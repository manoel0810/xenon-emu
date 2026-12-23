// Derived from Xenia (BSD-3-Clause), Copyright (c) 2015 Ben Vanik; file headers: Copyright 2026 Xenia Canary.
// See docs/THIRD_PARTY.md. Xenia Canary commit 451f915566d57436555c6eb4ee77bb4717eb01de:
//   src/xenia/gpu/spirv_shader_translator.cc       control flow, loops, VTE/viewport position epilogue
//   src/xenia/gpu/spirv_shader_translator_alu.cc   SM3 multiply, cube, dot products, scalar/vector opcodes
//   src/xenia/gpu/spirv_shader_translator_fetch.cc pull-model vertex fetch unpacking & normalization
//   src/xenia/gpu/d3d12/pipeline_cache.cc          RECTLIST longest-edge diagonal mirroring
//
//! Translates `XenosShaderIr` (Vertex and Pixel shaders) into valid WGSL shaders for `wgpu`.
//!
//! Features supported in Phase 2:
//! - Linear (`Exec`/`CondExec`/`CondExecPred`) and non-linear (`LoopStart`/`LoopEnd`/`CondJmp`/`CondCall`/`Return`) CF.
//! - Full dual-issue Xenos vector (0..=29) and scalar (0..=50) ALU opcodes with SM3 `0*NaN=+0`,
//!   `ps` previous-scalar retention, `a0`/`aL` relative addressing, `p0` predication, clamps, and `kill` -> `discard`.
//! - Pull-model vertex fetch (`vfetch_full` / `vfetch_mini`) with endian swap, bounds zeroing,
//!   15 `VertexFormat`s, signed/unsigned/normalized/integer/no-zero-RF modes, and `exp_adjust`.
//! - Xenos VTE / viewport / D3D9 pixel-center / window-offset position epilogue and GPU-side
//!   `RECTLIST` longest-edge diagonal mirroring (zero Geometry Shader needed).
//! - Texture fetch stub (`xenos_tfetch`) ready to bind to Phase 3's GPU `TextureCache`.

use std::fmt::Write as _;

use bytemuck::{Pod, Zeroable};

use crate::gpu::hw::shader_ir::{CfBlock, ExecGuard, IrOp, XenosShaderIr};
use crate::gpu::ucode::{
    export, fetch_dest_component_swizzle, swizzled_component_index, AluInstruction,
    FetchInstruction, ShaderType, SCALAR_OPCODES, SCALAR_RETAIN_PREV, VECTOR_OPCODES,
};

/// Maximum inter-stage `vec4<f32>` interpolators passed between translated VS and PS.
pub const MAX_WGSL_INTERPOLATORS: usize = 15;

/// Shared system-constants uniform block (`@group(0) @binding(0)`), strictly 16-byte aligned.
#[repr(C)]
#[derive(Debug, Clone, Copy, Pod, Zeroable)]
pub struct XenonSysConstants {
    /// `[PA_CL_VTE_CNTL, PA_CL_CLIP_CNTL, PA_SU_VTX_CNTL, PA_SU_SC_MODE_CNTL]`
    pub ctl: [u32; 4],
    /// `[VPORT_XSCALE, VPORT_XOFFSET, VPORT_YSCALE, VPORT_YOFFSET]`
    pub vport_xy: [f32; 4],
    /// `[VPORT_ZSCALE, VPORT_ZOFFSET, target_width, target_height]`
    pub vport_z_size: [f32; 4],
    /// `[window_offset_x, window_offset_y, 0.0, 0.0]`
    pub window_offset: [f32; 4],
    /// `[is_rectlist (0/1), alpha_test_enable (0/1), alpha_test_func (0..7), 0]`
    pub flags: [u32; 4],
    /// `[alpha_test_ref, 0.0, 0.0, 0.0]`
    pub alpha_ref: [f32; 4],
    /// 256 boolean constants packed as 8×u32 (`bool_consts[w >> 2][w & 3]`).
    pub bool_consts: [[u32; 4]; 2],
    /// 32 loop constants packed as 8×vec4<u32>.
    pub loop_consts: [[u32; 4]; 8],
}

impl Default for XenonSysConstants {
    fn default() -> Self {
        Self::zeroed()
    }
}

/// Translated WGSL source code plus metadata required to bind/cache a `wgpu::ShaderModule`.
#[derive(Debug, Clone)]
pub struct TranslatedWgsl {
    pub shader_type: ShaderType,
    pub hash: u64,
    pub interp_count: usize,
    pub wgsl: String,
}

const SHARED_HEADER: &str = r#"
struct XenonSysConstants {
    ctl: vec4<u32>,
    vport_xy: vec4<f32>,
    vport_z_size: vec4<f32>,
    window_offset: vec4<f32>,
    flags: vec4<u32>,
    alpha_ref: vec4<f32>,
    bool_consts: array<vec4<u32>, 2>,
    loop_consts: array<vec4<u32>, 8>,
};

@group(0) @binding(0) var<uniform> sys: XenonSysConstants;
@group(0) @binding(1) var<uniform> float_consts: array<vec4<f32>, 512>;

fn xenos_alpha_pass(func: u32, a: f32, r: f32) -> bool {
    switch (func & 7u) {
        case 0u: { return false; }
        case 1u: { return a < r; }
        case 2u: { return a == r; }
        case 3u: { return a <= r; }
        case 4u: { return a > r; }
        case 5u: { return a != r; }
        case 6u: { return a >= r; }
        default: { return true; }
    }
}

fn bool_const(addr: u32) -> bool {
    let a = addr & 255u;
    let w_idx = a >> 5u;
    let word = sys.bool_consts[w_idx >> 2u][w_idx & 3u];
    return ((word >> (a & 31u)) & 1u) != 0u;
}

fn loop_const(id: u32) -> u32 {
    let i = id & 31u;
    return sys.loop_consts[i >> 2u][i & 3u];
}

fn mul_sm3(a: f32, b: f32) -> f32 {
    return select(a * b, 0.0, a == 0.0 || b == 0.0);
}

fn mul_sm3_v4(a: vec4<f32>, b: vec4<f32>) -> vec4<f32> {
    return vec4<f32>(
        mul_sm3(a.x, b.x),
        mul_sm3(a.y, b.y),
        mul_sm3(a.z, b.z),
        mul_sm3(a.w, b.w)
    );
}

fn xenos_max(a: f32, b: f32) -> f32 {
    return select(b, a, a >= b);
}

fn xenos_min(a: f32, b: f32) -> f32 {
    return select(b, a, a < b);
}

fn xenos_max_v4(a: vec4<f32>, b: vec4<f32>) -> vec4<f32> {
    return vec4<f32>(xenos_max(a.x, b.x), xenos_max(a.y, b.y), xenos_max(a.z, b.z), xenos_max(a.w, b.w));
}

fn xenos_min_v4(a: vec4<f32>, b: vec4<f32>) -> vec4<f32> {
    return vec4<f32>(xenos_min(a.x, b.x), xenos_min(a.y, b.y), xenos_min(a.z, b.z), xenos_min(a.w, b.w));
}

fn xenos_addr(v: f32) -> i32 {
    let f = floor(v);
    if (!(f >= -256.0)) { return -256; }
    if (f > 255.0) { return 255; }
    return i32(f);
}

fn xenos_rcp(a: f32) -> f32 {
    if (a == 1.0) { return 1.0; }
    return 1.0 / a;
}

fn xenos_rsq(a: f32) -> f32 {
    if (a == 1.0) { return 1.0; }
    return 1.0 / sqrt(a);
}

fn xenos_exp2(a: f32) -> f32 {
    if (a == 0.0) { return 1.0; }
    return exp2(a);
}

fn xenos_log2(a: f32) -> f32 {
    if (a == 1.0) { return 0.0; }
    return log2(a);
}

fn xenos_cube(a: vec4<f32>) -> vec4<f32> {
    let z = a.x;
    let x = a.z;
    let y = a.w;
    let az = abs(z);
    let ax = abs(x);
    let ay = abs(y);
    if (az >= ax && az >= ay) {
        return vec4<f32>(-y, select(x, -x, z < 0.0), 2.0 * z, select(4.0, 5.0, z < 0.0));
    } else if (ay >= ax) {
        return vec4<f32>(select(z, -z, y < 0.0), x, 2.0 * y, select(2.0, 3.0, y < 0.0));
    }
    return vec4<f32>(-y, select(-z, z, x < 0.0), 2.0 * x, select(0.0, 1.0, x < 0.0));
}
"#;

const TEX_SAMPLING_HEADER: &str = r#"
struct TexSlotMeta {
    dims_flags: vec4<u32>,
    params: vec4<f32>,
};

@group(1) @binding(0) var<uniform> tex_meta: array<TexSlotMeta, 8>;
@group(1) @binding(1) var tex_0: texture_2d<f32>;
@group(1) @binding(2) var tex_1: texture_2d<f32>;
@group(1) @binding(3) var tex_2: texture_2d<f32>;
@group(1) @binding(4) var tex_3: texture_2d<f32>;
@group(1) @binding(5) var tex_4: texture_2d<f32>;
@group(1) @binding(6) var tex_5: texture_2d<f32>;
@group(1) @binding(7) var tex_6: texture_2d<f32>;
@group(1) @binding(8) var tex_7: texture_2d<f32>;

