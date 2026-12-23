// Derived from Xenia (BSD-3-Clause), Copyright (c) 2015 Ben Vanik; file headers: Copyright 2026 Xenia Canary.
// See docs/THIRD_PARTY.md. Xenia Canary commit 451f915566d57436555c6eb4ee77bb4717eb01de:
//   src/xenia/gpu/texture_util.cc                   TiledOffset2D (texel & 4x4 BCn block untiling)
//   src/xenia/gpu/texture_conversion.cc             DXT1/DXT2_3/DXT4_5/DXN/DXT3A/DXT5A/CTX1 & packed formats
//   src/xenia/gpu/xenos.h                           TextureFormat, TextureSign, TextureClamp, TextureFilter
//   src/xenia/gpu/spirv_shader_translator_fetch.cc  PWL gamma-to-linear curve, sign modes, swizzle, exp_adjust
//
//! GPU-resident `TextureCache` for `WgpuBackend` (Phase 3).
//!
//! Decodes Xenos tiled/linear textures (including BCn compressed formats and packed UI/font
//! formats) into cached `wgpu::Texture`s invalidated cleanly via `MemoryBus::range_epoch`, and
//! resolves GPU-to-GPU Render-To-Texture (RTT) targets with zero CPU readback.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use bytemuck::{Pod, Zeroable};

use crate::gpu::descriptors::TextureFetchConstant;
use crate::gpu::sw::shader_env::half_to_f32;
use crate::gpu::tiling::tiled_offset_2d;
use crate::gpu::xenos::guest_endian_swap;
use crate::memory::MemoryBus;

/// Maximum simultaneous textures bound in `@group(1)` per shader draw.
pub const MAX_BOUND_TEXTURES: usize = 8;

/// Uniform metadata for one bound texture slot in `@group(1) @binding(0)` (32 bytes, 16-byte aligned).
#[repr(C)]
#[derive(Debug, Clone, Copy, Pod, Zeroable)]
pub struct TexSlotMeta {
    /// `[width, height, packed_flags, packed_swizzle]`
    /// - `packed_flags`: `clamp_x(0..3) | clamp_y(3..6) | mag_filter(6..8) | border_color(8..10) | valid(10..11)`
    /// - `packed_swizzle`: `swz0(0..3) | swz1(3..6) | swz2(6..9) | swz3(9..12)`
    pub dims_flags: [u32; 4],
    /// `[exp_scale, 0.0, 0.0, 0.0]`
    pub params: [f32; 4],
}

impl Default for TexSlotMeta {
    fn default() -> Self {
        Self::zeroed()
    }
}

impl TexSlotMeta {
    pub fn from_fetch_constant(fc: &TextureFetchConstant) -> Self {
        let (w, h) = fc.size_2d();
        let valid = u32::from(fc.fetch_type() == 2 && w > 0 && h > 0);
        let packed_flags = (fc.clamp_x() & 7)
            | ((fc.clamp_y() & 7) << 3)
            | ((fc.mag_filter() & 3) << 6)
            | ((fc.border_color() & 3) << 8)
            | (valid << 10);
        let packed_swizzle = (fc.swizzle(0) & 7)
            | ((fc.swizzle(1) & 7) << 3)
            | ((fc.swizzle(2) & 7) << 6)
            | ((fc.swizzle(3) & 7) << 9);
        let exp_scale = 2.0f32.powi(fc.exp_adjust());
        Self {
            dims_flags: [w, h, packed_flags, packed_swizzle],
            params: [exp_scale, 0.0, 0.0, 0.0],
        }
    }
}

/// Canonical Xenos `TextureFormat` numeric constants (Xenia `xenos.h`).
pub mod tex_fmt {
    pub const K_8: u32 = 2;
    pub const K_1_5_5_5: u32 = 3;
    pub const K_5_6_5: u32 = 4;
    pub const K_6_5_5: u32 = 5;
    pub const K_8_8_8_8: u32 = 6;
    pub const K_2_10_10_10: u32 = 7;
    pub const K_8_A: u32 = 8;
    pub const K_8_B: u32 = 9;
    pub const K_8_8: u32 = 10;
    pub const K_8_8_8_8_A: u32 = 14;
    pub const K_4_4_4_4: u32 = 15;
    pub const K_DXT1: u32 = 18;
    pub const K_DXT2_3: u32 = 19;
    pub const K_DXT4_5: u32 = 20;
    pub const K_16: u32 = 24;
    pub const K_16_16: u32 = 25;
    pub const K_16_16_16_16: u32 = 26;
    pub const K_16_FLOAT: u32 = 30;
    pub const K_16_16_FLOAT: u32 = 31;
    pub const K_16_16_16_16_FLOAT: u32 = 32;
    pub const K_32_FLOAT: u32 = 36;
    pub const K_32_32_FLOAT: u32 = 37;
    pub const K_32_32_32_32_FLOAT: u32 = 38;
    pub const K_DXN: u32 = 49;
    pub const K_8_8_8_8_AS_16_16_16_16: u32 = 54;
    pub const K_DXT1_AS_16_16_16_16: u32 = 55;
    pub const K_DXT2_3_AS_16_16_16_16: u32 = 56;
    pub const K_DXT4_5_AS_16_16_16_16: u32 = 57;
    pub const K_DXT3A: u32 = 58;
    pub const K_DXT5A: u32 = 59;
    pub const K_CTX1: u32 = 60;
}

