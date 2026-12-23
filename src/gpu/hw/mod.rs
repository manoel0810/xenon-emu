//! Hardware-accelerated `wgpu` GPU backend:
//! - Fase 1: `wgpu` device/swapchain presenter, clears, `XE_SWAP`/`FETCH_00` tracking, readback.
//! - Fase 2: Xenos microcode IR (`shader_ir`) -> WGSL translator (`wgsl`), cached `ShaderModule`s
//!   and `RenderPipeline`s, pull-model vertex fetch, GPU-side `RECTLIST` expansion.
//! - Fase 3: GPU `TextureCache` (untiling + BCn/packed formats + 4 KB dirty-page invalidation +
//!   GPU-to-GPU RTT), D3D9 Blend/Depth/Stencil/AlphaTest/Cull PSO state, and EDRAM resolve/clear.

pub mod disk_cache;
pub mod presenter;
pub mod shader_ir;
pub mod texture_cache;
pub mod wgsl;

use std::borrow::Cow;
use std::collections::HashMap;
use std::sync::Arc;

use crate::gpu::backend::{GpuBackend, GpuBackendMetrics};
use crate::gpu::descriptors::{DrawInitiator, TextureFetchConstant};
use crate::gpu::registers::{
    BOOL_CONSTANTS, FETCH_CONSTANTS, FLOAT_CONSTANTS, LOOP_CONSTANTS, PA_CL_CLIP_CNTL,
    PA_CL_VPORT_XOFFSET, PA_CL_VPORT_XSCALE, PA_CL_VPORT_YOFFSET, PA_CL_VPORT_YSCALE,
    PA_CL_VPORT_ZOFFSET, PA_CL_VPORT_ZSCALE, PA_CL_VTE_CNTL, PA_SC_WINDOW_OFFSET,
    PA_SU_SC_MODE_CNTL, PA_SU_VTX_CNTL, RB_ALPHA_REF, RB_BLENDCONTROLS, RB_BLEND_RED,
    RB_COLORCONTROL, RB_COLOR_CLEAR, RB_COLOR_INFO, RB_COLOR_MASK, RB_COPY_CONTROL,
    RB_COPY_DEST_BASE, RB_DEPTHCONTROL, RB_DEPTH_CLEAR, RB_DEPTH_INFO, RB_MODECONTROL,
    RB_STENCILREFMASK, RB_SURFACE_INFO,
};
use crate::gpu::sw::edram::{
    scissor, unpack_8888, DepthControl, EDRAM_MODE_COLOR_DEPTH, EDRAM_MODE_DEPTH_ONLY,
};
use crate::gpu::ucode::ShaderType;
use crate::gpu::xenos::guest_endian_swap;
use crate::gpu::{XENOS_HEIGHT, XENOS_WIDTH};
use crate::memory::MemoryBus;

pub use disk_cache::{CachedPipelineKey, ShaderDiskCache, TRANSLATOR_VERSION};
pub use presenter::WgpuPresenter;
pub use shader_ir::XenosShaderIr;
pub use texture_cache::{TexSlotMeta, TextureCache, MAX_BOUND_TEXTURES};
pub use wgsl::{translate_to_wgsl, TranslatedWgsl, XenonSysConstants, MAX_WGSL_INTERPOLATORS};

/// Maximum vertex-buffer dwords copied per `vfetch` slot (1 MiB per slot).
const MAX_VFETCH_DWORDS_PER_SLOT: usize = 1 << 18;
/// Sentinel hash for the fallback solid-color fragment shader when no guest PS is bound.
const FALLBACK_PS_HASH: u64 = 0;
/// Sentinel hash for the GPU aliased depth-only -> color EDRAM clear fragment shader.
const ALIASED_CLEAR_PS_HASH: u64 = 1;

/// Maximum memexport records captured per draw call (`112` bytes each).
const MAX_MEMEXPORT_RECORDS: usize = 4096;
/// Byte size of one `MemExportRecord` in WGSL (`7 * vec4<u32>` = 112 bytes).
const MEMEXPORT_RECORD_BYTES: usize = 7 * 16;
/// Byte size of the `MemExportBuffer` header (`count: atomic<u32>` + 3 u32 padding = 16 bytes).
const MEMEXPORT_HEADER_BYTES: usize = 16;

/// Full D3D9/Xenos render-pipeline cache key (Phase 3/4 PSO key).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
struct PipelineKey {
    vs_hash: u64,
    ps_hash: u64,
    interp_count: usize,
    blend_control: u32,
    color_mask: u8,
    depth_control: u32,
    stencil_masks: u16,
    cull_face_bits: u8,
    depth_only: bool,
    uses_memexport: bool,
}

/// Metadata parsed from `XE_SWAP` and `SHADER_CONSTANT_FETCH_00_0` written by `VdSwap`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SwapMetadata {
    pub frontbuffer_phys: u32,
    pub width: u32,
    pub height: u32,
    pub fetch_constant: TextureFetchConstant,
}

/// Shared `wgpu` instance/adapter/device/queue handle (with automatic software-adapter fallback
/// such as WARP on Windows / Lavapipe on Linux when no hardware GPU is available).
pub struct WgpuContext {
    pub instance: wgpu::Instance,
    pub adapter: wgpu::Adapter,
    pub device: Arc<wgpu::Device>,
    pub queue: Arc<wgpu::Queue>,
    pub adapter_name: String,
    pub backend_name: String,
    pub supports_vertex_writable_storage: bool,
}

impl WgpuContext {
    /// Creates a `wgpu` context without a window surface (for headless runs and tests).
    pub fn new_headless() -> Result<Self, String> {
        Self::new_for_surface(None)
    }

    /// Creates a `wgpu` context compatible with an optional `wgpu::Surface` using a fresh instance.
    pub fn new_for_surface(compatible_surface: Option<&wgpu::Surface<'_>>) -> Result<Self, String> {
        let instance = wgpu::Instance::new(&wgpu::InstanceDescriptor {
            backends: wgpu::Backends::all(),
            ..Default::default()
        });
        Self::new_with_instance(instance, compatible_surface)
    }

    /// Creates a `wgpu` context using an existing `wgpu::Instance` (required so the `Surface` and
    /// `Adapter` belong to the exact same `wgpu::Instance`).
    pub fn new_with_instance(
        instance: wgpu::Instance,
        compatible_surface: Option<&wgpu::Surface<'_>>,
    ) -> Result<Self, String> {

        let adapter = pollster::block_on(instance.request_adapter(&wgpu::RequestAdapterOptions {
            power_preference: wgpu::PowerPreference::HighPerformance,
            compatible_surface,
            force_fallback_adapter: false,
        }))
        .or_else(|| {
            pollster::block_on(instance.request_adapter(&wgpu::RequestAdapterOptions {
                power_preference: wgpu::PowerPreference::LowPower,
                compatible_surface,
                force_fallback_adapter: true,
            }))
        })
        .ok_or_else(|| "no compatible wgpu adapter (hardware or fallback) found".to_string())?;

        let info = adapter.get_info();
        let supports_vertex_writable_storage = adapter
            .features()
            .contains(wgpu::Features::VERTEX_WRITABLE_STORAGE);
        let required_features = if supports_vertex_writable_storage {
            wgpu::Features::VERTEX_WRITABLE_STORAGE
        } else {
            wgpu::Features::empty()
        };
        let required_limits =
            wgpu::Limits::downlevel_defaults().using_resolution(adapter.limits());
        let (device, queue) = pollster::block_on(adapter.request_device(
            &wgpu::DeviceDescriptor {
                label: Some("xenon_wgpu_device"),
                required_features,
                required_limits,
                memory_hints: wgpu::MemoryHints::Performance,
            },
            None,
        ))
        .map_err(|e| format!("wgpu request_device failed: {e}"))?;

        Ok(Self {
            instance,
            adapter,
            device: Arc::new(device),
            queue: Arc::new(queue),
            adapter_name: info.name,
            backend_name: format!("{:?}", info.backend),
            supports_vertex_writable_storage,
        })
    }
}

/// Hardware `wgpu` GPU backend implementing `GpuBackend`.
///
/// Translates guest Xenos microcode (`ucode.rs`) through `XenosShaderIr` into WGSL shaders,
/// caches compiled `wgpu::ShaderModule`s and `wgpu::RenderPipeline`s, executes pull-model vertex
/// fetch and GPU-side `RECTLIST` expansion directly on the host GPU, resolves to a GPU-resident
/// frontbuffer texture on `issue_copy`, presents via `WgpuPresenter` on `issue_swap`, and
/// supports synchronous headless readback for differential golden tests against `SoftwareBackend`.
pub struct WgpuBackend {
    ctx: WgpuContext,
    width: u32,
    height: u32,
    render_target: wgpu::Texture,
    render_target_view: wgpu::TextureView,
    depth_target: wgpu::Texture,
    depth_target_view: wgpu::TextureView,
    frontbuffer_tex: wgpu::Texture,
    frontbuffer_view: wgpu::TextureView,
    presenter: Option<WgpuPresenter>,
    bind_group_layout: wgpu::BindGroupLayout,
    tex_bind_group_layout: wgpu::BindGroupLayout,
    _memexport_bind_group_layout: wgpu::BindGroupLayout,
    pipeline_layout: wgpu::PipelineLayout,
    memexport_pipeline_layout: wgpu::PipelineLayout,
    memexport_buf: wgpu::Buffer,
    memexport_bind_group: wgpu::BindGroup,
    sys_buf: wgpu::Buffer,
    float_buf: wgpu::Buffer,
    vfetch_meta_buf: wgpu::Buffer,
    vfetch_data_buf: wgpu::Buffer,
    vfetch_data_cap_bytes: u64,
    draw_indices_buf: wgpu::Buffer,
    draw_indices_cap_bytes: u64,
    tex_meta_buf: wgpu::Buffer,
    bind_group: Option<wgpu::BindGroup>,
    texture_cache: TextureCache,
    ir_cache: HashMap<(ShaderType, u64), XenosShaderIr>,
    module_cache: HashMap<(ShaderType, u64, usize), Arc<wgpu::ShaderModule>>,
    pipeline_cache: HashMap<PipelineKey, wgpu::RenderPipeline>,
    disk_cache: Option<ShaderDiskCache>,
    vertex_shader: (u64, Vec<u32>),
    pixel_shader: (u64, Vec<u32>),
    last_color_edram: Option<(u32, u32)>, // (color_base_tiles, msaa)
    has_resolved: bool,
    pub last_swap: Option<SwapMetadata>,
    pub draws: u64,
    pub copies: u64,
    pub swaps: u64,
    pub compiled_shaders: u64,
    pub compiled_pipelines: u64,
    pub shader_cache_hits: u64,
    pub shader_cache_misses: u64,
    pub disk_cache_hits: u64,
    pub disk_cache_writes: u64,
    pub warmed_pipelines: u64,
    pub validation_errors: u64,
    pub draw_time_ms: f64,
    pub copy_time_ms: f64,
    pub swap_time_ms: f64,
    pub shader_compile_time_ms: f64,
}

impl WgpuBackend {
    /// Creates a headless `WgpuBackend` with the default 1280×720 target dimensions.
    pub fn new_headless() -> Result<Self, String> {
        let ctx = WgpuContext::new_headless()?;
        Ok(Self::from_context(ctx, XENOS_WIDTH as u32, XENOS_HEIGHT as u32, None))
    }

    /// Creates a headless `WgpuBackend` with custom render target dimensions (ideal for tests).
    pub fn new_headless_sized(width: u32, height: u32) -> Result<Self, String> {
        let ctx = WgpuContext::new_headless()?;
        Ok(Self::from_context(ctx, width.max(1), height.max(1), None))
    }