fn xenos_clamp_coord(t: i32, size: i32, mode: u32) -> i32 {
    if (size <= 0) { return 0; }
    switch (mode & 7u) {
        case 0u: { // Wrap
            return ((t % size) + size) % size;
        }
        case 1u: { // Mirror
            let q = select((t - size + 1) / size, t / size, t >= 0);
            let r = ((t % size) + size) % size;
            return select(size - 1 - r, r, (abs(q) & 1) == 0);
        }
        case 3u, 4u, 5u: { // BorderColor / MirrorOnceBorder
            if (t < 0 || t >= size) { return -1; }
            return t;
        }
        default: { // ClampToEdge (2, 6, ...)
            return clamp(t, 0, size - 1);
        }
    }
}

fn load_bound_texel(slot: u32, xy: vec2<i32>) -> vec4<f32> {
    switch (slot) {
        case 0u: { return textureLoad(tex_0, xy, 0); }
        case 1u: { return textureLoad(tex_1, xy, 0); }
        case 2u: { return textureLoad(tex_2, xy, 0); }
        case 3u: { return textureLoad(tex_3, xy, 0); }
        case 4u: { return textureLoad(tex_4, xy, 0); }
        case 5u: { return textureLoad(tex_5, xy, 0); }
        case 6u: { return textureLoad(tex_6, xy, 0); }
        case 7u: { return textureLoad(tex_7, xy, 0); }
        default: { return vec4<f32>(1.0, 1.0, 1.0, 1.0); }
    }
}

fn xenos_swizzle_comp(raw: vec4<f32>, swz: u32) -> f32 {
    switch (swz & 7u) {
        case 0u: { return raw.x; }
        case 1u: { return raw.y; }
        case 2u: { return raw.z; }
        case 3u: { return raw.w; }
        case 4u: { return 0.0; }
        case 5u: { return 1.0; }
        default: { return 0.0; }
    }
}

fn xenos_sample_texel_2d(slot: u32, x_coord: i32, y_coord: i32) -> vec4<f32> {
    let tm = tex_meta[slot];
    let w = i32(tm.dims_flags.x);
    let h = i32(tm.dims_flags.y);
    let flags = tm.dims_flags.z;
    let cx = xenos_clamp_coord(x_coord, w, flags & 7u);
    let cy = xenos_clamp_coord(y_coord, h, (flags >> 3u) & 7u);
    if (cx < 0 || cy < 0) {
        let b = select(0.0, 1.0, ((flags >> 8u) & 3u) == 1u);
        return vec4<f32>(b, b, b, b);
    }
    let raw = load_bound_texel(slot, vec2<i32>(cx, cy));
    let swz = tm.dims_flags.w;
    let swizzled = vec4<f32>(
        xenos_swizzle_comp(raw, swz),
        xenos_swizzle_comp(raw, swz >> 3u),
        xenos_swizzle_comp(raw, swz >> 6u),
        xenos_swizzle_comp(raw, swz >> 9u)
    );
    return swizzled * tm.params.x;
}

fn xenos_tfetch_2d(
    slot: u32,
    coords: vec4<f32>,
    unnormalized: bool,
    off_x: f32,
    off_y: f32,
    inst_filter: u32
) -> vec4<f32> {
    if (slot >= 8u) {
        return vec4<f32>(1.0, 1.0, 1.0, 1.0);
    }
    let tm = tex_meta[slot];
    let flags = tm.dims_flags.z;
    if (((flags >> 10u) & 1u) == 0u || tm.dims_flags.x == 0u || tm.dims_flags.y == 0u) {
        return vec4<f32>(0.0, 0.0, 0.0, 0.0);
    }
    let wf = f32(tm.dims_flags.x);
    let hf = f32(tm.dims_flags.y);
    let u = select(coords.x * wf, coords.x, unnormalized) + off_x;
    let v = select(coords.y * hf, coords.y, unnormalized) + off_y;
    let filter_mode = select(inst_filter, (flags >> 6u) & 3u, inst_filter == 3u);
    if (filter_mode == 0u) {
        return xenos_sample_texel_2d(slot, i32(floor(u)), i32(floor(v)));
    }
    let u_prime = u - 0.5;
    let v_prime = v - 0.5;
    let x0 = i32(floor(u_prime));
    let y0 = i32(floor(v_prime));
    let fx = u_prime - f32(x0);
    let fy = v_prime - f32(y0);
    let t00 = xenos_sample_texel_2d(slot, x0, y0);
    let t10 = xenos_sample_texel_2d(slot, x0 + 1, y0);
    let t01 = xenos_sample_texel_2d(slot, x0, y0 + 1);
    let t11 = xenos_sample_texel_2d(slot, x0 + 1, y0 + 1);
    let w00 = (1.0 - fx) * (1.0 - fy);
    let w10 = fx * (1.0 - fy);
    let w01 = (1.0 - fx) * fy;
    let w11 = fx * fy;
    return t00 * w00 + t10 * w10 + t01 * w01 + t11 * w11;
}
"#;

const VS_PULL_HELPERS: &str = r#"
@group(0) @binding(2) var<storage, read> vfetch_meta: array<vec4<u32>, 96>;
@group(0) @binding(3) var<storage, read> vfetch_data: array<u32>;
@group(0) @binding(4) var<storage, read> draw_indices: array<u32>;

fn xenos_endian_swap(v: u32, endian: u32) -> u32 {
    let e = endian & 3u;
    if (e == 0u) {
        return ((v & 0x000000FFu) << 24u) | ((v & 0x0000FF00u) << 8u) | ((v & 0x00FF0000u) >> 8u) | ((v & 0xFF000000u) >> 24u);
    } else if (e == 1u) {
        return (v << 16u) | (v >> 16u);
    } else if (e == 2u) {
        return v;
    }
    return ((v << 8u) & 0xFF00FF00u) | ((v >> 8u) & 0x00FF00FFu);
}

fn vfetch_word(const_idx: u32, word_idx: i32) -> u32 {
    let vf_meta = vfetch_meta[const_idx];
    if (word_idx < 0 || u32(word_idx) >= vf_meta.y) {
        return 0u;
    }
    return xenos_endian_swap(vfetch_data[vf_meta.x + u32(word_idx)], vf_meta.z);
}

fn unpack_comp(raw_bits: u32, width: u32, is_signed: bool, is_int: bool, no_zero: bool) -> f32 {
    let mask = select((1u << width) - 1u, 0xFFFFFFFFu, width >= 32u);
    let u = raw_bits & mask;
    if (is_signed) {
        let shift = 32u - width;
        let s = bitcast<i32>(u << shift) >> shift;
        let f = f32(s);
        if (is_int) { return f; }
        let max_v = f32((1u << (width - 1u)) - 1u);
        if (no_zero) {
            return (f + 0.5) / (max_v + 0.5);
        }
        return max(f / max_v, -1.0);
    }
    let f = f32(u);
    if (is_int) { return f; }
    let max_v = f32(mask);
    return f / max_v;
}