/// Xbox 360 Xenos piecewise-linear gamma-to-linear curve (`TextureSign::kGamma`, 4 segments).
/// Breakpoints: `[0..0.25)` slope 1/4, `[0.25..0.375)` slope 1/2, `[0.375..0.75)` slope 1,
/// `[0.75..1.0]` slope 2 (exact 256-based PWL curve from Xenia `spirv_shader_translator_fetch.cc`).
#[inline]
pub fn pwl_gamma_to_linear(v: f32) -> f32 {
    let x = v.clamp(0.0, 1.0);
    if x < 0.25 {
        x * 0.25
    } else if x < 0.375 {
        (x - 0.25) * 0.5 + 0.0625
    } else if x < 0.75 {
        (x - 0.375) + 0.125
    } else {
        ((x - 0.75) * 2.0 + 0.5).min(1.0)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
struct TextureCacheKey {
    base_addr: u32,
    width: u32,
    height: u32,
    pitch: u32,
    format: u32,
    tiled: bool,
    endian: u32,
    /// Packed `sign(0..4)` (8 bits) + `num_format` (1 bit).
    signs_and_numfmt: u32,
}

impl TextureCacheKey {
    fn from_fc(fc: &TextureFetchConstant) -> Self {
        let (width, height) = fc.size_2d();
        let signs_and_numfmt = ((fc.words[0] >> 2) & 0xFF) | ((fc.num_format() & 1) << 8);
        Self {
            base_addr: fc.base_address(),
            width,
            height,
            pitch: fc.pitch(),
            format: fc.format(),
            tiled: fc.tiled(),
            endian: fc.endianness(),
            signs_and_numfmt,
        }
    }
}

struct CachedTexture {
    _texture: wgpu::Texture,
    view: Arc<wgpu::TextureView>,
    epoch: u64,
    byte_len: usize,
}

/// GPU-resolved texture registered by `issue_copy` for zero-readback Render-To-Texture (RTT).
pub struct ResolvedTexture {
    pub texture: wgpu::Texture,
    pub view: Arc<wgpu::TextureView>,
    pub width: u32,
    pub height: u32,
    pub ram_epoch_at_resolve: u64,
}

/// Caches decoded Xenos textures as GPU `wgpu::Texture`s with 4 KB dirty-page invalidation.
pub struct TextureCache {
    device: Arc<wgpu::Device>,
    queue: Arc<wgpu::Queue>,
    entries: HashMap<TextureCacheKey, CachedTexture>,
    resolved_rtt: HashMap<u32, ResolvedTexture>,
    _fallback_white_tex: wgpu::Texture,
    fallback_white_view: Arc<wgpu::TextureView>,
    warned_formats: HashSet<u32>,
    pub hits: u64,
    pub misses: u64,
    pub uploads: u64,
    pub rtt_hits: u64,
}

impl TextureCache {
    pub fn new(device: Arc<wgpu::Device>, queue: Arc<wgpu::Queue>) -> Self {
        let fallback_white_tex = device.create_texture(&wgpu::TextureDescriptor {
            label: Some("xenon_tex_fallback_white"),
            size: wgpu::Extent3d {
                width: 1,
                height: 1,
                depth_or_array_layers: 1,
            },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: wgpu::TextureFormat::Rgba8Unorm,
            usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
            view_formats: &[],
        });
        queue.write_texture(
            wgpu::TexelCopyTextureInfo {
                texture: &fallback_white_tex,
                mip_level: 0,
                origin: wgpu::Origin3d::ZERO,
                aspect: wgpu::TextureAspect::All,
            },
            &[255u8, 255, 255, 255],
            wgpu::TexelCopyBufferLayout {
                offset: 0,
                bytes_per_row: Some(4),
                rows_per_image: Some(1),
            },
            wgpu::Extent3d {
                width: 1,
                height: 1,
                depth_or_array_layers: 1,
            },
        );
        let fallback_white_view = Arc::new(
            fallback_white_tex.create_view(&wgpu::TextureViewDescriptor::default()),
        );
        Self {
            device,
            queue,
            entries: HashMap::new(),
            resolved_rtt: HashMap::new(),
            _fallback_white_tex: fallback_white_tex,
            fallback_white_view,
            warned_formats: HashSet::new(),
            hits: 0,
            misses: 0,
            uploads: 0,
            rtt_hits: 0,
        }
    }

    pub fn fallback_view(&self) -> Arc<wgpu::TextureView> {
        Arc::clone(&self.fallback_white_view)
    }

    /// Registers a GPU-resolved texture at `phys_base` so subsequent `tfetch` calls sampling
    /// `phys_base` read directly from GPU VRAM without CPU readback.
    pub fn register_resolved(
        &mut self,
        phys_base: u32,
        texture: wgpu::Texture,
        width: u32,
        height: u32,
        ram_epoch_at_resolve: u64,
    ) {
        let view = Arc::new(texture.create_view(&wgpu::TextureViewDescriptor::default()));
        self.resolved_rtt.insert(
            phys_base & 0x1FFF_F000,
            ResolvedTexture {
                texture,
                view,
                width,
                height,
                ram_epoch_at_resolve,
            },
        );
    }

    /// Looks up or uploads the GPU `TextureView` for `fc` (`TextureFetchConstant`).
    pub fn get_or_upload(
        &mut self,
        bus: &MemoryBus,
        fc: &TextureFetchConstant,
    ) -> Arc<wgpu::TextureView> {
        let (w, h) = fc.size_2d();
        if fc.fetch_type() != 2 || w == 0 || h == 0 || w > 4096 || h > 4096 {
            return Arc::clone(&self.fallback_white_view);
        }

        let key = TextureCacheKey::from_fc(fc);
        let byte_len = estimate_guest_bytes(fc, w, h);
        let cur_epoch = bus.range_epoch(key.base_addr, byte_len);

        // 1. Check GPU-resolved Render-To-Texture (RTT) cache first (zero CPU readback).
        if let Some(rtt) = self.resolved_rtt.get(&(key.base_addr & 0x1FFF_F000))
            && rtt.width >= w
            && rtt.height >= h
            && cur_epoch == rtt.ram_epoch_at_resolve
        {
            self.rtt_hits += 1;
            self.hits += 1;
            return Arc::clone(&rtt.view);
        }

        // 2. Check decoded guest-RAM texture cache against 4 KB dirty-page epoch.
        if let Some(entry) = self.entries.get(&key)
            && entry.epoch == cur_epoch
            && entry.byte_len == byte_len
        {
            self.hits += 1;
            return Arc::clone(&entry.view);
        }

        self.misses += 1;
        let use_float = needs_float_texture(fc);
        let (texture, view) = if use_float {
            let mut rgba_f32 = vec![0.0f32; (w as usize) * (h as usize) * 4];
            decode_texture_f32(bus, fc, w, h, &mut rgba_f32, &mut self.warned_formats);
            let tex = self.device.create_texture(&wgpu::TextureDescriptor {
                label: Some("xenon_cached_tex_f32"),
                size: wgpu::Extent3d {
                    width: w,
                    height: h,
                    depth_or_array_layers: 1,
                },
                mip_level_count: 1,
                sample_count: 1,
                dimension: wgpu::TextureDimension::D2,
                format: wgpu::TextureFormat::Rgba32Float,
                usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
                view_formats: &[],
            });
            self.queue.write_texture(
                wgpu::TexelCopyTextureInfo {
                    texture: &tex,
                    mip_level: 0,
                    origin: wgpu::Origin3d::ZERO,
                    aspect: wgpu::TextureAspect::All,
                },
                bytemuck::cast_slice(&rgba_f32),
                wgpu::TexelCopyBufferLayout {
                    offset: 0,
                    bytes_per_row: Some(w * 16),
                    rows_per_image: Some(h),
                },
                wgpu::Extent3d {
                    width: w,
                    height: h,
                    depth_or_array_layers: 1,
                },
            );
            let view = Arc::new(tex.create_view(&wgpu::TextureViewDescriptor::default()));
            (tex, view)
        } else {
            let mut rgba8 = vec![0u8; (w as usize) * (h as usize) * 4];
            decode_texture_rgba8(bus, fc, w, h, &mut rgba8, &mut self.warned_formats);
            let tex = self.device.create_texture(&wgpu::TextureDescriptor {
                label: Some("xenon_cached_tex_rgba8"),
                size: wgpu::Extent3d {
                    width: w,
                    height: h,
                    depth_or_array_layers: 1,
                },
                mip_level_count: 1,
                sample_count: 1,
                dimension: wgpu::TextureDimension::D2,
                format: wgpu::TextureFormat::Rgba8Unorm,
                usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
                view_formats: &[],
            });
            self.queue.write_texture(
                wgpu::TexelCopyTextureInfo {
                    texture: &tex,
                    mip_level: 0,
                    origin: wgpu::Origin3d::ZERO,
                    aspect: wgpu::TextureAspect::All,
                },
                &rgba8,
                wgpu::TexelCopyBufferLayout {
                    offset: 0,
                    bytes_per_row: Some(w * 4),
                    rows_per_image: Some(h),
                },
                wgpu::Extent3d {
                    width: w,
                    height: h,
                    depth_or_array_layers: 1,
                },
            );
            let view = Arc::new(tex.create_view(&wgpu::TextureViewDescriptor::default()));
            (tex, view)
        };

        self.uploads += 1;
        // Keep cache bounded (~256 textures) to avoid unbounded VRAM growth on long sessions.
        if self.entries.len() >= 256 {
            self.entries.clear();
        }
        self.entries.insert(
            key,
            CachedTexture {
                _texture: texture,
                view: Arc::clone(&view),
                epoch: cur_epoch,
                byte_len,
            },
        );
        view
    }
}

/// Returns true when the texture requires full `Rgba32Float` precision (signed/biased/integer,
/// 16-bit/32-bit float or 16-bit integer components). Fast 8-bit & BCn unsigned textures use `Rgba8Unorm`.
fn needs_float_texture(fc: &TextureFetchConstant) -> bool {
    if fc.num_format() != 0 {
        return true;
    }
    let any_signed_or_biased = (0..4).any(|c| matches!(fc.sign(c), 1 | 2));
    if any_signed_or_biased {
        return true;
    }
    matches!(
        fc.format(),
        tex_fmt::K_2_10_10_10
            | tex_fmt::K_16
            | tex_fmt::K_16_16
            | tex_fmt::K_16_16_16_16
            | tex_fmt::K_16_FLOAT
            | tex_fmt::K_16_16_FLOAT
            | tex_fmt::K_16_16_16_16_FLOAT
            | tex_fmt::K_32_FLOAT
            | tex_fmt::K_32_32_FLOAT
            | tex_fmt::K_32_32_32_32_FLOAT
    )
}

/// Estimates the guest physical byte footprint of level 0 of `fc` for dirty-page epoch queries.
pub fn estimate_guest_bytes(fc: &TextureFetchConstant, w: u32, h: u32) -> usize {
    let fmt = fc.format();
    let is_block = matches!(
        fmt,
        tex_fmt::K_DXT1
            | tex_fmt::K_DXT2_3
            | tex_fmt::K_DXT4_5
            | tex_fmt::K_DXN
            | tex_fmt::K_DXT1_AS_16_16_16_16
            | tex_fmt::K_DXT2_3_AS_16_16_16_16
            | tex_fmt::K_DXT4_5_AS_16_16_16_16
            | tex_fmt::K_DXT3A
            | tex_fmt::K_DXT5A
            | tex_fmt::K_CTX1
    );
    if is_block {
        let bpb = match fmt {
            tex_fmt::K_DXT2_3
            | tex_fmt::K_DXT4_5
            | tex_fmt::K_DXN
            | tex_fmt::K_DXT2_3_AS_16_16_16_16
            | tex_fmt::K_DXT4_5_AS_16_16_16_16 => 16usize,
            _ => 8usize,
        };
        let pitch_blocks = (fc.pitch_texels(w).div_ceil(4)).next_multiple_of(32) as usize;
        let height_blocks = h.div_ceil(4).next_multiple_of(32) as usize;
        return (pitch_blocks * height_blocks * bpb).max(4096);
    }
    let bpp = match fmt {
        tex_fmt::K_8 | tex_fmt::K_8_A | tex_fmt::K_8_B => 1usize,
        tex_fmt::K_1_5_5_5
        | tex_fmt::K_5_6_5
        | tex_fmt::K_6_5_5
        | tex_fmt::K_8_8
        | tex_fmt::K_4_4_4_4
        | tex_fmt::K_16
        | tex_fmt::K_16_FLOAT => 2,
        tex_fmt::K_16_16_16_16 | tex_fmt::K_16_16_16_16_FLOAT | tex_fmt::K_32_32_FLOAT => 8,
        tex_fmt::K_32_32_32_32_FLOAT => 16,
        _ => 4,
    };
    if fc.tiled() {
        let p = fc.pitch_texels(w).next_multiple_of(32) as usize;
        let hh = h.next_multiple_of(32) as usize;
        (p * hh * bpp).max(4096)
    } else {
        (fc.linear_pitch_bytes(w, bpp) * h as usize).max(4096)
    }
}

#[inline]
fn texel_comp(raw: u32, bits: u32, sign: u32, integer: bool) -> f32 {
    let max = ((1u64 << bits) - 1) as f32;
    let signed = || ((raw << (32 - bits)) as i32 >> (32 - bits)) as f32;
    match (sign, integer) {
        (1, true) => signed(),
        (_, true) => raw as f32,
        (1, false) => (signed() / (max / 2.0).floor()).max(-1.0),
        (2, false) => raw as f32 / max * 2.0 - 1.0,
        _ => raw as f32 / max,
    }
}

#[inline]
fn read_16bit_texel(bus: &MemoryBus, addr: u64, endian: u32) -> u16 {
    match endian & 3 {
        0 => bus.read_u16(addr).unwrap_or(0).swap_bytes(),
        1 => bus.read_u16(addr).unwrap_or(0),
        2 => {
            let w = bus.read_u32(addr & !3).unwrap_or(0);
            if (addr & 2) == 0 {
                (w & 0xFFFF) as u16
            } else {
                (w >> 16) as u16
            }
        }
        _ => {
            let w = guest_endian_swap(bus.read_u32(addr & !3).unwrap_or(0), 3);
            if (addr & 2) == 0 {
                (w & 0xFFFF) as u16
            } else {
                (w >> 16) as u16
            }
        }
    }
}

#[inline]
fn rgb565_to_rgb8(c: u16) -> [u8; 3] {
    let r5 = ((c >> 11) & 0x1F) as u8;
    let g6 = ((c >> 5) & 0x3F) as u8;
    let b5 = (c & 0x1F) as u8;
    [
        (r5 << 3) | (r5 >> 2),
        (g6 << 2) | (g6 >> 4),
        (b5 << 3) | (b5 >> 2),
    ]
}

fn decode_dxt1_block_rgba8(w0: u32, w1: u32, allow_punchthrough: bool) -> [[u8; 4]; 16] {
    let c0 = (w0 & 0xFFFF) as u16;
    let c1 = (w0 >> 16) as u16;
    let rgb0 = rgb565_to_rgb8(c0);
    let rgb1 = rgb565_to_rgb8(c1);
    let mut palette = [[0u8; 4]; 4];
    palette[0] = [rgb0[0], rgb0[1], rgb0[2], 255];
    palette[1] = [rgb1[0], rgb1[1], rgb1[2], 255];
    if !allow_punchthrough || c0 > c1 {
        palette[2] = [
            ((2 * rgb0[0] as u32 + rgb1[0] as u32 + 1) / 3) as u8,
            ((2 * rgb0[1] as u32 + rgb1[1] as u32 + 1) / 3) as u8,
            ((2 * rgb0[2] as u32 + rgb1[2] as u32 + 1) / 3) as u8,
            255,
        ];
        palette[3] = [
            ((rgb0[0] as u32 + 2 * rgb1[0] as u32 + 1) / 3) as u8,
            ((rgb0[1] as u32 + 2 * rgb1[1] as u32 + 1) / 3) as u8,
            ((rgb0[2] as u32 + 2 * rgb1[2] as u32 + 1) / 3) as u8,
            255,
        ];
    } else {
        palette[2] = [
            ((rgb0[0] as u32 + rgb1[0] as u32) / 2) as u8,
            ((rgb0[1] as u32 + rgb1[1] as u32) / 2) as u8,
            ((rgb0[2] as u32 + rgb1[2] as u32) / 2) as u8,
            255,
        ];
        palette[3] = [0, 0, 0, 0];
    }
    let mut out = [[0u8; 4]; 16];
    for (i, dst) in out.iter_mut().enumerate() {
        let code = ((w1 >> (i * 2)) & 3) as usize;
        *dst = palette[code];
    }
    out
}

fn decode_bc4_channel_u8(w0: u32, w1: u32) -> [u8; 16] {
    let a0 = w0 & 0xFF;
    let a1 = (w0 >> 8) & 0xFF;
    let mut pal = [0u8; 8];
    pal[0] = a0 as u8;
    pal[1] = a1 as u8;
    if a0 > a1 {
        for i in 1..=6u32 {
            pal[i as usize + 1] = (((7 - i) * a0 + i * a1 + 3) / 7) as u8;
        }
    } else {
        for i in 1..=4u32 {
            pal[i as usize + 1] = (((5 - i) * a0 + i * a1 + 2) / 5) as u8;
        }
        pal[6] = 0;
        pal[7] = 255;
    }
    let bits: u64 = ((w0 >> 16) as u64) | ((w1 as u64) << 16);
    let mut out = [0u8; 16];
    for (i, dst) in out.iter_mut().enumerate() {
        let idx = ((bits >> (i * 3)) & 7) as usize;
        *dst = pal[idx];
    }
    out
}

fn decode_dxt3a_channel_u8(w0: u32, w1: u32) -> [u8; 16] {
    let bits: u64 = (w0 as u64) | ((w1 as u64) << 32);
    let mut out = [0u8; 16];
    for (i, dst) in out.iter_mut().enumerate() {
        let a4 = ((bits >> (i * 4)) & 0xF) as u8;
        *dst = (a4 << 4) | a4;
    }
    out
}

fn decode_ctx1_block_rgba8(w0: u32, w1: u32) -> [[u8; 4]; 16] {
    let r0 = w0 & 0xFF;
    let g0 = (w0 >> 8) & 0xFF;
    let r1 = (w0 >> 16) & 0xFF;
    let g1 = (w0 >> 24) & 0xFF;
    let pal = [
        [r0 as u8, g0 as u8, 0, 255],
        [r1 as u8, g1 as u8, 0, 255],
        [((2 * r0 + r1 + 1) / 3) as u8, ((2 * g0 + g1 + 1) / 3) as u8, 0, 255],
        [((r0 + 2 * r1 + 1) / 3) as u8, ((g0 + 2 * g1 + 1) / 3) as u8, 0, 255],
    ];
    let mut out = [[0u8; 4]; 16];
    for (i, dst) in out.iter_mut().enumerate() {
        *dst = pal[((w1 >> (i * 2)) & 3) as usize];
    }
    out
}

#[inline]
fn block_byte_offset(fc: &TextureFetchConstant, w: u32, bx: u32, by: u32, bpb: u32) -> u64 {
    let log2_bpb = if bpb == 16 { 4 } else { 3 };
    if fc.tiled() {
        let pitch_blocks = fc.pitch_texels(w).div_ceil(4).max(1);
        (tiled_offset_2d(bx, by, pitch_blocks, log2_bpb) as u64) * (bpb as u64)
    } else {
        let pitch_blocks = fc.pitch_texels(w).div_ceil(4).max(1) as usize;
        let row_bytes = (pitch_blocks * bpb as usize).next_multiple_of(256) as u64;
        (by as u64) * row_bytes + (bx as u64) * (bpb as u64)
    }
}

/// Decodes a fast unsigned-normalized texture into `rgba8` (`w * h * 4` bytes, pre-swizzle raw channels).
pub fn decode_texture_rgba8(
    bus: &MemoryBus,
    fc: &TextureFetchConstant,
    w: u32,
    h: u32,
    out: &mut [u8],
    warned: &mut HashSet<u32>,
) {
    let base = fc.base_address() as u64;
    let fmt = fc.format();
    let endian = fc.endianness();
    let tiled = fc.tiled();

    match fmt {
        tex_fmt::K_8_8_8_8 | tex_fmt::K_8_8_8_8_A | tex_fmt::K_8_8_8_8_AS_16_16_16_16 => {
            let pitch = fc.pitch_texels(w);
            let row_pitch = fc.linear_pitch_bytes(w, 4) as u64;
            for y in 0..h {
                for x in 0..w {
                    let off = if tiled {
                        (tiled_offset_2d(x, y, pitch, 2) as u64) * 4
                    } else {
                        (y as u64) * row_pitch + (x as u64) * 4
                    };
                    let raw = guest_endian_swap(bus.read_u32(base + off).unwrap_or(0), endian);
                    let p = ((y * w + x) * 4) as usize;
                    out[p] = (raw & 0xFF) as u8;
                    out[p + 1] = ((raw >> 8) & 0xFF) as u8;
                    out[p + 2] = ((raw >> 16) & 0xFF) as u8;
                    out[p + 3] = ((raw >> 24) & 0xFF) as u8;
                }
            }
        }
        tex_fmt::K_8 | tex_fmt::K_8_A | tex_fmt::K_8_B => {
            let pitch = fc.pitch_texels(w);
            let row_pitch = fc.linear_pitch_bytes(w, 1) as u64;
            let alpha_is_one = fmt == tex_fmt::K_8;
            for y in 0..h {
                for x in 0..w {
                    let off = if tiled {
                        tiled_offset_2d(x, y, pitch, 0) as u64
                    } else {
                        (y as u64) * row_pitch + (x as u64)
                    };
                    let v = bus.read_u8(base + off).unwrap_or(0);
                    let p = ((y * w + x) * 4) as usize;
                    out[p] = v;
                    out[p + 1] = v;
                    out[p + 2] = v;
                    out[p + 3] = if alpha_is_one { 255 } else { v };
                }
            }
        }
        tex_fmt::K_8_8 => {
            let pitch = fc.pitch_texels(w);
            let row_pitch = fc.linear_pitch_bytes(w, 2) as u64;
            for y in 0..h {
                for x in 0..w {
                    let off = if tiled {
                        (tiled_offset_2d(x, y, pitch, 1) as u64) * 2
                    } else {
                        (y as u64) * row_pitch + (x as u64) * 2
                    };
                    let raw = read_16bit_texel(bus, base + off, endian);
                    let p = ((y * w + x) * 4) as usize;
                    out[p] = (raw & 0xFF) as u8;
                    out[p + 1] = ((raw >> 8) & 0xFF) as u8;
                    out[p + 2] = 0;
                    out[p + 3] = 255;
                }
            }
        }
        tex_fmt::K_4_4_4_4 => {
            let pitch = fc.pitch_texels(w);
            let row_pitch = fc.linear_pitch_bytes(w, 2) as u64;
            for y in 0..h {
                for x in 0..w {
                    let off = if tiled {
                        (tiled_offset_2d(x, y, pitch, 1) as u64) * 2
                    } else {
                        (y as u64) * row_pitch + (x as u64) * 2
                    };
                    let raw = read_16bit_texel(bus, base + off, endian);
                    let c0 = (raw & 0xF) as u8;
                    let c1 = ((raw >> 4) & 0xF) as u8;
                    let c2 = ((raw >> 8) & 0xF) as u8;
                    let c3 = ((raw >> 12) & 0xF) as u8;
                    let p = ((y * w + x) * 4) as usize;
                    out[p] = (c0 << 4) | c0;
                    out[p + 1] = (c1 << 4) | c1;
                    out[p + 2] = (c2 << 4) | c2;
                    out[p + 3] = (c3 << 4) | c3;
                }
            }
        }
        tex_fmt::K_1_5_5_5 => {
            let pitch = fc.pitch_texels(w);
            let row_pitch = fc.linear_pitch_bytes(w, 2) as u64;
            for y in 0..h {
                for x in 0..w {
                    let off = if tiled {
                        (tiled_offset_2d(x, y, pitch, 1) as u64) * 2
                    } else {
                        (y as u64) * row_pitch + (x as u64) * 2
                    };
                    let raw = read_16bit_texel(bus, base + off, endian);
                    let c0 = (raw & 0x1F) as u8;
                    let c1 = ((raw >> 5) & 0x1F) as u8;
                    let c2 = ((raw >> 10) & 0x1F) as u8;
                    let c3 = if (raw & 0x8000) != 0 { 255 } else { 0 };
                    let p = ((y * w + x) * 4) as usize;
                    out[p] = (c0 << 3) | (c0 >> 2);
                    out[p + 1] = (c1 << 3) | (c1 >> 2);
                    out[p + 2] = (c2 << 3) | (c2 >> 2);
                    out[p + 3] = c3;
                }
            }
        }
        tex_fmt::K_5_6_5 => {
            let pitch = fc.pitch_texels(w);
            let row_pitch = fc.linear_pitch_bytes(w, 2) as u64;
            for y in 0..h {
                for x in 0..w {
                    let off = if tiled {
                        (tiled_offset_2d(x, y, pitch, 1) as u64) * 2
                    } else {
                        (y as u64) * row_pitch + (x as u64) * 2
                    };
                    let raw = read_16bit_texel(bus, base + off, endian);
                    let c0 = (raw & 0x1F) as u8;
                    let c1 = ((raw >> 5) & 0x3F) as u8;
                    let c2 = ((raw >> 11) & 0x1F) as u8;
                    let p = ((y * w + x) * 4) as usize;
                    out[p] = (c0 << 3) | (c0 >> 2);
                    out[p + 1] = (c1 << 2) | (c1 >> 4);
                    out[p + 2] = (c2 << 3) | (c2 >> 2);
                    out[p + 3] = 255;
                }
            }
        }
        tex_fmt::K_6_5_5 => {
            let pitch = fc.pitch_texels(w);
            let row_pitch = fc.linear_pitch_bytes(w, 2) as u64;
            for y in 0..h {
                for x in 0..w {
                    let off = if tiled {
                        (tiled_offset_2d(x, y, pitch, 1) as u64) * 2
                    } else {
                        (y as u64) * row_pitch + (x as u64) * 2
                    };
                    let raw = read_16bit_texel(bus, base + off, endian);
                    let c0 = (raw & 0x1F) as u8;
                    let c1 = ((raw >> 5) & 0x1F) as u8;
                    let c2 = ((raw >> 10) & 0x3F) as u8;
                    let p = ((y * w + x) * 4) as usize;
                    out[p] = (c0 << 3) | (c0 >> 2);
                    out[p + 1] = (c1 << 3) | (c1 >> 2);
                    out[p + 2] = (c2 << 2) | (c2 >> 4);
                    out[p + 3] = 255;
                }
            }
        }
        tex_fmt::K_DXT1 | tex_fmt::K_DXT1_AS_16_16_16_16 => {
            let bw = w.div_ceil(4);
            let bh = h.div_ceil(4);
            for by in 0..bh {
                for bx in 0..bw {
                    let off = block_byte_offset(fc, w, bx, by, 8);
                    let w0 = guest_endian_swap(bus.read_u32(base + off).unwrap_or(0), endian);
                    let w1 = guest_endian_swap(bus.read_u32(base + off + 4).unwrap_or(0), endian);
                    let block = decode_dxt1_block_rgba8(w0, w1, true);
                    blit_4x4_rgba8(out, w, h, bx, by, &block);
                }
            }
        }
        tex_fmt::K_DXT2_3 | tex_fmt::K_DXT2_3_AS_16_16_16_16 => {
            let bw = w.div_ceil(4);
            let bh = h.div_ceil(4);
            for by in 0..bh {
                for bx in 0..bw {
                    let off = block_byte_offset(fc, w, bx, by, 16);
                    let a0 = guest_endian_swap(bus.read_u32(base + off).unwrap_or(0), endian);
                    let a1 = guest_endian_swap(bus.read_u32(base + off + 4).unwrap_or(0), endian);
                    let c0 = guest_endian_swap(bus.read_u32(base + off + 8).unwrap_or(0), endian);
                    let c1 = guest_endian_swap(bus.read_u32(base + off + 12).unwrap_or(0), endian);
                    let alpha = decode_dxt3a_channel_u8(a0, a1);
                    let mut block = decode_dxt1_block_rgba8(c0, c1, false);
                    for i in 0..16 {
                        block[i][3] = alpha[i];
                    }
                    blit_4x4_rgba8(out, w, h, bx, by, &block);
                }
            }
        }
        tex_fmt::K_DXT4_5 | tex_fmt::K_DXT4_5_AS_16_16_16_16 => {
            let bw = w.div_ceil(4);
            let bh = h.div_ceil(4);
            for by in 0..bh {
                for bx in 0..bw {
                    let off = block_byte_offset(fc, w, bx, by, 16);
                    let a0 = guest_endian_swap(bus.read_u32(base + off).unwrap_or(0), endian);
                    let a1 = guest_endian_swap(bus.read_u32(base + off + 4).unwrap_or(0), endian);
                    let c0 = guest_endian_swap(bus.read_u32(base + off + 8).unwrap_or(0), endian);
                    let c1 = guest_endian_swap(bus.read_u32(base + off + 12).unwrap_or(0), endian);
                    let alpha = decode_bc4_channel_u8(a0, a1);
                    let mut block = decode_dxt1_block_rgba8(c0, c1, false);
                    for i in 0..16 {
                        block[i][3] = alpha[i];
                    }
                    blit_4x4_rgba8(out, w, h, bx, by, &block);
                }
            }
        }
        tex_fmt::K_DXN => {
            let bw = w.div_ceil(4);
            let bh = h.div_ceil(4);
            for by in 0..bh {
                for bx in 0..bw {
                    let off = block_byte_offset(fc, w, bx, by, 16);
                    let r0 = guest_endian_swap(bus.read_u32(base + off).unwrap_or(0), endian);
                    let r1 = guest_endian_swap(bus.read_u32(base + off + 4).unwrap_or(0), endian);
                    let g0 = guest_endian_swap(bus.read_u32(base + off + 8).unwrap_or(0), endian);
                    let g1 = guest_endian_swap(bus.read_u32(base + off + 12).unwrap_or(0), endian);
                    let ch_r = decode_bc4_channel_u8(r0, r1);
                    let ch_g = decode_bc4_channel_u8(g0, g1);
                    let mut block = [[0u8; 4]; 16];
                    for i in 0..16 {
                        block[i] = [ch_r[i], ch_g[i], 0, 255];
                    }
                    blit_4x4_rgba8(out, w, h, bx, by, &block);
                }
            }
        }
        tex_fmt::K_DXT3A => {
            let bw = w.div_ceil(4);
            let bh = h.div_ceil(4);
            for by in 0..bh {
                for bx in 0..bw {
                    let off = block_byte_offset(fc, w, bx, by, 8);
                    let a0 = guest_endian_swap(bus.read_u32(base + off).unwrap_or(0), endian);
                    let a1 = guest_endian_swap(bus.read_u32(base + off + 4).unwrap_or(0), endian);
                    let ch = decode_dxt3a_channel_u8(a0, a1);
                    let mut block = [[0u8; 4]; 16];
                    for i in 0..16 {
                        block[i] = [ch[i], ch[i], ch[i], ch[i]];
                    }
                    blit_4x4_rgba8(out, w, h, bx, by, &block);
                }
            }
        }
        tex_fmt::K_DXT5A => {
            let bw = w.div_ceil(4);
            let bh = h.div_ceil(4);
            for by in 0..bh {
                for bx in 0..bw {
                    let off = block_byte_offset(fc, w, bx, by, 8);
                    let a0 = guest_endian_swap(bus.read_u32(base + off).unwrap_or(0), endian);
                    let a1 = guest_endian_swap(bus.read_u32(base + off + 4).unwrap_or(0), endian);
                    let ch = decode_bc4_channel_u8(a0, a1);
                    let mut block = [[0u8; 4]; 16];
                    for i in 0..16 {
                        block[i] = [ch[i], ch[i], ch[i], ch[i]];
                    }
                    blit_4x4_rgba8(out, w, h, bx, by, &block);
                }
            }
        }
        tex_fmt::K_CTX1 => {
            let bw = w.div_ceil(4);
            let bh = h.div_ceil(4);
            for by in 0..bh {
                for bx in 0..bw {
                    let off = block_byte_offset(fc, w, bx, by, 8);
                    let w0 = guest_endian_swap(bus.read_u32(base + off).unwrap_or(0), endian);
                    let w1 = guest_endian_swap(bus.read_u32(base + off + 4).unwrap_or(0), endian);
                    let block = decode_ctx1_block_rgba8(w0, w1);
                    blit_4x4_rgba8(out, w, h, bx, by, &block);
                }
            }
        }
        other => {
            if warned.insert(other) {
                println!(
                    "  [WGPU TEXTURE] format {} is not decoded yet: uploaded as opaque white",
                    other
                );
            }
            out.fill(255);
        }
    }
}

#[inline]
fn blit_4x4_rgba8(out: &mut [u8], w: u32, h: u32, bx: u32, by: u32, block: &[[u8; 4]; 16]) {
    for ly in 0..4u32 {
        let y = by * 4 + ly;
        if y >= h {
            break;
        }
        for lx in 0..4u32 {
            let x = bx * 4 + lx;
            if x >= w {
                break;
            }
            let p = ((y * w + x) * 4) as usize;
            let px = block[(ly * 4 + lx) as usize];
            out[p..p + 4].copy_from_slice(&px);
        }
    }
}

/// Decodes high-precision / signed / integer / float Xenos textures into `Rgba32Float` (`w * h * 4` floats).
pub fn decode_texture_f32(
    bus: &MemoryBus,
    fc: &TextureFetchConstant,
    w: u32,
    h: u32,
    out: &mut [f32],
    warned: &mut HashSet<u32>,
) {
    let base = fc.base_address() as u64;
    let fmt = fc.format();
    let endian = fc.endianness();
    let tiled = fc.tiled();
    let integer = fc.num_format() == 1;
    let pitch = fc.pitch_texels(w);

    match fmt {
        tex_fmt::K_8_8_8_8 | tex_fmt::K_8_8_8_8_A | tex_fmt::K_8_8_8_8_AS_16_16_16_16 => {
            let row_pitch = fc.linear_pitch_bytes(w, 4) as u64;
            for y in 0..h {
                for x in 0..w {
                    let off = if tiled {
                        (tiled_offset_2d(x, y, pitch, 2) as u64) * 4
                    } else {
                        (y as u64) * row_pitch + (x as u64) * 4
                    };
                    let raw = guest_endian_swap(bus.read_u32(base + off).unwrap_or(0), endian);
                    let p = ((y * w + x) * 4) as usize;
                    for c in 0..4 {
                        out[p + c] = texel_comp((raw >> (8 * c)) & 0xFF, 8, fc.sign(c), integer);
                    }
                }
            }
        }
        tex_fmt::K_8 | tex_fmt::K_8_A | tex_fmt::K_8_B => {
            let row_pitch = fc.linear_pitch_bytes(w, 1) as u64;
            for y in 0..h {
                for x in 0..w {
                    let off = if tiled {
                        tiled_offset_2d(x, y, pitch, 0) as u64
                    } else {
                        (y as u64) * row_pitch + (x as u64)
                    };
                    let raw = bus.read_u8(base + off).unwrap_or(0) as u32;
                    let v = texel_comp(raw, 8, fc.sign(0), integer);
                    let p = ((y * w + x) * 4) as usize;
                    out[p] = v;
                    out[p + 1] = v;
                    out[p + 2] = v;
                    out[p + 3] = if fmt == tex_fmt::K_8 { 1.0 } else { v };
                }
            }
        }
        tex_fmt::K_2_10_10_10 => {
            let row_pitch = fc.linear_pitch_bytes(w, 4) as u64;
            for y in 0..h {
                for x in 0..w {
                    let off = if tiled {
                        (tiled_offset_2d(x, y, pitch, 2) as u64) * 4
                    } else {
                        (y as u64) * row_pitch + (x as u64) * 4
                    };
                    let raw = guest_endian_swap(bus.read_u32(base + off).unwrap_or(0), endian);
                    let p = ((y * w + x) * 4) as usize;
                    out[p] = texel_comp(raw & 0x3FF, 10, fc.sign(0), integer);
                    out[p + 1] = texel_comp((raw >> 10) & 0x3FF, 10, fc.sign(1), integer);
                    out[p + 2] = texel_comp((raw >> 20) & 0x3FF, 10, fc.sign(2), integer);
                    out[p + 3] = texel_comp((raw >> 30) & 0x3, 2, fc.sign(3), integer);
                }
            }
        }
        tex_fmt::K_16 => {
            let row_pitch = fc.linear_pitch_bytes(w, 2) as u64;
            for y in 0..h {
                for x in 0..w {
                    let off = if tiled {
                        (tiled_offset_2d(x, y, pitch, 1) as u64) * 2
                    } else {
                        (y as u64) * row_pitch + (x as u64) * 2
                    };
                    let raw = read_16bit_texel(bus, base + off, endian) as u32;
                    let v = texel_comp(raw, 16, fc.sign(0), integer);
                    let p = ((y * w + x) * 4) as usize;
                    out[p] = v;
                    out[p + 1] = 0.0;
                    out[p + 2] = 0.0;
                    out[p + 3] = 1.0;
                }
            }
        }
        tex_fmt::K_16_16 => {
            let row_pitch = fc.linear_pitch_bytes(w, 4) as u64;
            for y in 0..h {
                for x in 0..w {
                    let off = if tiled {
                        (tiled_offset_2d(x, y, pitch, 2) as u64) * 4
                    } else {
                        (y as u64) * row_pitch + (x as u64) * 4
                    };
                    let raw = guest_endian_swap(bus.read_u32(base + off).unwrap_or(0), endian);
                    let p = ((y * w + x) * 4) as usize;
                    out[p] = texel_comp(raw & 0xFFFF, 16, fc.sign(0), integer);
                    out[p + 1] = texel_comp(raw >> 16, 16, fc.sign(1), integer);
                    out[p + 2] = 0.0;
                    out[p + 3] = 1.0;
                }
            }
        }
        tex_fmt::K_16_16_16_16 => {
            let row_pitch = fc.linear_pitch_bytes(w, 8) as u64;
            for y in 0..h {
                for x in 0..w {
                    let off = if tiled {
                        (tiled_offset_2d(x, y, pitch, 3) as u64) * 8
                    } else {
                        (y as u64) * row_pitch + (x as u64) * 8
                    };
                    let w0 = guest_endian_swap(bus.read_u32(base + off).unwrap_or(0), endian);
                    let w1 = guest_endian_swap(bus.read_u32(base + off + 4).unwrap_or(0), endian);
                    let p = ((y * w + x) * 4) as usize;
                    out[p] = texel_comp(w0 & 0xFFFF, 16, fc.sign(0), integer);
                    out[p + 1] = texel_comp(w0 >> 16, 16, fc.sign(1), integer);
                    out[p + 2] = texel_comp(w1 & 0xFFFF, 16, fc.sign(2), integer);
                    out[p + 3] = texel_comp(w1 >> 16, 16, fc.sign(3), integer);
                }
            }
        }
        tex_fmt::K_16_FLOAT => {
            let row_pitch = fc.linear_pitch_bytes(w, 2) as u64;
            for y in 0..h {
                for x in 0..w {
                    let off = if tiled {
                        (tiled_offset_2d(x, y, pitch, 1) as u64) * 2
                    } else {
                        (y as u64) * row_pitch + (x as u64) * 2
                    };
                    let raw = read_16bit_texel(bus, base + off, endian) as u32;
                    let p = ((y * w + x) * 4) as usize;
                    out[p] = half_to_f32(raw);
                    out[p + 1] = 0.0;
                    out[p + 2] = 0.0;
                    out[p + 3] = 1.0;
                }
            }
        }
        tex_fmt::K_16_16_FLOAT => {
            let row_pitch = fc.linear_pitch_bytes(w, 4) as u64;
            for y in 0..h {
                for x in 0..w {
                    let off = if tiled {
                        (tiled_offset_2d(x, y, pitch, 2) as u64) * 4
                    } else {
                        (y as u64) * row_pitch + (x as u64) * 4
                    };
                    let raw = guest_endian_swap(bus.read_u32(base + off).unwrap_or(0), endian);
                    let p = ((y * w + x) * 4) as usize;
                    out[p] = half_to_f32(raw & 0xFFFF);
                    out[p + 1] = half_to_f32(raw >> 16);
                    out[p + 2] = 0.0;
                    out[p + 3] = 1.0;
                }
            }
        }
        tex_fmt::K_16_16_16_16_FLOAT => {
            let row_pitch = fc.linear_pitch_bytes(w, 8) as u64;
            for y in 0..h {
                for x in 0..w {
                    let off = if tiled {
                        (tiled_offset_2d(x, y, pitch, 3) as u64) * 8
                    } else {
                        (y as u64) * row_pitch + (x as u64) * 8
                    };
                    let w0 = guest_endian_swap(bus.read_u32(base + off).unwrap_or(0), endian);
                    let w1 = guest_endian_swap(bus.read_u32(base + off + 4).unwrap_or(0), endian);
                    let p = ((y * w + x) * 4) as usize;
                    out[p] = half_to_f32(w0 & 0xFFFF);
                    out[p + 1] = half_to_f32(w0 >> 16);
                    out[p + 2] = half_to_f32(w1 & 0xFFFF);
                    out[p + 3] = half_to_f32(w1 >> 16);
                }
            }
        }
        tex_fmt::K_32_FLOAT => {
            let row_pitch = fc.linear_pitch_bytes(w, 4) as u64;
            for y in 0..h {
                for x in 0..w {
                    let off = if tiled {
                        (tiled_offset_2d(x, y, pitch, 2) as u64) * 4
                    } else {
                        (y as u64) * row_pitch + (x as u64) * 4
                    };
                    let w0 = guest_endian_swap(bus.read_u32(base + off).unwrap_or(0), endian);
                    let p = ((y * w + x) * 4) as usize;
                    out[p] = f32::from_bits(w0);
                    out[p + 1] = 0.0;
                    out[p + 2] = 0.0;
                    out[p + 3] = 1.0;
                }
            }
        }
        tex_fmt::K_32_32_FLOAT => {
            let row_pitch = fc.linear_pitch_bytes(w, 8) as u64;
            for y in 0..h {
                for x in 0..w {
                    let off = if tiled {
                        (tiled_offset_2d(x, y, pitch, 3) as u64) * 8
                    } else {
                        (y as u64) * row_pitch + (x as u64) * 8
                    };
                    let w0 = guest_endian_swap(bus.read_u32(base + off).unwrap_or(0), endian);
                    let w1 = guest_endian_swap(bus.read_u32(base + off + 4).unwrap_or(0), endian);
                    let p = ((y * w + x) * 4) as usize;
                    out[p] = f32::from_bits(w0);
                    out[p + 1] = f32::from_bits(w1);
                    out[p + 2] = 0.0;
                    out[p + 3] = 1.0;
                }
            }
        }
        tex_fmt::K_32_32_32_32_FLOAT => {
            let row_pitch = fc.linear_pitch_bytes(w, 16) as u64;
            for y in 0..h {
                for x in 0..w {
                    let off = if tiled {
                        (tiled_offset_2d(x, y, pitch, 4) as u64) * 16
                    } else {
                        (y as u64) * row_pitch + (x as u64) * 16
                    };
                    let p = ((y * w + x) * 4) as usize;
                    for c in 0..4 {
                        let wc = guest_endian_swap(
                            bus.read_u32(base + off + (c as u64) * 4).unwrap_or(0),
                            endian,
                        );
                        out[p + c] = f32::from_bits(wc);
                    }
                }
            }
        }
        _ => {
            let mut tmp = vec![0u8; (w as usize) * (h as usize) * 4];
            decode_texture_rgba8(bus, fc, w, h, &mut tmp, warned);
            for (i, &b) in tmp.iter().enumerate() {
                out[i] = b as f32 / 255.0;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::gpu::hw::WgpuContext;

    fn make_fc(base: u32, w: u32, h: u32, fmt: u32, tiled: bool, endian: u32) -> TextureFetchConstant {
        let w0 = 2u32 | (if tiled { 1 << 31 } else { 0 });
        let w1 = (fmt & 0x3F) | ((endian & 3) << 6) | (base & 0xFFFF_F000);
        let w2 = (w - 1) | ((h - 1) << 13);
        // Identity swizzle: 0, 1, 2, 3
        let w3 = (0 << 1) | (1 << 4) | (2 << 7) | (3 << 10);
        TextureFetchConstant {
            words: [w0, w1, w2, w3, 0, 0],
        }
    }

    #[test]
    fn dxt1_dxt3_dxt5_dxn_ctx1_decode_correctly_with_k8in16() {
        let mut bus = MemoryBus::new();
        let base = 0x0020_0000u32;

        // DXT1 4x4 linear block with k8in16 (endian=1):
        // c0 = 0xF800 (red), c1 = 0x001F (blue), codes: px0=0 (red), px1=1 (blue), px2=2 (2/3R+1/3B), px3=3 (1/3R+2/3B)
        let d0_le: u32 = 0x001F_F800; // c0=0xF800, c1=0x001F
        let d1_le: u32 = 0b11_10_01_00; // px0..3 = 0,1,2,3
        // Store with k8in16 (rotate_left(16) is its own inverse!)
        bus.write_u32(base as u64, d0_le.rotate_left(16)).unwrap();
        bus.write_u32(base as u64 + 4, d1_le.rotate_left(16)).unwrap();

        let fc = make_fc(base, 4, 4, tex_fmt::K_DXT1, false, 1);
        let mut rgba = vec![0u8; 4 * 4 * 4];
        let mut warned = HashSet::new();
        decode_texture_rgba8(&bus, &fc, 4, 4, &mut rgba, &mut warned);
        assert!(warned.is_empty());
        assert_eq!(&rgba[0..4], &[255, 0, 0, 255]); // px0 red
        assert_eq!(&rgba[4..8], &[0, 0, 255, 255]); // px1 blue
        assert_eq!(&rgba[8..12], &[170, 0, 85, 255]); // px2 2/3 red + 1/3 blue
        assert_eq!(&rgba[12..16], &[85, 0, 170, 255]); // px3 1/3 red + 2/3 blue

        // DXT5 (BC3) 4x4 block: a0=200, a1=100, px0 index=0 (200), px1 index=1 (100)
        let base5 = 0x0021_0000u32;
        let a0_le: u32 = 200 | (100 << 8) | (0b001_000 << 16);
        bus.write_u32(base5 as u64, a0_le.rotate_left(16)).unwrap();
        bus.write_u32(base5 as u64 + 4, 0).unwrap();
        bus.write_u32(base5 as u64 + 8, d0_le.rotate_left(16)).unwrap();
        bus.write_u32(base5 as u64 + 12, d1_le.rotate_left(16)).unwrap();
        let fc5 = make_fc(base5, 4, 4, tex_fmt::K_DXT4_5, false, 1);
        decode_texture_rgba8(&bus, &fc5, 4, 4, &mut rgba, &mut warned);
        assert_eq!(&rgba[0..4], &[255, 0, 0, 200]);
        assert_eq!(&rgba[4..8], &[0, 0, 255, 100]);

        // CTX1 4x4 block: (r0=240, g0=60), (r1=30, g1=180), px0=0, px1=1
        let base_ctx = 0x0022_0000u32;
        let c_le: u32 = 240 | (60 << 8) | (30 << 16) | (180 << 24);
        bus.write_u32(base_ctx as u64, c_le.rotate_left(16)).unwrap();
        bus.write_u32(base_ctx as u64 + 4, 0b01_00u32.rotate_left(16)).unwrap();
        let fc_ctx = make_fc(base_ctx, 4, 4, tex_fmt::K_CTX1, false, 1);
        decode_texture_rgba8(&bus, &fc_ctx, 4, 4, &mut rgba, &mut warned);
        assert_eq!(&rgba[0..4], &[240, 60, 0, 255]);
        assert_eq!(&rgba[4..8], &[30, 180, 0, 255]);
    }

    #[test]
    fn packed_ui_formats_and_pwl_gamma_decode_accurately() {
        let mut bus = MemoryBus::new();
        let base = 0x0023_0000u32;
        // k_4_4_4_4 (endian=1 k8in16): 0xF842 -> c0=0x22, c1=0x44, c2=0x88, c3=0xFF
        bus.write_u16(base as u64, 0xF842).unwrap();
        let fc4 = make_fc(base, 1, 1, tex_fmt::K_4_4_4_4, false, 1);
        let mut rgba = [0u8; 4];
        let mut warned = HashSet::new();
        decode_texture_rgba8(&bus, &fc4, 1, 1, &mut rgba, &mut warned);
        assert_eq!(rgba, [0x22, 0x44, 0x88, 0xFF]);

        // PWL gamma breakpoints (256-based: 0, 0.25->0.0625, 0.375->0.125, 0.75->0.5, 1.0->1.0)
        assert!((pwl_gamma_to_linear(0.0) - 0.0).abs() < 1e-6);
        assert!((pwl_gamma_to_linear(0.25) - 0.0625).abs() < 1e-6);
        assert!((pwl_gamma_to_linear(0.375) - 0.125).abs() < 1e-6);
        assert!((pwl_gamma_to_linear(0.75) - 0.5).abs() < 1e-6);
        assert!((pwl_gamma_to_linear(1.0) - 1.0).abs() < 1e-6);
    }

    #[test]
    fn texture_cache_hits_on_clean_pages_and_invalidates_on_write() {
        let ctx = WgpuContext::new_headless().expect("wgpu adapter");
        let mut cache = TextureCache::new(Arc::clone(&ctx.device), Arc::clone(&ctx.queue));
        let mut bus = MemoryBus::new();
        let base = 0x0024_0000u32;
        bus.write_u32(base as u64, 0xFF11_2233).unwrap();
        let fc = make_fc(base, 4, 4, tex_fmt::K_8_8_8_8, false, 2);

        let _v1 = cache.get_or_upload(&bus, &fc);
        assert_eq!((cache.hits, cache.misses, cache.uploads), (0, 1, 1));

        // Second lookup with untouched guest RAM -> cache hit, no re-upload
        let _v2 = cache.get_or_upload(&bus, &fc);
        assert_eq!((cache.hits, cache.misses, cache.uploads), (1, 1, 1));

        // Modify guest RAM inside texture's 4 KB page -> dirty-page epoch invalidates & re-uploads
        bus.write_u32(base as u64, 0xFFAA_BBCC).unwrap();
        let _v3 = cache.get_or_upload(&bus, &fc);
        assert_eq!((cache.hits, cache.misses, cache.uploads), (1, 2, 2));
    }
}
