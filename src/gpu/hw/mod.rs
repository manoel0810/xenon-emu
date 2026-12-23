//! Hardware-accelerated `wgpu` GPU backend (Fase 1: minimal presentation, clear, `RECTLIST`,
//! `XE_SWAP`/`FETCH_00` tracking, and headless readback validated against `SoftwareBackend`).

pub mod presenter;

use std::borrow::Cow;
use std::collections::HashMap;
use std::sync::Arc;

use bytemuck::{Pod, Zeroable};

use crate::gpu::backend::GpuBackend;
use crate::gpu::descriptors::{DrawInitiator, TextureFetchConstant};
use crate::gpu::registers::{
    FETCH_CONSTANTS, RB_COLOR_CLEAR, RB_COPY_CONTROL, RB_SURFACE_INFO,
};
use crate::gpu::sw::edram::{scissor, unpack_8888};
use crate::gpu::sw::primitive::{assemble_primitives, clip_position, clip_triangle, project, Vertex};
use crate::gpu::sw::shader_env::GpuShaderEnv;
use crate::gpu::sw::shader_interp::{ShaderCache, ShaderState};
use crate::gpu::sw::texture::GpuTextureSampler;
use crate::gpu::ucode::ShaderType;
use crate::gpu::{XENOS_HEIGHT, XENOS_WIDTH};
use crate::memory::MemoryBus;

pub use presenter::WgpuPresenter;

const PASSTHROUGH_WGSL: &str = r#"
struct VsIn {
    @location(0) pos: vec4<f32>,
    @location(1) color: vec4<f32>,
};

struct VsOut {
    @builtin(position) pos: vec4<f32>,
    @location(0) color: vec4<f32>,
};

@vertex
fn vs_main(v: VsIn) -> VsOut {
    var out: VsOut;
    out.pos = v.pos;
    out.color = v.color;
    return out;
}

@fragment
fn fs_main(in: VsOut) -> @location(0) vec4<f32> {
    return in.color;
}
"#;