fn unpack_vertex_fmt(
    const_idx: u32,
    base_word: i32,
    fmt: u32,
    is_signed: bool,
    is_int: bool,
    no_zero: bool,
    exp_adjust: i32
) -> vec4<f32> {
    let w0 = vfetch_word(const_idx, base_word);
    var out = vec4<f32>(0.0, 0.0, 0.0, 0.0);
    switch (fmt) {
        case 6u: { // FMT_8_8_8_8
            out = vec4<f32>(
                unpack_comp(w0, 8u, is_signed, is_int, no_zero),
                unpack_comp(w0 >> 8u, 8u, is_signed, is_int, no_zero),
                unpack_comp(w0 >> 16u, 8u, is_signed, is_int, no_zero),
                unpack_comp(w0 >> 24u, 8u, is_signed, is_int, no_zero)
            );
        }
        case 7u: { // FMT_2_10_10_10
            out = vec4<f32>(
                unpack_comp(w0, 10u, is_signed, is_int, no_zero),
                unpack_comp(w0 >> 10u, 10u, is_signed, is_int, no_zero),
                unpack_comp(w0 >> 20u, 10u, is_signed, is_int, no_zero),
                unpack_comp(w0 >> 30u, 2u, is_signed, is_int, no_zero)
            );
        }
        case 16u: { // FMT_10_11_11
            out = vec4<f32>(
                unpack_comp(w0, 11u, is_signed, is_int, no_zero),
                unpack_comp(w0 >> 11u, 11u, is_signed, is_int, no_zero),
                unpack_comp(w0 >> 22u, 10u, is_signed, is_int, no_zero),
                0.0
            );
        }
        case 17u: { // FMT_11_11_10
            out = vec4<f32>(
                unpack_comp(w0, 10u, is_signed, is_int, no_zero),
                unpack_comp(w0 >> 10u, 11u, is_signed, is_int, no_zero),
                unpack_comp(w0 >> 21u, 11u, is_signed, is_int, no_zero),
                0.0
            );
        }
        case 25u: { // FMT_16_16
            out = vec4<f32>(
                unpack_comp(w0, 16u, is_signed, is_int, no_zero),
                unpack_comp(w0 >> 16u, 16u, is_signed, is_int, no_zero),
                0.0,
                0.0
            );
        }
        case 26u: { // FMT_16_16_16_16
            let w1 = vfetch_word(const_idx, base_word + 1);
            out = vec4<f32>(
                unpack_comp(w0, 16u, is_signed, is_int, no_zero),
                unpack_comp(w0 >> 16u, 16u, is_signed, is_int, no_zero),
                unpack_comp(w1, 16u, is_signed, is_int, no_zero),
                unpack_comp(w1 >> 16u, 16u, is_signed, is_int, no_zero)
            );
        }
        case 31u: { // FMT_16_16_FLOAT
            let h = unpack2x16float(w0);
            out = vec4<f32>(h.x, h.y, 0.0, 0.0);
        }
        case 32u: { // FMT_16_16_16_16_FLOAT
            let h0 = unpack2x16float(w0);
            let h1 = unpack2x16float(vfetch_word(const_idx, base_word + 1));
            out = vec4<f32>(h0.x, h0.y, h1.x, h1.y);
        }
        case 33u: { // FMT_32
            out = vec4<f32>(unpack_comp(w0, 32u, is_signed, is_int, no_zero), 0.0, 0.0, 0.0);
        }
        case 34u: { // FMT_32_32
            let w1 = vfetch_word(const_idx, base_word + 1);
            out = vec4<f32>(
                unpack_comp(w0, 32u, is_signed, is_int, no_zero),
                unpack_comp(w1, 32u, is_signed, is_int, no_zero),
                0.0,
                0.0
            );
        }
        case 35u: { // FMT_32_32_32_32
            let w1 = vfetch_word(const_idx, base_word + 1);
            let w2 = vfetch_word(const_idx, base_word + 2);
            let w3 = vfetch_word(const_idx, base_word + 3);
            out = vec4<f32>(
                unpack_comp(w0, 32u, is_signed, is_int, no_zero),
                unpack_comp(w1, 32u, is_signed, is_int, no_zero),
                unpack_comp(w2, 32u, is_signed, is_int, no_zero),
                unpack_comp(w3, 32u, is_signed, is_int, no_zero)
            );
        }
        case 36u: { // FMT_32_FLOAT
            out = vec4<f32>(bitcast<f32>(w0), 0.0, 0.0, 0.0);
        }
        case 37u: { // FMT_32_32_FLOAT
            let w1 = vfetch_word(const_idx, base_word + 1);
            out = vec4<f32>(bitcast<f32>(w0), bitcast<f32>(w1), 0.0, 0.0);
        }
        case 57u: { // FMT_32_32_32_FLOAT
            let w1 = vfetch_word(const_idx, base_word + 1);
            let w2 = vfetch_word(const_idx, base_word + 2);
            out = vec4<f32>(bitcast<f32>(w0), bitcast<f32>(w1), bitcast<f32>(w2), 0.0);
        }
        case 38u: { // FMT_32_32_32_32_FLOAT
            let w1 = vfetch_word(const_idx, base_word + 1);
            let w2 = vfetch_word(const_idx, base_word + 2);
            let w3 = vfetch_word(const_idx, base_word + 3);
            out = vec4<f32>(bitcast<f32>(w0), bitcast<f32>(w1), bitcast<f32>(w2), bitcast<f32>(w3));
        }
        default: {}
    }
    if (exp_adjust != 0) {
        out = out * exp2(f32(exp_adjust));
    }
    return out;
}

fn xenos_epilogue_to_ndc(p: vec4<f32>) -> vec4<f32> {
    let vte = sys.ctl.x;
    let clip_cntl = sys.ctl.y;
    let su_vtx = sys.ctl.z;
    let su_sc = sys.ctl.w;

    // 1. Xenia position epilogue (clip_position in primitive.rs)
    let w = select(1.0 / p.w, p.w, (vte & (1u << 10u)) != 0u);
    let xy = select(1.0, w, (vte & (1u << 8u)) != 0u);
    let zs = select(1.0, w, (vte & (1u << 9u)) != 0u);
    let clip_pos = vec4<f32>(p.x * xy, p.y * xy, p.z * zs, w);

    // 2. Viewport transform to screen pixels, then convert to wgpu NDC (x: -1..1, y: +1..-1, z: 0..1)
    let inv_w = 1.0 / clip_pos.w;
    let nx = clip_pos.x * inv_w;
    let ny = clip_pos.y * inv_w;
    var nz = clip_pos.z * inv_w;
    if ((clip_cntl & (1u << 19u)) == 0u) {
        nz = nz * 0.5 + 0.5;
    }
    let sx_scale = select(1.0, sys.vport_xy.x, (vte & 1u) != 0u);
    let sx_off = select(0.0, sys.vport_xy.y, (vte & 2u) != 0u);
    let sy_scale = select(1.0, sys.vport_xy.z, (vte & 4u) != 0u);
    let sy_off = select(0.0, sys.vport_xy.w, (vte & 8u) != 0u);
    let sz_scale = select(1.0, sys.vport_z_size.x, (vte & 16u) != 0u);
    let sz_off = select(0.0, sys.vport_z_size.y, (vte & 32u) != 0u);

    var sx = nx * sx_scale + sx_off;
    var sy = ny * sy_scale + sy_off;
    let sz = clamp(nz * sz_scale + sz_off, 0.0, 1.0);

    // D3D9 pixel centers are at integer coordinates when PA_SU_VTX_CNTL.pix_center == 0
    if ((su_vtx & 1u) == 0u) {
        sx = sx + 0.5;
        sy = sy + 0.5;
    }
    if ((su_sc & (1u << 16u)) != 0u) {
        sx = sx + sys.window_offset.x;
        sy = sy + sys.window_offset.y;
    }

    let ndc_x = (sx / sys.vport_z_size.z) * 2.0 - 1.0;
    let ndc_y = 1.0 - (sy / sys.vport_z_size.w) * 2.0;
    let out_w = select(1.0, clip_pos.w, sys.flags.x == 0u && abs(clip_pos.w) > 1e-6);
    return vec4<f32>(ndc_x * out_w, ndc_y * out_w, sz * out_w, out_w);
}
"#;

const MEMEXPORT_HEADER: &str = r#"
struct MemExportRecord {
    ea_bits: vec4<u32>,
    flags_info: vec4<u32>,
    em0: vec4<u32>,
    em1: vec4<u32>,
    em2: vec4<u32>,
    em3: vec4<u32>,
    em4: vec4<u32>,
};
struct MemExportBuffer {
    count: atomic<u32>,
    _pad0: u32,
    _pad1: u32,
    _pad2: u32,
    records: array<MemExportRecord>,
};
@group(2) @binding(0) var<storage, read_write> memexport_buf: MemExportBuffer;

fn xenos_flush_memexport(
    ea: vec4<f32>,
    em0: vec4<f32>,
    em1: vec4<f32>,
    em2: vec4<f32>,
    em3: vec4<f32>,
    em4: vec4<f32>,
    written_mask: u32,
) {
    if (written_mask == 0u) {
        return;
    }
    let idx = atomicAdd(&memexport_buf.count, 1u);
    if (idx < arrayLength(&memexport_buf.records)) {
        memexport_buf.records[idx] = MemExportRecord(
            bitcast<vec4<u32>>(ea),
            vec4<u32>(written_mask, 0u, 0u, 0u),
            bitcast<vec4<u32>>(em0),
            bitcast<vec4<u32>>(em1),
            bitcast<vec4<u32>>(em2),
            bitcast<vec4<u32>>(em3),
            bitcast<vec4<u32>>(em4),
        );
    }
}
"#;

/// Translates an analyzed `XenosShaderIr` into WGSL source code.
/// `interp_count` (`0..=15`) defines the shared VS->PS inter-stage `@location(0..interp_count)` contract.
pub fn translate_to_wgsl(ir: &XenosShaderIr, interp_count: usize) -> TranslatedWgsl {
    let interp_count = interp_count.min(MAX_WGSL_INTERPOLATORS);
    let mut s = String::with_capacity(6144);
    s.push_str(SHARED_HEADER);
    if !ir.used_tfetch_constants.is_empty() {
        s.push_str(TEX_SAMPLING_HEADER);
    }
    if ir.uses_memexport {
        s.push_str(MEMEXPORT_HEADER);
    }

    match ir.shader_type {
        ShaderType::Vertex => emit_vertex_shader(&mut s, ir, interp_count),
        ShaderType::Pixel => emit_pixel_shader(&mut s, ir, interp_count),
    }

    TranslatedWgsl {
        shader_type: ir.shader_type,
        hash: ir.hash,
        interp_count,
        wgsl: s,
    }
}

