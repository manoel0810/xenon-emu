//! ETAPA 2: Xenos command processor state, GPU backend selection (`XENON_GPU=sw|wgpu`),
//! and primary ring buffer.

use xenon_emu::diag::{self, GpuBackendKind};
use xenon_emu::gpu::{RingBuffer, WgpuBackend, XenosGpu};

use crate::ui::wgpu_window::WgpuWindow;

/// Returns the primary ring buffer (re-bound by the frame loop once the guest initializes its own),
/// the `XenosGpu` command processor, and an optional `WgpuWindow` when `XENON_GPU=wgpu` is active
/// in windowed mode.
pub fn setup(is_metro: bool) -> (RingBuffer, XenosGpu, Option<WgpuWindow>) {
    println!("\n>>> [ETAPA 2] ATI Xenos GPU Command Processor (CP) & Primary Ring Buffer <<<");

    let ring_base: u64 = if is_metro { 0x9010_4000 } else { 0x1000_0000 };
    let ring_size: usize = 64 * 1024; // 64 KB Primary Ring Buffer
    let ring_buffer = RingBuffer::new(ring_base, ring_size);
    println!(
        "[+] Initialized Xenos Primary Ring Buffer at 0x{:08X} (Size: {} KB)",
        ring_base,
        ring_size / 1024
    );

    let cfg = diag::config();
    match cfg.gpu_backend {
        GpuBackendKind::Software => {
            println!("[+] GPU Backend: SoftwareBackend (CPU reference oracle)");
            (ring_buffer, XenosGpu::new(), None)
        }
        GpuBackendKind::Wgpu => {
            if !cfg.headless {
                let win_title = if is_metro {
                    "Xenon-Emu [wgpu]: Xbox 360 Metro Dashboard [17559]"
                } else {
                    "Xenon-Emu [wgpu]: Xbox 360 Blades Dashboard [4532]"
                };
                match WgpuWindow::open(win_title) {
                    Ok((window, backend)) => {
                        let (adapter, api) = backend.adapter_info();
                        println!(
                            "[+] GPU Backend: WgpuBackend ({}, {}) + winit 1280x720 swapchain",
                            adapter, api
                        );
                        return (ring_buffer, XenosGpu::with_backend(Box::new(backend)), Some(window));
                    }
                    Err(e) => {
                        println!("[!] WgpuWindow open failed ({}); falling back to headless wgpu.", e);
                    }
                }
            }
            match WgpuBackend::new_headless() {
                Ok(mut backend) => {
                    if let Some(dir) = diag::config().shader_cache_dir.as_deref() {
                        backend.enable_disk_cache(std::path::Path::new(dir));
                    }
                    let (adapter, api) = backend.adapter_info();
                    println!("[+] GPU Backend: WgpuBackend headless ({}, {})", adapter, api);
                    (ring_buffer, XenosGpu::with_backend(Box::new(backend)), None)
                }
                Err(e) => {
                    println!("[!] WgpuBackend unavailable ({}); falling back to SoftwareBackend.", e);
                    (ring_buffer, XenosGpu::new(), None)
                }
            }
        }
    }
}
