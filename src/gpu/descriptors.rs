// Derived from Xenia (BSD-3-Clause), Copyright (c) 2013 Ben Vanik; file headers: Copyright 2026 Xenia Canary.
// See docs/THIRD_PARTY.md. Xenia Canary commit 451f915566d57436555c6eb4ee77bb4717eb01de:
//   src/xenia/gpu/registers.h                        VGT_DRAW_INITIATOR, VGT_DMA_SIZE
//   src/xenia/gpu/xenos.h                            xe_gpu_vertex_fetch_t, xe_gpu_texture_fetch_t
//   src/xenia/gpu/pm4_command_processor_implement.h  draw index sources (DMA base/size, auto index)
//
//! Shared Xenos draw/fetch descriptors (`DrawInitiator`, `TextureFetchConstant`,
//! `VertexFetchConstant`, and `draw_indices`) used by both the software oracle and hardware backend.

use crate::gpu::pm4::{PM4_DRAW_INDX, PM4_DRAW_INDX_BIN};
use crate::gpu::registers::VGT_INDX_OFFSET;
use crate::gpu::xenos::guest_endian_swap;
use crate::memory::MemoryBus;

/// Fields of `VGT_DRAW_INITIATOR` (`registers.h`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DrawInitiator {
    pub prim_type: u32,
    pub source_select: u32,
    pub major_mode: u32,
    pub index_32bit: bool,
    pub not_eop: bool,
    pub num_indices: u32,
}

impl DrawInitiator {
    pub fn decode(v: u32) -> Self {
        Self {
            prim_type: v & 0x3F,
            source_select: (v >> 6) & 3,
            major_mode: (v >> 8) & 3,
            index_32bit: (v >> 11) & 1 != 0,
            not_eop: (v >> 12) & 1 != 0,
            num_indices: v >> 16,
        }
    }
}

/// `xe_gpu_vertex_fetch_t`: 2-dword vertex buffer fetch constant (`SHADER_CONSTANT_FETCH_*`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct VertexFetchConstant {
    pub words: [u32; 2],
}

impl VertexFetchConstant {
    /// `FetchConstantType` (3 = vertex).
    pub fn fetch_type(&self) -> u32 {
        self.words[0] & 3
    }

    /// Physical byte address of the vertex buffer (dword-aligned).
    pub fn base_address(&self) -> u32 {
        self.words[0] & !3
    }

    /// `xenos::Endian` (bits 0..1 of dword 1).
    pub fn endianness(&self) -> u32 {
        self.words[1] & 3
    }

    /// Buffer size in 32-bit dwords (bits 2..23 of dword 1).
    pub fn size_dwords(&self) -> u32 {
        (self.words[1] >> 2) & 0x003F_FFFF
    }
}

/// `xe_gpu_texture_fetch_t`: 6-dword texture descriptor (`SHADER_CONSTANT_FETCH_*`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TextureFetchConstant {
    pub words: [u32; 6],
}

