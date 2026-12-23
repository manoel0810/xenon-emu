//! Hardware-accelerated `wgpu` GPU backend:
//! - Fase 1: `wgpu` device/swapchain presenter, clears, `XE_SWAP`/`FETCH_00` tracking, readback.
//! - Fase 2: Xenos microcode IR (`shader_ir`) -> WGSL translator (`wgsl`), cached `ShaderModule`s
//!   and `RenderPipeline`s, pull-model vertex fetch, GPU-side `RECTLIST` expansion (zero CPU
//!   shader interpretation in `WgpuBackend::issue_draw`).

pub mod presenter;
pub mod shader_ir;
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
    PA_SU_SC_MODE_CNTL, PA_SU_VTX_CNTL, RB_COLOR_CLEAR, RB_COPY_CONTROL, RB_SURFACE_INFO,
};
use crate::gpu::sw::edram::{scissor, unpack_8888};
use crate::gpu::ucode::ShaderType;
use crate::gpu::{XENOS_HEIGHT, XENOS_WIDTH};
use crate::memory::MemoryBus;

pub use presenter::WgpuPresenter;
pub use shader_ir::XenosShaderIr;
pub use wgsl::{translate_to_wgsl, TranslatedWgsl, XenonSysConstants, MAX_WGSL_INTERPOLATORS};