fn emit_vertex_shader(s: &mut String, ir: &XenosShaderIr, interp_count: usize) {
    s.push_str(VS_PULL_HELPERS);
    let _ = writeln!(s, "\nstruct VsOut {{");
    let _ = writeln!(s, "    @builtin(position) pos: vec4<f32>,");
    for i in 0..interp_count {
        let _ = writeln!(s, "    @location({i}) o{i}: vec4<f32>,");
    }
    let _ = writeln!(s, "}};\n");

    let _ = writeln!(s, "fn eval_vertex(vertex_idx: u32) -> VsOut {{");
    emit_state_decls(s, ir, true);
    let _ = writeln!(s, "    r[0] = vec4<f32>(f32(vertex_idx), 0.0, 0.0, 0.0);");
    let _ = writeln!(s, "    var e_pos: vec4<f32> = vec4<f32>(0.0, 0.0, 0.0, 1.0);");
    for i in 0..interp_count {
        let _ = writeln!(s, "    var o{i}: vec4<f32> = vec4<f32>(0.0, 0.0, 0.0, 0.0);");
    }

    emit_cf_body(s, ir, interp_count);

    if ir.uses_memexport {
        let _ = writeln!(s, "    xenos_flush_memexport(eA, eM0, eM1, eM2, eM3, eM4, eM_written);");
    }

    let _ = writeln!(s, "    var out: VsOut;");
    let _ = writeln!(s, "    out.pos = xenos_epilogue_to_ndc(e_pos);");
    for i in 0..interp_count {
        let _ = writeln!(s, "    out.o{i} = o{i};");
    }
    let _ = writeln!(s, "    return out;");
    let _ = writeln!(s, "}}\n");

    // Helper for RECTLIST mirrored 4th vertex: v_a + v_b - v_opp.
    let _ = writeln!(s, "fn mirror_vs_out(opp: VsOut, a: VsOut, b: VsOut) -> VsOut {{");
    let _ = writeln!(s, "    var out: VsOut;");
    let _ = writeln!(s, "    out.pos = a.pos + b.pos - opp.pos;");
    for i in 0..interp_count {
        let _ = writeln!(s, "    out.o{i} = a.o{i} + b.o{i} - opp.o{i};");
    }
    let _ = writeln!(s, "    return out;");
    let _ = writeln!(s, "}}\n");

    let _ = writeln!(s, "@vertex");
    let _ = writeln!(s, "fn vs_main(@builtin(vertex_index) vi: u32) -> VsOut {{");
    let _ = writeln!(s, "    if (sys.flags.x == 0u) {{");
    let _ = writeln!(s, "        return eval_vertex(draw_indices[vi]);");
    let _ = writeln!(s, "    }}");
    let _ = writeln!(s, "    // RECTLIST GPU expansion (longest edge is the diagonal, mirroring Xenia GS):");
    let _ = writeln!(s, "    let rect_base = (vi / 6u) * 3u;");
    let _ = writeln!(s, "    let corner = vi % 6u;");
    let _ = writeln!(s, "    let v0 = eval_vertex(draw_indices[rect_base]);");
    let _ = writeln!(s, "    let v1 = eval_vertex(draw_indices[rect_base + 1u]);");
    let _ = writeln!(s, "    let v2 = eval_vertex(draw_indices[rect_base + 2u]);");
    let _ = writeln!(s, "    if (corner == 0u) {{ return v0; }}");
    let _ = writeln!(s, "    if (corner == 1u) {{ return v1; }}");
    let _ = writeln!(s, "    if (corner == 2u) {{ return v2; }}");
    let _ = writeln!(s, "    let d01 = dot(v0.pos.xy - v1.pos.xy, v0.pos.xy - v1.pos.xy);");
    let _ = writeln!(s, "    let d12 = dot(v1.pos.xy - v2.pos.xy, v1.pos.xy - v2.pos.xy);");
    let _ = writeln!(s, "    let d20 = dot(v2.pos.xy - v0.pos.xy, v2.pos.xy - v0.pos.xy);");
    let _ = writeln!(s, "    if (d12 >= d01 && d12 >= d20) {{");
    let _ = writeln!(s, "        if (corner == 3u) {{ return v1; }}");
    let _ = writeln!(s, "        if (corner == 4u) {{ return v2; }}");
    let _ = writeln!(s, "        return mirror_vs_out(v0, v1, v2);");
    let _ = writeln!(s, "    }} else if (d20 >= d01) {{");
    let _ = writeln!(s, "        if (corner == 3u) {{ return v2; }}");
    let _ = writeln!(s, "        if (corner == 4u) {{ return v0; }}");
    let _ = writeln!(s, "        return mirror_vs_out(v1, v0, v2);");
    let _ = writeln!(s, "    }}");
    let _ = writeln!(s, "    if (corner == 3u) {{ return v0; }}");
    let _ = writeln!(s, "    if (corner == 4u) {{ return v1; }}");
    let _ = writeln!(s, "    return mirror_vs_out(v2, v0, v1);");
    let _ = writeln!(s, "}}");
}

fn emit_pixel_shader(s: &mut String, ir: &XenosShaderIr, interp_count: usize) {
    let _ = writeln!(s, "\nstruct PsIn {{");
    let _ = writeln!(s, "    @builtin(position) pos: vec4<f32>,");
    for i in 0..interp_count {
        let _ = writeln!(s, "    @location({i}) o{i}: vec4<f32>,");
    }
    let _ = writeln!(s, "}};\n");

    if ir.exports_depth {
        let _ = writeln!(s, "struct PsOut {{");
        let _ = writeln!(s, "    @location(0) color: vec4<f32>,");
        let _ = writeln!(s, "    @builtin(frag_depth) depth: f32,");
        let _ = writeln!(s, "}};\n");
    }

    let _ = writeln!(s, "@fragment");
    if ir.exports_depth {
        let _ = writeln!(s, "fn fs_main(in: PsIn) -> PsOut {{");
    } else {
        let _ = writeln!(s, "fn fs_main(in: PsIn) -> @location(0) vec4<f32> {{");
    }
    emit_state_decls(s, ir, false);
    let reg_cap = ir.temps_used.max(interp_count).clamp(1, 64);
    for i in 0..interp_count.min(reg_cap) {
        let _ = writeln!(s, "    r[{i}] = in.o{i};");
    }
    let _ = writeln!(s, "    var oC0: vec4<f32> = vec4<f32>(0.0, 0.0, 0.0, 1.0);");
    if ir.exports_depth {
        let _ = writeln!(s, "    var oDepth: vec4<f32> = vec4<f32>(in.pos.z, 0.0, 0.0, 0.0);");
    }
    let _ = writeln!(s, "    var killed: bool = false;");

    emit_cf_body(s, ir, interp_count);

    if ir.uses_memexport {
        let _ = writeln!(s, "    if (!killed) {{ xenos_flush_memexport(eA, eM0, eM1, eM2, eM3, eM4, eM_written); }}");
    }

    let _ = writeln!(s, "    if (killed) {{ discard; }}");
    let _ = writeln!(s, "    if (sys.flags.y != 0u && !xenos_alpha_pass(sys.flags.z, oC0.a, sys.alpha_ref.x)) {{ discard; }}");
    if ir.exports_depth {
        let _ = writeln!(s, "    var out: PsOut;");
        let _ = writeln!(s, "    out.color = clamp(oC0, vec4<f32>(0.0), vec4<f32>(1.0));");
        let _ = writeln!(s, "    out.depth = clamp(oDepth.x, 0.0, 1.0);");
        let _ = writeln!(s, "    return out;");
    } else {
        let _ = writeln!(s, "    return clamp(oC0, vec4<f32>(0.0), vec4<f32>(1.0));");
    }
    let _ = writeln!(s, "}}");
}

fn emit_state_decls(s: &mut String, ir: &XenosShaderIr, _is_vs: bool) {
    let _ = writeln!(s, "    var r: array<vec4<f32>, 64>;");
    let _ = writeln!(s, "    var ps: f32 = 0.0;");
    let _ = writeln!(s, "    var a0: i32 = 0;");
    let _ = writeln!(s, "    var al: i32 = 0;");
    let _ = writeln!(s, "    var p0: bool = false;");
    if ir.uses_memexport {
        let _ = writeln!(s, "    var eA: vec4<f32> = vec4<f32>(0.0);");
        let _ = writeln!(s, "    var eM0: vec4<f32> = vec4<f32>(0.0);");
        let _ = writeln!(s, "    var eM1: vec4<f32> = vec4<f32>(0.0);");
        let _ = writeln!(s, "    var eM2: vec4<f32> = vec4<f32>(0.0);");
        let _ = writeln!(s, "    var eM3: vec4<f32> = vec4<f32>(0.0);");
        let _ = writeln!(s, "    var eM4: vec4<f32> = vec4<f32>(0.0);");
        let _ = writeln!(s, "    var eM_written: u32 = 0u;");
    }
    if ir.has_non_linear_cf {
        let _ = writeln!(s, "    var loop_count_stack: array<u32, 8>;");
        let _ = writeln!(s, "    var loop_al_stack: array<i32, 8>;");
        let _ = writeln!(s, "    var loop_sp: u32 = 0u;");
        let _ = writeln!(s, "    var call_stack: array<u32, 8>;");
        let _ = writeln!(s, "    var call_sp: u32 = 0u;");
    }
}