impl TextureFetchConstant {
    /// `FetchConstantType` (2 = texture).
    pub fn fetch_type(&self) -> u32 {
        self.words[0] & 3
    }
    pub fn pitch(&self) -> u32 {
        (self.words[0] >> 22) & 0x1FF
    }
    pub fn tiled(&self) -> bool {
        self.words[0] >> 31 != 0
    }
    /// `xenos::TextureFormat`.
    pub fn format(&self) -> u32 {
        self.words[1] & 0x3F
    }
    pub fn endianness(&self) -> u32 {
        (self.words[1] >> 6) & 3
    }
    /// Physical address of the base level (`base_address << 12`).
    pub fn base_address(&self) -> u32 {
        (self.words[1] >> 12) << 12
    }
    /// Width and height of a 2D texture (stored minus one).
    pub fn size_2d(&self) -> (u32, u32) {
        ((self.words[2] & 0x1FFF) + 1, ((self.words[2] >> 13) & 0x1FFF) + 1)
    }
    pub fn clamp_x(&self) -> u32 {
        (self.words[0] >> 10) & 7
    }
    pub fn clamp_y(&self) -> u32 {
        (self.words[0] >> 13) & 7
    }
    pub fn clamp_z(&self) -> u32 {
        (self.words[0] >> 16) & 7
    }
    /// `dword_3`: `num_format` (0 = fraction, 1 = integer).
    pub fn num_format(&self) -> u32 {
        self.words[3] & 1
    }
    /// `XE_GPU_TEXTURE_SWIZZLE` of `component`: 0..3 = X/Y/Z/W, 4 = 0, 5 = 1.
    pub fn swizzle(&self, component: usize) -> u32 {
        (self.words[3] >> (1 + 3 * component)) & 7
    }
    pub fn exp_adjust(&self) -> i32 {
        ((self.words[3] << 13) as i32) >> 26
    }
    pub fn mag_filter(&self) -> u32 {
        (self.words[3] >> 19) & 3
    }
    pub fn min_filter(&self) -> u32 {
        (self.words[3] >> 21) & 3
    }
    pub fn mip_filter(&self) -> u32 {
        (self.words[3] >> 23) & 3
    }
    pub fn aniso_filter(&self) -> u32 {
        (self.words[3] >> 25) & 7
    }
    /// `dword_5`: `BorderColor`.
    pub fn border_color(&self) -> u32 {
        self.words[5] & 3
    }
    /// `TextureSign` of `component` (`dword_0`): 0 unsigned, 1 signed, 2 unsigned biased (2c - 1), 3 gamma.
    pub fn sign(&self, component: usize) -> u32 {
        (self.words[0] >> (2 + 2 * component)) & 3
    }
    /// Row pitch in texels: the pitch field counts 32-texel units.
    pub fn pitch_texels(&self, width: u32) -> u32 {
        match self.pitch() {
            0 => width.next_multiple_of(32),
            p => p * 32,
        }
    }
    /// Bytes per row of a linear texture: the pitch in texels times the texel size, rows aligned to 256 bytes
    /// (`texture_util.cc kTextureLinearRowAlignmentBytes`).
    pub fn linear_pitch_bytes(&self, width: u32, bpp: usize) -> usize {
        (self.pitch_texels(width) as usize * bpp).next_multiple_of(256)
    }
}

/// Decodes a draw packet's vertex indices (at most `limit`) with `VGT_INDX_OFFSET` applied.
pub fn draw_indices(bus: &MemoryBus, opcode: u8, data: &[u32], limit: u32) -> Result<Vec<u32>, String> {
    let dma = opcode == PM4_DRAW_INDX || opcode == PM4_DRAW_INDX_BIN;
    let di = DrawInitiator::decode(data.get(if dma { 1 } else { 0 }).copied().unwrap_or(0));
    let count = di.num_indices.min(limit);
    let offset = bus.gpu_regs.get(VGT_INDX_OFFSET);
    let raw: Vec<u32> = match di.source_select {
        // auto index
        2 => (0..count).collect(),
        // DMA: VGT_DMA_BASE, VGT_DMA_SIZE (num_words in bits 0..23, swap mode in 30..31)
        0 => {
            let (base, size) = match (data.get(2), data.get(3)) {
                (Some(&b), Some(&s)) if dma => (b & 0x1FFF_FFFF, s),
                _ => return Err("DMA indices without VGT_DMA_BASE/SIZE".into()),
            };
            let swap = size >> 30;
            (0..count)
                .map(|i| {
                    if di.index_32bit {
                        guest_endian_swap(bus.read_u32((base & !3) as u64 + 4 * i as u64).unwrap_or(0), swap)
                    } else {
                        // 16-bit: k8in16 reads as the guest wrote it, kNone byte-swapped
                        let v = bus.read_u16((base & !1) as u64 + 2 * i as u64).unwrap_or(0);
                        (if swap == 0 { v.swap_bytes() } else { v }) as u32
                    }
                })
                .collect()
        }
        _ => return Err("immediate indices are not handled".into()),
    };
    Ok(raw.into_iter().map(|i| i.wrapping_add(offset) & 0x00FF_FFFF).collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn vertex_fetch_constant_decodes_fields() {
        let vf = VertexFetchConstant { words: [0x1234_5678 | 3, (128 << 2) | 2] };
        assert_eq!(vf.fetch_type(), 3);
        assert_eq!(vf.base_address(), 0x1234_5678);
        assert_eq!(vf.endianness(), 2);
        assert_eq!(vf.size_dwords(), 128);
    }
}