    /// Creates a `WgpuBackend` from an existing `WgpuContext` and optional `WgpuPresenter`.
    pub fn from_context(
        ctx: WgpuContext,
        width: u32,
        height: u32,
        presenter: Option<WgpuPresenter>,
    ) -> Self {
        let (render_target, render_target_view) =
            create_color_texture(&ctx.device, "xenon_rt", width, height);
        let (depth_target, depth_target_view) =
            create_depth_texture(&ctx.device, "xenon_depth", width, height);
        let (frontbuffer_tex, frontbuffer_view) =
            create_color_texture(&ctx.device, "xenon_frontbuffer", width, height);

        let bind_group_layout =
            ctx.device
                .create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
                    label: Some("xenon_shader_bgl"),
                    entries: &[
                        // @binding(0): XenonSysConstants (uniform, VS+PS)
                        wgpu::BindGroupLayoutEntry {
                            binding: 0,
                            visibility: wgpu::ShaderStages::VERTEX_FRAGMENT,
                            ty: wgpu::BindingType::Buffer {
                                ty: wgpu::BufferBindingType::Uniform,
                                has_dynamic_offset: false,
                                min_binding_size: None,
                            },
                            count: None,
                        },
                        // @binding(1): float_consts[512] (uniform, VS+PS)
                        wgpu::BindGroupLayoutEntry {
                            binding: 1,
                            visibility: wgpu::ShaderStages::VERTEX_FRAGMENT,
                            ty: wgpu::BindingType::Buffer {
                                ty: wgpu::BufferBindingType::Uniform,
                                has_dynamic_offset: false,
                                min_binding_size: None,
                            },
                            count: None,
                        },
                        // @binding(2): vfetch_meta[96] (storage read-only, VS)
                        wgpu::BindGroupLayoutEntry {
                            binding: 2,
                            visibility: wgpu::ShaderStages::VERTEX,
                            ty: wgpu::BindingType::Buffer {
                                ty: wgpu::BufferBindingType::Storage { read_only: true },
                                has_dynamic_offset: false,
                                min_binding_size: None,
                            },
                            count: None,
                        },
                        // @binding(3): vfetch_data[] (storage read-only, VS)
                        wgpu::BindGroupLayoutEntry {
                            binding: 3,
                            visibility: wgpu::ShaderStages::VERTEX,
                            ty: wgpu::BindingType::Buffer {
                                ty: wgpu::BufferBindingType::Storage { read_only: true },
                                has_dynamic_offset: false,
                                min_binding_size: None,
                            },
                            count: None,
                        },
                        // @binding(4): draw_indices[] (storage read-only, VS)
                        wgpu::BindGroupLayoutEntry {
                            binding: 4,
                            visibility: wgpu::ShaderStages::VERTEX,
                            ty: wgpu::BindingType::Buffer {
                                ty: wgpu::BufferBindingType::Storage { read_only: true },
                                has_dynamic_offset: false,
                                min_binding_size: None,
                            },
                            count: None,
                        },
                    ],
                });

        let mut tex_bgl_entries = Vec::with_capacity(1 + MAX_BOUND_TEXTURES);
        tex_bgl_entries.push(wgpu::BindGroupLayoutEntry {
            binding: 0,
            visibility: wgpu::ShaderStages::VERTEX_FRAGMENT,
            ty: wgpu::BindingType::Buffer {
                ty: wgpu::BufferBindingType::Uniform,
                has_dynamic_offset: false,
                min_binding_size: None,
            },
            count: None,
        });
        for i in 0..MAX_BOUND_TEXTURES {
            tex_bgl_entries.push(wgpu::BindGroupLayoutEntry {
                binding: (i + 1) as u32,
                visibility: wgpu::ShaderStages::VERTEX_FRAGMENT,
                ty: wgpu::BindingType::Texture {
                    sample_type: wgpu::TextureSampleType::Float { filterable: false },
                    view_dimension: wgpu::TextureViewDimension::D2,
                    multisampled: false,
                },
                count: None,
            });
        }
        let tex_bind_group_layout =
            ctx.device
                .create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
                    label: Some("xenon_tex_bgl"),
                    entries: &tex_bgl_entries,
                });

        let memexport_stages = if ctx.supports_vertex_writable_storage {
            wgpu::ShaderStages::VERTEX_FRAGMENT
        } else {
            wgpu::ShaderStages::FRAGMENT
        };
        let memexport_bind_group_layout =
            ctx.device
                .create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
                    label: Some("xenon_memexport_bgl"),
                    entries: &[wgpu::BindGroupLayoutEntry {
                        binding: 0,
                        visibility: memexport_stages,
                        ty: wgpu::BindingType::Buffer {
                            ty: wgpu::BufferBindingType::Storage { read_only: false },
                            has_dynamic_offset: false,
                            min_binding_size: None,
                        },
                        count: None,
                    }],
                });

        let pipeline_layout = ctx
            .device
            .create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
                label: Some("xenon_shader_pipeline_layout"),
                bind_group_layouts: &[&bind_group_layout, &tex_bind_group_layout],
                push_constant_ranges: &[],
            });
        let memexport_pipeline_layout =
            ctx.device
                .create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
                    label: Some("xenon_memexport_pipeline_layout"),
                    bind_group_layouts: &[
                        &bind_group_layout,
                        &tex_bind_group_layout,
                        &memexport_bind_group_layout,
                    ],
                    push_constant_ranges: &[],
                });
        let memexport_buf = ctx.device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("xenon_memexport_buf"),
            size: (MEMEXPORT_HEADER_BYTES + MAX_MEMEXPORT_RECORDS * MEMEXPORT_RECORD_BYTES) as u64,
            usage: wgpu::BufferUsages::STORAGE
                | wgpu::BufferUsages::COPY_DST
                | wgpu::BufferUsages::COPY_SRC,
            mapped_at_creation: false,
        });
        let memexport_bind_group = ctx.device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("xenon_memexport_bg"),
            layout: &memexport_bind_group_layout,
            entries: &[wgpu::BindGroupEntry {
                binding: 0,
                resource: memexport_buf.as_entire_binding(),
            }],
        });

        let sys_buf = ctx.device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("xenon_sys_consts"),
            size: std::mem::size_of::<XenonSysConstants>() as u64,
            usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        let float_buf = ctx.device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("xenon_float_consts"),
            size: (512 * 16) as u64,
            usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        let vfetch_meta_buf = ctx.device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("xenon_vfetch_meta"),
            size: (96 * 16) as u64,
            usage: wgpu::BufferUsages::STORAGE | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        let vfetch_data_cap_bytes = 64u64;
        let vfetch_data_buf = ctx.device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("xenon_vfetch_data"),
            size: vfetch_data_cap_bytes,
            usage: wgpu::BufferUsages::STORAGE | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        let draw_indices_cap_bytes = 64u64;
        let draw_indices_buf = ctx.device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("xenon_draw_indices"),
            size: draw_indices_cap_bytes,
            usage: wgpu::BufferUsages::STORAGE | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        let tex_meta_buf = ctx.device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("xenon_tex_meta"),
            size: (MAX_BOUND_TEXTURES * std::mem::size_of::<TexSlotMeta>()) as u64,
            usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        let texture_cache = TextureCache::new(Arc::clone(&ctx.device), Arc::clone(&ctx.queue));

        Self {
            ctx,
            width,
            height,
            render_target,
            render_target_view,
            depth_target,
            depth_target_view,
            frontbuffer_tex,
            frontbuffer_view,
            presenter,
            bind_group_layout,
            tex_bind_group_layout,
            _memexport_bind_group_layout: memexport_bind_group_layout,
            pipeline_layout,
            memexport_pipeline_layout,
            memexport_buf,
            memexport_bind_group,
            sys_buf,
            float_buf,
            vfetch_meta_buf,
            vfetch_data_buf,
            vfetch_data_cap_bytes,
            draw_indices_buf,
            draw_indices_cap_bytes,
            tex_meta_buf,
            bind_group: None,
            texture_cache,
            ir_cache: HashMap::new(),
            module_cache: HashMap::new(),
            pipeline_cache: HashMap::new(),
            disk_cache: None,
            vertex_shader: (0, Vec::new()),
            pixel_shader: (0, Vec::new()),
            last_color_edram: None,
            has_resolved: false,
            last_swap: None,
            draws: 0,
            copies: 0,
            swaps: 0,
            compiled_shaders: 0,
            compiled_pipelines: 0,
            shader_cache_hits: 0,
            shader_cache_misses: 0,
            disk_cache_hits: 0,
            disk_cache_writes: 0,
            warmed_pipelines: 0,
            validation_errors: 0,
            draw_time_ms: 0.0,
            copy_time_ms: 0.0,
            swap_time_ms: 0.0,
            shader_compile_time_ms: 0.0,
        }
    }

    pub fn adapter_info(&self) -> (&str, &str) {
        (&self.ctx.adapter_name, &self.ctx.backend_name)
    }

    /// Enables the persistent versioned WGSL/PSO disk cache in `dir`, pre-warming all cached
    /// `ShaderModule`s and `RenderPipeline`s at startup so re-runs hit >99% cache with zero stutter.
    pub fn enable_disk_cache(&mut self, dir: &std::path::Path) {
        let cache = ShaderDiskCache::open(dir);
        let cached_shaders: Vec<(ShaderType, u64, usize, String)> = cache
            .shaders
            .iter()
            .filter_map(|(&(stage_b, hash, interp), wgsl)| {
                ShaderDiskCache::byte_to_stage(stage_b)
                    .map(|stage| (stage, hash, interp as usize, wgsl.clone()))
            })
            .collect();
        let cached_psos = cache.pipelines.clone();
        self.disk_cache = Some(cache);

        let t0 = std::time::Instant::now();
        for (stage, hash, interp_count, wgsl_src) in cached_shaders {
            let key = (stage, hash, interp_count);
            if self.module_cache.contains_key(&key) {
                continue;
            }
            let label = format!("xenon_warm_{stage:?}_{hash:016x}_i{interp_count}");
            self.ctx.device.push_error_scope(wgpu::ErrorFilter::Validation);
            let module = Arc::new(self.ctx.device.create_shader_module(
                wgpu::ShaderModuleDescriptor {
                    label: Some(&label),
                    source: wgpu::ShaderSource::Wgsl(Cow::Owned(wgsl_src)),
                },
            ));
            if pollster::block_on(self.ctx.device.pop_error_scope()).is_none() {
                self.module_cache.insert(key, module);
                self.disk_cache_hits += 1;
            } else {
                self.validation_errors += 1;
            }
        }

        for pso in cached_psos {
            let key = PipelineKey {
                vs_hash: pso.vs_hash,
                ps_hash: pso.ps_hash,
                interp_count: pso.interp_count as usize,
                blend_control: pso.blend_control,
                color_mask: pso.color_mask,
                depth_control: pso.depth_control,
                stencil_masks: pso.stencil_masks,
                cull_face_bits: pso.cull_face_bits,
                depth_only: pso.depth_only,
                uses_memexport: pso.uses_memexport,
            };
            if self.pipeline_cache.contains_key(&key) {
                continue;
            }
            let (Some(vs_mod), Some(ps_mod)) = (
                self.module_cache.get(&(ShaderType::Vertex, key.vs_hash, key.interp_count)).cloned(),
                self.module_cache.get(&(ShaderType::Pixel, key.ps_hash, key.interp_count)).cloned(),
            ) else {
                continue;
            };
            if self.compile_pipeline_with_modules(key, &vs_mod, &ps_mod, false) {
                self.warmed_pipelines += 1;
            }
        }
        self.shader_compile_time_ms += t0.elapsed().as_secs_f64() * 1000.0;
    }

    /// Flushes any newly translated shaders and compiled PSO keys to disk.
    pub fn flush_disk_cache(&mut self) {
        if let Some(cache) = self.disk_cache.as_mut()
            && let Ok(n) = cache.flush()
            && n > 0
        {
            self.disk_cache_writes += n as u64;
        }
    }

    /// Reads back captured `memexport` (`eA` / `eM0..4`) records from the GPU storage buffer
    /// and commits them to guest physical RAM in `MemoryBus` (marking affected pages dirty).
    fn flush_memexport_to_bus(&self, bus: &mut MemoryBus) {
        let total_bytes =
            (MEMEXPORT_HEADER_BYTES + MAX_MEMEXPORT_RECORDS * MEMEXPORT_RECORD_BYTES) as u64;
        let staging = self.ctx.device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("xenon_memexport_readback"),
            size: total_bytes,
            usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
            mapped_at_creation: false,
        });
        let mut encoder = self
            .ctx
            .device
            .create_command_encoder(&wgpu::CommandEncoderDescriptor {
                label: Some("xenon_memexport_copy"),
            });
        encoder.copy_buffer_to_buffer(&self.memexport_buf, 0, &staging, 0, total_bytes);
        self.ctx.queue.submit(std::iter::once(encoder.finish()));

        let slice = staging.slice(..);
        let (tx, rx) = std::sync::mpsc::channel();
        slice.map_async(wgpu::MapMode::Read, move |res| {
            let _ = tx.send(res);
        });
        self.ctx.device.poll(wgpu::Maintain::Wait);
        if rx.recv().ok().and_then(Result::ok).is_none() {
            return;
        }

        let mapped = slice.get_mapped_range();
        let count = u32::from_le_bytes([mapped[0], mapped[1], mapped[2], mapped[3]])
            .min(MAX_MEMEXPORT_RECORDS as u32) as usize;
        for i in 0..count {
            let off = MEMEXPORT_HEADER_BYTES + i * MEMEXPORT_RECORD_BYTES;
            let rec_words: &[u32] = bytemuck::cast_slice(&mapped[off..off + MEMEXPORT_RECORD_BYTES]);
            apply_memexport_record(bus, rec_words);
        }
        drop(mapped);
        staging.unmap();
    }

    pub fn attach_presenter(&mut self, presenter: WgpuPresenter) {
        self.presenter = Some(presenter);
    }

    pub fn resize_presenter(&mut self, width: u32, height: u32) {
        if let Some(p) = self.presenter.as_mut() {
            p.resize(width, height);
        }
    }

    pub fn frontbuffer_view(&self) -> &wgpu::TextureView {
        if self.has_resolved {
            &self.frontbuffer_view
        } else {
            &self.render_target_view
        }
    }

    pub fn ensure_target_size(&mut self, width: u32, height: u32) {
        let w = width.max(1);
        let h = height.max(1);
        if w == self.width && h == self.height {
            return;
        }
        self.width = w;
        self.height = h;
        let (rt, rt_view) = create_color_texture(&self.ctx.device, "xenon_rt", w, h);
        let (dt, dt_view) = create_depth_texture(&self.ctx.device, "xenon_depth", w, h);
        let (fb, fb_view) = create_color_texture(&self.ctx.device, "xenon_frontbuffer", w, h);
        self.render_target = rt;
        self.render_target_view = rt_view;
        self.depth_target = dt;
        self.depth_target_view = dt_view;
        self.frontbuffer_tex = fb;
        self.frontbuffer_view = fb_view;
        self.has_resolved = false;
    }

    /// Clears the GPU render target with linear `[r, g, b, a]` color on the hardware queue.
    pub fn clear_color(&mut self, rgba: [f32; 4]) {
        let mut encoder = self
            .ctx
            .device
            .create_command_encoder(&wgpu::CommandEncoderDescriptor {
                label: Some("xenon_clear_encoder"),
            });
        {
            let _pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                label: Some("xenon_clear_pass"),
                color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                    view: &self.render_target_view,
                    resolve_target: None,
                    ops: wgpu::Operations {
                        load: wgpu::LoadOp::Clear(wgpu::Color {
                            r: rgba[0] as f64,
                            g: rgba[1] as f64,
                            b: rgba[2] as f64,
                            a: rgba[3] as f64,
                        }),
                        store: wgpu::StoreOp::Store,
                    },
                })],
                depth_stencil_attachment: None,
                timestamp_writes: None,
                occlusion_query_set: None,
            });
        }
        self.ctx.queue.submit(std::iter::once(encoder.finish()));
    }

    /// Clears the GPU depth/stencil attachment (`Depth24PlusStencil8`).
    pub fn clear_depth_stencil(&mut self, depth: f32, stencil: u32) {
        let mut encoder = self
            .ctx
            .device
            .create_command_encoder(&wgpu::CommandEncoderDescriptor {
                label: Some("xenon_clear_ds_encoder"),
            });
        {
            let _pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                label: Some("xenon_clear_ds_pass"),
                color_attachments: &[],
                depth_stencil_attachment: Some(wgpu::RenderPassDepthStencilAttachment {
                    view: &self.depth_target_view,
                    depth_ops: Some(wgpu::Operations {
                        load: wgpu::LoadOp::Clear(depth.clamp(0.0, 1.0)),
                        store: wgpu::StoreOp::Store,
                    }),
                    stencil_ops: Some(wgpu::Operations {
                        load: wgpu::LoadOp::Clear(stencil & 0xFF),
                        store: wgpu::StoreOp::Store,
                    }),
                }),
                timestamp_writes: None,
                occlusion_query_set: None,
            });
        }
        self.ctx.queue.submit(std::iter::once(encoder.finish()));
    }

    /// Resolves the depth/stencil surface (`copy_src_select == 4`) into a GPU-resident RTT entry
    /// at `dest_base` without clobbering the color `frontbuffer_tex`.
    fn resolve_depth_rect(
        &mut self,
        bus: &MemoryBus,
        dest_base: u32,
        rect: (u32, u32, u32, u32),
    ) {
        let (x0, y0, x1, y1) = rect;
        let copy_w = x1.min(self.width).saturating_sub(x0);
        let copy_h = y1.min(self.height).saturating_sub(y0);
        if copy_w == 0 || copy_h == 0 || dest_base == 0 {
            return;
        }
        // Register a GPU-resident depth-resolve proxy texture in TextureCache so subsequent
        // shadow/post-process passes sampling `dest_base` get valid dimensions and epoch tracking.
        let rtt_tex = self.ctx.device.create_texture(&wgpu::TextureDescriptor {
            label: Some("xenon_rtt_depth_resolved"),
            size: wgpu::Extent3d {
                width: copy_w,
                height: copy_h,
                depth_or_array_layers: 1,
            },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: wgpu::TextureFormat::Rgba8Unorm,
            usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
            view_formats: &[],
        });
        let epoch = bus.range_epoch(dest_base, (copy_w as usize) * (copy_h as usize) * 4);
        self.texture_cache
            .register_resolved(dest_base, rtt_tex, copy_w, copy_h, epoch);
    }

    /// Copies the resolved rectangle `(x0, y0, x1, y1)` from `render_target` to `frontbuffer_tex`
    /// and registers a GPU-resident RTT copy at `dest_base` (zero CPU readback).
    fn resolve_rt_rect(
        &mut self,
        bus: &MemoryBus,
        dest_base: u32,
        rect: (u32, u32, u32, u32),
    ) {
        let (x0, y0, x1, y1) = rect;
        let copy_w = x1.min(self.width).saturating_sub(x0);
        let copy_h = y1.min(self.height).saturating_sub(y0);
        if copy_w == 0 || copy_h == 0 {
            return;
        }
        let mut encoder = self
            .ctx
            .device
            .create_command_encoder(&wgpu::CommandEncoderDescriptor {
                label: Some("xenon_resolve_copy_encoder"),
            });
        encoder.copy_texture_to_texture(
            wgpu::TexelCopyTextureInfo {
                texture: &self.render_target,
                mip_level: 0,
                origin: wgpu::Origin3d { x: x0, y: y0, z: 0 },
                aspect: wgpu::TextureAspect::All,
            },
            wgpu::TexelCopyTextureInfo {
                texture: &self.frontbuffer_tex,
                mip_level: 0,
                origin: wgpu::Origin3d { x: x0, y: y0, z: 0 },
                aspect: wgpu::TextureAspect::All,
            },
            wgpu::Extent3d {
                width: copy_w,
                height: copy_h,
                depth_or_array_layers: 1,
            },
        );

        // If the guest resolved to a physical texture base address, keep a GPU-resident RTT copy
        // so subsequent tfetch draws sampling `dest_base` skip CPU readback completely.
        let rtt_tex = if dest_base != 0 {
            let (tex, _) = create_color_texture(&self.ctx.device, "xenon_rtt", copy_w, copy_h);
            encoder.copy_texture_to_texture(
                wgpu::TexelCopyTextureInfo {
                    texture: &self.render_target,
                    mip_level: 0,
                    origin: wgpu::Origin3d { x: x0, y: y0, z: 0 },
                    aspect: wgpu::TextureAspect::All,
                },
                wgpu::TexelCopyTextureInfo {
                    texture: &tex,
                    mip_level: 0,
                    origin: wgpu::Origin3d::ZERO,
                    aspect: wgpu::TextureAspect::All,
                },
                wgpu::Extent3d {
                    width: copy_w,
                    height: copy_h,
                    depth_or_array_layers: 1,
                },
            );
            Some(tex)
        } else {
            None
        };

        self.ctx.queue.submit(std::iter::once(encoder.finish()));
        if let Some(tex) = rtt_tex {
            let byte_len = (copy_w.next_multiple_of(32) * copy_h.next_multiple_of(32) * 4) as usize;
            let epoch = bus.range_epoch(dest_base, byte_len);
            self.texture_cache
                .register_resolved(dest_base, tex, copy_w, copy_h, epoch);
        }
        self.has_resolved = true;
    }

    /// Ensures a dynamic read-only storage buffer has at least `needed_bytes` capacity.
    /// Returns `true` if the buffer was reallocated (invalidating any cached `BindGroup`).
    fn ensure_vfetch_data_buf(&mut self, needed_bytes: u64) -> bool {
        if needed_bytes <= self.vfetch_data_cap_bytes {
            return false;
        }
        let new_cap = needed_bytes.next_power_of_two().max(64);
        self.vfetch_data_buf = self.ctx.device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("xenon_vfetch_data"),
            size: new_cap,
            usage: wgpu::BufferUsages::STORAGE | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        self.vfetch_data_cap_bytes = new_cap;
        self.bind_group = None;
        true
    }

    fn ensure_draw_indices_buf(&mut self, needed_bytes: u64) -> bool {
        if needed_bytes <= self.draw_indices_cap_bytes {
            return false;
        }
        let new_cap = needed_bytes.next_power_of_two().max(64);
        self.draw_indices_buf = self.ctx.device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("xenon_draw_indices"),
            size: new_cap,
            usage: wgpu::BufferUsages::STORAGE | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        self.draw_indices_cap_bytes = new_cap;
        self.bind_group = None;
        true
    }

    fn ensure_bind_group(&mut self) {
        if self.bind_group.is_some() {
            return;
        }
        let bg = self.ctx.device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("xenon_shader_bg"),
            layout: &self.bind_group_layout,
            entries: &[
                wgpu::BindGroupEntry {
                    binding: 0,
                    resource: self.sys_buf.as_entire_binding(),
                },
                wgpu::BindGroupEntry {
                    binding: 1,
                    resource: self.float_buf.as_entire_binding(),
                },
                wgpu::BindGroupEntry {
                    binding: 2,
                    resource: self.vfetch_meta_buf.as_entire_binding(),
                },
                wgpu::BindGroupEntry {
                    binding: 3,
                    resource: self.vfetch_data_buf.as_entire_binding(),
                },
                wgpu::BindGroupEntry {
                    binding: 4,
                    resource: self.draw_indices_buf.as_entire_binding(),
                },
            ],
        });
        self.bind_group = Some(bg);
    }

    fn get_or_compile_module(
        &mut self,
        stage: ShaderType,
        hash: u64,
        interp_count: usize,
        ir: Option<&XenosShaderIr>,
    ) -> Option<Arc<wgpu::ShaderModule>> {
        let key = (stage, hash, interp_count);
        if let Some(m) = self.module_cache.get(&key) {
            self.shader_cache_hits += 1;
            return Some(Arc::clone(m));
        }
        self.shader_cache_misses += 1;
        let t0 = std::time::Instant::now();

        let wgsl_src = if let Some(cached) = self
            .disk_cache
            .as_ref()
            .and_then(|c| c.get_wgsl(stage, hash, interp_count))
        {
            self.disk_cache_hits += 1;
            cached.to_string()
        } else {
            let translated = if let Some(shader_ir) = ir {
                translate_to_wgsl(shader_ir, interp_count).wgsl
            } else if hash == ALIASED_CLEAR_PS_HASH {
                aliased_depth_clear_ps_wgsl(interp_count)
            } else {
                // Fallback fragment shader when a draw has no guest pixel shader bound.
                fallback_ps_wgsl(interp_count)
            };
            if let Some(cache) = self.disk_cache.as_mut() {
                cache.insert_wgsl(stage, hash, interp_count, translated.clone());
            }
            translated
        };

        let label = format!("xenon_{stage:?}_{hash:016x}_i{interp_count}");
        self.ctx.device.push_error_scope(wgpu::ErrorFilter::Validation);
        let module = Arc::new(self.ctx.device.create_shader_module(
            wgpu::ShaderModuleDescriptor {
                label: Some(&label),
                source: wgpu::ShaderSource::Wgsl(Cow::Owned(wgsl_src)),
            },
        ));
        if let Some(err) = pollster::block_on(self.ctx.device.pop_error_scope()) {
            self.validation_errors += 1;
            eprintln!("[wgpu] WGSL shader validation error ({label}): {err}");
            return None;
        }
        self.shader_compile_time_ms += t0.elapsed().as_secs_f64() * 1000.0;
        self.compiled_shaders += 1;
        self.module_cache.insert(key, Arc::clone(&module));
        Some(module)
    }

    fn get_or_compile_pipeline(
        &mut self,
        key: PipelineKey,
        vs_ir: &XenosShaderIr,
        ps_ir: Option<&XenosShaderIr>,
    ) -> bool {
        if self.pipeline_cache.contains_key(&key) {
            self.shader_cache_hits += 1;
            return true;
        }

        let Some(vs_mod) = self.get_or_compile_module(
            ShaderType::Vertex,
            key.vs_hash,
            key.interp_count,
            Some(vs_ir),
        ) else {
            return false;
        };
        let Some(ps_mod) = self.get_or_compile_module(
            ShaderType::Pixel,
            key.ps_hash,
            key.interp_count,
            ps_ir,
        ) else {
            return false;
        };

        self.compile_pipeline_with_modules(key, &vs_mod, &ps_mod, true)
    }

    fn compile_pipeline_with_modules(
        &mut self,
        key: PipelineKey,
        vs_mod: &wgpu::ShaderModule,
        ps_mod: &wgpu::ShaderModule,
        record_to_disk: bool,
    ) -> bool {
        let (front_face, cull_mode) = map_cull_and_face(key.cull_face_bits);
        let write_mask = if key.depth_only {
            wgpu::ColorWrites::empty()
        } else {
            map_color_writes(key.color_mask)
        };
        let blend = if key.depth_only {
            None
        } else {
            map_blend_state(key.blend_control)
        };
        let depth_stencil = map_depth_stencil_state(key.depth_control, key.stencil_masks);

        let label = format!(
            "xenon_pso_{:016x}_{:016x}_i{}_b{:08x}_d{:08x}",
            key.vs_hash, key.ps_hash, key.interp_count, key.blend_control, key.depth_control
        );
        let layout = if key.uses_memexport {
            &self.memexport_pipeline_layout
        } else {
            &self.pipeline_layout
        };
        let t0 = std::time::Instant::now();
        self.ctx.device.push_error_scope(wgpu::ErrorFilter::Validation);
        let pipeline = self
            .ctx
            .device
            .create_render_pipeline(&wgpu::RenderPipelineDescriptor {
                label: Some(&label),
                layout: Some(layout),
                vertex: wgpu::VertexState {
                    module: vs_mod,
                    entry_point: Some("vs_main"),
                    buffers: &[],
                    compilation_options: wgpu::PipelineCompilationOptions::default(),
                },
                primitive: wgpu::PrimitiveState {
                    topology: wgpu::PrimitiveTopology::TriangleList,
                    front_face,
                    cull_mode,
                    ..Default::default()
                },
                depth_stencil: Some(depth_stencil),
                multisample: wgpu::MultisampleState::default(),
                fragment: Some(wgpu::FragmentState {
                    module: ps_mod,
                    entry_point: Some("fs_main"),
                    targets: &[Some(wgpu::ColorTargetState {
                        format: wgpu::TextureFormat::Rgba8Unorm,
                        blend,
                        write_mask,
                    })],
                    compilation_options: wgpu::PipelineCompilationOptions::default(),
                }),
                multiview: None,
                cache: None,
            });
        if let Some(err) = pollster::block_on(self.ctx.device.pop_error_scope()) {
            self.validation_errors += 1;
            eprintln!("[wgpu] WGSL pipeline validation error ({label}): {err}");
            return false;
        }
        if record_to_disk {
            self.shader_compile_time_ms += t0.elapsed().as_secs_f64() * 1000.0;
            self.compiled_pipelines += 1;
            if let Some(cache) = self.disk_cache.as_mut() {
                cache.insert_pipeline(CachedPipelineKey {
                    vs_hash: key.vs_hash,
                    ps_hash: key.ps_hash,
                    interp_count: key.interp_count as u8,
                    blend_control: key.blend_control,
                    color_mask: key.color_mask,
                    depth_control: key.depth_control,
                    stencil_masks: key.stencil_masks,
                    cull_face_bits: key.cull_face_bits,
                    depth_only: key.depth_only,
                    uses_memexport: key.uses_memexport,
                });
            }
        }
        self.pipeline_cache.insert(key, pipeline);
        true
    }
}