#[repr(C)]
#[derive(Debug, Clone, Copy, Pod, Zeroable)]
struct SimpleVertex {
    /// NDC coordinates `(x, y, z, 1.0)` in `wgpu` clip space (`x: -1..1`, `y: -1..1` top=+1).
    pos: [f32; 4],
    /// Linear RGBA color `[0..1]`.
    color: [f32; 4],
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
        let (device, queue) = pollster::block_on(adapter.request_device(
            &wgpu::DeviceDescriptor {
                label: Some("xenon_wgpu_device"),
                required_features: wgpu::Features::empty(),
                required_limits: wgpu::Limits::downlevel_webgl2_defaults()
                    .using_resolution(adapter.limits()),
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

/// Phase-1 `wgpu` GPU backend implementing `GpuBackend`.
///
/// Renders clears and `RECTLIST`/triangle draws onto a GPU-resident `Rgba8Unorm` render target,
/// resolves to a GPU-resident frontbuffer texture on `issue_copy`, presents directly to an
/// attached `WgpuPresenter` on `issue_swap` (zero CPU pixel copy), and supports synchronous
/// headless readback for differential golden tests against `SoftwareBackend`.
pub struct WgpuBackend {
    ctx: WgpuContext,
    width: u32,
    height: u32,
    render_target: wgpu::Texture,
    render_target_view: wgpu::TextureView,
    frontbuffer_tex: wgpu::Texture,
    frontbuffer_view: wgpu::TextureView,
    pipeline: wgpu::RenderPipeline,
    presenter: Option<WgpuPresenter>,
    shader_cache: ShaderCache,
    vertex_shader: (u64, Vec<u32>),
    pixel_shader: (u64, Vec<u32>),
    has_resolved: bool,
    pub last_swap: Option<SwapMetadata>,
    pub draws: u64,
    pub copies: u64,
    pub swaps: u64,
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

        let shader = ctx.device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("xenon_phase1_passthrough"),
            source: wgpu::ShaderSource::Wgsl(Cow::Borrowed(PASSTHROUGH_WGSL)),
        });
        let layout = ctx
            .device
            .create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
                label: Some("xenon_phase1_layout"),
                bind_group_layouts: &[],
                push_constant_ranges: &[],
            });
        let pipeline = ctx
            .device
            .create_render_pipeline(&wgpu::RenderPipelineDescriptor {
                label: Some("xenon_phase1_pipeline"),
                layout: Some(&layout),
                vertex: wgpu::VertexState {
                    module: &shader,
                    entry_point: Some("vs_main"),
                    buffers: &[wgpu::VertexBufferLayout {
                        array_stride: std::mem::size_of::<SimpleVertex>() as wgpu::BufferAddress,
                        step_mode: wgpu::VertexStepMode::Vertex,
                        attributes: &[
                            wgpu::VertexAttribute {
                                format: wgpu::VertexFormat::Float32x4,
                                offset: 0,
                                shader_location: 0,
                            },
                            wgpu::VertexAttribute {
                                format: wgpu::VertexFormat::Float32x4,
                                offset: 16,
                                shader_location: 1,
                            },
                        ],
                    }],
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
                    module: &shader,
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

        Self {
            ctx,
            width,
            height,
            render_target,
            render_target_view,
            frontbuffer_tex,
            frontbuffer_view,
            pipeline,
            presenter,
            shader_cache: ShaderCache::new(),
            vertex_shader: (0, Vec::new()),
            pixel_shader: (0, Vec::new()),
            has_resolved: false,
            last_swap: None,
            draws: 0,
            copies: 0,
            swaps: 0,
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

    /// Evaluates a vertex's solid/interpolated color for Phase 1's fixed WGSL fragment pipeline
    /// (until Phase 2's full Xenos `ucode.rs` -> WGSL shader translator replaces this step).
    fn eval_phase1_vertex_color(&mut self, bus: &MemoryBus, v: &Vertex) -> [f32; 4] {
        let (ps_hash, ps_words) = (&self.pixel_shader.0, &self.pixel_shader.1);
        if ps_words.is_empty() {
            return v.interpolators[0].unwrap_or([1.0, 1.0, 1.0, 1.0]);
        }
        let mut sampler = GpuTextureSampler::new(bus);
        let env = GpuShaderEnv {
            bus,
            sampler: &mut sampler,
        };
        let ps_bound = self
            .shader_cache
            .get_or_compile(ShaderType::Pixel, *ps_hash, ps_words, &env);
        let mut state = ShaderState::default();
        for (i, interp) in v.interpolators.iter().enumerate() {
            if let Some(val) = interp {
                state.r[i] = *val;
            }
        }
        let mut run_sampler = GpuTextureSampler::new(bus);
        let mut run_env = GpuShaderEnv {
            bus,
            sampler: &mut run_sampler,
        };
        if ps_bound.compiled.run(&mut state, &mut run_env).is_ok()
            && let Some(c) = state.exports.colors[0]
        {
            return c.map(|x| x.clamp(0.0, 1.0));
        }
        v.interpolators[0].unwrap_or([1.0, 1.0, 1.0, 1.0])
    }
}

impl GpuBackend for WgpuBackend {
    fn set_shader(&mut self, stage: ShaderType, hash: u64, words: &[u32]) {
        self.shader_cache.predecode(stage, hash, words);
        match stage {
            ShaderType::Vertex => self.vertex_shader = (hash, words.to_vec()),
            ShaderType::Pixel => self.pixel_shader = (hash, words.to_vec()),
        }
    }

    fn issue_draw(&mut self, bus: &mut MemoryBus, initiator: DrawInitiator, indices: &[u32]) {
        if !matches!(initiator.prim_type, 0x04 | 0x05 | 0x06 | 0x08 | 0x0D) {
            return;
        }
        if self.vertex_shader.1.is_empty() {
            return;
        }

        // Shade unique vertex indices (Phase 2 will move vertex fetch + VS execution to WGSL).
        let vertices: Vec<Vertex> = {
            let mut sampler = GpuTextureSampler::new(bus);
            let env = GpuShaderEnv {
                bus,
                sampler: &mut sampler,
            };
            let (vs_hash, vs_words) = &self.vertex_shader;
            let vs_bound = self
                .shader_cache
                .get_or_compile(ShaderType::Vertex, *vs_hash, vs_words, &env);
            let mut shaded: HashMap<u32, Vertex> = HashMap::new();
            let mut run_sampler = GpuTextureSampler::new(bus);
            indices
                .iter()
                .map(|&index| {
                    shaded
                        .entry(index)
                        .or_insert_with(|| {
                            let mut vs = ShaderState::default();
                            vs.r[0][0] = index as f32;
                            let mut run_env = GpuShaderEnv {
                                bus,
                                sampler: &mut run_sampler,
                            };
                            let _ = vs_bound.compiled.run(&mut vs, &mut run_env);
                            Vertex {
                                position: clip_position(
                                    bus,
                                    vs.exports.position.unwrap_or([0.0, 0.0, 0.0, 1.0]),
                                ),
                                interpolators: vs.exports.interpolators,
                            }
                        })
                        .clone()
                })
                .collect()
        };

        let mut gpu_verts: Vec<SimpleVertex> = Vec::new();
        let w_f = self.width as f32;
        let h_f = self.height as f32;
        for tri in assemble_primitives(initiator.prim_type, &vertices) {
            let clipped = clip_triangle(bus, &tri);
            let projected: Vec<_> = clipped.iter().map(|v| project(bus, v)).collect();
            let colors: Vec<[f32; 4]> = clipped
                .iter()
                .map(|v| self.eval_phase1_vertex_color(bus, v))
                .collect();
            for i in 1..projected.len().saturating_sub(1) {
                for &idx in &[0, i, i + 1] {
                    let sv = &projected[idx];
                    // Convert Xenos screen space (x: 0..W, y: 0..H top-down) to wgpu NDC (x: -1..1, y: +1..-1).
                    let ndc_x = (sv.x / w_f) * 2.0 - 1.0;
                    let ndc_y = 1.0 - (sv.y / h_f) * 2.0;
                    let ndc_z = sv.z.clamp(0.0, 1.0);
                    gpu_verts.push(SimpleVertex {
                        pos: [ndc_x, ndc_y, ndc_z, 1.0],
                        color: colors[idx],
                    });
                }
            }
        }
        if gpu_verts.is_empty() {
            return;
        }

        let vb_bytes = bytemuck::cast_slice(&gpu_verts);
        let vb = self.ctx.device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("xenon_phase1_vb"),
            size: vb_bytes.len() as u64,
            usage: wgpu::BufferUsages::VERTEX | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        self.ctx.queue.write_buffer(&vb, 0, vb_bytes);

        let (sx0, sy0, sx1, sy1) = scissor(bus);
        let sc_x = sx0.clamp(0, self.width as i32) as u32;
        let sc_y = sy0.clamp(0, self.height as i32) as u32;
        let sc_w = (sx1.clamp(0, self.width as i32) as u32).saturating_sub(sc_x);
        let sc_h = (sy1.clamp(0, self.height as i32) as u32).saturating_sub(sc_y);
        if sc_w == 0 || sc_h == 0 {
            return;
        }

        let mut encoder = self
            .ctx
            .device
            .create_command_encoder(&wgpu::CommandEncoderDescriptor {
                label: Some("xenon_phase1_draw_encoder"),
            });
        {
            let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                label: Some("xenon_phase1_draw_pass"),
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
            pass.set_pipeline(&self.pipeline);
            pass.set_scissor_rect(sc_x, sc_y, sc_w, sc_h);
            pass.set_vertex_buffer(0, vb.slice(..));
            pass.draw(0..gpu_verts.len() as u32, 0..1);
        }
        self.ctx.queue.submit(std::iter::once(encoder.finish()));
        self.draws += 1;
    }

    fn issue_copy(&mut self, bus: &mut MemoryBus) {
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
    }

    fn issue_swap(&mut self, bus: &MemoryBus, frontbuffer_phys: u32, width: u32, height: u32) {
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
}