fn emit_cf_body(s: &mut String, ir: &XenosShaderIr, interp_count: usize) {
    if !ir.has_non_linear_cf {
        // Fast path: straight-line Exec / CondExec blocks without a CF state-machine loop.
        for block in &ir.blocks {
            if let CfBlock::Exec {
                guard,
                ends_shader,
                ops,
            } = block
            {
                emit_exec_block(s, ir, *guard, ops, interp_count, "    ");
                if *ends_shader {
                    break;
                }
            }
        }
        return;
    }

    // General structured CF state machine supporting loops, conditional jumps, and calls.
    let _ = writeln!(s, "    var pc: u32 = 0u;");
    let _ = writeln!(s, "    var step_guard: u32 = 0u;");
    let _ = writeln!(s, "    loop {{");
    let _ = writeln!(s, "        if (pc >= {}u || step_guard >= 65536u) {{ break; }}", ir.blocks.len());
    let _ = writeln!(s, "        step_guard = step_guard + 1u;");
    let _ = writeln!(s, "        var next_pc: u32 = pc + 1u;");
    let _ = writeln!(s, "        var done: bool = false;");
    let _ = writeln!(s, "        switch (pc) {{");
    for (idx, block) in ir.blocks.iter().enumerate() {
        let _ = writeln!(s, "            case {idx}u: {{");
        match block {
            CfBlock::Nop => {}
            CfBlock::Exec {
                guard,
                ends_shader,
                ops,
            } => {
                emit_exec_block(s, ir, *guard, ops, interp_count, "                ");
                if *ends_shader {
                    let _ = writeln!(s, "                done = true;");
                }
            }
            CfBlock::LoopStart {
                loop_id,
                target_cf,
                is_repeat,
            } => {
                let _ = writeln!(s, "                let lc = loop_const({loop_id}u);");
                let _ = writeln!(s, "                let cnt = lc & 0xFFu;");
                let _ = writeln!(s, "                if (cnt == 0u) {{");
                let _ = writeln!(s, "                    next_pc = {target_cf}u;");
                let _ = writeln!(s, "                }} else if (loop_sp < 8u) {{");
                let _ = writeln!(s, "                    loop_count_stack[loop_sp] = cnt;");
                let _ = writeln!(s, "                    loop_al_stack[loop_sp] = al;");
                let _ = writeln!(s, "                    loop_sp = loop_sp + 1u;");
                if !is_repeat {
                    let _ = writeln!(s, "                    al = i32((lc >> 8u) & 0xFFu);");
                }
                let _ = writeln!(s, "                }}");
            }
            CfBlock::LoopEnd {
                loop_id,
                target_cf,
                is_predicated_break,
                condition,
            } => {
                let _ = writeln!(s, "                let lc = loop_const({loop_id}u);");
                let _ = writeln!(s, "                if (loop_sp > 0u) {{");
                let _ = writeln!(s, "                    let top = loop_sp - 1u;");
                let _ = writeln!(s, "                    let rem = loop_count_stack[top] - 1u;");
                let pred_break = if *is_predicated_break {
                    format!(" || (p0 == {})", condition)
                } else {
                    String::new()
                };
                let _ = writeln!(s, "                    if (rem == 0u{pred_break}) {{");
                let _ = writeln!(s, "                        al = loop_al_stack[top];");
                let _ = writeln!(s, "                        loop_sp = top;");
                let _ = writeln!(s, "                    }} else {{");
                let _ = writeln!(s, "                        loop_count_stack[top] = rem;");
                let _ = writeln!(s, "                        let step_i8 = bitcast<i32>(((lc >> 16u) & 0xFFu) << 24u) >> 24u;");
                let _ = writeln!(s, "                        al = al + step_i8;");
                let _ = writeln!(s, "                        next_pc = {target_cf}u;");
                let _ = writeln!(s, "                    }}");
                let _ = writeln!(s, "                }}");
            }
            CfBlock::CondJmp {
                unconditional,
                predicated,
                bool_addr,
                condition,
                target_cf,
            } => {
                let cond_expr = cf_branch_cond(*unconditional, *predicated, *bool_addr, *condition);
                let _ = writeln!(s, "                if ({cond_expr}) {{ next_pc = {target_cf}u; }}");
            }
            CfBlock::CondCall {
                unconditional,
                predicated,
                bool_addr,
                condition,
                target_cf,
            } => {
                let cond_expr = cf_branch_cond(*unconditional, *predicated, *bool_addr, *condition);
                let _ = writeln!(s, "                if ({cond_expr}) {{");
                let _ = writeln!(s, "                    if (call_sp < 8u) {{ call_stack[call_sp] = pc + 1u; call_sp = call_sp + 1u; }}");
                let _ = writeln!(s, "                    next_pc = {target_cf}u;");
                let _ = writeln!(s, "                }}");
            }
            CfBlock::Return => {
                let _ = writeln!(s, "                if (call_sp > 0u) {{");
                let _ = writeln!(s, "                    call_sp = call_sp - 1u;");
                let _ = writeln!(s, "                    next_pc = call_stack[call_sp];");
                let _ = writeln!(s, "                }} else {{ done = true; }}");
            }
        }
        let _ = writeln!(s, "            }}");
    }
    let _ = writeln!(s, "            default: {{ done = true; }}");
    let _ = writeln!(s, "        }}");
    let _ = writeln!(s, "        if (done) {{ break; }}");
    let _ = writeln!(s, "        pc = next_pc;");
    let _ = writeln!(s, "    }}");
}

fn cf_branch_cond(unconditional: bool, predicated: bool, bool_addr: u32, condition: bool) -> String {
    if unconditional {
        "true".to_string()
    } else if predicated {
        format!("p0 == {condition}")
    } else {
        format!("bool_const({bool_addr}u) == {condition}")
    }
}

fn emit_exec_block(
    s: &mut String,
    ir: &XenosShaderIr,
    guard: ExecGuard,
    ops: &[IrOp],
    interp_count: usize,
    indent: &str,
) {
    let shader_type = ir.shader_type;
    let (inner_indent, close) = match guard {
        ExecGuard::Always => (indent.to_string(), false),
        ExecGuard::BoolConst { addr, condition } => {
            let _ = writeln!(s, "{indent}if (bool_const({addr}u) == {condition}) {{");
            (format!("{indent}    "), true)
        }
        ExecGuard::Predicate { condition } => {
            let _ = writeln!(s, "{indent}if (p0 == {condition}) {{");
            (format!("{indent}    "), true)
        }
    };

    for op in ops {
        match op {
            IrOp::Alu(a) => emit_alu(s, a, ir, interp_count, &inner_indent),
            IrOp::VertexFetch { op, full } => {
                if shader_type == ShaderType::Vertex {
                    emit_vfetch(s, op, full, &inner_indent);
                }
            }
            IrOp::TextureFetch(f) => emit_tfetch(s, f, ir, &inner_indent),
        }
    }

    if close {
        let _ = writeln!(s, "{indent}}}");
    }
}

fn temp_idx_expr(index: u32, relative: bool) -> String {
    if relative {
        format!("u32((i32({}u) + al) & 63)", index & 63)
    } else {
        format!("{}u", index & 63)
    }
}

fn emit_vfetch(s: &mut String, op: &FetchInstruction, full: &FetchInstruction, indent: &str) {
    let (ind, close) = if op.is_predicated() {
        let _ = writeln!(s, "{indent}if (p0 == {}) {{", op.predicate_condition());
        (format!("{indent}    "), true)
    } else {
        let _ = writeln!(s, "{indent}{{");
        (format!("{indent}    "), true)
    };

    let src_idx = temp_idx_expr(full.src(), full.is_src_relative());
    let src_comp = full.vf_src_swizzle() & 3;
    let comp_ch = ['x', 'y', 'z', 'w'][src_comp as usize];
    let rounded = if full.vf_is_index_rounded() { " + 0.5" } else { "" };
    let stride = full.vf_stride();
    let offset = op.vf_offset();
    let const_idx = full.vf_fetch_constant_index();
    let fmt = op.vf_data_format();
    let is_signed = op.vf_is_signed();
    let is_int = !op.vf_is_normalized();
    let no_zero = op.vf_signed_rf_mode() == 1;
    let exp_adj = op.vf_exp_adjust();

    let _ = writeln!(s, "{ind}let vf_idx_f = r[{src_idx}].{comp_ch}{rounded};");
    let _ = writeln!(s, "{ind}let vf_word = i32(floor(vf_idx_f)) * {stride} + ({offset});");
    let _ = writeln!(
        s,
        "{ind}let vf_val = unpack_vertex_fmt({const_idx}u, vf_word, {fmt}u, {is_signed}, {is_int}, {no_zero}, {exp_adj});"
    );
    emit_fetch_dest_write(s, op, "vf_val", &ind);

    if close {
        let _ = writeln!(s, "{indent}}}");
    }
}

fn emit_tfetch(s: &mut String, op: &FetchInstruction, ir: &XenosShaderIr, indent: &str) {
    let _ = writeln!(
        s,
        "{indent}{}",
        if op.is_predicated() {
            format!("if (p0 == {}) {{", op.predicate_condition())
        } else {
            "{".to_string()
        }
    );
    let ind = format!("{indent}    ");
    let src_idx = temp_idx_expr(op.src(), op.is_src_relative());
    let swz = op.tf_src_swizzle();
    let c0 = ['x', 'y', 'z', 'w'][(swz & 3) as usize];
    let c1 = ['x', 'y', 'z', 'w'][((swz >> 2) & 3) as usize];
    let c2 = ['x', 'y', 'z', 'w'][((swz >> 4) & 3) as usize];
    let guest_slot = op.tf_fetch_constant_index();
    let local_slot = ir
        .used_tfetch_constants
        .iter()
        .position(|&c| c == guest_slot)
        .unwrap_or(8) as u32;
    let unnorm = op.tf_unnormalized_coordinates();
    let off_x = op.tf_offset_x();
    let off_y = op.tf_offset_y();
    let mag_filter = op.tf_mag_filter();
    let _ = writeln!(s, "{ind}let tf_s = r[{src_idx}];");
    let _ = writeln!(
        s,
        "{ind}let tf_val = xenos_tfetch_2d({local_slot}u, vec4<f32>(tf_s.{c0}, tf_s.{c1}, tf_s.{c2}, 0.0), {unnorm}, {off_x:.6}, {off_y:.6}, {mag_filter}u);"
    );
    emit_fetch_dest_write(s, op, "tf_val", &ind);
    let _ = writeln!(s, "{indent}}}");
}