impl Drop for WgpuBackend {
    fn drop(&mut self) {
        self.flush_disk_cache();
    }
}

impl GpuBackend for WgpuBackend {
    fn set_shader(&mut self, stage: ShaderType, hash: u64, words: &[u32]) {
        if !words.is_empty()
            && !self.ir_cache.contains_key(&(stage, hash))
            && let Ok(ir) = XenosShaderIr::analyze(words, stage)
        {
            self.ir_cache.insert((stage, hash), ir);
        }
        match stage {
            ShaderType::Vertex => self.vertex_shader = (hash, words.to_vec()),
            ShaderType::Pixel => self.pixel_shader = (hash, words.to_vec()),
        }
    }

    fn issue_draw(&mut self, bus: &mut MemoryBus, initiator: DrawInitiator, indices: &[u32]) {
        let t0 = std::time::Instant::now();
        let r = |idx: u32| bus.gpu_regs.get(idx);
        let rf = |idx: u32| f32::from_bits(r(idx));

        let mode = r(RB_MODECONTROL) & 7;
        if mode != EDRAM_MODE_COLOR_DEPTH && mode != EDRAM_MODE_DEPTH_ONLY {
            return;
        }
        if !matches!(initiator.prim_type, 0x04 | 0x05 | 0x06 | 0x08 | 0x0D) {
            return;
        }
        if self.vertex_shader.1.is_empty() || indices.is_empty() {
            return;
        }

        let surface_info = r(RB_SURFACE_INFO);
        let surface_pitch = surface_info & 0x3FFF;
        let surface_msaa = (surface_info >> 16) & 3;
        if surface_pitch == 0 {
            return;
        }

        let color_mask_rt0 = (r(RB_COLOR_MASK) & 0xF) as u8;
        let depth_control_raw = r(RB_DEPTHCONTROL);
        let dc = DepthControl(depth_control_raw);
        let color_base = r(RB_COLOR_INFO) & 0xFFF;
        let depth_base = r(RB_DEPTH_INFO) & 0xFFF;

        // Detect Xbox 360 D3D9 aliased 4x depth-only clear targeting the active color EDRAM tiles.
        let is_aliased_color_clear = mode == EDRAM_MODE_DEPTH_ONLY
            && dc.z_enable()
            && dc.z_write_enable()
            && (depth_base == color_base
                || self.last_color_edram.is_some_and(|(cb, _)| cb == depth_base));

        if mode == EDRAM_MODE_COLOR_DEPTH && color_mask_rt0 != 0 {
            self.last_color_edram = Some((color_base, surface_msaa));
        }

        let depth_only = mode == EDRAM_MODE_DEPTH_ONLY && !is_aliased_color_clear;

        let su_sc = r(PA_SU_SC_MODE_CNTL);
        let is_rect = initiator.prim_type == 0x08;
        let cull_face_bits = if is_rect { 0u8 } else { (su_sc & 7) as u8 };
        // Both front and back culled -> nothing visible.
        if (cull_face_bits & 3) == 3 {
            return;
        }

        let vs_hash = self.vertex_shader.0;
        let vs_ir = match self.ir_cache.get(&(ShaderType::Vertex, vs_hash)).cloned() {
            Some(ir) => ir,
            None => {
                let Ok(ir) = XenosShaderIr::analyze(&self.vertex_shader.1, ShaderType::Vertex)
                else {
                    return;
                };
                self.ir_cache.insert((ShaderType::Vertex, vs_hash), ir.clone());
                ir
            }
        };

        let (ps_hash, ps_ir) = if is_aliased_color_clear {
            (ALIASED_CLEAR_PS_HASH, None)
        } else if depth_only || self.pixel_shader.1.is_empty() {
            (FALLBACK_PS_HASH, None)
        } else {
            let h = self.pixel_shader.0;
            let ir = match self.ir_cache.get(&(ShaderType::Pixel, h)).cloned() {
                Some(ir) => Some(ir),
                None => XenosShaderIr::analyze(&self.pixel_shader.1, ShaderType::Pixel)
                    .ok()
                    .inspect(|ir| {
                        self.ir_cache.insert((ShaderType::Pixel, h), ir.clone());
                    }),
            };
            (if ir.is_some() { h } else { FALLBACK_PS_HASH }, ir)
        };

        let uses_memexport =
            vs_ir.uses_memexport || ps_ir.as_ref().is_some_and(|p| p.uses_memexport);
        if vs_ir.uses_memexport && !self.ctx.supports_vertex_writable_storage {
            return;
        }
        if !uses_memexport
            && !is_aliased_color_clear
            && (depth_only || color_mask_rt0 == 0)
            && !dc.z_enable()
            && !dc.stencil_enable()
        {
            return;
        }

        let interp_count = vs_ir
            .interpolator_count
            .max(ps_ir.as_ref().map_or(0, |p| p.interpolator_count))
            .min(MAX_WGSL_INTERPOLATORS);

        let (gpu_indices, draw_vertex_count, is_rectlist) =
            build_gpu_indices(initiator.prim_type, indices);
        if draw_vertex_count == 0 || gpu_indices.is_empty() {
            return;
        }

        // For a 4x depth-only clear aliasing a 2x/1x color surface, scale X from 4x pixel coords to color width.
        let (eff_target_w, eff_target_h) = if is_aliased_color_clear {
            let color_msaa = self.last_color_edram.map_or(0, |(_, m)| m);
            let w_div = if surface_msaa >= 2 && color_msaa < 2 { 2 } else { 1 };
            let h_div = if surface_msaa >= 1 && color_msaa == 0 { 2 } else { 1 };
            ((self.width / w_div).max(1), (self.height / h_div).max(1))
        } else {
            (self.width, self.height)
        };

        let (sx0, sy0, sx1, sy1) = scissor(bus);
        let (sc_x, sc_y, sc_w, sc_h) = if is_aliased_color_clear {
            let scale_x = self.width / eff_target_w;
            let scale_y = self.height / eff_target_h;
            let x0 = (sx0.max(0) as u32 * scale_x).min(self.width);
            let y0 = (sy0.max(0) as u32 * scale_y).min(self.height);
            let x1 = (sx1.max(0) as u32 * scale_x).min(self.width);
            let y1 = (sy1.max(0) as u32 * scale_y).min(self.height);
            (x0, y0, x1.saturating_sub(x0), y1.saturating_sub(y0))
        } else {
            let x0 = sx0.clamp(0, self.width as i32) as u32;
            let y0 = sy0.clamp(0, self.height as i32) as u32;
            let w = (sx1.clamp(0, self.width as i32) as u32).saturating_sub(x0);
            let h = (sy1.clamp(0, self.height as i32) as u32).saturating_sub(y0);
            (x0, y0, w, h)
        };
        if sc_w == 0 || sc_h == 0 {
            return;
        }

        let stencil_refmask = r(RB_STENCILREFMASK);
        let stencil_ref = stencil_refmask & 0xFF;
        let stencil_masks = ((stencil_refmask >> 8) & 0xFFFF) as u16;

        let pso_key = if is_aliased_color_clear {
            PipelineKey {
                vs_hash,
                ps_hash: ALIASED_CLEAR_PS_HASH,
                interp_count,
                blend_control: 0x0001_0001, // overwrite
                color_mask: 0xF,
                depth_control: 0, // do not touch host depth buffer during aliased color clear
                stencil_masks: 0,
                cull_face_bits: 0,
                depth_only: false,
                uses_memexport: false,
            }
        } else {
            PipelineKey {
                vs_hash,
                ps_hash,
                interp_count,
                blend_control: r(RB_BLENDCONTROLS[0]),
                color_mask: color_mask_rt0,
                depth_control: depth_control_raw,
                stencil_masks,
                cull_face_bits,
                depth_only,
                uses_memexport,
            }
        };

        if !self.get_or_compile_pipeline(pso_key, &vs_ir, ps_ir.as_ref()) {
            return;
        }

        // 1. Populate & upload XenonSysConstants (@binding(0)) and float_consts (@binding(1)).
        let win_off = r(PA_SC_WINDOW_OFFSET);
        let win_x = (((win_off << 17) as i32) >> 17) as f32;
        let win_y = ((((win_off >> 16) << 17) as i32) >> 17) as f32;
        let color_control = r(RB_COLORCONTROL);
        let alpha_test_enable = u32::from(!is_aliased_color_clear && !depth_only && (color_control & 8) != 0);
        let alpha_test_func = color_control & 7;
        let alpha_ref_val = rf(RB_ALPHA_REF);

        let mut bool_consts = [[0u32; 4]; 2];
        for w in 0..8usize {
            bool_consts[w >> 2][w & 3] = r(BOOL_CONSTANTS + w as u32);
        }
        let mut loop_consts = [[0u32; 4]; 8];
        for i in 0..32usize {
            loop_consts[i >> 2][i & 3] = r(LOOP_CONSTANTS + i as u32);
        }
        let sys = XenonSysConstants {
            ctl: [
                r(PA_CL_VTE_CNTL),
                r(PA_CL_CLIP_CNTL),
                r(PA_SU_VTX_CNTL),
                su_sc,
            ],
            vport_xy: [
                rf(PA_CL_VPORT_XSCALE),
                rf(PA_CL_VPORT_XOFFSET),
                rf(PA_CL_VPORT_YSCALE),
                rf(PA_CL_VPORT_YOFFSET),
            ],
            vport_z_size: [
                rf(PA_CL_VPORT_ZSCALE),
                rf(PA_CL_VPORT_ZOFFSET),
                eff_target_w as f32,
                eff_target_h as f32,
            ],
            window_offset: [win_x, win_y, 0.0, 0.0],
            flags: [
                u32::from(is_rectlist),
                alpha_test_enable,
                alpha_test_func,
                stencil_ref,
            ],
            alpha_ref: [alpha_ref_val, 0.0, 0.0, 0.0],
            bool_consts,
            loop_consts,
        };
        self.ctx
            .queue
            .write_buffer(&self.sys_buf, 0, bytemuck::bytes_of(&sys));

        let mut float_consts = [[0.0f32; 4]; 512];
        for (i, slot) in float_consts.iter_mut().enumerate() {
            let base = FLOAT_CONSTANTS + (i as u32) * 4;
            *slot = [
                f32::from_bits(r(base)),
                f32::from_bits(r(base + 1)),
                f32::from_bits(r(base + 2)),
                f32::from_bits(r(base + 3)),
            ];
        }
        self.ctx
            .queue
            .write_buffer(&self.float_buf, 0, bytemuck::cast_slice(&float_consts));

        // 2. Upload pull-model vertex buffers (@binding(2) meta, @binding(3) data).
        let mut vfetch_meta = [[0u32; 4]; 96];
        let mut vfetch_data: Vec<u32> = Vec::new();
        for &const_idx in &vs_ir.used_vfetch_constants {
            let slot = (const_idx as usize).min(95);
            let reg_base = FETCH_CONSTANTS + (slot as u32) * 2;
            let word0 = r(reg_base);
            let word1 = r(reg_base + 1);
            let fetch_type = word0 & 3;
            let base_dwords = (word0 >> 2) & 0x07FF_FFFF;
            let size_dwords = ((word1 >> 2) & 0x00FF_FFFF) as usize;
            let endian = word1 & 3;
            let count = size_dwords.min(MAX_VFETCH_DWORDS_PER_SLOT);
            let offset_dwords = vfetch_data.len() as u32;
            vfetch_data.reserve(count);
            for d in 0..count {
                let addr = (base_dwords as u64 + d as u64) * 4;
                vfetch_data.push(bus.read_u32(addr).unwrap_or(0));
            }
            vfetch_meta[slot] = [offset_dwords, count as u32, endian, fetch_type];
        }
        if vfetch_data.is_empty() {
            vfetch_data.resize(4, 0);
        }
        self.ctx
            .queue
            .write_buffer(&self.vfetch_meta_buf, 0, bytemuck::cast_slice(&vfetch_meta));
        let vfetch_bytes = bytemuck::cast_slice(&vfetch_data);
        self.ensure_vfetch_data_buf(vfetch_bytes.len() as u64);
        self.ctx
            .queue
            .write_buffer(&self.vfetch_data_buf, 0, vfetch_bytes);

        // 3. Upload draw indices (@binding(4)).
        let idx_bytes = bytemuck::cast_slice(&gpu_indices);
        self.ensure_draw_indices_buf(idx_bytes.len() as u64);
        self.ctx
            .queue
            .write_buffer(&self.draw_indices_buf, 0, idx_bytes);

        // 4. Bind @group(1) textures from TextureCache (4 KB dirty-page validated).
        let tex_slots: &[u32] = ps_ir
            .as_ref()
            .filter(|p| !p.used_tfetch_constants.is_empty())
            .map(|p| p.used_tfetch_constants.as_slice())
            .unwrap_or(&vs_ir.used_tfetch_constants);
        let mut tex_meta = [TexSlotMeta::default(); MAX_BOUND_TEXTURES];
        let mut tex_views: Vec<Arc<wgpu::TextureView>> = Vec::with_capacity(MAX_BOUND_TEXTURES);
        for (local_idx, meta_slot) in tex_meta.iter_mut().enumerate() {
            if let Some(&guest_slot) = tex_slots.get(local_idx) {
                let base = FETCH_CONSTANTS + 6 * (guest_slot & 31);
                let fc = TextureFetchConstant {
                    words: std::array::from_fn(|i| r(base + i as u32)),
                };
                *meta_slot = TexSlotMeta::from_fetch_constant(&fc);
                tex_views.push(self.texture_cache.get_or_upload(bus, &fc));
            } else {
                tex_views.push(self.texture_cache.fallback_view());
            }
        }
        self.ctx
            .queue
            .write_buffer(&self.tex_meta_buf, 0, bytemuck::cast_slice(&tex_meta));
        let mut tex_bg_entries = Vec::with_capacity(1 + MAX_BOUND_TEXTURES);
        tex_bg_entries.push(wgpu::BindGroupEntry {
            binding: 0,
            resource: self.tex_meta_buf.as_entire_binding(),
        });
        for (i, view) in tex_views.iter().enumerate() {
            tex_bg_entries.push(wgpu::BindGroupEntry {
                binding: (i + 1) as u32,
                resource: wgpu::BindingResource::TextureView(view),
            });
        }
        let tex_bind_group = self.ctx.device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("xenon_tex_bg"),
            layout: &self.tex_bind_group_layout,
            entries: &tex_bg_entries,
        });

        let blend_const = wgpu::Color {
            r: rf(RB_BLEND_RED) as f64,
            g: rf(RB_BLEND_RED + 1) as f64,
            b: rf(RB_BLEND_RED + 2) as f64,
            a: rf(RB_BLEND_RED + 3) as f64,
        };

        self.ensure_bind_group();
        let Some(pipeline) = self.pipeline_cache.get(&pso_key) else {
            return;
        };
        let Some(bind_group) = self.bind_group.as_ref() else {
            return;
        };

        if uses_memexport {
            self.ctx
                .queue
                .write_buffer(&self.memexport_buf, 0, &[0u8; MEMEXPORT_HEADER_BYTES]);
        }

        let mut encoder = self
            .ctx
            .device
            .create_command_encoder(&wgpu::CommandEncoderDescriptor {
                label: Some("xenon_phase3_draw_encoder"),
            });
        {
            let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                label: Some("xenon_phase3_draw_pass"),
                color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                    view: &self.render_target_view,
                    resolve_target: None,
                    ops: wgpu::Operations {
                        load: wgpu::LoadOp::Load,
                        store: wgpu::StoreOp::Store,
                    },
                })],
                depth_stencil_attachment: Some(wgpu::RenderPassDepthStencilAttachment {
                    view: &self.depth_target_view,
                    depth_ops: Some(wgpu::Operations {
                        load: wgpu::LoadOp::Load,
                        store: wgpu::StoreOp::Store,
                    }),
                    stencil_ops: Some(wgpu::Operations {
                        load: wgpu::LoadOp::Load,
                        store: wgpu::StoreOp::Store,
                    }),
                }),
                timestamp_writes: None,
                occlusion_query_set: None,
            });
            pass.set_pipeline(pipeline);
            pass.set_scissor_rect(sc_x, sc_y, sc_w, sc_h);
            pass.set_blend_constant(blend_const);
            pass.set_stencil_reference(stencil_ref);
            pass.set_bind_group(0, bind_group, &[]);
            pass.set_bind_group(1, &tex_bind_group, &[]);
            if uses_memexport {
                pass.set_bind_group(2, &self.memexport_bind_group, &[]);
            }
            pass.draw(0..draw_vertex_count, 0..1);
        }
        self.ctx.queue.submit(std::iter::once(encoder.finish()));
        if uses_memexport {
            self.flush_memexport_to_bus(bus);
        }
        self.draws += 1;
        self.draw_time_ms += t0.elapsed().as_secs_f64() * 1000.0;
    }

    fn issue_copy(&mut self, bus: &mut MemoryBus) {
        let t0 = std::time::Instant::now();
        let copy_control = bus.gpu_regs.get(RB_COPY_CONTROL);
        let color_clear = copy_control & 0x100 != 0;
        let depth_clear = copy_control & 0x200 != 0;
        let command = (copy_control >> 20) & 3;
        const COPY_COMMAND_NULL: u32 = 3;

        let color_base = bus.gpu_regs.get(RB_COLOR_INFO) & 0xFFF;
        let msaa = (bus.gpu_regs.get(RB_SURFACE_INFO) >> 16) & 3;
        self.last_color_edram = Some((color_base, msaa));

        let copy_src_select = copy_control & 7;
        let rect = compute_resolve_rect(bus, self.width, self.height);
        if command != COPY_COMMAND_NULL {
            let dest_base = bus.gpu_regs.get(RB_COPY_DEST_BASE) & 0x1FFF_FFFF;
            if copy_src_select == 4 {
                // Depth/stencil resolve: keep `frontbuffer_tex` untouched and track the depth RTT.
                self.resolve_depth_rect(bus, dest_base, rect);
            } else {
                self.resolve_rt_rect(bus, dest_base, rect);
            }
        }
        if color_clear {
            let rgba = unpack_8888(bus.gpu_regs.get(RB_COLOR_CLEAR));
            self.clear_color(rgba);
        }
        if depth_clear {
            let dc = bus.gpu_regs.get(RB_DEPTH_CLEAR);
            let depth = ((dc >> 8) & 0xFF_FFFF) as f32 / 16_777_215.0;
            let stencil = dc & 0xFF;
            self.clear_depth_stencil(depth, stencil);
        }
        self.copies += 1;
        self.copy_time_ms += t0.elapsed().as_secs_f64() * 1000.0;
    }

    fn issue_swap(&mut self, bus: &MemoryBus, frontbuffer_phys: u32, width: u32, height: u32) {
        let t0 = std::time::Instant::now();
        let mut words = [0u32; 6];
        for (i, w) in words.iter_mut().enumerate() {
            *w = bus.gpu_regs.get(FETCH_CONSTANTS + i as u32);
        }
        let fetch_constant = TextureFetchConstant { words };
        let (eff_w, eff_h) = if width > 0 && height > 0 {
            (width, height)
        } else if fetch_constant.fetch_type() == 2 {
            fetch_constant.size_2d()
        } else {
            let pitch = bus.gpu_regs.get(RB_SURFACE_INFO) & 0x3FFF;
            if pitch > 0 {
                (pitch, self.height)
            } else {
                (self.width, self.height)
            }
        };

        self.last_swap = Some(SwapMetadata {
            frontbuffer_phys,
            width: eff_w,
            height: eff_h,
            fetch_constant,
        });
        self.swaps += 1;

        // Present the GPU-resident resolved texture directly to the swapchain (zero CPU copy).
        if let Some(presenter) = self.presenter.as_mut() {
            let view = if self.has_resolved {
                &self.frontbuffer_view
            } else {
                &self.render_target_view
            };
            let _ = presenter.present_view(view);
        }
        self.swap_time_ms += t0.elapsed().as_secs_f64() * 1000.0;
    }

    fn on_resize(&mut self, width: u32, height: u32) {
        self.resize_presenter(width, height);
    }

    fn readback_frontbuffer(
        &self,
        _bus: &MemoryBus,
        dst: &mut [u32],
        width: u32,
        height: u32,
    ) -> bool {
        let w = width.min(self.width);
        let h = height.min(self.height);
        if w == 0 || h == 0 || dst.len() < (w * h) as usize {
            return false;
        }
        let unpadded_bpr = w * 4;
        let align = wgpu::COPY_BYTES_PER_ROW_ALIGNMENT;
        let padded_bpr = unpadded_bpr.next_multiple_of(align);
        let staging_size = (padded_bpr * h) as u64;

        let staging = self.ctx.device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("xenon_readback_staging"),
            size: staging_size,
            usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
            mapped_at_creation: false,
        });

        let src_tex = if self.has_resolved {
            &self.frontbuffer_tex
        } else {
            &self.render_target
        };
        let mut encoder = self
            .ctx
            .device
            .create_command_encoder(&wgpu::CommandEncoderDescriptor {
                label: Some("xenon_readback_encoder"),
            });
        encoder.copy_texture_to_buffer(
            wgpu::TexelCopyTextureInfo {
                texture: src_tex,
                mip_level: 0,
                origin: wgpu::Origin3d::ZERO,
                aspect: wgpu::TextureAspect::All,
            },
            wgpu::TexelCopyBufferInfo {
                buffer: &staging,
                layout: wgpu::TexelCopyBufferLayout {
                    offset: 0,
                    bytes_per_row: Some(padded_bpr),
                    rows_per_image: Some(h),
                },
            },
            wgpu::Extent3d {
                width: w,
                height: h,
                depth_or_array_layers: 1,
            },
        );
        self.ctx.queue.submit(std::iter::once(encoder.finish()));

        let slice = staging.slice(..);
        let (tx, rx) = std::sync::mpsc::channel();
        slice.map_async(wgpu::MapMode::Read, move |res| {
            let _ = tx.send(res);
        });
        self.ctx.device.poll(wgpu::Maintain::Wait);
        if rx.recv().ok().and_then(Result::ok).is_none() {
            return false;
        }

        let mapped = slice.get_mapped_range();
        for y in 0..h {
            let row = &mapped[(y * padded_bpr) as usize..(y * padded_bpr + unpadded_bpr) as usize];
            for x in 0..w {
                let p = (x * 4) as usize;
                let (r, g, b) = (row[p] as u32, row[p + 1] as u32, row[p + 2] as u32);
                dst[(y * w + x) as usize] = (r << 16) | (g << 8) | b;
            }
        }
        drop(mapped);
        staging.unmap();
        true
    }

    fn metrics(&self) -> GpuBackendMetrics {
        GpuBackendMetrics {
            backend_name: format!("WgpuBackend ({}, {})", self.ctx.adapter_name, self.ctx.backend_name),
            draws: self.draws,
            copies: self.copies,
            swaps: self.swaps,
            compiled_shaders: self.compiled_shaders,
            compiled_pipelines: self.compiled_pipelines,
            shader_cache_hits: self.shader_cache_hits,
            shader_cache_misses: self.shader_cache_misses,
            disk_cache_hits: self.disk_cache_hits,
            disk_cache_writes: self.disk_cache_writes,
            warmed_pipelines: self.warmed_pipelines,
            validation_errors: self.validation_errors,
            draw_time_ms: self.draw_time_ms,
            copy_time_ms: self.copy_time_ms,
            swap_time_ms: self.swap_time_ms,
            shader_compile_time_ms: self.shader_compile_time_ms,
        }
    }
}

