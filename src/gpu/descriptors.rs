// Derived from Xenia (BSD-3-Clause), Copyright (c) 2013 Ben Vanik; file headers: Copyright 2026 Xenia Canary.
// See docs/THIRD_PARTY.md. Xenia Canary commit 451f915566d57436555c6eb4ee77bb4717eb01de:
//   src/xenia/gpu/registers.h                        VGT_DRAW_INITIATOR, VGT_DMA_SIZE
//   src/xenia/gpu/xenos.h                            xe_gpu_vertex_fetch_t, xe_gpu_texture_fetch_t
//   src/xenia/gpu/pm4_command_processor_implement.h  draw index sources (DMA base/size, auto index)
//
//! Shared Xenos draw/fetch descriptors (`DrawInitiator`, `TextureFetchConstant`,
//! `VertexFetchConstant`, and `draw_indices`) used by both the software oracle and hardware backend.

use crate::gpu::pm4::{PM4_DRAW_INDX, PM4_DRAW_INDX_BIN};
use crate::gpu::registers::{PA_SU_SC_MODE_CNTL, VGT_INDX_OFFSET, VGT_MULTI_PRIM_IB_RESET_INDX};
use crate::gpu::xenos::guest_endian_swap;
use crate::memory::MemoryBus;

/// Sentinel index value emitted by `draw_indices` when `PA_SU_SC_MODE_CNTL.multi_prim_ib_ena`
/// (bit 21) is set and a raw index matches `VGT_MULTI_PRIM_IB_RESET_INDX`.
/// Valid vertex indices are always masked to 24 bits (`& 0x00FF_FFFF`), so `u32::MAX` never collides.
pub const PRIMITIVE_RESTART_MARKER: u32 = u32::MAX;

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
/// Supports auto-index (`source_select == 2`), DMA index buffer (`source_select == 0`), and
/// immediate inline indices (`source_select == 1`), plus primitive restart (`VGT_MULTI_PRIM_IB_RESET_INDX`)
/// when `PA_SU_SC_MODE_CNTL` bit 21 (`multi_prim_ib_ena`) is enabled.
pub fn draw_indices(bus: &MemoryBus, opcode: u8, data: &[u32], limit: u32) -> Result<Vec<u32>, String> {
    let dma = opcode == PM4_DRAW_INDX || opcode == PM4_DRAW_INDX_BIN;
    let di = DrawInitiator::decode(data.get(if dma { 1 } else { 0 }).copied().unwrap_or(0));
    let count = di.num_indices.min(limit);
    let offset = bus.gpu_regs.get(VGT_INDX_OFFSET);
    let restart_enabled =
        di.source_select != 2 && (bus.gpu_regs.get(PA_SU_SC_MODE_CNTL) & (1 << 21)) != 0;
    let reset_index = if di.index_32bit {
        bus.gpu_regs.get(VGT_MULTI_PRIM_IB_RESET_INDX)
    } else {
        bus.gpu_regs.get(VGT_MULTI_PRIM_IB_RESET_INDX) & 0xFFFF
    };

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
        // Immediate inline indices (Xenia DrawIndexImmd): follow VGT_DRAW_INITIATOR in the PM4 payload.
        1 => {
            let start = if dma { 2 } else { 1 };
            let payload = data.get(start..).unwrap_or(&[]);
            (0..count)
                .map(|i| {
                    if di.index_32bit {
                        payload.get(i as usize).copied().unwrap_or(0)
                    } else {
                        let w = payload.get((i / 2) as usize).copied().unwrap_or(0);
                        if i & 1 == 0 {
                            w & 0xFFFF
                        } else {
                            (w >> 16) & 0xFFFF
                        }
                    }
                })
                .collect()
        }
        _ => return Err(format!("unsupported index source_select {}", di.source_select)),
    };
    Ok(raw
        .into_iter()
        .map(|i| {
            if restart_enabled && i == reset_index {
                PRIMITIVE_RESTART_MARKER
            } else {
                i.wrapping_add(offset) & 0x00FF_FFFF
            }
        })
        .collect())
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

    #[test]
    fn immediate_indices_16bit_32bit_and_primitive_restart() {
        use crate::gpu::pm4::PM4_DRAW_INDX_2;
        let mut bus = MemoryBus::new();
        bus.gpu_regs.set(VGT_INDX_OFFSET, 10);
        bus.gpu_regs.set(PA_SU_SC_MODE_CNTL, 1 << 21); // multi_prim_ib_ena
        bus.gpu_regs.set(VGT_MULTI_PRIM_IB_RESET_INDX, 0xFFFF);

        // 16-bit immediate indices (source_select=1, index_32bit=0, prim=6 strip, count=7):
        // [0, 1, 2, 0xFFFF, 3, 4, 5] packed two per dword
        let di16 = (7u32 << 16) | (1u32 << 6) | 0x06;
        let data16 = [di16, (1u32 << 16) | 0, (0xFFFFu32 << 16) | 2, (4u32 << 16) | 3, 5];
        let idx16 = draw_indices(&bus, PM4_DRAW_INDX_2, &data16, 16).unwrap();
        assert_eq!(idx16, vec![10, 11, 12, PRIMITIVE_RESTART_MARKER, 13, 14, 15]);

        // 32-bit immediate indices with 0xFFFF_FFFF restart
        bus.gpu_regs.set(VGT_MULTI_PRIM_IB_RESET_INDX, 0xFFFF_FFFF);
        let di32 = (4u32 << 16) | (1u32 << 11) | (1u32 << 6) | 0x06;
        let data32 = [di32, 0, 1, 0xFFFF_FFFF, 2];
        let idx32 = draw_indices(&bus, PM4_DRAW_INDX_2, &data32, 16).unwrap();
        assert_eq!(idx32, vec![10, 11, PRIMITIVE_RESTART_MARKER, 12]);
    }
}
