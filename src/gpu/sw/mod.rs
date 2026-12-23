//! Software reference oracle GPU backend (`SoftwareBackend`): EDRAM tile storage,
//! constant-aware `ShaderCache`, CPU vertex/pixel shader execution, primitive assembly/clipping,
//! and multithreaded triangle rasterization.

pub mod edram;
pub mod primitive;
pub mod rasterizer;
pub mod shader_env;
pub mod shader_interp;
pub mod texture;

use std::collections::HashMap;

use crate::gpu::backend::{GpuBackend, GpuBackendMetrics};
use crate::gpu::descriptors::{DrawInitiator, TextureFetchConstant};
use crate::gpu::registers::{FETCH_CONSTANTS, RB_SURFACE_INFO};
use crate::gpu::tiling::tiled_offset_2d;
use crate::gpu::ucode::ShaderType;
use crate::memory::MemoryBus;

use edram::{Edram, RenderState};
use primitive::{assemble_primitives, clip_position, clip_triangle, project, ScreenVertex, Vertex};
use rasterizer::rasterize_triangle;
use shader_env::GpuShaderEnv;
use shader_interp::{ShaderCache, ShaderState};
use texture::GpuTextureSampler;

type RasterProfile = (HashMap<u64, (u64, f64)>, u64, f64);

/// Deterministic software Xenos GPU backend kept as a reference oracle for differential testing
/// against future hardware (`wgpu`/Vulkan) backends.
pub struct SoftwareBackend {
    pub edram: Edram,
    shader_cache: ShaderCache,
    vertex_shader: (u64, Vec<u32>),
    pixel_shader: (u64, Vec<u32>),
    raster_enabled: bool,
    raster_profile: Option<RasterProfile>,
    draws: u64,
    copies: u64,
    swaps: u64,
    draw_time_ms: f64,
    copy_time_ms: f64,
    last_swap: Option<(u32, u32, u32)>,
    last_copy_dest_info: u32,
}

impl SoftwareBackend {
    /// Creates a software backend configured from `crate::diag::config()`.
    pub fn from_config() -> Self {
        let cfg = crate::diag::config();
        Self {
            edram: Edram::new(),
            shader_cache: ShaderCache::new(),
            vertex_shader: (0, Vec::new()),
            pixel_shader: (0, Vec::new()),
            raster_enabled: cfg.raster,
            raster_profile: cfg.raster_profile.then(|| (HashMap::new(), 0, 0.0)),
            draws: 0,
            copies: 0,
            swaps: 0,
            draw_time_ms: 0.0,
            copy_time_ms: 0.0,
            last_swap: None,
            last_copy_dest_info: 0,
        }
    }

    /// Creates a software backend with explicit rasterization toggle (independent of env config).
    pub fn new(raster_enabled: bool) -> Self {
        Self {
            edram: Edram::new(),
            shader_cache: ShaderCache::new(),
            vertex_shader: (0, Vec::new()),
            pixel_shader: (0, Vec::new()),
            raster_enabled,
            raster_profile: None,
            draws: 0,
            copies: 0,
            swaps: 0,
            draw_time_ms: 0.0,
            copy_time_ms: 0.0,
            last_swap: None,
            last_copy_dest_info: 0,
        }
    }

    /// Returns `(cache_hits, cache_misses, decoded_shaders)` for diagnostics/testing.
    pub fn shader_cache_stats(&self) -> (u64, u64, usize) {
        (
            self.shader_cache.hits,
            self.shader_cache.misses,
            self.shader_cache.decoded_count(),
        )
    }
}

impl Default for SoftwareBackend {
    fn default() -> Self {
        Self::new(true)
    }
}

impl GpuBackend for SoftwareBackend {
    fn set_shader(&mut self, stage: ShaderType, hash: u64, words: &[u32]) {
        self.shader_cache.predecode(stage, hash, words);
        match stage {
            ShaderType::Vertex => self.vertex_shader = (hash, words.to_vec()),
            ShaderType::Pixel => self.pixel_shader = (hash, words.to_vec()),
        }
    }