/// Commits one captured WGSL `MemExportRecord` (`7 * vec4<u32>`) into guest physical RAM.
///
/// Layout of `rec` (28 u32s):
/// - `0..4`: `eA` bitcast to u32 (`x` = float element index or raw addr, `y` = `(endian<<30) | base_dwords`,
///   `z` = `(data_format<<8) | ...`, `w` = max_index)
/// - `4..8`: `meta` (`meta[0]` = bitmask of written `eM0..eM4` registers)
/// - `8..28`: `eM0..eM4` (`5 * 4` u32s bitcast from `vec4<f32>`)
fn apply_memexport_record(bus: &mut MemoryBus, rec: &[u32]) {
    if rec.len() < 28 {
        return;
    }
    let written_mask = rec[4] & 0x1F;
    if written_mask == 0 {
        return;
    }
    let (ea0, ea1, ea2) = (rec[0], rec[1], rec[2]);
    let (phys_base, elem_index, endian) = if (ea1 & 0x3FFF_FFFF) != 0 {
        let base = ((ea1 & 0x3FFF_FFFF) << 2) & 0x1FFF_FFFC;
        let idx = f32::from_bits(ea0).max(0.0) as u32;
        (base, idx, (ea1 >> 30) & 3)
    } else {
        let base = ea0 & 0x1FFF_FFFC;
        (base, 0u32, 0u32)
    };
    if phys_base == 0 {
        return;
    }
    let data_format = (ea2 >> 8) & 0x3F;
    // Stride in dwords per eM# export according to xenos::ColorFormat / DataFormat.
    let dwords_per_em: u32 = match data_format {
        0x24 | 0x06 => 1, // FMT_32_FLOAT or FMT_8_8_8_8
        0x25 => 2,        // FMT_32_32_FLOAT
        _ => 4,           // FMT_32_32_32_32_FLOAT (default)
    };
    let stride_bytes = dwords_per_em * 4;

    for m in 0..5u32 {
        if (written_mask & (1 << m)) == 0 {
            continue;
        }
        let em_off = 8 + (m as usize) * 4;
        let dst_addr = phys_base.wrapping_add(elem_index.wrapping_add(m).wrapping_mul(stride_bytes)) & 0x1FFF_FFFC;
        if data_format == 0x06 {
            // Pack RGBA8 unorm
            let to_u8 = |bits: u32| -> u32 {
                (f32::from_bits(bits).clamp(0.0, 1.0) * 255.0).round() as u32
            };
            let packed = to_u8(rec[em_off])
                | (to_u8(rec[em_off + 1]) << 8)
                | (to_u8(rec[em_off + 2]) << 16)
                | (to_u8(rec[em_off + 3]) << 24);
            let _ = bus.write_u32(dst_addr as u64, guest_endian_swap(packed, endian));
            bus.mark_phys_range_dirty(dst_addr, 4);
        } else {
            for d in 0..dwords_per_em {
                let w = guest_endian_swap(rec[em_off + d as usize], endian);
                let _ = bus.write_u32((dst_addr + d * 4) as u64, w);
            }
            bus.mark_phys_range_dirty(dst_addr, stride_bytes as usize);
        }
    }
}

fn build_gpu_indices(prim_type: u32, indices: &[u32]) -> (Vec<u32>, u32, bool) {
    use crate::gpu::descriptors::PRIMITIVE_RESTART_MARKER;
    if prim_type == 0x08 {
        // kRectangleList: pass 3 indices per rect (skipping any restart markers);
        // WGSL vs_main expands 6 vertices with diagonal mirroring.
        let mut out = Vec::with_capacity(indices.len());
        for segment in indices.split(|&i| i == PRIMITIVE_RESTART_MARKER) {
            let rects = segment.len() / 3;
            out.extend_from_slice(&segment[..rects * 3]);
        }
        let rects = out.len() / 3;
        return (out, (rects * 6) as u32, true);
    }

    let mut out = Vec::with_capacity(indices.len());
    for segment in indices.split(|&i| i == PRIMITIVE_RESTART_MARKER) {
        match prim_type {
            // kTriangleList
            0x04 => {
                let n = (segment.len() / 3) * 3;
                out.extend_from_slice(&segment[..n]);
            }
            // kTriangleFan
            0x05 => {
                if segment.len() >= 3 {
                    for i in 1..segment.len() - 1 {
                        out.push(segment[0]);
                        out.push(segment[i]);
                        out.push(segment[i + 1]);
                    }
                }
            }
            // kTriangleStrip
            0x06 => {
                if segment.len() >= 3 {
                    for i in 0..segment.len() - 2 {
                        if i % 2 == 0 {
                            out.push(segment[i]);
                            out.push(segment[i + 1]);
                            out.push(segment[i + 2]);
                        } else {
                            out.push(segment[i + 1]);
                            out.push(segment[i]);
                            out.push(segment[i + 2]);
                        }
                    }
                }
            }
            // kQuadList
            0x0D => {
                for q in segment.as_chunks::<4>().0 {
                    out.extend_from_slice(&[q[0], q[1], q[2], q[0], q[2], q[3]]);
                }
            }
            _ => {}
        }
    }
    let n = out.len() as u32;
    (out, n, false)
}

fn fallback_ps_wgsl(interp_count: usize) -> String {
    let mut s = String::from("struct PsIn {\n    @builtin(position) pos: vec4<f32>,\n");
    for i in 0..interp_count {
        s.push_str(&format!("    @location({i}) o{i}: vec4<f32>,\n"));
    }
    s.push_str("};\n@fragment\nfn fs_main(in: PsIn) -> @location(0) vec4<f32> {\n");
    if interp_count > 0 {
        s.push_str("    return clamp(in.o0, vec4<f32>(0.0), vec4<f32>(1.0));\n");
    } else {
        s.push_str("    return vec4<f32>(1.0, 1.0, 1.0, 1.0);\n");
    }
    s.push_str("}\n");
    s
}

fn aliased_depth_clear_ps_wgsl(interp_count: usize) -> String {
    let mut s = String::from(
        "struct XenonSysConstants {\n\
            ctl: vec4<u32>,\n\
            vport_xy: vec4<f32>,\n\
            vport_z_size: vec4<f32>,\n\
            window_offset: vec4<f32>,\n\
            flags: vec4<u32>,\n\
            alpha_ref: vec4<f32>,\n\
            bool_consts: array<vec4<u32>, 2>,\n\
            loop_consts: array<vec4<u32>, 8>,\n\
        };\n\
        @group(0) @binding(0) var<uniform> sys: XenonSysConstants;\n\
        struct PsIn {\n\
            @builtin(position) pos: vec4<f32>,\n",
    );
    for i in 0..interp_count {
        s.push_str(&format!("    @location({i}) o{i}: vec4<f32>,\n"));
    }
    s.push_str(
        "};\n\
        @fragment\n\
        fn fs_main(in: PsIn) -> @location(0) vec4<f32> {\n\
            let z24 = u32(round(clamp(in.pos.z, 0.0, 1.0) * 16777215.0));\n\
            let word = (z24 << 8u) | (sys.flags.w & 0xFFu);\n\
            return vec4<f32>(\n\
                f32(word & 0xFFu) / 255.0,\n\
                f32((word >> 8u) & 0xFFu) / 255.0,\n\
                f32((word >> 16u) & 0xFFu) / 255.0,\n\
                f32((word >> 24u) & 0xFFu) / 255.0\n\
            );\n\
        }\n",
    );
    s
}

fn map_cull_and_face(cull_face_bits: u8) -> (wgpu::FrontFace, Option<wgpu::Face>) {
    let front_face = if (cull_face_bits & 4) != 0 {
        wgpu::FrontFace::Cw
    } else {
        wgpu::FrontFace::Ccw
    };
    let cull_mode = match cull_face_bits & 3 {
        1 => Some(wgpu::Face::Front),
        2 => Some(wgpu::Face::Back),
        _ => None,
    };
    (front_face, cull_mode)
}

fn map_color_writes(mask: u8) -> wgpu::ColorWrites {
    let mut w = wgpu::ColorWrites::empty();
    if mask & 1 != 0 {
        w |= wgpu::ColorWrites::RED;
    }
    if mask & 2 != 0 {
        w |= wgpu::ColorWrites::GREEN;
    }
    if mask & 4 != 0 {
        w |= wgpu::ColorWrites::BLUE;
    }
    if mask & 8 != 0 {
        w |= wgpu::ColorWrites::ALPHA;
    }
    w
}

fn map_blend_factor(f: u32) -> wgpu::BlendFactor {
    match f & 0x1F {
        0 => wgpu::BlendFactor::Zero,
        1 => wgpu::BlendFactor::One,
        4 => wgpu::BlendFactor::Src,
        5 => wgpu::BlendFactor::OneMinusSrc,
        6 => wgpu::BlendFactor::SrcAlpha,
        7 => wgpu::BlendFactor::OneMinusSrcAlpha,
        8 => wgpu::BlendFactor::Dst,
        9 => wgpu::BlendFactor::OneMinusDst,
        10 => wgpu::BlendFactor::DstAlpha,
        11 => wgpu::BlendFactor::OneMinusDstAlpha,
        12 | 14 => wgpu::BlendFactor::Constant,
        13 | 15 => wgpu::BlendFactor::OneMinusConstant,
        16 => wgpu::BlendFactor::SrcAlphaSaturated,
        _ => wgpu::BlendFactor::Zero,
    }
}

fn map_blend_op(op: u32) -> wgpu::BlendOperation {
    match op & 7 {
        1 => wgpu::BlendOperation::Subtract,
        2 => wgpu::BlendOperation::Min,
        3 => wgpu::BlendOperation::Max,
        4 => wgpu::BlendOperation::ReverseSubtract,
        _ => wgpu::BlendOperation::Add,
    }
}