fn emit_fetch_dest_write(s: &mut String, op: &FetchInstruction, val_var: &str, indent: &str) {
    let dst_idx = temp_idx_expr(op.dest(), op.is_dest_relative());
    let swz = op.dest_swizzle();
    let comp_names = ['x', 'y', 'z', 'w'];
    for (c, &ch) in comp_names.iter().enumerate() {
        match fetch_dest_component_swizzle(swz, c as u32) {
            k @ 0..=3 => {
                let src_ch = comp_names[k as usize];
                let _ = writeln!(s, "{indent}r[{dst_idx}].{ch} = {val_var}.{src_ch};");
            }
            5 => {
                let _ = writeln!(s, "{indent}r[{dst_idx}].{ch} = 1.0;");
            }
            7 => {} // keep
            _ => {
                let _ = writeln!(s, "{indent}r[{dst_idx}].{ch} = 0.0;");
            }
        }
    }
}

fn alu_src_expr(a: &AluInstruction, i: u32, shader_type: ShaderType) -> String {
    let reg = a.src_reg(i);
    let swz_bits = a.src_swizzle(i);
    let swz_chars: String = (0..4)
        .map(|c| ['x', 'y', 'z', 'w'][swizzled_component_index(swz_bits, c) as usize])
        .collect();
    let base_const = if shader_type == ShaderType::Pixel { 256u32 } else { 0u32 };

    let (raw, abs_flag) = if a.src_is_temp(i) {
        let idx = temp_idx_expr(reg & 0x3F, reg & 0x40 != 0);
        (format!("r[{idx}]"), reg & 0x80 != 0)
    } else if a.src_const_is_addressed(i) {
        let addr_reg = if a.is_const_address_register_relative() { "a0" } else { "al" };
        let idx = format!("({base_const}u + u32((i32({}u) + {addr_reg}) & 255))", reg & 0xFF);
        (format!("float_consts[{idx}]"), a.abs_constants())
    } else {
        let idx = base_const + (reg & 0xFF);
        (format!("float_consts[{idx}u]"), a.abs_constants())
    };

    let mut expr = format!("{raw}.{swz_chars}");
    if abs_flag {
        expr = format!("abs({expr})");
    }
    if a.src_negate(i) {
        expr = format!("(-({expr}))");
    }
    expr
}

fn emit_alu(
    s: &mut String,
    a: &AluInstruction,
    ir: &XenosShaderIr,
    interp_count: usize,
    indent: &str,
) {
    let shader_type = ir.shader_type;
    let _ = writeln!(
        s,
        "{indent}{}",
        if a.is_predicated() {
            format!("if (p0 == {}) {{", a.predicate_condition())
        } else {
            "{".to_string()
        }
    );
    let ind = format!("{indent}    ");

    let vop = a.vector_opcode();
    let sop = a.scalar_opcode();
    let v_count = VECTOR_OPCODES[vop as usize].operand_count();
    let s_info = &SCALAR_OPCODES[sop as usize];

    let has_v_side_effect = matches!(vop, 20..=27 | 29);
    let has_v_write = if a.is_export() {
        a.vector_op_result_write_mask() != 0
            || a.constant_0_write_mask() != 0
            || a.constant_1_write_mask() != 0
    } else {
        a.vector_write_mask() != 0
    };
    let need_v = has_v_write || has_v_side_effect;

    let has_s_write = if a.is_export() {
        a.scalar_op_result_write_mask() != 0
    } else {
        a.scalar_write_mask() != 0
    };
    let need_s = sop != SCALAR_RETAIN_PREV || has_s_write;

    // 1. Read all required source operands BEFORE any register writes.
    if need_v && v_count >= 1 {
        let _ = writeln!(s, "{ind}let s1 = {};", alu_src_expr(a, 1, shader_type));
    }
    if need_v && v_count >= 2 {
        let _ = writeln!(s, "{ind}let s2 = {};", alu_src_expr(a, 2, shader_type));
    }
    let need_s3 = (need_v && v_count >= 3) || (need_s && s_info.operand_count == 1);
    if need_s3 {
        let _ = writeln!(s, "{ind}let s3 = {};", alu_src_expr(a, 3, shader_type));
    }

    if need_s && s_info.operand_count == 2 {
        let swz = a.src_swizzle(3);
        let c_a = ['x', 'y', 'z', 'w'][swizzled_component_index(swz, 3) as usize];
        let c_b = ['x', 'y', 'z', 'w'][swizzled_component_index(swz, 0) as usize];
        let base_const = if shader_type == ShaderType::Pixel { 256u32 } else { 0u32 };
        let mut expr_a = if a.src_const_is_addressed(3) {
            let addr_reg = if a.is_const_address_register_relative() { "a0" } else { "al" };
            format!(
                "float_consts[{base_const}u + u32((i32({}u) + {addr_reg}) & 255)].{c_a}",
                a.src_reg(3) & 0xFF
            )
        } else {
            format!("float_consts[{}u].{c_a}", base_const + (a.src_reg(3) & 0xFF))
        };
        let mut expr_b = format!("r[{}u].{c_b}", a.scalar_const_reg_op_src_temp_reg() & 63);
        if a.abs_constants() {
            expr_a = format!("abs({expr_a})");
            expr_b = format!("abs({expr_b})");
        }
        if a.src_negate(3) {
            expr_a = format!("(-({expr_a}))");
            expr_b = format!("(-({expr_b}))");
        }
        let _ = writeln!(s, "{ind}let sa = {expr_a};");
        let _ = writeln!(s, "{ind}let sb = {expr_b};");
    } else if need_s && s_info.operand_count == 1 {
        let second = if v_count == 3 { 'z' } else { 'x' };
        let _ = writeln!(s, "{ind}let sa = s3.w;");
        let _ = writeln!(s, "{ind}let sb = s3.{second};");
    }

    // 2. Evaluate vector operation.
    if need_v {
        emit_vector_op(s, vop, shader_type == ShaderType::Pixel, &ind);
        if a.vector_clamp() {
            let _ = writeln!(s, "{ind}vres = clamp(vres, vec4<f32>(0.0), vec4<f32>(1.0));");
        }
    }

    // 3. Evaluate scalar operation & update `ps`.
    if need_s {
        emit_scalar_op(s, sop, shader_type == ShaderType::Pixel, &ind);
        if a.scalar_clamp() && sop != SCALAR_RETAIN_PREV {
            let _ = writeln!(s, "{ind}sres = clamp(sres, 0.0, 1.0);");
        }
        if sop != SCALAR_RETAIN_PREV {
            let _ = writeln!(s, "{ind}ps = sres;");
        }
    }

    // 4. Write results to export registers or temporaries.
    if a.is_export() {
        let vmask = a.vector_op_result_write_mask();
        let smask = a.scalar_op_result_write_mask();
        let zmask = a.constant_0_write_mask();
        let omask = a.constant_1_write_mask();
        let all_mask = vmask | smask | zmask | omask;
        if all_mask != 0 {
            let dst = a.vector_dest();
            let target_var = match shader_type {
                ShaderType::Vertex if dst == export::VS_POSITION => Some("e_pos".to_string()),
                ShaderType::Vertex if (dst as usize) < interp_count => Some(format!("o{dst}")),
                ShaderType::Pixel if dst == export::PS_COLOR_0 => Some("oC0".to_string()),
                ShaderType::Pixel if dst == export::PS_DEPTH && ir.exports_depth => {
                    Some("oDepth".to_string())
                }
                _ if ir.uses_memexport && dst == export::EXPORT_ADDRESS => Some("eA".to_string()),
                _ if ir.uses_memexport
                    && (export::EXPORT_DATA_0..=export::EXPORT_DATA_4).contains(&dst) =>
                {
                    Some(format!("eM{}", dst - export::EXPORT_DATA_0))
                }
                _ => None,
            };
            if let Some(tvar) = target_var {
                if ir.uses_memexport && dst == export::EXPORT_ADDRESS {
                    let _ = writeln!(
                        s,
                        "{ind}if (eM_written != 0u) {{ xenos_flush_memexport(eA, eM0, eM1, eM2, eM3, eM4, eM_written); eM_written = 0u; }}"
                    );
                } else if ir.uses_memexport
                    && (export::EXPORT_DATA_0..=export::EXPORT_DATA_4).contains(&dst)
                {
                    let m_idx = dst - export::EXPORT_DATA_0;
                    let _ = writeln!(s, "{ind}eM_written = eM_written | {}u;", 1u32 << m_idx);
                }
                let comps = ['x', 'y', 'z', 'w'];
                for (c, &ch) in comps.iter().enumerate() {
                    let bit = 1u32 << c;
                    if (all_mask & bit) == 0 {
                        continue;
                    }
                    if (omask & bit) != 0 {
                        let _ = writeln!(s, "{ind}{tvar}.{ch} = 1.0;");
                    } else if (vmask & bit) != 0 {
                        let _ = writeln!(s, "{ind}{tvar}.{ch} = vres.{ch};");
                    } else if (smask & bit) != 0 {
                        let _ = writeln!(s, "{ind}{tvar}.{ch} = sres;");
                    } else if (zmask & bit) != 0 {
                        let _ = writeln!(s, "{ind}{tvar}.{ch} = 0.0;");
                    }
                }
            }
        }
    } else {
        let vmask = a.vector_write_mask();
        if vmask != 0 {
            let dst = temp_idx_expr(a.vector_dest(), a.is_vector_dest_relative());
            emit_masked_v4_write(s, &format!("r[{dst}]"), "vres", vmask, &ind);
        }
        let smask = a.scalar_write_mask();
        if smask != 0 {
            let dst = temp_idx_expr(a.scalar_dest(), a.is_scalar_dest_relative());
            emit_masked_scalar_write(s, &format!("r[{dst}]"), "sres", smask, &ind);
        }
    }

    let _ = writeln!(s, "{indent}}}");
}