/// Maximum vertex-buffer dwords copied per `vfetch` slot in Phase 2 (1 MiB per slot).
const MAX_VFETCH_DWORDS_PER_SLOT: usize = 1 << 18;
/// Sentinel hash for the fallback solid-color fragment shader when no guest PS is bound.
const FALLBACK_PS_HASH: u64 = 0;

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
        let required_limits =
            wgpu::Limits::downlevel_defaults().using_resolution(adapter.limits());
        let (device, queue) = pollster::block_on(adapter.request_device(
            &wgpu::DeviceDescriptor {
                label: Some("xenon_wgpu_device"),
                required_features: wgpu::Features::empty(),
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
    frontbuffer_tex: wgpu::Texture,
    frontbuffer_view: wgpu::TextureView,
    presenter: Option<WgpuPresenter>,
    bind_group_layout: wgpu::BindGroupLayout,
    pipeline_layout: wgpu::PipelineLayout,
    sys_buf: wgpu::Buffer,
    float_buf: wgpu::Buffer,
    vfetch_meta_buf: wgpu::Buffer,
    vfetch_data_buf: wgpu::Buffer,
    vfetch_data_cap_bytes: u64,
    draw_indices_buf: wgpu::Buffer,
    draw_indices_cap_bytes: u64,
    bind_group: Option<wgpu::BindGroup>,
    ir_cache: HashMap<(ShaderType, u64), XenosShaderIr>,
    module_cache: HashMap<(ShaderType, u64, usize), Arc<wgpu::ShaderModule>>,
    pipeline_cache: HashMap<(u64, u64, usize), wgpu::RenderPipeline>,
    vertex_shader: (u64, Vec<u32>),
    pixel_shader: (u64, Vec<u32>),
    has_resolved: bool,
    pub last_swap: Option<SwapMetadata>,
    pub draws: u64,
    pub copies: u64,
    pub swaps: u64,
    pub compiled_shaders: u64,
    pub compiled_pipelines: u64,
    pub shader_cache_hits: u64,
    pub shader_cache_misses: u64,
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

        let pipeline_layout = ctx
            .device
            .create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
                label: Some("xenon_shader_pipeline_layout"),
                bind_group_layouts: &[&bind_group_layout],
                push_constant_ranges: &[],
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

        Self {
            ctx,
            width,
            height,
            render_target,
            render_target_view,
            frontbuffer_tex,
            frontbuffer_view,
            presenter,
            bind_group_layout,
            pipeline_layout,
            sys_buf,
            float_buf,
            vfetch_meta_buf,
            vfetch_data_buf,
            vfetch_data_cap_bytes,
            draw_indices_buf,
            draw_indices_cap_bytes,
            bind_group: None,
            ir_cache: HashMap::new(),
            module_cache: HashMap::new(),
            pipeline_cache: HashMap::new(),
            vertex_shader: (0, Vec::new()),
            pixel_shader: (0, Vec::new()),
            has_resolved: false,
            last_swap: None,
            draws: 0,
            copies: 0,
            swaps: 0,
            compiled_shaders: 0,
            compiled_pipelines: 0,
            shader_cache_hits: 0,
            shader_cache_misses: 0,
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
        let (fb, fb_view) = create_color_texture(&self.ctx.device, "xenon_frontbuffer", w, h);
        self.render_target = rt;
        self.render_target_view = rt_view;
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

    /// Copies the GPU render target directly to the GPU frontbuffer texture (zero CPU readback).
    fn copy_rt_to_frontbuffer(&mut self) {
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
                origin: wgpu::Origin3d::ZERO,
                aspect: wgpu::TextureAspect::All,
            },
            wgpu::TexelCopyTextureInfo {
                texture: &self.frontbuffer_tex,
                mip_level: 0,
                origin: wgpu::Origin3d::ZERO,
                aspect: wgpu::TextureAspect::All,
            },
            wgpu::Extent3d {
                width: self.width,
                height: self.height,
                depth_or_array_layers: 1,
            },
        );
        self.ctx.queue.submit(std::iter::once(encoder.finish()));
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

        let wgsl_src = if let Some(shader_ir) = ir {
            translate_to_wgsl(shader_ir, interp_count).wgsl
        } else {
            // Fallback fragment shader when a draw has no guest pixel shader bound.
            fallback_ps_wgsl(interp_count)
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
        vs_hash: u64,
        vs_ir: &XenosShaderIr,
        ps_hash: u64,
        ps_ir: Option<&XenosShaderIr>,
        interp_count: usize,
    ) -> bool {
        let key = (vs_hash, ps_hash, interp_count);
        if self.pipeline_cache.contains_key(&key) {
            return true;
        }

        let Some(vs_mod) =
            self.get_or_compile_module(ShaderType::Vertex, vs_hash, interp_count, Some(vs_ir))
        else {
            return false;
        };
        let Some(ps_mod) =
            self.get_or_compile_module(ShaderType::Pixel, ps_hash, interp_count, ps_ir)
        else {
            return false;
        };

        let label = format!("xenon_pso_{vs_hash:016x}_{ps_hash:016x}_i{interp_count}");
        let t0 = std::time::Instant::now();
        self.ctx.device.push_error_scope(wgpu::ErrorFilter::Validation);
        let pipeline = self
            .ctx
            .device
            .create_render_pipeline(&wgpu::RenderPipelineDescriptor {
                label: Some(&label),
                layout: Some(&self.pipeline_layout),
                vertex: wgpu::VertexState {
                    module: &vs_mod,
                    entry_point: Some("vs_main"),
                    buffers: &[],
                    compilation_options: wgpu::PipelineCompilationOptions::default(),
                },
                primitive: wgpu::PrimitiveState {
                    topology: wgpu::PrimitiveTopology::TriangleList,
                    cull_mode: None,
                    ..Default::default()
                },
                depth_stencil: None,
                multisample: wgpu::MultisampleState::default(),
                fragment: Some(wgpu::FragmentState {
                    module: &ps_mod,
                    entry_point: Some("fs_main"),
                    targets: &[Some(wgpu::ColorTargetState {
                        format: wgpu::TextureFormat::Rgba8Unorm,
                        blend: None,
                        write_mask: wgpu::ColorWrites::ALL,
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
        self.shader_compile_time_ms += t0.elapsed().as_secs_f64() * 1000.0;
        self.compiled_pipelines += 1;
        self.pipeline_cache.insert(key, pipeline);
        true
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
        if !matches!(initiator.prim_type, 0x04 | 0x05 | 0x06 | 0x08 | 0x0D) {
            return;
        }
        if self.vertex_shader.1.is_empty() || indices.is_empty() {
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

        let (ps_hash, ps_ir) = if self.pixel_shader.1.is_empty() {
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

        let interp_count = vs_ir
            .interpolator_count
            .max(ps_ir.as_ref().map_or(0, |p| p.interpolator_count))
            .min(MAX_WGSL_INTERPOLATORS);

        let (gpu_indices, draw_vertex_count, is_rectlist) =
            build_gpu_indices(initiator.prim_type, indices);
        if draw_vertex_count == 0 || gpu_indices.is_empty() {
            return;
        }

        let (sx0, sy0, sx1, sy1) = scissor(bus);
        let sc_x = sx0.clamp(0, self.width as i32) as u32;
        let sc_y = sy0.clamp(0, self.height as i32) as u32;
        let sc_w = (sx1.clamp(0, self.width as i32) as u32).saturating_sub(sc_x);
        let sc_h = (sy1.clamp(0, self.height as i32) as u32).saturating_sub(sc_y);
        if sc_w == 0 || sc_h == 0 {
            return;
        }

        if !self.get_or_compile_pipeline(vs_hash, &vs_ir, ps_hash, ps_ir.as_ref(), interp_count) {
            return;
        }

        // 1. Populate & upload XenonSysConstants (@binding(0)) and float_consts (@binding(1)).
        let r = |idx: u32| bus.gpu_regs.get(idx);
        let rf = |idx: u32| f32::from_bits(r(idx));
        let win_off = r(PA_SC_WINDOW_OFFSET);
        let win_x = (((win_off << 17) as i32) >> 17) as f32;
        let win_y = ((((win_off >> 16) << 17) as i32) >> 17) as f32;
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
                r(PA_SU_SC_MODE_CNTL),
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
                self.width as f32,
                self.height as f32,
            ],
            window_offset: [win_x, win_y, 0.0, 0.0],
            flags: [u32::from(is_rectlist), 0, 0, 0],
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

        self.ensure_bind_group();
        let pso_key = (vs_hash, ps_hash, interp_count);
        let Some(pipeline) = self.pipeline_cache.get(&pso_key) else {
            return;
        };
        let Some(bind_group) = self.bind_group.as_ref() else {
            return;
        };

        let mut encoder = self
            .ctx
            .device
            .create_command_encoder(&wgpu::CommandEncoderDescriptor {
                label: Some("xenon_phase2_draw_encoder"),
            });
        {
            let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                label: Some("xenon_phase2_draw_pass"),
                color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                    view: &self.render_target_view,
                    resolve_target: None,
                    ops: wgpu::Operations {
                        load: wgpu::LoadOp::Load,
                        store: wgpu::StoreOp::Store,
                    },
                })],
                depth_stencil_attachment: None,
                timestamp_writes: None,
                occlusion_query_set: None,
            });
            pass.set_pipeline(pipeline);
            pass.set_scissor_rect(sc_x, sc_y, sc_w, sc_h);
            pass.set_bind_group(0, bind_group, &[]);
            pass.draw(0..draw_vertex_count, 0..1);
        }
        self.ctx.queue.submit(std::iter::once(encoder.finish()));
        self.draws += 1;
        self.draw_time_ms += t0.elapsed().as_secs_f64() * 1000.0;
    }

    fn issue_copy(&mut self, bus: &mut MemoryBus) {
        let t0 = std::time::Instant::now();
        let copy_control = bus.gpu_regs.get(RB_COPY_CONTROL);
        let color_clear = copy_control & 0x100 != 0;
        let command = (copy_control >> 20) & 3;
        const COPY_COMMAND_NULL: u32 = 3;

        if command != COPY_COMMAND_NULL {
            self.copy_rt_to_frontbuffer();
        }
        if color_clear {
            let rgba = unpack_8888(bus.gpu_regs.get(RB_COLOR_CLEAR));
            self.clear_color(rgba);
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
            validation_errors: self.validation_errors,
            draw_time_ms: self.draw_time_ms,
            copy_time_ms: self.copy_time_ms,
            swap_time_ms: self.swap_time_ms,
            shader_compile_time_ms: self.shader_compile_time_ms,
        }
    }
}

fn build_gpu_indices(prim_type: u32, indices: &[u32]) -> (Vec<u32>, u32, bool) {
    match prim_type {
        // kTriangleList
        0x04 => {
            let n = (indices.len() / 3) * 3;
            (indices[..n].to_vec(), n as u32, false)
        }
        // kTriangleFan
        0x05 => {
            if indices.len() < 3 {
                return (Vec::new(), 0, false);
            }
            let mut out = Vec::with_capacity((indices.len() - 2) * 3);
            for i in 1..indices.len() - 1 {
                out.push(indices[0]);
                out.push(indices[i]);
                out.push(indices[i + 1]);
            }
            let n = out.len() as u32;
            (out, n, false)
        }
        // kTriangleStrip
        0x06 => {
            if indices.len() < 3 {
                return (Vec::new(), 0, false);
            }
            let mut out = Vec::with_capacity((indices.len() - 2) * 3);
            for i in 0..indices.len() - 2 {
                if i % 2 == 0 {
                    out.push(indices[i]);
                    out.push(indices[i + 1]);
                    out.push(indices[i + 2]);
                } else {
                    out.push(indices[i + 1]);
                    out.push(indices[i]);
                    out.push(indices[i + 2]);
                }
            }
            let n = out.len() as u32;
            (out, n, false)
        }
        // kRectangleList: pass 3 indices per rect; WGSL vs_main expands 6 vertices with diagonal mirroring.
        0x08 => {
            let rects = indices.len() / 3;
            (indices[..rects * 3].to_vec(), (rects * 6) as u32, true)
        }
        // kQuadList
        0x0D => {
            let mut out = Vec::with_capacity((indices.len() / 4) * 6);
            for q in indices.as_chunks::<4>().0 {
                out.extend_from_slice(&[q[0], q[1], q[2], q[0], q[2], q[3]]);
            }
            let n = out.len() as u32;
            (out, n, false)
        }
        _ => (Vec::new(), 0, false),
    }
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
}