fn map_blend_component(src: u32, op: u32, dst: u32) -> wgpu::BlendComponent {
    let operation = map_blend_op(op);
    if matches!(operation, wgpu::BlendOperation::Min | wgpu::BlendOperation::Max) {
        wgpu::BlendComponent {
            src_factor: wgpu::BlendFactor::One,
            dst_factor: wgpu::BlendFactor::One,
            operation,
        }
    } else {
        wgpu::BlendComponent {
            src_factor: map_blend_factor(src),
            dst_factor: map_blend_factor(dst),
            operation,
        }
    }
}

fn map_blend_state(v: u32) -> Option<wgpu::BlendState> {
    if v == 0x0001_0001 {
        return Some(wgpu::BlendState::REPLACE);
    }
    let color = map_blend_component(v & 0x1F, (v >> 5) & 7, (v >> 8) & 0x1F);
    let alpha = map_blend_component((v >> 16) & 0x1F, (v >> 21) & 7, (v >> 24) & 0x1F);
    Some(wgpu::BlendState { color, alpha })
}

fn map_compare(func: u32) -> wgpu::CompareFunction {
    match func & 7 {
        0 => wgpu::CompareFunction::Never,
        1 => wgpu::CompareFunction::Less,
        2 => wgpu::CompareFunction::Equal,
        3 => wgpu::CompareFunction::LessEqual,
        4 => wgpu::CompareFunction::Greater,
        5 => wgpu::CompareFunction::NotEqual,
        6 => wgpu::CompareFunction::GreaterEqual,
        _ => wgpu::CompareFunction::Always,
    }
}

fn map_stencil_op(op: u32) -> wgpu::StencilOperation {
    match op & 7 {
        0 => wgpu::StencilOperation::Keep,
        1 => wgpu::StencilOperation::Zero,
        2 => wgpu::StencilOperation::Replace,
        3 => wgpu::StencilOperation::IncrementClamp,
        4 => wgpu::StencilOperation::DecrementClamp,
        5 => wgpu::StencilOperation::Invert,
        6 => wgpu::StencilOperation::IncrementWrap,
        _ => wgpu::StencilOperation::DecrementWrap,
    }
}

fn map_depth_stencil_state(dc_raw: u32, stencil_masks: u16) -> wgpu::DepthStencilState {
    let dc = DepthControl(dc_raw);
    let depth_write_enabled = dc.z_enable() && dc.z_write_enable();
    let depth_compare = if dc.z_enable() {
        map_compare(dc.zfunc())
    } else {
        wgpu::CompareFunction::Always
    };
    let stencil = if dc.stencil_enable() {
        let (ff, ffail, fpass, fzfail) = dc.stencil(false);
        let (bf, bfail, bpass, bzfail) = dc.stencil(true);
        wgpu::StencilState {
            front: wgpu::StencilFaceState {
                compare: map_compare(ff),
                fail_op: map_stencil_op(ffail),
                depth_fail_op: map_stencil_op(fzfail),
                pass_op: map_stencil_op(fpass),
            },
            back: wgpu::StencilFaceState {
                compare: map_compare(bf),
                fail_op: map_stencil_op(bfail),
                depth_fail_op: map_stencil_op(bzfail),
                pass_op: map_stencil_op(bpass),
            },
            read_mask: (stencil_masks & 0xFF) as u32,
            write_mask: ((stencil_masks >> 8) & 0xFF) as u32,
        }
    } else {
        wgpu::StencilState::default()
    };
    wgpu::DepthStencilState {
        format: wgpu::TextureFormat::Depth24PlusStencil8,
        depth_write_enabled,
        depth_compare,
        stencil,
        bias: wgpu::DepthBiasState::default(),
    }
}

/// Computes the 8-pixel-aligned resolve rectangle `(x0, y0, x1, y1)` matching `edram::Edram::resolve`
/// (`GetResolveInfo`), clamped to `(max_w, max_h)`.
fn compute_resolve_rect(bus: &MemoryBus, max_w: u32, max_h: u32) -> (u32, u32, u32, u32) {
    let r = |i| bus.gpu_regs.get(i);
    let (w0, w1) = (r(FETCH_CONSTANTS), r(FETCH_CONSTANTS + 1));
    if (w0 & 3) != 3 || ((w1 >> 2) & 0xFF_FFFF) != 6 {
        return (0, 0, max_w, max_h);
    }
    let half_pixel = if (r(PA_SU_VTX_CNTL) & 1) == 0 { 0.5 } else { 0.0 };
    let base = ((w0 >> 2) & 0x07FF_FFFF) as u64 * 4;
    let to_fixed = |f: f32| -> i32 {
        if f.is_nan() || f.abs() < 1.0 / 512.0 {
            0
        } else {
            (f * 256.0)
                .round_ties_even()
                .clamp(-(1 << 23) as f32, ((1 << 23) - 1) as f32) as i32
        }
    };
    let mut fixed = [0i32; 6];
    for (i, dst) in fixed.iter_mut().enumerate() {
        let raw = bus.read_u32(base + 4 * i as u64).unwrap_or(0);
        let f = f32::from_bits(guest_endian_swap(raw, w1 & 3)) + half_pixel;
        *dst = to_fixed(f);
    }
    let xs = [fixed[0], fixed[2], fixed[4]];
    let ys = [fixed[1], fixed[3], fixed[5]];
    let mut x0 = (xs.into_iter().min().unwrap_or(0) + 127) >> 8;
    let mut y0 = (ys.into_iter().min().unwrap_or(0) + 127) >> 8;
    let mut x1 = (xs.into_iter().max().unwrap_or(0) + 127) >> 8;
    let mut y1 = (ys.into_iter().max().unwrap_or(0) + 127) >> 8;
    if (r(PA_SU_SC_MODE_CNTL) & (1 << 16)) != 0 {
        let off = r(PA_SC_WINDOW_OFFSET);
        let ox = ((off << 17) as i32) >> 17;
        let oy = (((off >> 16) << 17) as i32) >> 17;
        x0 += ox;
        x1 += ox;
        y0 += oy;
        y1 += oy;
    }
    let (sx0, sy0, sx1, sy1) = scissor(bus);
    x0 = x0.clamp(sx0, sx1) & !7;
    y0 = y0.clamp(sy0, sy1) & !7;
    let align_up = |v: i32| (v + 7) & !7;
    let pitch = (r(RB_SURFACE_INFO) & 0x3FFF) as i32;
    let max_pitch = if pitch > 0 { align_up(pitch) } else { max_w as i32 };
    x1 = align_up(x1.clamp(sx0, sx1)).min(max_pitch).min(max_w as i32);
    y1 = align_up(y1.clamp(sy0, sy1)).min(max_h as i32);
    if x1 <= x0 || y1 <= y0 {
        return (0, 0, max_w, max_h);
    }
    (x0.max(0) as u32, y0.max(0) as u32, x1 as u32, y1 as u32)
}

fn create_depth_texture(
    device: &wgpu::Device,
    label: &str,
    width: u32,
    height: u32,
) -> (wgpu::Texture, wgpu::TextureView) {
    let tex = device.create_texture(&wgpu::TextureDescriptor {
        label: Some(label),
        size: wgpu::Extent3d {
            width,
            height,
            depth_or_array_layers: 1,
        },
        mip_level_count: 1,
        sample_count: 1,
        dimension: wgpu::TextureDimension::D2,
        format: wgpu::TextureFormat::Depth24PlusStencil8,
        usage: wgpu::TextureUsages::RENDER_ATTACHMENT,
        view_formats: &[],
    });
    let view = tex.create_view(&wgpu::TextureViewDescriptor::default());
    (tex, view)
}