fn emit_masked_v4_write(s: &mut String, dst: &str, src: &str, mask: u32, indent: &str) {
    if mask == 0xF {
        let _ = writeln!(s, "{indent}{dst} = {src};");
        return;
    }
    for (c, ch) in ['x', 'y', 'z', 'w'].iter().enumerate() {
        if (mask & (1 << c)) != 0 {
            let _ = writeln!(s, "{indent}{dst}.{ch} = {src}.{ch};");
        }
    }
}

fn emit_masked_scalar_write(s: &mut String, dst: &str, src: &str, mask: u32, indent: &str) {
    if mask == 0xF {
        let _ = writeln!(s, "{indent}{dst} = vec4<f32>({src});");
        return;
    }
    for (c, ch) in ['x', 'y', 'z', 'w'].iter().enumerate() {
        if (mask & (1 << c)) != 0 {
            let _ = writeln!(s, "{indent}{dst}.{ch} = {src};");
        }
    }
}

fn emit_vector_op(s: &mut String, vop: u32, is_ps: bool, indent: &str) {
    let _ = writeln!(s, "{indent}var vres: vec4<f32> = vec4<f32>(0.0);");
    match vop {
        0 => { let _ = writeln!(s, "{indent}vres = s1 + s2;"); }
        1 => { let _ = writeln!(s, "{indent}vres = mul_sm3_v4(s1, s2);"); }
        2 => { let _ = writeln!(s, "{indent}vres = xenos_max_v4(s1, s2);"); }
        3 => { let _ = writeln!(s, "{indent}vres = xenos_min_v4(s1, s2);"); }
        4 => { let _ = writeln!(s, "{indent}vres = vec4<f32>(select(0.0, 1.0, s1.x == s2.x), select(0.0, 1.0, s1.y == s2.y), select(0.0, 1.0, s1.z == s2.z), select(0.0, 1.0, s1.w == s2.w));"); }
        5 => { let _ = writeln!(s, "{indent}vres = vec4<f32>(select(0.0, 1.0, s1.x > s2.x), select(0.0, 1.0, s1.y > s2.y), select(0.0, 1.0, s1.z > s2.z), select(0.0, 1.0, s1.w > s2.w));"); }
        6 => { let _ = writeln!(s, "{indent}vres = vec4<f32>(select(0.0, 1.0, s1.x >= s2.x), select(0.0, 1.0, s1.y >= s2.y), select(0.0, 1.0, s1.z >= s2.z), select(0.0, 1.0, s1.w >= s2.w));"); }
        7 => { let _ = writeln!(s, "{indent}vres = vec4<f32>(select(0.0, 1.0, s1.x != s2.x), select(0.0, 1.0, s1.y != s2.y), select(0.0, 1.0, s1.z != s2.z), select(0.0, 1.0, s1.w != s2.w));"); }
        8 => { let _ = writeln!(s, "{indent}vres = s1 - floor(s1);"); }
        9 => { let _ = writeln!(s, "{indent}vres = trunc(s1);"); }
        10 => { let _ = writeln!(s, "{indent}vres = floor(s1);"); }
        11 => { let _ = writeln!(s, "{indent}vres = mul_sm3_v4(s1, s2) + s3;"); }
        12 => { let _ = writeln!(s, "{indent}vres = vec4<f32>(select(s3.x, s2.x, s1.x == 0.0), select(s3.y, s2.y, s1.y == 0.0), select(s3.z, s2.z, s1.z == 0.0), select(s3.w, s2.w, s1.w == 0.0));"); }
        13 => { let _ = writeln!(s, "{indent}vres = vec4<f32>(select(s3.x, s2.x, s1.x >= 0.0), select(s3.y, s2.y, s1.y >= 0.0), select(s3.z, s2.z, s1.z >= 0.0), select(s3.w, s2.w, s1.w >= 0.0));"); }
        14 => { let _ = writeln!(s, "{indent}vres = vec4<f32>(select(s3.x, s2.x, s1.x > 0.0), select(s3.y, s2.y, s1.y > 0.0), select(s3.z, s2.z, s1.z > 0.0), select(s3.w, s2.w, s1.w > 0.0));"); }
        15 => { let _ = writeln!(s, "{indent}vres = vec4<f32>(((mul_sm3(s1.x, s2.x) + mul_sm3(s1.y, s2.y)) + mul_sm3(s1.z, s2.z)) + mul_sm3(s1.w, s2.w));"); }
        16 => { let _ = writeln!(s, "{indent}vres = vec4<f32>((mul_sm3(s1.x, s2.x) + mul_sm3(s1.y, s2.y)) + mul_sm3(s1.z, s2.z));"); }
        17 => { let _ = writeln!(s, "{indent}vres = vec4<f32>((mul_sm3(s1.x, s2.x) + mul_sm3(s1.y, s2.y)) + s3.x);"); }
        18 => { let _ = writeln!(s, "{indent}vres = xenos_cube(s1);"); }
        19 => { let _ = writeln!(s, "{indent}vres = vec4<f32>(xenos_max(xenos_max(s1.x, s1.y), xenos_max(s1.z, s1.w)));"); }
        20..=23 => {
            let (cmp_w, cmp_x) = match vop {
                20 => ("s1.w == 0.0 && s2.w == 0.0", "s1.x == 0.0 && s2.x == 0.0"),
                21 => ("s1.w == 0.0 && s2.w != 0.0", "s1.x == 0.0 && s2.x != 0.0"),
                22 => ("s1.w == 0.0 && s2.w > 0.0", "s1.x == 0.0 && s2.x > 0.0"),
                _ => ("s1.w == 0.0 && s2.w >= 0.0", "s1.x == 0.0 && s2.x >= 0.0"),
            };
            let _ = writeln!(s, "{indent}p0 = ({cmp_w});");
            let _ = writeln!(s, "{indent}vres = vec4<f32>(select(s1.x + 1.0, 0.0, {cmp_x}));");
        }
        24..=27 => {
            let op = match vop {
                24 => "==",
                25 => ">",
                26 => ">=",
                _ => "!=",
            };
            let _ = writeln!(
                s,
                "{indent}let vk = (s1.x {op} s2.x) || (s1.y {op} s2.y) || (s1.z {op} s2.z) || (s1.w {op} s2.w);"
            );
            if is_ps {
                let _ = writeln!(s, "{indent}killed = killed || vk;");
            }
            let _ = writeln!(s, "{indent}vres = vec4<f32>(select(0.0, 1.0, vk));");
        }
        28 => { let _ = writeln!(s, "{indent}vres = vec4<f32>(1.0, mul_sm3(s1.y, s2.y), s1.z, s2.w);"); }
        29 => {
            let _ = writeln!(s, "{indent}a0 = xenos_addr(s1.w + 0.5);");
            let _ = writeln!(s, "{indent}vres = xenos_max_v4(s1, s2);");
        }
        _ => {}
    }
}

