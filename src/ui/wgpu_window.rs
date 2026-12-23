//! `winit` + `wgpu` hardware-accelerated presentation window (Fase 1).
//!
//! Uses `winit 0.30` with `EventLoopExtPumpEvents::pump_app_events` so the emulator's frame loop
//! can pump window events without blocking, while `WgpuBackend` presents the GPU-resident
//! frontbuffer directly onto the swapchain at 60 FPS with zero CPU 1280×720 copy.

use std::sync::Arc;
use std::time::Duration;

use winit::application::ApplicationHandler;
use winit::dpi::LogicalSize;
use winit::event::{ElementState, WindowEvent};
use winit::event_loop::{ActiveEventLoop, EventLoop};
use winit::keyboard::{KeyCode, PhysicalKey};
use winit::platform::pump_events::EventLoopExtPumpEvents;
use winit::window::{Window, WindowAttributes, WindowId};

use xenon_emu::gpu::hw::{WgpuBackend, WgpuContext, WgpuPresenter};
use xenon_emu::gpu::{DISPLAY_HEIGHT, DISPLAY_WIDTH};

struct WindowState {
    title: String,
    window: Option<Arc<Window>>,
    open: bool,
    pending_resize: Option<(u32, u32)>,
    pending_capture: bool,
}

impl ApplicationHandler for WindowState {
    fn resumed(&mut self, event_loop: &ActiveEventLoop) {
        if self.window.is_none() {
            let attrs = WindowAttributes::default()
                .with_title(self.title.clone())
                .with_inner_size(LogicalSize::new(DISPLAY_WIDTH as f64, DISPLAY_HEIGHT as f64));
            if let Ok(win) = event_loop.create_window(attrs) {
                self.window = Some(Arc::new(win));
            }
        }
    }

    fn window_event(
        &mut self,
        _event_loop: &ActiveEventLoop,
        _window_id: WindowId,
        event: WindowEvent,
    ) {
        match event {
            WindowEvent::CloseRequested => {
                self.open = false;
            }
            WindowEvent::Resized(size) if size.width > 0 && size.height > 0 => {
                self.pending_resize = Some((size.width, size.height));
            }
            WindowEvent::KeyboardInput { event, .. }
                if event.state == ElementState::Pressed
                    && !event.repeat
                    && event.physical_key == PhysicalKey::Code(KeyCode::F12) =>
            {
                self.pending_capture = true;
            }
            _ => {}
        }
    }
}

/// Manages a `winit` OS window wired to a `WgpuBackend` swapchain presenter.
pub struct WgpuWindow {
    event_loop: EventLoop<()>,
    state: WindowState,
}

impl WgpuWindow {
    /// Opens a 1280×720 `winit` window and returns `(WgpuWindow, WgpuBackend)` sharing one
    /// hardware `wgpu::Device` / `wgpu::Surface` so `XE_SWAP` presents directly on the GPU.
    pub fn open(title: &str) -> Result<(Self, WgpuBackend), String> {
        let mut event_loop = EventLoop::new().map_err(|e| format!("winit EventLoop failed: {e}"))?;
        let mut state = WindowState {
            title: title.to_string(),
            window: None,
            open: true,
            pending_resize: None,
            pending_capture: false,
        };
        // Pump once so `ApplicationHandler::resumed` creates the native window.
        let _ = event_loop.pump_app_events(Some(Duration::ZERO), &mut state);
        let window = state
            .window
            .clone()
            .ok_or_else(|| "winit did not create window during initial resume".to_string())?;

        let instance = wgpu::Instance::new(&wgpu::InstanceDescriptor {
            backends: wgpu::Backends::all(),
            ..Default::default()
        });
        let surface = instance
            .create_surface(Arc::clone(&window))
            .map_err(|e| format!("wgpu create_surface failed: {e}"))?;
        let ctx = WgpuContext::new_with_instance(instance, Some(&surface))?;
        let size = window.inner_size();
        let w = size.width.max(1);
        let h = size.height.max(1);
        let presenter = WgpuPresenter::new(
            Arc::clone(&ctx.device),
            Arc::clone(&ctx.queue),
            &ctx.adapter,
            surface,
            w,
            h,
        )?;
        let mut backend = WgpuBackend::from_context(
            ctx,
            DISPLAY_WIDTH as u32,
            DISPLAY_HEIGHT as u32,
            Some(presenter),
        );
        if let Some(dir) = xenon_emu::diag::config().shader_cache_dir.as_deref() {
            backend.enable_disk_cache(std::path::Path::new(dir));
        }
        Ok((Self { event_loop, state }, backend))
    }

    pub fn is_open(&self) -> bool {
        self.state.open
    }

    /// Pumps pending OS window events non-blockingly and returns any resize `(w, h)`.
    pub fn poll_events(&mut self) -> Option<(u32, u32)> {
        let _ = self
            .event_loop
            .pump_app_events(Some(Duration::ZERO), &mut self.state);
        self.state.pending_resize.take()
    }

    /// Returns `true` once per `F12` keypress requesting a live GPU screenshot.
    pub fn take_capture_request(&mut self) -> bool {
        std::mem::take(&mut self.state.pending_capture)
    }
}
