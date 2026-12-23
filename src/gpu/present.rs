//! Display presentation abstraction (`DisplaySink`) decoupling the emulator loop from
//! concrete windowing/swapchain implementations (`WgpuPresenter`, `HeadlessDisplaySink`, legacy `GpuDisplay`).

use std::collections::HashSet;
use std::path::Path;

use crate::gpu::backend::GpuBackend;
use crate::gpu::tiling::tiled_offset_2d;
use crate::memory::MemoryBus;

/// Summary statistics of a captured linear `0x00RRGGBB` frame.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct FrameStats {
    pub width: u32,
    pub height: u32,
    pub total_pixels: u64,
    pub non_black_pixels: u64,
    /// Distinct RGB colors (capped at 65,536 to bound memory on high-entropy frames).
    pub unique_colors: usize,
    pub mean_rgb: [f32; 3],
    pub first_non_black: Option<u32>,
}

/// Computes pixel statistics for a linear `0x00RRGGBB` framebuffer.
pub fn analyze_xrgb_frame(pixels: &[u32], width: u32, height: u32) -> FrameStats {
    let total = (width as usize).saturating_mul(height as usize).min(pixels.len());
    let mut non_black = 0u64;
    let mut sum_r = 0u64;
    let mut sum_g = 0u64;
    let mut sum_b = 0u64;
    let mut first_non_black = None;
    let mut unique = HashSet::new();
    const UNIQUE_CAP: usize = 65_536;

    for &px in &pixels[..total] {
        let rgb = px & 0x00FF_FFFF;
        if rgb != 0 {
            non_black += 1;
            if first_non_black.is_none() {
                first_non_black = Some(rgb);
            }
        }
        sum_r += ((rgb >> 16) & 0xFF) as u64;
        sum_g += ((rgb >> 8) & 0xFF) as u64;
        sum_b += (rgb & 0xFF) as u64;
        if unique.len() < UNIQUE_CAP {
            unique.insert(rgb);
        }
    }
    let denom = total.max(1) as f32;
    FrameStats {
        width,
        height,
        total_pixels: total as u64,
        non_black_pixels: non_black,
        unique_colors: unique.len(),
        mean_rgb: [
            sum_r as f32 / denom,
            sum_g as f32 / denom,
            sum_b as f32 / denom,
        ],
        first_non_black,
    }
}

/// Saves a linear `0x00RRGGBB` framebuffer to disk as PNG (default) or uncompressed 24-bit BMP
/// (when `path` ends with `.bmp`), creating parent directories if needed.
pub fn save_xrgb_image(
    path: &Path,
    pixels: &[u32],
    width: u32,
    height: u32,
) -> Result<FrameStats, String> {
    let expected = (width as usize).saturating_mul(height as usize);
    if width == 0 || height == 0 || pixels.len() < expected {
        return Err(format!(
            "invalid capture buffer: {} pixels for {}x{}",
            pixels.len(),
            width,
            height
        ));
    }
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        std::fs::create_dir_all(parent)
            .map_err(|e| format!("failed to create capture dir {}: {e}", parent.display()))?;
    }

    let stats = analyze_xrgb_frame(&pixels[..expected], width, height);
    let is_bmp = path
        .extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| e.eq_ignore_ascii_case("bmp"));

    if is_bmp {
        write_bmp_24(path, &pixels[..expected], width, height)?;
    } else {
        let mut rgba = Vec::with_capacity(expected * 4);
        for &px in &pixels[..expected] {
            rgba.push(((px >> 16) & 0xFF) as u8);
            rgba.push(((px >> 8) & 0xFF) as u8);
            rgba.push((px & 0xFF) as u8);
            rgba.push(0xFF);
        }
        let img = image::RgbaImage::from_raw(width, height, rgba)
            .ok_or_else(|| "failed to construct RgbaImage".to_string())?;
        img.save_with_format(path, image::ImageFormat::Png)
            .map_err(|e| format!("failed to save PNG {}: {e}", path.display()))?;
    }
    Ok(stats)
}

/// Captures the active `GpuBackend`'s rendered frontbuffer directly via `readback_frontbuffer`
/// and writes it to `path` (PNG or BMP).
pub fn capture_backend_frame(
    backend: &dyn GpuBackend,
    bus: &MemoryBus,
    path: &Path,
    width: u32,
    height: u32,
) -> Result<FrameStats, String> {
    let mut pixels = vec![0u32; (width as usize).saturating_mul(height as usize)];
    if !backend.readback_frontbuffer(bus, &mut pixels, width, height) {
        return Err("backend readback_frontbuffer returned false (no frame ready)".to_string());
    }
    save_xrgb_image(path, &pixels, width, height)
}

fn write_bmp_24(path: &Path, pixels: &[u32], width: u32, height: u32) -> Result<(), String> {
    let row_bytes = width as usize * 3;
    let pad = (4 - (row_bytes % 4)) % 4;
    let pixel_bytes = (row_bytes + pad) * height as usize;
    let file_size = 54 + pixel_bytes;
    let mut out = Vec::with_capacity(file_size);
    out.extend_from_slice(b"BM");
    out.extend_from_slice(&(file_size as u32).to_le_bytes());
    out.extend_from_slice(&[0u8; 4]);
    out.extend_from_slice(&54u32.to_le_bytes());
    out.extend_from_slice(&40u32.to_le_bytes());
    out.extend_from_slice(&(width as i32).to_le_bytes());
    out.extend_from_slice(&(-(height as i32)).to_le_bytes()); // top-down
    out.extend_from_slice(&1u16.to_le_bytes());
    out.extend_from_slice(&24u16.to_le_bytes());
    out.extend_from_slice(&0u32.to_le_bytes());
    out.extend_from_slice(&(pixel_bytes as u32).to_le_bytes());
    out.extend_from_slice(&[0u8; 16]);
    for y in 0..height as usize {
        let row = &pixels[y * width as usize..(y + 1) * width as usize];
        for &px in row {
            out.push((px & 0xFF) as u8);
            out.push(((px >> 8) & 0xFF) as u8);
            out.push(((px >> 16) & 0xFF) as u8);
        }
        out.resize(out.len() + pad, 0);
    }
    std::fs::write(path, out).map_err(|e| format!("failed to write BMP {}: {e}", path.display()))
}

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

    #[test]
    fn save_xrgb_image_writes_valid_png_and_stats() {
        let dir = std::env::temp_dir().join("xenon_emu_present_test");
        let png_path = dir.join("frame.png");
        let bmp_path = dir.join("frame.bmp");
        let pixels = [0x0000_0000, 0x00FF_0000, 0x0000_FF00, 0x0000_00FF];

        let stats = save_xrgb_image(&png_path, &pixels, 2, 2).expect("save png");
        assert_eq!(stats.total_pixels, 4);
        assert_eq!(stats.non_black_pixels, 3);
        assert_eq!(stats.unique_colors, 4);
        assert_eq!(stats.first_non_black, Some(0x00FF_0000));
        let decoded = image::open(&png_path).expect("reload png").to_rgba8();
        assert_eq!(decoded.dimensions(), (2, 2));
        assert_eq!(decoded.get_pixel(1, 0).0, [255, 0, 0, 255]);

        let bmp_stats = save_xrgb_image(&bmp_path, &pixels, 2, 2).expect("save bmp");
        assert_eq!(bmp_stats.non_black_pixels, 3);
        assert!(std::fs::metadata(&bmp_path).unwrap().len() >= 54);

        let _ = std::fs::remove_dir_all(&dir);
    }
}