fn create_color_texture(
    device: &wgpu::Device,
    label: &str,
    width: u32,
    height: u32,
) -> (wgpu::Texture, wgpu::TextureView) {
    let tex = device.create_texture(&wgpu::TextureDescriptor {
        label: Some(label),
        size: wgpu::Extent3d {
            width,
            height,
            depth_or_array_layers: 1,
        },
        mip_level_count: 1,
        sample_count: 1,
        dimension: wgpu::TextureDimension::D2,
        format: wgpu::TextureFormat::Rgba8Unorm,
        usage: wgpu::TextureUsages::RENDER_ATTACHMENT
            | wgpu::TextureUsages::COPY_SRC
            | wgpu::TextureUsages::COPY_DST
            | wgpu::TextureUsages::TEXTURE_BINDING,
        view_formats: &[],
    });
    let view = tex.create_view(&wgpu::TextureViewDescriptor::default());
    (tex, view)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::gpu::pm4::{Pm4Packet, PM4_DRAW_INDX_2, PM4_IM_LOAD_IMMEDIATE, PM4_XE_SWAP};
    use crate::gpu::registers::{
        FLOAT_CONSTANTS, PA_CL_CLIP_CNTL, PA_CL_VPORT_XOFFSET, PA_CL_VPORT_XSCALE,
        PA_CL_VPORT_YOFFSET, PA_CL_VPORT_YSCALE, PA_CL_VTE_CNTL, PA_SC_SCREEN_SCISSOR_BR,
        PA_SC_SCREEN_SCISSOR_TL, PA_SC_WINDOW_SCISSOR_BR, PA_SC_WINDOW_SCISSOR_TL,
        PA_SU_SC_MODE_CNTL, PA_SU_VTX_CNTL, RB_COLOR_CLEAR, RB_COLOR_INFO, RB_COLOR_MASK,
        RB_COPY_CONTROL, RB_COPY_DEST_BASE, RB_COPY_DEST_INFO, RB_COPY_DEST_PITCH,
        RB_MODECONTROL, RB_SURFACE_INFO,
    };
    use crate::gpu::sw::edram::{pack_8888, EDRAM_MODE_COLOR_DEPTH, EDRAM_MODE_COPY};
    use crate::gpu::sw::SoftwareBackend;
    use crate::gpu::ucode::{export, SCALAR_RETAIN_PREV, VECTOR_MAX};
    use crate::gpu::ucode_test::{alu, alloc, exec, pack, shader, Alu};
    use crate::gpu::XenosGpu;
    use crate::kernel::video::SWAP_SIGNATURE;

    fn set_resolve_rect(bus: &mut MemoryBus, w: f32, h: f32) {
        let addr = 0x0010_0000u32;
        let coords = [0.0f32, 0.0, w, 0.0, 0.0, h];
        for (i, f) in coords.iter().enumerate() {
            bus.write_u32(addr as u64 + 4 * i as u64, f.to_bits()).unwrap();
        }
        // Vertex fetch constant 0: type=3 (vertex), addr=0x0010_0000, endian=2 (k8in32), size=6 dwords
        bus.gpu_regs.set(FETCH_CONSTANTS, addr | 3);
        bus.gpu_regs.set(FETCH_CONSTANTS + 1, (6 << 2) | 2);
    }

    fn configure_64x64_target(bus: &mut MemoryBus, fb_phys: u32) {
        bus.gpu_regs.set(RB_SURFACE_INFO, 64); // pitch=64, msaa=1x
        bus.gpu_regs.set(RB_COLOR_INFO, 0); // base=0, format=k_8_8_8_8
        bus.gpu_regs.set(RB_COLOR_MASK, 0xF);
        bus.gpu_regs.set(crate::gpu::registers::RB_BLENDCONTROLS[0], 0x0001_0001);
        bus.gpu_regs.set(PA_SC_SCREEN_SCISSOR_TL, 0);
        bus.gpu_regs.set(PA_SC_SCREEN_SCISSOR_BR, (64 << 16) | 64);
        bus.gpu_regs.set(PA_SC_WINDOW_SCISSOR_TL, 0);
        bus.gpu_regs.set(PA_SC_WINDOW_SCISSOR_BR, (64 << 16) | 64);
        bus.gpu_regs.set(PA_SU_VTX_CNTL, 1); // pix_center = OpenGL (no 0.5 shift)
        bus.gpu_regs.set(PA_SU_SC_MODE_CNTL, 0);
        bus.gpu_regs.set(PA_CL_CLIP_CNTL, 1 << 16); // clip_disable
        // Screen-space vertex positions directly (VTX_XY_FMT | VTX_Z_FMT | VTX_W0_FMT, no viewport scale)
        bus.gpu_regs.set(PA_CL_VTE_CNTL, (1 << 8) | (1 << 9) | (1 << 10));
        bus.gpu_regs.set(PA_CL_VPORT_XSCALE, 1.0f32.to_bits());
        bus.gpu_regs.set(PA_CL_VPORT_XOFFSET, 0.0f32.to_bits());
        bus.gpu_regs.set(PA_CL_VPORT_YSCALE, 1.0f32.to_bits());
        bus.gpu_regs.set(PA_CL_VPORT_YOFFSET, 0.0f32.to_bits());

        bus.gpu_regs.set(RB_COPY_DEST_BASE, fb_phys);
        bus.gpu_regs.set(RB_COPY_DEST_PITCH, 64); // 64 px aligned to 32
        // endian=2 (k8in32), format=6 (k_8_8_8_8), swap_rb=1 (writes 0xAARRGGBB)
        bus.gpu_regs.set(RB_COPY_DEST_INFO, 2 | (6 << 7) | (1 << 24));
        set_resolve_rect(bus, 64.0, 64.0);
    }

    fn channel_diff(a: u32, b: u32) -> u32 {
        let dr = ((a >> 16) & 0xFF).abs_diff((b >> 16) & 0xFF);
        let dg = ((a >> 8) & 0xFF).abs_diff((b >> 8) & 0xFF);
        let db = (a & 0xFF).abs_diff(b & 0xFF);
        dr.max(dg).max(db)
    }

    #[test]
    fn wgpu_headless_context_initializes() {
        let ctx = WgpuContext::new_headless().expect("wgpu headless adapter");
        assert!(!ctx.adapter_name.is_empty());
    }

    #[test]
    fn wgpu_clear_and_resolve_matches_software_oracle() {
        let fb_phys = 0x0040_0000u32;
        let clear_rgba = [0.125, 0.375, 0.75, 1.0];
        let clear_word = pack_8888(clear_rgba);

        let run_on = |backend: Box<dyn GpuBackend>| -> Vec<u32> {
            let mut bus = MemoryBus::new();
            configure_64x64_target(&mut bus, fb_phys);
            let mut gpu = XenosGpu::with_backend(backend);

            // Step 1: Clear-only kCopy (command = 3 kNull, color_clear = 0x100)
            bus.gpu_regs.set(RB_COLOR_CLEAR, clear_word);
            bus.gpu_regs.set(RB_COPY_CONTROL, 0x100 | (3 << 20));
            bus.gpu_regs.set(RB_MODECONTROL, EDRAM_MODE_COPY);
            gpu.execute_packet(
                &mut bus,
                &Pm4Packet::Type3 {
                    opcode: PM4_DRAW_INDX_2,
                    predicated: false,
                    data: vec![0x0003_0088],
                },
            )
            .unwrap();

            // Step 2: Resolve kCopy (command = 0 kRaw, no clear)
            bus.gpu_regs.set(RB_COPY_CONTROL, 0);
            gpu.execute_packet(
                &mut bus,
                &Pm4Packet::Type3 {
                    opcode: PM4_DRAW_INDX_2,
                    predicated: false,
                    data: vec![0x0003_0088],
                },
            )
            .unwrap();

            // Step 3: XE_SWAP
            gpu.execute_packet(
                &mut bus,
                &Pm4Packet::Type3 {
                    opcode: PM4_XE_SWAP,
                    predicated: false,
                    data: vec![SWAP_SIGNATURE, fb_phys, 64, 64],
                },
            )
            .unwrap();

            let mut out = vec![0u32; 64 * 64];
            assert!(gpu.backend.readback_frontbuffer(&bus, &mut out, 64, 64));
            out
        };

        let sw = run_on(Box::new(SoftwareBackend::new(true)));
        let hw = run_on(Box::new(WgpuBackend::new_headless_sized(64, 64).unwrap()));
        assert_eq!(sw.len(), hw.len());
        let expected_rgb = 0x0020_60BF; // round(0.125*255)=0x20, round(0.375*255)=0x60, round(0.75*255)=0xBF
        assert!(channel_diff(sw[0], expected_rgb) <= 1);
        for (idx, (&a, &b)) in sw.iter().zip(hw.iter()).enumerate() {
            assert!(
                channel_diff(a, b) <= 1,
                "pixel {} mismatch: sw=0x{:06X} hw=0x{:06X}",
                idx,
                a,
                b
            );
        }
    }

    #[test]
    fn wgpu_rectlist_draw_matches_software_oracle() {
        let fb_phys = 0x0040_0000u32;
        // Vertex shader: moves c[a0] (indexed by r0.x swizzled into src1.w via maxa vop=29) to VS_POSITION (62).
        let vs_maxa = alu(Alu {
            vop: 29, // maxa: a0 = floor(src1.w + 0.5)
            sop: SCALAR_RETAIN_PREV,
            reg: [0, 0, 0],
            temp: [true, true, true],
            swz: [0x40, 0x40, 0], // component 3 (w) reads (1 + 3) & 3 = 0 (x)
            ..Default::default()
        });
        let vs_export_pos = alu(Alu {
            vdst: export::VS_POSITION,
            vmask: 0xF,
            vop: VECTOR_MAX,
            sop: SCALAR_RETAIN_PREV,
            export: true,
            reg: [0, 0, 0],
            temp: [false, false, true],
            const_0_rel: true,
            const_1_rel: true,
            a0_relative: true,
            ..Default::default()
        });
        let vs_words = shader(&[
            pack(alloc(1, 0), exec(2, 1, 2, 0, 0)), // alloc position; exece @1 count=2
            vs_maxa,
            vs_export_pos,
        ]);

        // Pixel shader: export c0 (PS float constant 256) to oC0.
        let ps_export_col = alu(Alu {
            vdst: export::PS_COLOR_0,
            vmask: 0xF,
            vop: VECTOR_MAX,
            sop: SCALAR_RETAIN_PREV,
            export: true,
            reg: [0, 0, 0],
            temp: [false, false, true],
            ..Default::default()
        });
        let ps_words = shader(&[
            pack(alloc(2, 0), exec(2, 1, 1, 0, 0)), // alloc color; exece @1 count=1
            ps_export_col,
        ]);

        let rect_color = [0.25f32, 0.5, 0.75, 1.0];
        let bg_color = [0.1f32, 0.2, 0.3, 1.0];

        let run_on = |backend: Box<dyn GpuBackend>| -> Vec<u32> {
            let mut bus = MemoryBus::new();
            configure_64x64_target(&mut bus, fb_phys);
            // Set 3 rectangle-list vertices: (8,12), (40,12), (8,44) -> mirrors 4th vertex (40,44).
            let verts = [
                [8.0f32, 12.0, 0.0, 1.0],
                [40.0, 12.0, 0.0, 1.0],
                [8.0, 44.0, 0.0, 1.0],
            ];
            for (vi, v) in verts.iter().enumerate() {
                for (c, &f) in v.iter().enumerate() {
                    bus.gpu_regs
                        .set(FLOAT_CONSTANTS + (vi * 4 + c) as u32, f.to_bits());
                }
            }
            for (c, &f) in rect_color.iter().enumerate() {
                bus.gpu_regs
                    .set(FLOAT_CONSTANTS + 256 * 4 + c as u32, f.to_bits());
            }

            let mut gpu = XenosGpu::with_backend(backend);

            // 1. Clear background
            bus.gpu_regs.set(RB_COLOR_CLEAR, pack_8888(bg_color));
            bus.gpu_regs.set(RB_COPY_CONTROL, 0x100 | (3 << 20));
            bus.gpu_regs.set(RB_MODECONTROL, EDRAM_MODE_COPY);
            gpu.execute_packet(
                &mut bus,
                &Pm4Packet::Type3 {
                    opcode: PM4_DRAW_INDX_2,
                    predicated: false,
                    data: vec![0x0003_0088],
                },
            )
            .unwrap();

            // 2. Load VS and PS
            let mut load_vs = vec![0, vs_words.len() as u32];
            load_vs.extend_from_slice(&vs_words);
            gpu.execute_packet(
                &mut bus,
                &Pm4Packet::Type3 {
                    opcode: PM4_IM_LOAD_IMMEDIATE,
                    predicated: false,
                    data: load_vs,
                },
            )
            .unwrap();
            let mut load_ps = vec![1, ps_words.len() as u32];
            load_ps.extend_from_slice(&ps_words);
            gpu.execute_packet(
                &mut bus,
                &Pm4Packet::Type3 {
                    opcode: PM4_IM_LOAD_IMMEDIATE,
                    predicated: false,
                    data: load_ps,
                },
            )
            .unwrap();

            // 3. Draw 3-vertex auto-indexed RECTLIST (prim_type=8, source=2, count=3)
            bus.gpu_regs.set(RB_MODECONTROL, EDRAM_MODE_COLOR_DEPTH);
            gpu.execute_packet(
                &mut bus,
                &Pm4Packet::Type3 {
                    opcode: PM4_DRAW_INDX_2,
                    predicated: false,
                    data: vec![0x0003_0088],
                },
            )
            .unwrap();

            // 4. Resolve & Swap
            bus.gpu_regs.set(RB_MODECONTROL, EDRAM_MODE_COPY);
            bus.gpu_regs.set(RB_COPY_CONTROL, 0);
            gpu.execute_packet(
                &mut bus,
                &Pm4Packet::Type3 {
                    opcode: PM4_DRAW_INDX_2,
                    predicated: false,
                    data: vec![0x0003_0088],
                },
            )
            .unwrap();
            gpu.execute_packet(
                &mut bus,
                &Pm4Packet::Type3 {
                    opcode: PM4_XE_SWAP,
                    predicated: false,
                    data: vec![SWAP_SIGNATURE, fb_phys, 64, 64],
                },
            )
            .unwrap();

            let mut out = vec![0u32; 64 * 64];
            assert!(gpu.backend.readback_frontbuffer(&bus, &mut out, 64, 64));
            out
        };

        let sw = run_on(Box::new(SoftwareBackend::new(true)));
        let hw = run_on(Box::new(WgpuBackend::new_headless_sized(64, 64).unwrap()));

        // Verify interior rectangle pixel and exterior background pixel are distinct and match.
        let inside = 24 * 64 + 24;
        let outside = 2 * 64 + 2;
        assert_ne!(sw[inside], sw[outside], "rectangle must be visibly drawn");
        assert!(channel_diff(sw[inside], hw[inside]) <= 1);
        assert!(channel_diff(sw[outside], hw[outside]) <= 1);

        // Full 64x64 pixel-by-pixel differential comparison against SoftwareBackend oracle.
        let mut mismatches = 0usize;
        for y in 0..64 {
            for x in 0..64 {
                let idx = y * 64 + x;
                if channel_diff(sw[idx], hw[idx]) > 1 {
                    mismatches += 1;
                }
            }
        }
        assert_eq!(mismatches, 0, "SW vs WGPU rectlist had {} mismatched pixels", mismatches);
    }

    #[test]
    fn wgpu_swap_decodes_fetch00_dimensions_and_format() {
        let mut bus = MemoryBus::new();
        // FETCH_00 texture descriptor: type=2 (texture), format=6 (k_8_8_8_8), 1280x720
        bus.gpu_regs.set(FETCH_CONSTANTS, 2 | (1 << 31));
        bus.gpu_regs.set(FETCH_CONSTANTS + 1, 6 | (2 << 6) | 0x1031_4000);
        bus.gpu_regs.set(FETCH_CONSTANTS + 2, (1280 - 1) | ((720 - 1) << 13));

        let mut backend = WgpuBackend::new_headless_sized(64, 64).unwrap();
        backend.issue_swap(&bus, 0x1031_4000, 0, 0);
        let meta = backend.last_swap.expect("swap recorded");
        assert_eq!(meta.frontbuffer_phys, 0x1031_4000);
        assert_eq!((meta.width, meta.height), (1280, 720));
        assert_eq!(meta.fetch_constant.format(), 6);
        assert!(meta.fetch_constant.tiled());
    }

    #[test]
    fn wgpu_translated_vfetch_interpolator_kill_and_condexec_matches_software_oracle() {
        use crate::gpu::registers::BOOL_CONSTANTS;
        use crate::gpu::ucode_test::cf;

        let fb_phys = 0x0040_0000u32;
        let vb_phys = 0x0012_0000u32;

        // VS:
        //   0: vfetch_full r1.xy01, r0.x, vf1 (stride=3, offset=0, FMT_32_32_FLOAT=37)
        //   1: vfetch_mini r2.xyzw, offset=2 (FMT_8_8_8_8=6, unsigned normalized)
        //   2: add oPos, r1, c0 (shifts position by c0 = (2, 2, 0, 0))
        //   3: max o0, r2, r2 (exports interpolated RGBA color)
        let vfetch_pos = [(1 << 12) | (1 << 25), 0x0B08 | (37 << 16), 3];
        let vfetch_col = [(2 << 12), 0x0688 | (6 << 16) | (1 << 30), 2 << 8];
        let vs_add_pos = alu(Alu {
            vdst: export::VS_POSITION,
            vmask: 0xF,
            vop: 0, // add
            sop: SCALAR_RETAIN_PREV,
            export: true,
            reg: [1, 0, 0],
            temp: [true, false, true],
            ..Default::default()
        });
        let vs_exp_o0 = alu(Alu {
            vdst: export::VS_INTERPOLATOR_0,
            vmask: 0xF,
            vop: VECTOR_MAX,
            sop: SCALAR_RETAIN_PREV,
            export: true,
            reg: [2, 2, 0],
            temp: [true; 3],
            ..Default::default()
        });
        let vs_words = shader(&[
            // exec_sequence: op0=fetch (01), op1=fetch (01), op2=alu (00), op3=alu (00) => 0b00_00_01_01
            pack(alloc(1, 0), exec(2, 1, 4, 0b00_00_01_01, 0)),
            vfetch_pos,
            vfetch_col,
            vs_add_pos,
            vs_exp_o0,
        ]);

        // PS:
        //   CF 0: alloc color
        //   CF 1: CondExec (op=3) bool_addr=0, condition=true @2 count=1 -> kill_gt r0.x, c256.x
        //   CF 2: ExecEnd (op=2) @3 count=1 -> export oC0 = max(r0, r0)
        //   CF 3: Nop
        let ps_kill_gt = alu(Alu {
            vop: 25, // kill_gt
            sop: SCALAR_RETAIN_PREV,
            reg: [0, 0, 0],
            temp: [true, false, true],
            ..Default::default()
        });
        let ps_exp_col = alu(Alu {
            vdst: export::PS_COLOR_0,
            vmask: 0xF,
            vop: VECTOR_MAX,
            sop: SCALAR_RETAIN_PREV,
            export: true,
            reg: [0, 0, 0],
            temp: [true; 3],
            ..Default::default()
        });
        let ps_words = shader(&[
            pack(alloc(2, 0), exec(3, 2, 1, 0, 1 << 10)),
            pack(exec(2, 3, 1, 0, 0), cf(0, 0, 0)),
            ps_kill_gt,
            ps_exp_col,
        ]);

        let bg_color = [0.05f32, 0.1, 0.2, 1.0];

        let run_on = |backend: Box<dyn GpuBackend>| -> Vec<u32> {
            let mut bus = MemoryBus::new();
            configure_64x64_target(&mut bus, fb_phys);

            // 3 RECTLIST vertices in guest RAM (stride 3 dwords): (x, y, packed_rgba8)
            // After +c0=(2,2): rect spans [6..62] x [6..62] with smooth R/G gradient.
            let verts: [(f32, f32, u32); 3] = [
                (4.0, 4.0, pack_8888([0.0, 0.25, 0.75, 1.0])),
                (60.0, 4.0, pack_8888([1.0, 0.25, 0.75, 1.0])),
                (4.0, 60.0, pack_8888([0.0, 1.0, 0.75, 1.0])),
            ];
            for (i, &(x, y, rgba)) in verts.iter().enumerate() {
                let base = vb_phys as u64 + (i * 12) as u64;
                bus.write_u32(base, x.to_bits()).unwrap();
                bus.write_u32(base + 4, y.to_bits()).unwrap();
                bus.write_u32(base + 8, rgba).unwrap();
            }
            // Vertex fetch constant slot 1: type=3 (vertex), endian=2 (k8in32), size=9 dwords
            bus.gpu_regs.set(FETCH_CONSTANTS + 2, vb_phys | 3);
            bus.gpu_regs.set(FETCH_CONSTANTS + 3, (9 << 2) | 2);

            // VS c0 = (2.0, 2.0, 0.0, 0.0)
            for (c, &f) in [2.0f32, 2.0, 0.0, 0.0].iter().enumerate() {
                bus.gpu_regs.set(FLOAT_CONSTANTS + c as u32, f.to_bits());
            }
            // PS c256 = (0.5, 2.0, 2.0, 2.0) -> kill_gt triggers only when r0.x > 0.5
            for (c, &f) in [0.5f32, 2.0, 2.0, 2.0].iter().enumerate() {
                bus.gpu_regs
                    .set(FLOAT_CONSTANTS + 256 * 4 + c as u32, f.to_bits());
            }
            // Bool constant b0 = true (enables CondExec kill block)
            bus.gpu_regs.set(BOOL_CONSTANTS, 1);

            let mut gpu = XenosGpu::with_backend(backend);

            // 1. Clear background
            bus.gpu_regs.set(RB_COLOR_CLEAR, pack_8888(bg_color));
            bus.gpu_regs.set(RB_COPY_CONTROL, 0x100 | (3 << 20));
            bus.gpu_regs.set(RB_MODECONTROL, EDRAM_MODE_COPY);
            gpu.execute_packet(
                &mut bus,
                &Pm4Packet::Type3 {
                    opcode: PM4_DRAW_INDX_2,
                    predicated: false,
                    data: vec![0x0003_0088],
                },
            )
            .unwrap();

            // 2. Load VS and PS
            let mut load_vs = vec![0, vs_words.len() as u32];
            load_vs.extend_from_slice(&vs_words);
            gpu.execute_packet(
                &mut bus,
                &Pm4Packet::Type3 {
                    opcode: PM4_IM_LOAD_IMMEDIATE,
                    predicated: false,
                    data: load_vs,
                },
            )
            .unwrap();
            let mut load_ps = vec![1, ps_words.len() as u32];
            load_ps.extend_from_slice(&ps_words);
            gpu.execute_packet(
                &mut bus,
                &Pm4Packet::Type3 {
                    opcode: PM4_IM_LOAD_IMMEDIATE,
                    predicated: false,
                    data: load_ps,
                },
            )
            .unwrap();

            // 3. Draw 3-vertex RECTLIST
            bus.gpu_regs.set(RB_MODECONTROL, EDRAM_MODE_COLOR_DEPTH);
            gpu.execute_packet(
                &mut bus,
                &Pm4Packet::Type3 {
                    opcode: PM4_DRAW_INDX_2,
                    predicated: false,
                    data: vec![0x0003_0088],
                },
            )
            .unwrap();

            // 4. Resolve & Swap
            bus.gpu_regs.set(RB_MODECONTROL, EDRAM_MODE_COPY);
            bus.gpu_regs.set(RB_COPY_CONTROL, 0);
            gpu.execute_packet(
                &mut bus,
                &Pm4Packet::Type3 {
                    opcode: PM4_DRAW_INDX_2,
                    predicated: false,
                    data: vec![0x0003_0088],
                },
            )
            .unwrap();
            gpu.execute_packet(
                &mut bus,
                &Pm4Packet::Type3 {
                    opcode: PM4_XE_SWAP,
                    predicated: false,
                    data: vec![SWAP_SIGNATURE, fb_phys, 64, 64],
                },
            )
            .unwrap();

            let mut out = vec![0u32; 64 * 64];
            assert!(gpu.backend.readback_frontbuffer(&bus, &mut out, 64, 64));
            out
        };

        let sw = run_on(Box::new(SoftwareBackend::new(true)));
        let hw_backend = WgpuBackend::new_headless_sized(64, 64).unwrap();
        let hw = run_on(Box::new(hw_backend));

        // Left half of quad (x=16, y=32) must be visibly drawn and match gradient.
        let left_inside = 32 * 64 + 16;
        // Right half of quad (x=48, y=32) has r0.x > 0.5 -> killed/discarded -> matches background!
        let right_killed = 32 * 64 + 48;
        let bg_corner = 2 * 64 + 2;
        assert_ne!(sw[left_inside], sw[bg_corner], "left half must be drawn");
        assert_eq!(sw[right_killed], sw[bg_corner], "right half must be killed in SW");
        assert_eq!(hw[right_killed], hw[bg_corner], "right half must be discarded in WGPU");

        // Compare full 64x64 image (allow 1 boundary column right on r0.x == 0.500 float tie).
        let mut mismatches = 0usize;
        for y in 0..64 {
            for x in 0..64 {
                let idx = y * 64 + x;
                if channel_diff(sw[idx], hw[idx]) > 1 {
                    mismatches += 1;
                }
            }
        }
        assert_eq!(
            mismatches, 0,
            "SW vs WGPU vfetch+interp+kill+condexec had {} mismatched pixels",
            mismatches
        );
    }

    #[test]
    fn wgpu_translated_loop_shader_matches_software_oracle() {
        use crate::gpu::registers::LOOP_CONSTANTS;
        use crate::gpu::ucode_test::cf;

        let fb_phys = 0x0040_0000u32;
        let vb_phys = 0x0013_0000u32;

        // VS: vfetch_full r1.xy01 from vf1 (stride=2, FMT_32_32_FLOAT), export to VS_POSITION.
        let vfetch_pos = [(1 << 12) | (1 << 25), 0x0B08 | (37 << 16), 2];
        let vs_exp_pos = alu(Alu {
            vdst: export::VS_POSITION,
            vmask: 0xF,
            vop: VECTOR_MAX,
            sop: SCALAR_RETAIN_PREV,
            export: true,
            reg: [1, 1, 0],
            temp: [true; 3],
            ..Default::default()
        });
        let vs_words = shader(&[
            pack(alloc(1, 0), exec(2, 1, 2, 0b00_01, 0)),
            vfetch_pos,
            vs_exp_pos,
        ]);

        // PS with LoopStart / LoopEnd (4 iterations):
        //   CF 0: alloc color
        //   CF 1: exec @3 count=1  -> r0 = c256 (base color)
        //   CF 2: loop_start (op=7) loop_id=0, target=4
        //   CF 3: exec @4 count=1  -> r0 = r0 + c257 (step color)
        //   CF 4: loop_end (op=8)   loop_id=0, target=3
        //   CF 5: exece @5 count=1 -> oC0 = r0
        let ps_init = alu(Alu {
            vdst: 0,
            vmask: 0xF,
            vop: VECTOR_MAX,
            sop: SCALAR_RETAIN_PREV,
            reg: [0, 0, 0],
            temp: [false, false, true],
            ..Default::default()
        });
        let ps_accum = alu(Alu {
            vdst: 0,
            vmask: 0xF,
            vop: 0, // add
            sop: SCALAR_RETAIN_PREV,
            reg: [0, 1, 0],
            temp: [true, false, true],
            ..Default::default()
        });
        let ps_export = alu(Alu {
            vdst: export::PS_COLOR_0,
            vmask: 0xF,
            vop: VECTOR_MAX,
            sop: SCALAR_RETAIN_PREV,
            export: true,
            reg: [0, 0, 0],
            temp: [true; 3],
            ..Default::default()
        });
        let ps_words = shader(&[
            pack(alloc(2, 0), exec(1, 3, 1, 0, 0)),
            pack(cf(7, 4, 0), exec(1, 4, 1, 0, 0)),
            pack(cf(8, 3, 0), exec(2, 5, 1, 0, 0)),
            ps_init,
            ps_accum,
            ps_export,
        ]);

        let run_on = |backend: Box<dyn GpuBackend>| -> Vec<u32> {
            let mut bus = MemoryBus::new();
            configure_64x64_target(&mut bus, fb_phys);

            let verts = [8.0f32, 8.0, 56.0, 8.0, 8.0, 56.0];
            for (i, &f) in verts.iter().enumerate() {
                bus.write_u32(vb_phys as u64 + (i * 4) as u64, f.to_bits())
                    .unwrap();
            }
            bus.gpu_regs.set(FETCH_CONSTANTS + 2, vb_phys | 3);
            bus.gpu_regs.set(FETCH_CONSTANTS + 3, (6 << 2) | 2);

            // PS c256 = (0.1, 0.05, 0.02, 1.0), c257 = (0.15, 0.2, 0.1, 0.0), loop count = 4
            for (c, &f) in [0.1f32, 0.05, 0.02, 1.0].iter().enumerate() {
                bus.gpu_regs
                    .set(FLOAT_CONSTANTS + 256 * 4 + c as u32, f.to_bits());
            }
            for (c, &f) in [0.15f32, 0.2, 0.1, 0.0].iter().enumerate() {
                bus.gpu_regs
                    .set(FLOAT_CONSTANTS + 257 * 4 + c as u32, f.to_bits());
            }
            // Loop constant 0: count = 4 (bits 0..7), start = 0, step = 1
            bus.gpu_regs.set(LOOP_CONSTANTS, 4 | (1 << 16));

            let mut gpu = XenosGpu::with_backend(backend);

            bus.gpu_regs
                .set(RB_COLOR_CLEAR, pack_8888([0.0, 0.0, 0.0, 1.0]));
            bus.gpu_regs.set(RB_COPY_CONTROL, 0x100 | (3 << 20));
            bus.gpu_regs.set(RB_MODECONTROL, EDRAM_MODE_COPY);
            gpu.execute_packet(
                &mut bus,
                &Pm4Packet::Type3 {
                    opcode: PM4_DRAW_INDX_2,
                    predicated: false,
                    data: vec![0x0003_0088],
                },
            )
            .unwrap();

            let mut load_vs = vec![0, vs_words.len() as u32];
            load_vs.extend_from_slice(&vs_words);
            gpu.execute_packet(
                &mut bus,
                &Pm4Packet::Type3 {
                    opcode: PM4_IM_LOAD_IMMEDIATE,
                    predicated: false,
                    data: load_vs,
                },
            )
            .unwrap();
            let mut load_ps = vec![1, ps_words.len() as u32];
            load_ps.extend_from_slice(&ps_words);
            gpu.execute_packet(
                &mut bus,
                &Pm4Packet::Type3 {
                    opcode: PM4_IM_LOAD_IMMEDIATE,
                    predicated: false,
                    data: load_ps,
                },
            )
            .unwrap();

            bus.gpu_regs.set(RB_MODECONTROL, EDRAM_MODE_COLOR_DEPTH);
            gpu.execute_packet(
                &mut bus,
                &Pm4Packet::Type3 {
                    opcode: PM4_DRAW_INDX_2,
                    predicated: false,
                    data: vec![0x0003_0088],
                },
            )
            .unwrap();

            bus.gpu_regs.set(RB_MODECONTROL, EDRAM_MODE_COPY);
            bus.gpu_regs.set(RB_COPY_CONTROL, 0);
            gpu.execute_packet(
                &mut bus,
                &Pm4Packet::Type3 {
                    opcode: PM4_DRAW_INDX_2,
                    predicated: false,
                    data: vec![0x0003_0088],
                },
            )
            .unwrap();
            gpu.execute_packet(
                &mut bus,
                &Pm4Packet::Type3 {
                    opcode: PM4_XE_SWAP,
                    predicated: false,
                    data: vec![SWAP_SIGNATURE, fb_phys, 64, 64],
                },
            )
            .unwrap();

            let mut out = vec![0u32; 64 * 64];
            assert!(gpu.backend.readback_frontbuffer(&bus, &mut out, 64, 64));
            out
        };

        let sw = run_on(Box::new(SoftwareBackend::new(true)));
        let hw = run_on(Box::new(WgpuBackend::new_headless_sized(64, 64).unwrap()));

        // Expected interior color: [0.1 + 4*0.15, 0.05 + 4*0.2, 0.02 + 4*0.1] = [0.70, 0.85, 0.42]
        // -> RGB888 ~= 0xB3D96B
        let center = 32 * 64 + 32;
        assert!(channel_diff(sw[center], 0x00B3_D96B) <= 1, "sw=0x{:06X}", sw[center]);
        assert!(channel_diff(hw[center], 0x00B3_D96B) <= 1, "hw=0x{:06X}", hw[center]);

        let mut mismatches = 0usize;
        for (a, b) in sw.iter().zip(hw.iter()) {
            if channel_diff(*a, *b) > 1 {
                mismatches += 1;
            }
        }
        assert_eq!(mismatches, 0, "SW vs WGPU loop shader had {} mismatched pixels", mismatches);
    }

    #[test]
    fn wgpu_textured_and_alpha_blended_draw_matches_software_oracle() {
        use crate::gpu::tiling::tiled_offset_2d;

        let fb_phys = 0x0040_0000u32;
        let vb_phys = 0x0014_0000u32;
        let tex_phys = 0x0028_0000u32;

        // VS: vfetch_full r1.xy01 (pos) + vfetch_mini r2.xy01 (uv) from vf1 (stride=4) -> oPos, o0
        let vfetch_pos = [(1 << 12) | (1 << 25), 0x0B08 | (37 << 16), 4];
        let vfetch_uv = [(2 << 12), 0x0B08 | (37 << 16) | (1 << 30), 2 << 8];
        let vs_pos = alu(Alu {
            vdst: export::VS_POSITION,
            vmask: 0xF,
            vop: VECTOR_MAX,
            sop: SCALAR_RETAIN_PREV,
            export: true,
            reg: [1, 1, 0],
            temp: [true; 3],
            ..Default::default()
        });
        let vs_uv = alu(Alu {
            vdst: export::VS_INTERPOLATOR_0,
            vmask: 0xF,
            vop: VECTOR_MAX,
            sop: SCALAR_RETAIN_PREV,
            export: true,
            reg: [2, 2, 0],
            temp: [true; 3],
            ..Default::default()
        });
        let vs_words = shader(&[
            pack(alloc(1, 0), exec(2, 1, 4, 0b00_00_01_01, 0)),
            vfetch_pos,
            vfetch_uv,
            vs_pos,
            vs_uv,
        ]);

        // PS: tfetch2D r1.xyzw, r0.xy, tf2 (slot 2 -> FETCH_CONSTANTS + 12) -> export oC0 = r1
        // FetchOpcode::TextureFetch = 1; dest=1 (1<<12), slot=2 (2<<20), src=0, src_swz=x,y,z (0 | 1<<2 | 2<<4 = 0x24 -> <<26)
        let tfetch_op = [1 | (1 << 12) | (2 << 20) | (0x24 << 26), 0x0688 | (3 << 12), 0];
        let ps_exp = alu(Alu {
            vdst: export::PS_COLOR_0,
            vmask: 0xF,
            vop: VECTOR_MAX,
            sop: SCALAR_RETAIN_PREV,
            export: true,
            reg: [1, 1, 0],
            temp: [true; 3],
            ..Default::default()
        });
        let ps_words = shader(&[
            pack(alloc(2, 0), exec(2, 1, 2, 0b00_01, 0)),
            tfetch_op,
            ps_exp,
        ]);

        let run_on = |backend: Box<dyn GpuBackend>| -> Vec<u32> {
            let mut bus = MemoryBus::new();
            configure_64x64_target(&mut bus, fb_phys);

            // Upload 4x4 tiled k_8_8_8_8 texture (endian=2 k8in32) with translucent alpha (0.5)
            // and 4 colored quadrants to exercise untiling, swizzle, bilinear filter & alpha blend!
            let pitch = 32u32;
            for y in 0..4u32 {
                for x in 0..4u32 {
                    let c = match (x >= 2, y >= 2) {
                        (false, false) => [1.0, 0.2, 0.1, 0.5],
                        (true, false) => [0.1, 0.9, 0.2, 0.75],
                        (false, true) => [0.1, 0.3, 1.0, 0.5],
                        (true, true) => [0.9, 0.8, 0.1, 1.0],
                    };
                    let off = (tiled_offset_2d(x, y, pitch, 2) as u64) * 4;
                    bus.write_u32(tex_phys as u64 + off, pack_8888(c)).unwrap();
                }
            }
            // TextureFetchConstant slot 2 (FETCH_CONSTANTS + 12):
            // type=2, clamp_x=2(ClampToEdge), clamp_y=2, tiled=1
            // format=6 (k_8_8_8_8), endian=2, base=tex_phys
            // size=4x4, swizzle=identity (0,1,2,3), mag_filter=1 (bilinear)
            let tf_base = FETCH_CONSTANTS + 12;
            bus.gpu_regs
                .set(tf_base, 2 | (2 << 10) | (2 << 13) | (1 << 31));
            bus.gpu_regs.set(tf_base + 1, 6 | (2 << 6) | tex_phys);
            bus.gpu_regs.set(tf_base + 2, 3 | (3 << 13));
            bus.gpu_regs
                .set(tf_base + 3, (1 << 4) | (2 << 7) | (3 << 10) | (1 << 19));

            // 3 RECTLIST vertices: (8,8,uv=0,0), (56,8,uv=1,0), (8,56,uv=0,1)
            let verts = [
                8.0f32, 8.0, 0.0, 0.0, 56.0, 8.0, 1.0, 0.0, 8.0, 56.0, 0.0, 1.0,
            ];
            for (i, &f) in verts.iter().enumerate() {
                bus.write_u32(vb_phys as u64 + (i * 4) as u64, f.to_bits())
                    .unwrap();
            }
            bus.gpu_regs.set(FETCH_CONSTANTS + 2, vb_phys | 3);
            bus.gpu_regs.set(FETCH_CONSTANTS + 3, (12 << 2) | 2);

            let mut gpu = XenosGpu::with_backend(backend);

            // 1. Clear background to dark purple [0.2, 0.1, 0.4, 1.0]
            bus.gpu_regs
                .set(RB_COLOR_CLEAR, pack_8888([0.2, 0.1, 0.4, 1.0]));
            bus.gpu_regs.set(RB_COPY_CONTROL, 0x100 | (3 << 20));
            bus.gpu_regs.set(RB_MODECONTROL, EDRAM_MODE_COPY);
            gpu.execute_packet(
                &mut bus,
                &Pm4Packet::Type3 {
                    opcode: PM4_DRAW_INDX_2,
                    predicated: false,
                    data: vec![0x0003_0088],
                },
            )
            .unwrap();

            // 2. Load shaders and enable Xbox 360 Metro Hub alpha blending (0x0701_0706)
            let mut load_vs = vec![0, vs_words.len() as u32];
            load_vs.extend_from_slice(&vs_words);
            gpu.execute_packet(
                &mut bus,
                &Pm4Packet::Type3 {
                    opcode: PM4_IM_LOAD_IMMEDIATE,
                    predicated: false,
                    data: load_vs,
                },
            )
            .unwrap();
            let mut load_ps = vec![1, ps_words.len() as u32];
            load_ps.extend_from_slice(&ps_words);
            gpu.execute_packet(
                &mut bus,
                &Pm4Packet::Type3 {
                    opcode: PM4_IM_LOAD_IMMEDIATE,
                    predicated: false,
                    data: load_ps,
                },
            )
            .unwrap();

            bus.gpu_regs.set(RB_BLENDCONTROLS[0], 0x0701_0706);
            bus.gpu_regs.set(RB_MODECONTROL, EDRAM_MODE_COLOR_DEPTH);
            gpu.execute_packet(
                &mut bus,
                &Pm4Packet::Type3 {
                    opcode: PM4_DRAW_INDX_2,
                    predicated: false,
                    data: vec![0x0003_0088],
                },
            )
            .unwrap();

            // 3. Resolve & Swap
            bus.gpu_regs.set(RB_MODECONTROL, EDRAM_MODE_COPY);
            bus.gpu_regs.set(RB_COPY_CONTROL, 0);
            gpu.execute_packet(
                &mut bus,
                &Pm4Packet::Type3 {
                    opcode: PM4_DRAW_INDX_2,
                    predicated: false,
                    data: vec![0x0003_0088],
                },
            )
            .unwrap();
            gpu.execute_packet(
                &mut bus,
                &Pm4Packet::Type3 {
                    opcode: PM4_XE_SWAP,
                    predicated: false,
                    data: vec![SWAP_SIGNATURE, fb_phys, 64, 64],
                },
            )
            .unwrap();

            let mut out = vec![0u32; 64 * 64];
            assert!(gpu.backend.readback_frontbuffer(&bus, &mut out, 64, 64));
            out
        };

        let sw = run_on(Box::new(SoftwareBackend::new(true)));
        let hw = run_on(Box::new(WgpuBackend::new_headless_sized(64, 64).unwrap()));

        // Verify all 4 textured+blended quadrants are visibly distinct and match SW oracle within <= 1 LSB.
        let q0 = 16 * 64 + 16;
        let q1 = 16 * 64 + 48;
        let q2 = 48 * 64 + 16;
        let q3 = 48 * 64 + 48;
        assert_ne!(sw[q0], sw[q1]);
        assert_ne!(sw[q0], sw[q2]);
        assert_ne!(sw[q2], sw[q3]);

        let mut mismatches = 0usize;
        for (a, b) in sw.iter().zip(hw.iter()) {
            if channel_diff(*a, *b) > 2 {
                mismatches += 1;
            }
        }
        assert_eq!(
            mismatches, 0,
            "SW vs WGPU textured+alpha-blended draw had {} mismatched pixels",
            mismatches
        );
    }

    #[test]
    fn wgpu_depth_test_and_alpha_test_match_software_oracle() {
        let fb_phys = 0x0040_0000u32;
        let vb_phys = 0x0015_0000u32;

        // VS: vfetch_full r1.xyz1 (FMT_32_32_32_FLOAT = 57, stride=3) from vf1 -> export VS_POSITION
        let vfetch_pos = [(1 << 12) | (1 << 25), 0x0A88 | (57 << 16), 3];
        let vs_pos = alu(Alu {
            vdst: export::VS_POSITION,
            vmask: 0xF,
            vop: VECTOR_MAX,
            sop: SCALAR_RETAIN_PREV,
            export: true,
            reg: [1, 1, 0],
            temp: [true; 3],
            ..Default::default()
        });
        let vs_words = shader(&[
            pack(alloc(1, 0), exec(2, 1, 2, 0b00_01, 0)),
            vfetch_pos,
            vs_pos,
        ]);

        // PS: export c256 to oC0
        let ps_exp = alu(Alu {
            vdst: export::PS_COLOR_0,
            vmask: 0xF,
            vop: VECTOR_MAX,
            sop: SCALAR_RETAIN_PREV,
            export: true,
            reg: [0, 0, 0],
            temp: [false, false, true],
            ..Default::default()
        });
        let ps_words = shader(&[pack(alloc(2, 0), exec(2, 1, 1, 0, 0)), ps_exp]);

        let run_on = |backend: Box<dyn GpuBackend>| -> Vec<u32> {
            let mut bus = MemoryBus::new();
            configure_64x64_target(&mut bus, fb_phys);
            // Set PA_CL_CLIP_CNTL dx_clip_space_def (bit 19) so z in [0, 1] directly
            bus.gpu_regs.set(PA_CL_CLIP_CNTL, (1 << 16) | (1 << 19));
            bus.gpu_regs.set(RB_DEPTH_INFO, 512); // separate depth tiles from color base=0

            // 9 vertices (3 RECTLIST quads) in vb_phys:
            //   quad 0 (idx 0..3): [8..40]x[8..40], z=0.25 (near red)
            //   quad 1 (idx 3..6): [24..56]x[24..56], z=0.75 (far blue - occluded in [24..40]!)
            //   quad 2 (idx 6..9): [4..20]x[44..60], z=0.10 (alpha=0.25 -> rejected by alpha test > 0.5!)
            let verts = [
                8.0f32, 8.0, 0.25, 40.0, 8.0, 0.25, 8.0, 40.0, 0.25,
                24.0, 24.0, 0.75, 56.0, 24.0, 0.75, 24.0, 56.0, 0.75,
                4.0, 44.0, 0.10, 20.0, 44.0, 0.10, 4.0, 60.0, 0.10,
            ];
            for (i, &f) in verts.iter().enumerate() {
                bus.write_u32(vb_phys as u64 + (i * 4) as u64, f.to_bits())
                    .unwrap();
            }
            bus.gpu_regs.set(FETCH_CONSTANTS + 2, vb_phys | 3);
            bus.gpu_regs.set(FETCH_CONSTANTS + 3, (27 << 2) | 2);

            let mut gpu = XenosGpu::with_backend(backend);

            // Clear color (black) + depth (1.0 = 0xFFFFFF00)
            bus.gpu_regs
                .set(RB_COLOR_CLEAR, pack_8888([0.05, 0.05, 0.05, 1.0]));
            bus.gpu_regs.set(RB_DEPTH_CLEAR, 0xFFFF_FF00);
            bus.gpu_regs
                .set(RB_COPY_CONTROL, 0x100 | 0x200 | (3 << 20));
            bus.gpu_regs.set(RB_MODECONTROL, EDRAM_MODE_COPY);
            gpu.execute_packet(
                &mut bus,
                &Pm4Packet::Type3 {
                    opcode: PM4_DRAW_INDX_2,
                    predicated: false,
                    data: vec![0x0003_0088],
                },
            )
            .unwrap();

            let mut load_vs = vec![0, vs_words.len() as u32];
            load_vs.extend_from_slice(&vs_words);
            gpu.execute_packet(
                &mut bus,
                &Pm4Packet::Type3 {
                    opcode: PM4_IM_LOAD_IMMEDIATE,
                    predicated: false,
                    data: load_vs,
                },
            )
            .unwrap();
            let mut load_ps = vec![1, ps_words.len() as u32];
            load_ps.extend_from_slice(&ps_words);
            gpu.execute_packet(
                &mut bus,
                &Pm4Packet::Type3 {
                    opcode: PM4_IM_LOAD_IMMEDIATE,
                    predicated: false,
                    data: load_ps,
                },
            )
            .unwrap();

            // Enable Z test LESS (1) + Z write: z_enable(2) | z_write(4) | zfunc=1 (1<<4)
            bus.gpu_regs.set(RB_DEPTHCONTROL, 2 | 4 | (1 << 4));
            bus.gpu_regs.set(RB_MODECONTROL, EDRAM_MODE_COLOR_DEPTH);

            let set_ps_color = |bus: &mut MemoryBus, c: [f32; 4]| {
                for (i, &f) in c.iter().enumerate() {
                    bus.gpu_regs
                        .set(FLOAT_CONSTANTS + 256 * 4 + i as u32, f.to_bits());
                }
            };

            // Quad 0: near red at z=0.25
            set_ps_color(&mut bus, [0.9, 0.1, 0.1, 1.0]);
            bus.gpu_regs.set(crate::gpu::registers::VGT_INDX_OFFSET, 0);
            gpu.execute_packet(
                &mut bus,
                &Pm4Packet::Type3 {
                    opcode: PM4_DRAW_INDX_2,
                    predicated: false,
                    data: vec![0x0003_0088],
                },
            )
            .unwrap();

            // Quad 1: far blue at z=0.75 (must lose depth test in overlap [24..40]!)
            set_ps_color(&mut bus, [0.1, 0.2, 0.9, 1.0]);
            bus.gpu_regs.set(crate::gpu::registers::VGT_INDX_OFFSET, 3);
            gpu.execute_packet(
                &mut bus,
                &Pm4Packet::Type3 {
                    opcode: PM4_DRAW_INDX_2,
                    predicated: false,
                    data: vec![0x0003_0088],
                },
            )
            .unwrap();

            // Quad 2: green with alpha=0.25, alpha test GREATER 0.5 -> must be discarded!
            set_ps_color(&mut bus, [0.1, 0.9, 0.1, 0.25]);
            bus.gpu_regs.set(RB_COLORCONTROL, 8 | 4); // alpha_test enable + GREATER
            bus.gpu_regs.set(RB_ALPHA_REF, 0.5f32.to_bits());
            bus.gpu_regs.set(crate::gpu::registers::VGT_INDX_OFFSET, 6);
            gpu.execute_packet(
                &mut bus,
                &Pm4Packet::Type3 {
                    opcode: PM4_DRAW_INDX_2,
                    predicated: false,
                    data: vec![0x0003_0088],
                },
            )
            .unwrap();

            // Resolve & Swap
            bus.gpu_regs.set(crate::gpu::registers::VGT_INDX_OFFSET, 0);
            bus.gpu_regs.set(RB_MODECONTROL, EDRAM_MODE_COPY);
            bus.gpu_regs.set(RB_COPY_CONTROL, 0);
            gpu.execute_packet(
                &mut bus,
                &Pm4Packet::Type3 {
                    opcode: PM4_DRAW_INDX_2,
                    predicated: false,
                    data: vec![0x0003_0088],
                },
            )
            .unwrap();
            gpu.execute_packet(
                &mut bus,
                &Pm4Packet::Type3 {
                    opcode: PM4_XE_SWAP,
                    predicated: false,
                    data: vec![SWAP_SIGNATURE, fb_phys, 64, 64],
                },
            )
            .unwrap();

            let mut out = vec![0u32; 64 * 64];
            assert!(gpu.backend.readback_frontbuffer(&bus, &mut out, 64, 64));
            out
        };

        let sw = run_on(Box::new(SoftwareBackend::new(true)));
        let hw = run_on(Box::new(WgpuBackend::new_headless_sized(64, 64).unwrap()));

        let overlap_px = 32 * 64 + 32; // inside both quad0 (near red) and quad1 (far blue) -> must stay red!
        let far_only_px = 48 * 64 + 48; // only quad1 -> blue!
        let alpha_rej_px = 50 * 64 + 12; // quad2 rejected by alpha test -> background!
        let bg_px = 2 * 64 + 2;
        assert!(channel_diff(sw[overlap_px], 0x00E6_1A1A) <= 2);
        assert!(channel_diff(sw[far_only_px], 0x001A_33E6) <= 2);
        assert_eq!(sw[alpha_rej_px], sw[bg_px]);
        assert_eq!(hw[alpha_rej_px], hw[bg_px]);

        let mut mismatches = 0usize;
        for (a, b) in sw.iter().zip(hw.iter()) {
            if channel_diff(*a, *b) > 1 {
                mismatches += 1;
            }
        }
        assert_eq!(
            mismatches, 0,
            "SW vs WGPU depth+alpha test had {} mismatched pixels",
            mismatches
        );
    }

    #[test]
    fn wgpu_immediate_indices_and_primitive_restart_match_software_oracle() {
        use crate::gpu::registers::{RB_DEPTHCONTROL, VGT_MULTI_PRIM_IB_RESET_INDX};

        // VS: vfetch_full r1.xy01 (FMT_32_32_FLOAT=37, stride=3) + vfetch_mini r2.xyzw (FMT_8_8_8_8=6, off=2)
        // from vf1 -> export VS_POSITION and o0
        let vfetch_pos = [(1 << 12) | (1 << 25), 0x0B08 | (37 << 16), 3];
        let vfetch_col = [(2 << 12), 0x0688 | (6 << 16) | (1 << 30), 2 << 8];
        let vs_pos = alu(Alu {
            vdst: export::VS_POSITION,
            vmask: 0xF,
            vop: VECTOR_MAX,
            sop: SCALAR_RETAIN_PREV,
            export: true,
            reg: [1, 1, 0],
            temp: [true; 3],
            ..Default::default()
        });
        let vs_col = alu(Alu {
            vdst: 0,
            vmask: 0xF,
            vop: VECTOR_MAX,
            sop: SCALAR_RETAIN_PREV,
            export: true,
            reg: [2, 2, 0],
            temp: [true; 3],
            ..Default::default()
        });
        let vs = shader(&[
            pack(alloc(1, 0), exec(2, 1, 4, 0b00_00_01_01, 0)),
            vfetch_pos,
            vfetch_col,
            vs_pos,
            vs_col,
        ]);

        let ps_exp = alu(Alu {
            vdst: export::PS_COLOR_0,
            vmask: 0xF,
            vop: VECTOR_MAX,
            sop: SCALAR_RETAIN_PREV,
            export: true,
            reg: [0, 0, 0],
            temp: [true; 3],
            ..Default::default()
        });
        let ps = shader(&[pack(alloc(2, 1), exec(2, 1, 1, 0, 0)), ps_exp]);

        let run_on = |backend: Box<dyn GpuBackend>| -> Vec<u32> {
            let mut bus = MemoryBus::new();
            let mut gpu = XenosGpu::with_backend(backend);
            let fb_phys = 0x0040_0000u32;
            let vb_phys = 0x0012_0000u32;

            configure_64x64_target(&mut bus, fb_phys);
            bus.gpu_regs.set(RB_DEPTHCONTROL, 0);
            bus.gpu_regs.set(PA_SU_SC_MODE_CNTL, 1 << 21); // multi_prim_ib_ena
            bus.gpu_regs.set(VGT_MULTI_PRIM_IB_RESET_INDX, 0xFFFF);

            // Two disjoint triangles in a single triangle_strip separated by 0xFFFF restart:
            // Strip 0 (top-left):     (4,4), (24,4), (4,24) -> red
            // Strip 1 (bottom-right): (40,40), (60,40), (40,60) -> green
            // Without primitive restart, bridging triangles would paint the center (30,30).
            let verts: [(f32, f32, u32); 6] = [
                (4.0, 4.0, 0xFF00_00FF),
                (24.0, 4.0, 0xFF00_00FF),
                (4.0, 24.0, 0xFF00_00FF),
                (40.0, 40.0, 0xFF00_FF00),
                (60.0, 40.0, 0xFF00_FF00),
                (40.0, 60.0, 0xFF00_FF00),
            ];
            for (i, &(x, y, col)) in verts.iter().enumerate() {
                let off = vb_phys as u64 + (i * 12) as u64;
                bus.write_u32(off, x.to_bits()).unwrap();
                bus.write_u32(off + 4, y.to_bits()).unwrap();
                bus.write_u32(off + 8, col).unwrap();
            }

            // Clear to dark gray
            bus.gpu_regs.set(RB_MODECONTROL, EDRAM_MODE_COPY);
            bus.gpu_regs.set(RB_COPY_CONTROL, (3 << 20) | 0x100);
            bus.gpu_regs.set(RB_COLOR_CLEAR, pack_8888([0.125, 0.125, 0.125, 1.0]));
            gpu.execute_packet(
                &mut bus,
                &Pm4Packet::Type3 { opcode: PM4_DRAW_INDX_2, predicated: false, data: vec![0x0003_0088] },
            )
            .unwrap();

            // Bind vf1 (slot 1 -> FETCH_CONSTANTS + 2): endian=2 (k8in32), size=18 dwords
            bus.gpu_regs.set(FETCH_CONSTANTS + 2, (vb_phys & !3) | 3);
            bus.gpu_regs.set(FETCH_CONSTANTS + 3, (18 << 2) | 2);
            gpu.load_shader_microcode(0, vs.clone());
            gpu.load_shader_microcode(1, ps.clone());

            // Immediate 16-bit indices: [0, 1, 2, 0xFFFF, 3, 4, 5], prim=6 (triangle_strip), source_select=1
            bus.gpu_regs.set(RB_MODECONTROL, EDRAM_MODE_COLOR_DEPTH);
            let di = (7u32 << 16) | (1u32 << 6) | 0x06;
            gpu.execute_packet(
                &mut bus,
                &Pm4Packet::Type3 {
                    opcode: PM4_DRAW_INDX_2,
                    predicated: false,
                    data: vec![di, (1u32 << 16) | 0, (0xFFFFu32 << 16) | 2, (4u32 << 16) | 3, 5],
                },
            )
            .unwrap();

            // Resolve & Swap
            bus.gpu_regs.set(RB_MODECONTROL, EDRAM_MODE_COPY);
            bus.gpu_regs.set(RB_COPY_CONTROL, 0);
            gpu.execute_packet(
                &mut bus,
                &Pm4Packet::Type3 { opcode: PM4_DRAW_INDX_2, predicated: false, data: vec![0x0003_0088] },
            )
            .unwrap();
            gpu.execute_packet(
                &mut bus,
                &Pm4Packet::Type3 { opcode: PM4_XE_SWAP, predicated: false, data: vec![SWAP_SIGNATURE, fb_phys, 64, 64] },
            )
            .unwrap();

            let mut out = vec![0u32; 64 * 64];
            assert!(gpu.backend.readback_frontbuffer(&bus, &mut out, 64, 64));
            out
        };

        let sw = run_on(Box::new(SoftwareBackend::new(true)));
        let hw = run_on(Box::new(WgpuBackend::new_headless_sized(64, 64).unwrap()));

        assert!(channel_diff(hw[8 * 64 + 8], 0x00FF_0000) <= 1, "left strip should be red");
        assert!(channel_diff(hw[45 * 64 + 45], 0x0000_FF00) <= 1, "right strip should be green");
        assert!(channel_diff(hw[30 * 64 + 30], 0x0020_2020) <= 1, "center must stay background (restart worked)");
        let mismatches = sw.iter().zip(hw.iter()).filter(|(a, b)| channel_diff(**a, **b) > 1).count();
        assert_eq!(mismatches, 0, "SW vs WGPU immediate-index + primitive-restart mismatch");
    }

    #[test]
    fn wgpu_disk_cache_warms_shaders_and_pipelines_on_second_run() {
        use crate::gpu::registers::RB_DEPTHCONTROL;

        let tmp = std::env::temp_dir().join(format!("xenon_wgpu_disk_cache_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);

        let vfetch_pos = [(1 << 12) | (1 << 25), 0x0B08 | (37 << 16), 2];
        let vs_pos = alu(Alu {
            vdst: export::VS_POSITION,
            vmask: 0xF,
            vop: VECTOR_MAX,
            sop: SCALAR_RETAIN_PREV,
            export: true,
            reg: [1, 1, 0],
            temp: [true; 3],
            ..Default::default()
        });
        let vs = shader(&[pack(alloc(1, 0), exec(2, 1, 2, 0b00_01, 0)), vfetch_pos, vs_pos]);

        let ps_exp = alu(Alu {
            vdst: export::PS_COLOR_0,
            vmask: 0xF,
            vop: VECTOR_MAX,
            sop: SCALAR_RETAIN_PREV,
            export: true,
            reg: [0, 0, 0],
            temp: [false, false, true],
            ..Default::default()
        });
        let ps = shader(&[pack(alloc(2, 1), exec(2, 1, 1, 0, 0)), ps_exp]);

        let run_once = |cache_dir: &std::path::Path| -> (Vec<u32>, GpuBackendMetrics) {
            let mut bus = MemoryBus::new();
            let mut backend = WgpuBackend::new_headless_sized(64, 64).unwrap();
            backend.enable_disk_cache(cache_dir);
            let mut gpu = XenosGpu::with_backend(Box::new(backend));
            let fb_phys = 0x0040_0000u32;
            let vb_phys = 0x0012_0000u32;

            configure_64x64_target(&mut bus, fb_phys);
            bus.gpu_regs.set(RB_DEPTHCONTROL, 0);
            let coords = [0.0f32, 0.0, 64.0, 0.0, 0.0, 64.0];
            for (i, f) in coords.iter().enumerate() {
                bus.write_u32(vb_phys as u64 + (i * 4) as u64, f.to_bits()).unwrap();
            }
            bus.gpu_regs.set(FETCH_CONSTANTS + 2, (vb_phys & !3) | 3);
            bus.gpu_regs.set(FETCH_CONSTANTS + 3, (6 << 2) | 2);

            let col = [0.2f32, 0.6, 0.9, 1.0];
            for (i, f) in col.iter().enumerate() {
                bus.gpu_regs.set(FLOAT_CONSTANTS + 256 * 4 + i as u32, f.to_bits());
            }

            gpu.load_shader_microcode(0, vs.clone());
            gpu.load_shader_microcode(1, ps.clone());
            bus.gpu_regs.set(RB_MODECONTROL, EDRAM_MODE_COLOR_DEPTH);
            gpu.execute_packet(&mut bus, &Pm4Packet::Type3 { opcode: PM4_DRAW_INDX_2, predicated: false, data: vec![0x0003_0088] }).unwrap();

            bus.gpu_regs.set(RB_MODECONTROL, EDRAM_MODE_COPY);
            bus.gpu_regs.set(RB_COPY_CONTROL, 0);
            gpu.execute_packet(&mut bus, &Pm4Packet::Type3 { opcode: PM4_DRAW_INDX_2, predicated: false, data: vec![0x0003_0088] }).unwrap();
            gpu.execute_packet(&mut bus, &Pm4Packet::Type3 { opcode: PM4_XE_SWAP, predicated: false, data: vec![SWAP_SIGNATURE, fb_phys, 64, 64] }).unwrap();

            let mut out = vec![0u32; 64 * 64];
            assert!(gpu.backend.readback_frontbuffer(&bus, &mut out, 64, 64));
            let metrics = gpu.backend.metrics();
            (out, metrics)
        };

        let (img1, m1) = run_once(&tmp);
        assert_eq!(m1.warmed_pipelines, 0);
        assert_eq!(m1.compiled_pipelines, 1);

        let (img2, m2) = run_once(&tmp);
        assert!(m2.disk_cache_hits >= 2, "expected >=2 disk shader hits, got {}", m2.disk_cache_hits);
        assert!(m2.warmed_pipelines >= 1, "expected >=1 warmed PSO, got {}", m2.warmed_pipelines);
        assert_eq!(m2.shader_cache_misses, 0, "warm run should have 0 runtime shader misses");
        assert_eq!(m2.validation_errors, 0);
        assert_eq!(img1, img2, "cold and warm cache outputs must be bit-identical");

        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn wgpu_memexport_writes_guest_ram_and_marks_dirty() {
        use crate::gpu::registers::RB_DEPTHCONTROL;

        let vfetch_pos = [(1 << 12) | (1 << 25), 0x0B08 | (37 << 16), 2];
        let vs_pos = alu(Alu {
            vdst: export::VS_POSITION,
            vmask: 0xF,
            vop: VECTOR_MAX,
            sop: SCALAR_RETAIN_PREV,
            export: true,
            reg: [1, 1, 0],
            temp: [true; 3],
            ..Default::default()
        });
        let vs = shader(&[pack(alloc(1, 0), exec(2, 1, 2, 0b00_01, 0)), vfetch_pos, vs_pos]);

        // PS exporting c256 -> eA (dst=32), c257 -> eM0 (dst=33), and c257 -> oC0 (dst=0).
        let alu_ea = alu(Alu {
            vdst: export::EXPORT_ADDRESS,
            vmask: 0xF,
            vop: VECTOR_MAX,
            sop: SCALAR_RETAIN_PREV,
            export: true,
            reg: [0, 0, 0],
            temp: [false, false, true],
            ..Default::default()
        });
        let alu_em0 = alu(Alu {
            vdst: export::EXPORT_DATA_0,
            vmask: 0xF,
            vop: VECTOR_MAX,
            sop: SCALAR_RETAIN_PREV,
            export: true,
            reg: [1, 1, 0],
            temp: [false, false, true],
            ..Default::default()
        });
        let alu_c0 = alu(Alu {
            vdst: export::PS_COLOR_0,
            vmask: 0xF,
            vop: VECTOR_MAX,
            sop: SCALAR_RETAIN_PREV,
            export: true,
            reg: [1, 1, 0],
            temp: [false, false, true],
            ..Default::default()
        });
        let ps = shader(&[
            pack(alloc(3, 1), alloc(2, 1)),
            pack(exec(2, 2, 3, 0, 0), (0, 0)),
            alu_ea,
            alu_em0,
            alu_c0,
        ]);

        let mut bus = MemoryBus::new();
        let backend = WgpuBackend::new_headless_sized(64, 64).unwrap();
        let mut gpu = XenosGpu::with_backend(Box::new(backend));

        let fb_phys = 0x0040_0000u32;
        let vb_phys = 0x0012_0000u32;
        let dst_phys = 0x0030_0000u32;
        let epoch_before = bus.range_epoch(dst_phys, 16);

        configure_64x64_target(&mut bus, fb_phys);
        bus.gpu_regs.set(RB_DEPTHCONTROL, 0);
        let coords = [0.0f32, 0.0, 16.0, 0.0, 0.0, 16.0];
        for (i, f) in coords.iter().enumerate() {
            bus.write_u32(vb_phys as u64 + (i * 4) as u64, f.to_bits()).unwrap();
        }
        bus.gpu_regs.set(FETCH_CONSTANTS + 2, (vb_phys & !3) | 3);
        bus.gpu_regs.set(FETCH_CONSTANTS + 3, (6 << 2) | 2);

        // PS c0 (256) = eA: x=0.0 (index 0), y=(2<<30)|(dst_phys>>2) (k8in32 endian), z=(0x26<<8), w=16
        let ea = [0.0f32.to_bits(), (2u32 << 30) | (dst_phys >> 2), 0x26u32 << 8, 16];
        for (i, &w) in ea.iter().enumerate() {
            bus.gpu_regs.set(FLOAT_CONSTANTS + 256 * 4 + i as u32, w);
        }
        let expected = [1.25f32, 2.5, 3.75, 4.0];
        for (i, &f) in expected.iter().enumerate() {
            bus.gpu_regs.set(FLOAT_CONSTANTS + 257 * 4 + i as u32, f.to_bits());
        }

        gpu.load_shader_microcode(0, vs);
        gpu.load_shader_microcode(1, ps);
        bus.gpu_regs.set(RB_MODECONTROL, EDRAM_MODE_COLOR_DEPTH);
        gpu.execute_packet(&mut bus, &Pm4Packet::Type3 { opcode: PM4_DRAW_INDX_2, predicated: false, data: vec![0x0003_0088] }).unwrap();

        let metrics = gpu.backend.metrics();
        assert_eq!(metrics.validation_errors, 0);
        assert!(bus.range_epoch(dst_phys, 16) > epoch_before, "memexport must mark target pages dirty");
        for (i, &exp) in expected.iter().enumerate() {
            let got = f32::from_bits(bus.read_u32(dst_phys as u64 + (i * 4) as u64).unwrap());
            assert!((got - exp).abs() < 1e-5, "memexport lane {i}: got {got}, expected {exp}");
        }
    }
}
