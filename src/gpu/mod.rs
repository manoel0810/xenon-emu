pub mod backend;
pub mod descriptors;
pub mod display;
pub mod draw_log;
pub mod font;
pub mod hw;
pub mod pm4;
pub mod present;
pub mod register_file;
pub mod registers;
pub mod ring_buffer;
pub mod shader_exec;
pub mod shader_log;
pub mod sw;
pub mod tiling;
pub mod trace;
pub mod ucode;
pub mod ucode_disasm;
#[cfg(test)]
pub(crate) mod ucode_test;
pub mod xenos;

// Backwards-compatible module re-exports for the software reference oracle moved under `gpu::sw`.
pub use sw::{edram, primitive, rasterizer, shader_env, shader_interp, texture};

pub use backend::{GpuBackend, GpuBackendMetrics, NullBackend};
pub use display::{
    BufferSource, ColorSwizzle, DisplayMode, GpuDisplay, UntileMode, ViewMode, DISPLAY_HEIGHT,
    DISPLAY_WIDTH,
};
pub use hw::{WgpuBackend, WgpuContext, WgpuPresenter};
pub use pm4::{build_type0, build_type3, Pm4Packet};
pub use present::{
    analyze_xrgb_frame, capture_backend_frame, save_xrgb_image, DisplaySink, FrameStats,
    HeadlessDisplaySink,
};
pub use rasterizer::{blend_pixel, rasterize_rounded_card};
pub use ring_buffer::RingBuffer;
pub use sw::SoftwareBackend;
pub use texture::{Texture, TextureAtlas};
pub use xenos::{XenosGpu, XENOS_HEIGHT, XENOS_WIDTH};