fn emit_scalar_op(s: &mut String, sop: u32, is_ps: bool, indent: &str) {
    let _ = writeln!(s, "{indent}var sres: f32 = 0.0;");
    match sop {
        0 => { let _ = writeln!(s, "{indent}sres = sa + sb;"); }
        1 => { let _ = writeln!(s, "{indent}sres = sa + ps;"); }
        2 => { let _ = writeln!(s, "{indent}sres = mul_sm3(sa, sb);"); }
        3 => { let _ = writeln!(s, "{indent}sres = mul_sm3(sa, ps);"); }
        4 => { let _ = writeln!(s, "{indent}sres = select(mul_sm3(sa, ps), -3.40282347e+38, sb <= 0.0);"); }
        5 => { let _ = writeln!(s, "{indent}sres = xenos_max(sa, sb);"); }
        6 => { let _ = writeln!(s, "{indent}sres = xenos_min(sa, sb);"); }
        7 => { let _ = writeln!(s, "{indent}sres = select(0.0, 1.0, sa == 0.0);"); }
        8 => { let _ = writeln!(s, "{indent}sres = select(0.0, 1.0, sa > 0.0);"); }
        9 => { let _ = writeln!(s, "{indent}sres = select(0.0, 1.0, sa >= 0.0);"); }
        10 => { let _ = writeln!(s, "{indent}sres = select(0.0, 1.0, sa != 0.0);"); }
        11 => { let _ = writeln!(s, "{indent}sres = sa - floor(sa);"); }
        12 => { let _ = writeln!(s, "{indent}sres = trunc(sa);"); }
        13 => { let _ = writeln!(s, "{indent}sres = floor(sa);"); }
        14 => { let _ = writeln!(s, "{indent}sres = xenos_exp2(sa);"); }
        15 => { let _ = writeln!(s, "{indent}sres = max(xenos_log2(sa), -3.40282347e+38);"); }
        16 => { let _ = writeln!(s, "{indent}sres = xenos_log2(sa);"); }
        17 => { let _ = writeln!(s, "{indent}sres = clamp(xenos_rcp(sa), -3.40282347e+38, 3.40282347e+38);"); }
        18 => { let _ = writeln!(s, "{indent}sres = select(xenos_rcp(sa), 0.0, sa == 0.0);"); }
        19 => { let _ = writeln!(s, "{indent}sres = xenos_rcp(sa);"); }
        20 => { let _ = writeln!(s, "{indent}sres = clamp(xenos_rsq(sa), -3.40282347e+38, 3.40282347e+38);"); }
        21 => { let _ = writeln!(s, "{indent}sres = select(xenos_rsq(sa), 0.0, sa == 0.0);"); }
        22 => { let _ = writeln!(s, "{indent}sres = xenos_rsq(sa);"); }
        23 | 24 => {
            let off = if sop == 23 { " + 0.5" } else { "" };
            let _ = writeln!(s, "{indent}a0 = xenos_addr(sa{off});");
            let _ = writeln!(s, "{indent}sres = xenos_max(sa, sb);");
        }
        25 => { let _ = writeln!(s, "{indent}sres = sa - sb;"); }
        26 => { let _ = writeln!(s, "{indent}sres = sa - ps;"); }
        27 => { let _ = writeln!(s, "{indent}p0 = (sa == 0.0); sres = select(1.0, 0.0, p0);"); }
        28 => { let _ = writeln!(s, "{indent}p0 = (sa != 0.0); sres = select(1.0, 0.0, p0);"); }
        29 => { let _ = writeln!(s, "{indent}p0 = (sa > 0.0); sres = select(1.0, 0.0, p0);"); }
        30 => { let _ = writeln!(s, "{indent}p0 = (sa >= 0.0); sres = select(1.0, 0.0, p0);"); }
        31 => { let _ = writeln!(s, "{indent}p0 = (sa == 1.0); sres = select(select(sa, 1.0, sa == 0.0), 0.0, p0);"); }
        32 => { let _ = writeln!(s, "{indent}p0 = ((sa - 1.0) <= 0.0); sres = select(sa - 1.0, 0.0, p0);"); }
        33 => { let _ = writeln!(s, "{indent}p0 = false; sres = 3.40282347e+38;"); }
        34 => { let _ = writeln!(s, "{indent}p0 = (sa == 0.0); sres = select(sa, 0.0, p0);"); }
        35..=39 => {
            let cond = match sop {
                35 => "sa == 0.0",
                36 => "sa > 0.0",
                37 => "sa >= 0.0",
                38 => "sa != 0.0",
                _ => "sa == 1.0",
            };
            let _ = writeln!(s, "{indent}let sk = ({cond});");
            if is_ps {
                let _ = writeln!(s, "{indent}killed = killed || sk;");
            }
            let _ = writeln!(s, "{indent}sres = select(0.0, 1.0, sk);");
        }
        40 => { let _ = writeln!(s, "{indent}sres = sqrt(sa);"); }
        42 | 43 => { let _ = writeln!(s, "{indent}sres = mul_sm3(sa, sb);"); }
        44 | 45 => { let _ = writeln!(s, "{indent}sres = sa + sb;"); }
        46 | 47 => { let _ = writeln!(s, "{indent}sres = sa - sb;"); }
        48 => { let _ = writeln!(s, "{indent}sres = sin(sa);"); }
        49 => { let _ = writeln!(s, "{indent}sres = cos(sa);"); }
        50 => { let _ = writeln!(s, "{indent}sres = ps;"); }
        _ => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::gpu::hw::WgpuContext;
    use crate::gpu::ucode::{export, SCALAR_RETAIN_PREV, VECTOR_MAX};
    use crate::gpu::ucode_test::{alu, alloc, cf, exec, pack, shader, Alu};
    use std::borrow::Cow;

    fn validate_wgsl_on_device(ctx: &WgpuContext, label: &str, wgsl: &str) {
        ctx.device.push_error_scope(wgpu::ErrorFilter::Validation);
        let _module = ctx.device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some(label),
            source: wgpu::ShaderSource::Wgsl(Cow::Borrowed(wgsl)),
        });
        let err = pollster::block_on(ctx.device.pop_error_scope());
        assert!(err.is_none(), "WGSL validation error in {label}:\n{err:?}\n--- WGSL ---\n{wgsl}");
    }

    #[test]
    fn translated_vs_and_ps_validate_in_wgpu_naga() {
        let ctx = WgpuContext::new_headless().expect("wgpu adapter");

        // VS with vfetch + mad + maxa + export pos + export o0
        let vfetch = [(1 << 19) | (1 << 25) | (1 << 12), 37 << 16, 4];
        let mad_op = alu(Alu {
            vdst: 2,
            vmask: 0xF,
            vop: 11, // mad
            sop: 19, // rcp
            sdst: 3,
            smask: 1,
            reg: [1, 0, 1],
            temp: [true, false, false],
            ..Default::default()
        });
        let exp_pos = alu(Alu {
            vdst: export::VS_POSITION,
            vmask: 0xF,
            vop: VECTOR_MAX,
            sop: SCALAR_RETAIN_PREV,
            export: true,
            reg: [2, 2, 0],
            temp: [true; 3],
            ..Default::default()
        });
        let exp_o0 = alu(Alu {
            vdst: export::VS_INTERPOLATOR_0,
            vmask: 0xF,
            vop: VECTOR_MAX,
            sop: SCALAR_RETAIN_PREV,
            export: true,
            reg: [3, 3, 0],
            temp: [true; 3],
            ..Default::default()
        });
        let vs_words = shader(&[
            pack(alloc(1, 0), exec(2, 1, 4, 0b00_00_00_01, 0)),
            vfetch,
            mad_op,
            exp_pos,
            exp_o0,
        ]);
        let vs_ir = XenosShaderIr::analyze(&vs_words, ShaderType::Vertex).unwrap();
        let vs_wgsl = translate_to_wgsl(&vs_ir, 1);
        validate_wgsl_on_device(&ctx, "test_vs", &vs_wgsl.wgsl);

        // PS with loop + tfetch + kill_gt + CondExec + oC0 export
        let tfetch = [1 | (2 << 20), 0, 1 << 14];
        let kill_gt = alu(Alu {
            vop: 25,
            sop: SCALAR_RETAIN_PREV,
            reg: [0, 0, 0],
            temp: [true, false, true],
            ..Default::default()
        });
        let exp_col = alu(Alu {
            vdst: export::PS_COLOR_0,
            vmask: 0xF,
            vop: 1, // mul
            sop: SCALAR_RETAIN_PREV,
            export: true,
            reg: [0, 0, 0],
            temp: [true, false, true],
            ..Default::default()
        });
        let ps_words = shader(&[
            pack(cf(7, 3, 0), exec(1, 2, 3, 0b00_00_01, 0)),
            pack(cf(8, 1, 0), exec(2, 2, 0, 0, 0)),
            tfetch,
            kill_gt,
            exp_col,
        ]);
        let ps_ir = XenosShaderIr::analyze(&ps_words, ShaderType::Pixel).unwrap();
        let ps_wgsl = translate_to_wgsl(&ps_ir, 1);
        validate_wgsl_on_device(&ctx, "test_ps", &ps_wgsl.wgsl);
    }

    #[test]
    #[ignore]
    fn dumped_dash_shaders_translate_and_validate_in_wgpu() {
        let dir = std::env::var("XENON_SHADER_DIR").expect("set XENON_SHADER_DIR");
        let ctx = WgpuContext::new_headless().expect("wgpu adapter");
        let mut count = 0usize;
        for entry in std::fs::read_dir(&dir).unwrap() {
            let path = entry.unwrap().path();
            let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
                continue;
            };
            let stage = if name.starts_with("vs_") {
                ShaderType::Vertex
            } else if name.starts_with("ps_") {
                ShaderType::Pixel
            } else {
                continue;
            };
            let bytes = std::fs::read(&path).unwrap();
            let words: Vec<u32> = bytes
                .chunks_exact(4)
                .map(|c| u32::from_be_bytes([c[0], c[1], c[2], c[3]]))
                .collect();
            let ir = XenosShaderIr::analyze(&words, stage).unwrap();
            let translated = translate_to_wgsl(&ir, ir.interpolator_count.max(1));
            validate_wgsl_on_device(&ctx, name, &translated.wgsl);
            count += 1;
        }
        assert!(count > 0, "no dumped shaders found in {}", dir);
    }
}