    fn issue_copy(&mut self, bus: &mut MemoryBus) {
        let start = std::time::Instant::now();
        let copy_control = bus.gpu_regs.get(crate::gpu::registers::RB_COPY_CONTROL);
        if ((copy_control >> 20) & 3) != 3 {
            self.last_copy_dest_info = bus.gpu_regs.get(crate::gpu::registers::RB_COPY_DEST_INFO);
        }
        self.edram.resolve(bus);
        let elapsed = start.elapsed().as_secs_f64();
        self.copies += 1;
        self.copy_time_ms += elapsed * 1000.0;
        if let Some((_, count, seconds)) = self.raster_profile.as_mut() {
            *count += 1;
            *seconds += elapsed;
        }
    }

    fn issue_draw(&mut self, bus: &mut MemoryBus, initiator: DrawInitiator, indices: &[u32]) {
        if !self.raster_enabled {
            return;
        }
        let Some(state) = RenderState::from_registers(bus) else {
            return;
        };
        self.edram.check_formats(&state);
        if !matches!(initiator.prim_type, 0x04 | 0x05 | 0x06 | 0x08 | 0x0D) {
            self.edram.warn_once(format!("primitive type {}", initiator.prim_type));
            return;
        }

        // Shade unique vertex indices using the cached compiled vertex shader, skipping
        // primitive-restart markers (`PRIMITIVE_RESTART_MARKER`).
        let mut shaded: HashMap<u32, Vertex> = HashMap::new();
        {
            let mut sampler = GpuTextureSampler::new(bus);
            let env = GpuShaderEnv { bus, sampler: &mut sampler };
            let (vs_hash, vs_words) = &self.vertex_shader;
            let vs_bound = self
                .shader_cache
                .get_or_compile(ShaderType::Vertex, *vs_hash, vs_words, &env);
            let mut sampler = GpuTextureSampler::new(bus);
            for &index in indices {
                if index == crate::gpu::descriptors::PRIMITIVE_RESTART_MARKER {
                    continue;
                }
                shaded.entry(index).or_insert_with(|| {
                    let mut vs = ShaderState::default();
                    vs.r[0][0] = index as f32;
                    let mut run_env = GpuShaderEnv { bus, sampler: &mut sampler };
                    let _ = vs_bound.compiled.run(&mut vs, &mut run_env);
                    Vertex {
                        position: clip_position(
                            bus,
                            vs.exports.position.unwrap_or([0.0, 0.0, 0.0, 1.0]),
                        ),
                        interpolators: vs.exports.interpolators,
                    }
                });
            }
        }

        let threads = std::thread::available_parallelism().map_or(1, |n| n.get());
        let start = std::time::Instant::now();
        let (ps_hash, ps_words) = (&self.pixel_shader.0, &self.pixel_shader.1);
        let ps_bound = if ps_words.is_empty() {
            None
        } else {
            let mut sampler = GpuTextureSampler::new(bus);
            let env = GpuShaderEnv { bus, sampler: &mut sampler };
            Some(self.shader_cache.get_or_compile(ShaderType::Pixel, *ps_hash, ps_words, &env))
        };
        let compiled_ps = ps_bound.map(|b| &b.compiled);
        let batch_ps = ps_bound.and_then(|b| b.batch.as_ref());

        for segment in indices.split(|&i| i == crate::gpu::descriptors::PRIMITIVE_RESTART_MARKER) {
            if segment.is_empty() {
                continue;
            }
            let seg_verts: Vec<Vertex> = segment.iter().map(|i| shaded[i].clone()).collect();
            for tri in assemble_primitives(initiator.prim_type, &seg_verts) {
                let polygon: Vec<ScreenVertex> =
                    clip_triangle(bus, &tri).iter().map(|v| project(bus, v)).collect();
                for i in 1..polygon.len().saturating_sub(1) {
                    let tri = [polygon[0].clone(), polygon[i].clone(), polygon[i + 1].clone()];
                    rasterize_triangle(&mut self.edram, &state, &tri, bus, compiled_ps, batch_ps, threads);
                }
            }
        }

        let elapsed = start.elapsed().as_secs_f64();
        self.draws += 1;
        self.draw_time_ms += elapsed * 1000.0;
        if let Some((draws, _, _)) = self.raster_profile.as_mut() {
            let entry = draws.entry(*ps_hash).or_insert((0, 0.0));
            entry.0 += 1;
            entry.1 += elapsed;
        }
    }

