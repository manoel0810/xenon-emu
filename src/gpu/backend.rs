//! Abstract GPU rendering backend trait (`GpuBackend`) separating the Xenos Command Processor
//! from concrete execution backends (`SoftwareBackend` reference oracle, future `WgpuBackend`,
//! and `NullBackend` for headless/CP-only tests).

use crate::gpu::descriptors::DrawInitiator;
use crate::gpu::ucode::ShaderType;
use crate::memory::MemoryBus;

/// Runtime performance and cache telemetry reported by a `GpuBackend`.
#[derive(Debug, Clone, Default)]
pub struct GpuBackendMetrics {
    pub backend_name: String,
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

/// Rendering and resource backend driven by the Xenos Command Processor (`XenosGpu`).
pub trait GpuBackend {
    /// Notified whenever the CP writes a Xenos register (`Type0`, `Type1`, `SET_CONSTANT*`, `REG_RMW`, etc.).
    fn on_register_write(&mut self, _reg: u32, _value: u32) {}

    /// Binds active shader microcode loaded by `IM_LOAD` / `IM_LOAD_IMMEDIATE`.
    fn set_shader(&mut self, stage: ShaderType, hash: u64, words: &[u32]);

    /// Executes a normal geometry draw (`RB_MODECONTROL != kCopy`).
    fn issue_draw(&mut self, bus: &mut MemoryBus, initiator: DrawInitiator, indices: &[u32]);

    /// Executes an EDRAM resolve / clear copy draw (`RB_MODECONTROL == kCopy`).
    fn issue_copy(&mut self, bus: &mut MemoryBus);

    /// Notified when `PM4_XE_SWAP` executes.
    fn issue_swap(&mut self, _bus: &MemoryBus, _frontbuffer_phys: u32, _width: u32, _height: u32) {}

    /// Notified on `PM4_INVALIDATE_STATE`.
    fn invalidate_state(&mut self, _mask: u32) {}

    /// Notified when the host presentation surface is resized.
    fn on_resize(&mut self, _width: u32, _height: u32) {}

    /// Reads back the latest presented frontbuffer into `dst` (host `0x00RRGGBB`) for headless/golden testing.
    fn readback_frontbuffer(&self, _bus: &MemoryBus, _dst: &mut [u32], _width: u32, _height: u32) -> bool {
        false
    }

    /// Returns runtime draw/resolve/shader/timing telemetry for diagnostics and benchmarking.
    fn metrics(&self) -> GpuBackendMetrics {
        GpuBackendMetrics {
            backend_name: "Unknown".into(),
            ..Default::default()
        }
    }
}

/// No-op GPU backend for CP-only unit tests and benchmarks without rasterization.
#[derive(Debug, Default)]
pub struct NullBackend {
    pub register_writes: u64,
    pub shader_loads: u64,
    pub draws: u64,
    pub copies: u64,
    pub swaps: u64,
    pub invalidations: u64,
}

impl GpuBackend for NullBackend {
    fn on_register_write(&mut self, _reg: u32, _value: u32) {
        self.register_writes += 1;
    }

    fn set_shader(&mut self, _stage: ShaderType, _hash: u64, _words: &[u32]) {
        self.shader_loads += 1;
    }

    fn issue_draw(&mut self, _bus: &mut MemoryBus, _initiator: DrawInitiator, _indices: &[u32]) {
        self.draws += 1;
    }

    fn issue_copy(&mut self, _bus: &mut MemoryBus) {
        self.copies += 1;
    }

    fn issue_swap(&mut self, _bus: &MemoryBus, _frontbuffer_phys: u32, _width: u32, _height: u32) {
        self.swaps += 1;
    }

    fn invalidate_state(&mut self, _mask: u32) {
        self.invalidations += 1;
    }
}
