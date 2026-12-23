//! Display presentation abstraction (`DisplaySink`) decoupling the emulator loop from
//! concrete windowing/swapchain implementations (`WgpuPresenter`, `HeadlessDisplaySink`, legacy `GpuDisplay`).

use crate::gpu::tiling::tiled_offset_2d;
use crate::memory::MemoryBus;

/// Abstract display presentation target.
pub trait DisplaySink {
    /// Returns `false` once the host window has been closed.
    fn is_open(&self) -> bool;

    /// Pumps host window/input events without blocking the frame loop.
    fn poll_events(&mut self) {}

    /// Presents a linear host `0x00RRGGBB` framebuffer.
    fn present_xrgb(&mut self, pixels: &[u32], width: u32, height: u32) -> Result<(), String>;

    /// Untiles and presents a guest physical `k_8_8_8_8` frontbuffer (fallback for SW backend).
    fn present_guest_frontbuffer(
        &mut self,
        bus: &MemoryBus,
        frontbuffer_phys: u32,
        width: u32,
        height: u32,
    ) -> Result<(), String> {
        let base = (frontbuffer_phys & 0x1FFF_FFFF) as u64;
        let pitch_aligned = width.next_multiple_of(32);
        let mut linear = vec![0u32; (width * height) as usize];
        for y in 0..height {
            for x in 0..width {
                let tiled = tiled_offset_2d(x, y, pitch_aligned, 2) as u64;
                let raw = bus.read_u32(base + tiled * 4).unwrap_or(0);
                linear[(y * width + x) as usize] = raw & 0x00FF_FFFF;
            }
        }
        self.present_xrgb(&linear, width, height)
    }
}

/// Headless `DisplaySink` retaining the latest presented frame in memory for CI and golden tests.
#[derive(Debug, Default)]
pub struct HeadlessDisplaySink {
    pub width: u32,
    pub height: u32,
    pub pixels: Vec<u32>,
    pub frames_presented: u64,
    open: bool,
}

impl HeadlessDisplaySink {
    pub fn new() -> Self {
        Self {
            width: 0,
            height: 0,
            pixels: Vec::new(),
            frames_presented: 0,
            open: true,
        }
    }

    pub fn close(&mut self) {
        self.open = false;
    }
}

impl DisplaySink for HeadlessDisplaySink {
    fn is_open(&self) -> bool {
        self.open
    }

    fn present_xrgb(&mut self, pixels: &[u32], width: u32, height: u32) -> Result<(), String> {
        let expected = (width as usize).saturating_mul(height as usize);
        if pixels.len() < expected {
            return Err(format!(
                "framebuffer slice too small: got {}, need {} ({}x{})",
                pixels.len(),
                expected,
                width,
                height
            ));
        }
        self.width = width;
        self.height = height;
        self.pixels.clear();
        self.pixels.extend_from_slice(&pixels[..expected]);
        self.frames_presented += 1;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn headless_sink_captures_presented_frames() {
        let mut sink = HeadlessDisplaySink::new();
        assert!(sink.is_open());
        sink.present_xrgb(&[0x0011_2233, 0x0044_5566, 0x0077_8899, 0x00AA_BBCC], 2, 2)
            .unwrap();
        assert_eq!((sink.width, sink.height, sink.frames_presented), (2, 2, 1));
        assert_eq!(sink.pixels[3], 0x00AA_BBCC);
        assert!(sink.present_xrgb(&[0], 2, 2).is_err());
        sink.close();
        assert!(!sink.is_open());
    }
}