    fn issue_swap(&mut self, bus: &MemoryBus, frontbuffer_phys: u32, width: u32, height: u32) {
        self.swaps += 1;
        let (eff_w, eff_h) = if width > 0 && height > 0 {
            (width, height)
        } else {
            let mut words = [0u32; 6];
            for (i, w) in words.iter_mut().enumerate() {
                *w = bus.gpu_regs.get(FETCH_CONSTANTS + i as u32);
            }
            let fc = TextureFetchConstant { words };
            if fc.fetch_type() == 2 {
                fc.size_2d()
            } else {
                let pitch = bus.gpu_regs.get(RB_SURFACE_INFO) & 0x3FFF;
                if pitch > 0 { (pitch, 720) } else { (1280, 720) }
            }
        };
        self.last_swap = Some((frontbuffer_phys, eff_w, eff_h));
        if let Some((draws, resolves, resolve_seconds)) = self.raster_profile.as_ref()
            && self.swaps.is_multiple_of(100)
        {
            let mut rows: Vec<_> = draws.iter().collect();
            rows.sort_by(|a, b| b.1 .1.total_cmp(&a.1 .1));
            let total: f64 = rows.iter().map(|r| r.1 .1).sum::<f64>() + resolve_seconds;
            println!(
                "  [RASTER PROFILE] {} swaps: {:.2} s ({} resolves {:.2} s) | shader cache: {} hits / {} misses",
                self.swaps, total, resolves, resolve_seconds, self.shader_cache.hits, self.shader_cache.misses
            );
            for (hash, (n, seconds)) in rows {
                println!("    ps {:016x}: {} draws {:.2} s", hash, n, seconds);
            }
        }
    }

    fn readback_frontbuffer(&self, bus: &MemoryBus, dst: &mut [u32], width: u32, height: u32) -> bool {
        let Some((phys, sw_w, sw_h)) = self.last_swap else {
            return false;
        };
        let w = width.min(sw_w);
        let h = height.min(sw_h);
        if w == 0 || h == 0 || dst.len() < (w * h) as usize {
            return false;
        }
        let dest_info = self.last_copy_dest_info;
        let endian = dest_info & 7;
        let swap_rb = dest_info & (1 << 24) != 0;
        let base = (phys & 0x1FFF_FFFF) as u64;
        let pitch_aligned = sw_w.next_multiple_of(32);
        for y in 0..h {
            for x in 0..w {
                let tiled = tiled_offset_2d(x, y, pitch_aligned, 2) as u64;
                let raw = bus.read_u32(base + tiled * 4).unwrap_or(0);
                let packed = crate::gpu::xenos::guest_endian_swap(raw, endian);
                // `pack_8888` stores R in bits 0..7, G in 8..15, B in 16..23; `swap_rb` swaps R and B.
                let (r, g, b) = if swap_rb {
                    ((packed >> 16) & 0xFF, (packed >> 8) & 0xFF, packed & 0xFF)
                } else {
                    (packed & 0xFF, (packed >> 8) & 0xFF, (packed >> 16) & 0xFF)
                };
                dst[(y * w + x) as usize] = (r << 16) | (g << 8) | b;
            }
        }
        true
    }

    fn metrics(&self) -> GpuBackendMetrics {
        GpuBackendMetrics {
            backend_name: "SoftwareBackend (CPU)".into(),
            draws: self.draws,
            copies: self.copies,
            swaps: self.swaps,
            compiled_shaders: self.shader_cache.decoded_count() as u64,
            compiled_pipelines: 0,
            shader_cache_hits: self.shader_cache.hits,
            shader_cache_misses: self.shader_cache.misses,
            disk_cache_hits: 0,
            disk_cache_writes: 0,
            warmed_pipelines: 0,
            validation_errors: 0,
            draw_time_ms: self.draw_time_ms,
            copy_time_ms: self.copy_time_ms,
            swap_time_ms: 0.0,
            shader_compile_time_ms: 0.0,
        }
    }
}
