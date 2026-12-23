// Derived from Xenia (BSD-3-Clause), Copyright (c) 2013 Ben Vanik; file headers: Copyright 2026 Xenia Canary.
// See docs/THIRD_PARTY.md. Xenia Canary commit 451f915566d57436555c6eb4ee77bb4717eb01de:
//   src/xenia/gpu/texture_util.cc       TiledOffset2D (Xenos macro/micro tiling untile)
//
//! Canonical Xenos 2D macro/micro tiling address arithmetic shared by the software oracle,
//! display presenter, EDRAM resolve, and future hardware texture cache.

/// Untile offset for 2D textures according to Xenos micro/macro tiling.
/// Returns the element offset (in pixels for uncompressed formats, or in 4x4 blocks for compressed formats).
/// Multiply by `bytes_per_element` (`1 << log2_bpp`) to get the byte offset.
///
/// Ported from Xenia Canary `src/xenia/gpu/texture_util.cc` (`TiledOffset2D`).
#[inline(always)]
pub fn tiled_offset_2d(x: u32, y: u32, width_aligned: u32, log2_bpp: u32) -> u32 {
    let macro_val = ((x >> 5) + (y >> 5) * (width_aligned >> 5)) << (log2_bpp + 7);
    let micro = ((x & 7) + ((y & 6) << 2)) << log2_bpp;
    let offset = macro_val
        + ((micro & !15) << 1)
        + (micro & 15)
        + ((y & 8) << (3 + log2_bpp))
        + ((y & 1) << 4);
    let bank = ((((y & 8) >> 2) + ((x >> 3) & 3)) & 3) << 6;
    (((offset & !511) << 3)
        + ((offset & 448) << 2)
        + (offset & 63)
        + ((y & 16) << 7)
        + bank)
        >> log2_bpp
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tiled_offset_2d_origin_and_macro_tile_alignment() {
        assert_eq!(tiled_offset_2d(0, 0, 32, 2), 0);
        // 1280x720 32bpp framebuffer: second 32x32 macro tile at x=32, y=0 starts at 1024 texels.
        assert_eq!(tiled_offset_2d(32, 0, 1280, 2), 1024);
        // Distinct pixels within a 32x32 macro tile map to distinct offsets < 1024.
        let mut seen = std::collections::HashSet::new();
        for y in 0..32 {
            for x in 0..32 {
                let off = tiled_offset_2d(x, y, 32, 2);
                assert!(off < 1024, "offset {} out of 32x32 macro tile", off);
                assert!(seen.insert(off), "collision at ({}, {}) -> {}", x, y, off);
            }
        }
        assert_eq!(seen.len(), 1024);
    }
}
