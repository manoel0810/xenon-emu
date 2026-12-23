//! Minimal deterministic GPU command trace recorder, binary serializer, and replayer (Fase 0).
//!
//! Captures register snapshots, register writes, shader loads, draws/resolves, state invalidations,
//! and `XE_SWAP` events so golden draw streams can be replayed identically on both
//! `SoftwareBackend` (reference oracle) and future hardware (`wgpu`/Vulkan) backends.

use crate::gpu::pm4::{Pm4Packet, PM4_XE_SWAP};
use crate::gpu::xenos::XenosGpu;
use crate::kernel::video::SWAP_SIGNATURE;
use crate::memory::MemoryBus;

const TRACE_MAGIC: &[u8; 4] = b"XGT1";
const TRACE_VERSION: u32 = 1;

const TAG_REG_WRITE: u8 = 1;
const TAG_LOAD_SHADER: u8 = 2;
const TAG_DRAW: u8 = 3;
const TAG_SWAP: u8 = 4;
const TAG_INVALIDATE: u8 = 5;

/// One GPU event captured from the Command Processor.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TraceEvent {
    RegisterWrite { reg: u32, value: u32 },
    LoadShader { stage: u8, words: Vec<u32> },
    Draw { opcode: u8, data: Vec<u32> },
    Swap { frontbuffer_phys: u32, width: u32, height: u32 },
    InvalidateState(u32),
}

/// Snapshot of initial non-zero GPU registers plus the sequence of recorded CP events.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct GpuTrace {
    pub initial_regs: Vec<(u32, u32)>,
    pub events: Vec<TraceEvent>,
}

impl GpuTrace {
    /// Captures all currently non-zero registers from `bus.gpu_regs` as the trace baseline.
    pub fn capture_initial_regs(bus: &MemoryBus) -> Self {
        Self {
            initial_regs: bus.gpu_regs.non_zero().collect(),
            events: Vec::new(),
        }
    }

    pub fn record_register_write(&mut self, reg: u32, value: u32) {
        self.events.push(TraceEvent::RegisterWrite { reg, value });
    }

    pub fn record_shader_load(&mut self, stage: u32, words: &[u32]) {
        self.events.push(TraceEvent::LoadShader {
            stage: (stage & 0xFF) as u8,
            words: words.to_vec(),
        });
    }

    pub fn record_draw(&mut self, opcode: u8, data: &[u32]) {
        self.events.push(TraceEvent::Draw {
            opcode,
            data: data.to_vec(),
        });
    }

    pub fn record_swap(&mut self, frontbuffer_phys: u32, width: u32, height: u32) {
        self.events.push(TraceEvent::Swap {
            frontbuffer_phys,
            width,
            height,
        });
    }

    pub fn record_invalidate_state(&mut self, mask: u32) {
        self.events.push(TraceEvent::InvalidateState(mask));
    }

    /// Serializes the trace into a portable little-endian binary format (`XGT1`).
    pub fn to_bytes(&self) -> Vec<u8> {
        let mut out = Vec::new();
        out.extend_from_slice(TRACE_MAGIC);
        out.extend_from_slice(&TRACE_VERSION.to_le_bytes());
        out.extend_from_slice(&(self.initial_regs.len() as u32).to_le_bytes());
        for &(reg, val) in &self.initial_regs {
            out.extend_from_slice(&reg.to_le_bytes());
            out.extend_from_slice(&val.to_le_bytes());
        }
        out.extend_from_slice(&(self.events.len() as u32).to_le_bytes());
        for ev in &self.events {
            match ev {
                TraceEvent::RegisterWrite { reg, value } => {
                    out.push(TAG_REG_WRITE);
                    out.extend_from_slice(&reg.to_le_bytes());
                    out.extend_from_slice(&value.to_le_bytes());
                }
                TraceEvent::LoadShader { stage, words } => {
                    out.push(TAG_LOAD_SHADER);
                    out.push(*stage);
                    out.extend_from_slice(&(words.len() as u32).to_le_bytes());
                    for &w in words {
                        out.extend_from_slice(&w.to_le_bytes());
                    }
                }
                TraceEvent::Draw { opcode, data } => {
                    out.push(TAG_DRAW);
                    out.push(*opcode);
                    out.extend_from_slice(&(data.len() as u32).to_le_bytes());
                    for &w in data {
                        out.extend_from_slice(&w.to_le_bytes());
                    }
                }
                TraceEvent::Swap {
                    frontbuffer_phys,
                    width,
                    height,
                } => {
                    out.push(TAG_SWAP);
                    out.extend_from_slice(&frontbuffer_phys.to_le_bytes());
                    out.extend_from_slice(&width.to_le_bytes());
                    out.extend_from_slice(&height.to_le_bytes());
                }
                TraceEvent::InvalidateState(mask) => {
                    out.push(TAG_INVALIDATE);
                    out.extend_from_slice(&mask.to_le_bytes());
                }
            }
        }
        out
    }

    /// Deserializes a binary `XGT1` trace with strict bounds checking.
    pub fn from_bytes(bytes: &[u8]) -> Result<Self, String> {
        let mut cursor = 0usize;
        let read_exact = |cur: &mut usize, n: usize| -> Result<&[u8], String> {
            let end = cur.checked_add(n).ok_or_else(|| "trace offset overflow".to_string())?;
            let slice = bytes.get(*cur..end).ok_or_else(|| "unexpected EOF in GPU trace".to_string())?;
            *cur = end;
            Ok(slice)
        };
        let read_u8 = |cur: &mut usize| -> Result<u8, String> { Ok(read_exact(cur, 1)?[0]) };
        let read_u32 = |cur: &mut usize| -> Result<u32, String> {
            let b = read_exact(cur, 4)?;
            Ok(u32::from_le_bytes([b[0], b[1], b[2], b[3]]))
        };

        if read_exact(&mut cursor, 4)? != TRACE_MAGIC {
            return Err("invalid GPU trace magic".into());
        }
        let version = read_u32(&mut cursor)?;
        if version != TRACE_VERSION {
            return Err(format!("unsupported GPU trace version {}", version));
        }

        let reg_count = read_u32(&mut cursor)? as usize;
        let mut initial_regs = Vec::with_capacity(reg_count.min(4096));
        for _ in 0..reg_count {
            let reg = read_u32(&mut cursor)?;
            let val = read_u32(&mut cursor)?;
            initial_regs.push((reg, val));
        }

        let event_count = read_u32(&mut cursor)? as usize;
        let mut events = Vec::with_capacity(event_count.min(4096));
        for _ in 0..event_count {
            let tag = read_u8(&mut cursor)?;
            let ev = match tag {
                TAG_REG_WRITE => TraceEvent::RegisterWrite {
                    reg: read_u32(&mut cursor)?,
                    value: read_u32(&mut cursor)?,
                },
                TAG_LOAD_SHADER => {
                    let stage = read_u8(&mut cursor)?;
                    let len = read_u32(&mut cursor)? as usize;
                    let mut words = Vec::with_capacity(len.min(4096));
                    for _ in 0..len {
                        words.push(read_u32(&mut cursor)?);
                    }
                    TraceEvent::LoadShader { stage, words }
                }
                TAG_DRAW => {
                    let opcode = read_u8(&mut cursor)?;
                    let len = read_u32(&mut cursor)? as usize;
                    let mut data = Vec::with_capacity(len.min(1024));
                    for _ in 0..len {
                        data.push(read_u32(&mut cursor)?);
                    }
                    TraceEvent::Draw { opcode, data }
                }
                TAG_SWAP => TraceEvent::Swap {
                    frontbuffer_phys: read_u32(&mut cursor)?,
                    width: read_u32(&mut cursor)?,
                    height: read_u32(&mut cursor)?,
                },
                TAG_INVALIDATE => TraceEvent::InvalidateState(read_u32(&mut cursor)?),
                other => return Err(format!("unknown GPU trace event tag {}", other)),
            };
            events.push(ev);
        }

        Ok(Self { initial_regs, events })
    }

    /// Replays this trace onto `gpu` and `bus` by restoring initial register values and executing
    /// each recorded event in order.
    pub fn replay(&self, gpu: &mut XenosGpu, bus: &mut MemoryBus) -> Result<(), String> {
        for &(reg, val) in &self.initial_regs {
            gpu.write_register(reg, val, bus);
        }
        for ev in &self.events {
            match ev {
                TraceEvent::RegisterWrite { reg, value } => gpu.write_register(*reg, *value, bus),
                TraceEvent::LoadShader { stage, words } => {
                    gpu.load_shader_microcode(u32::from(*stage), words.clone());
                }
                TraceEvent::Draw { opcode, data } => {
                    let pkt = Pm4Packet::Type3 {
                        opcode: *opcode,
                        predicated: false,
                        data: data.clone(),
                    };
                    gpu.execute_packet(bus, &pkt)?;
                }
                TraceEvent::Swap {
                    frontbuffer_phys,
                    width,
                    height,
                } => {
                    let pkt = Pm4Packet::Type3 {
                        opcode: PM4_XE_SWAP,
                        predicated: false,
                        data: vec![SWAP_SIGNATURE, *frontbuffer_phys, *width, *height],
                    };
                    gpu.execute_packet(bus, &pkt)?;
                }
                TraceEvent::InvalidateState(mask) => {
                    gpu.backend.invalidate_state(*mask);
                }
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::gpu::backend::NullBackend;
    use crate::gpu::pm4::{PM4_DRAW_INDX_2, PM4_IM_LOAD_IMMEDIATE, PM4_INVALIDATE_STATE};
    use crate::gpu::registers::RB_MODECONTROL;

    #[test]
    fn binary_codec_round_trips_and_rejects_corrupt_input() {
        let trace = GpuTrace {
            initial_regs: vec![(0x2000, 0x1234_5678), (RB_MODECONTROL, 4)],
            events: vec![
                TraceEvent::RegisterWrite { reg: 0x2001, value: 0xABCD },
                TraceEvent::LoadShader { stage: 0, words: vec![1, 2, 3] },
                TraceEvent::Draw { opcode: PM4_DRAW_INDX_2, data: vec![0x0003_0088] },
                TraceEvent::Swap { frontbuffer_phys: 0x1031_4000, width: 1280, height: 720 },
                TraceEvent::InvalidateState(0xFF),
            ],
        };
        let bytes = trace.to_bytes();
        let decoded = GpuTrace::from_bytes(&bytes).unwrap();
        assert_eq!(decoded, trace);

        assert!(GpuTrace::from_bytes(b"NOPE").is_err());
        assert!(GpuTrace::from_bytes(&bytes[..bytes.len() - 3]).is_err());
    }

    #[test]
    fn capture_serialize_and_replay_reproduces_cp_and_backend_state() {
        let mut bus_rec = MemoryBus::new();
        bus_rec.gpu_regs.set(0x2000, 0x0000_0500);
        let mut gpu_rec = XenosGpu::with_backend(Box::new(NullBackend::default()));
        gpu_rec.start_trace(&bus_rec);

        gpu_rec.execute_packet(&mut bus_rec, &Pm4Packet::Type0 {
            base_reg: RB_MODECONTROL,
            one_reg: false,
            values: vec![4],
        }).unwrap();
        gpu_rec.execute_packet(&mut bus_rec, &Pm4Packet::Type3 {
            opcode: PM4_IM_LOAD_IMMEDIATE,
            predicated: false,
            data: vec![0, 3, 0x1111_1111, 0x2222_2222, 0x3333_3333],
        }).unwrap();
        gpu_rec.execute_packet(&mut bus_rec, &Pm4Packet::Type3 {
            opcode: PM4_DRAW_INDX_2,
            predicated: false,
            data: vec![0x0003_0088],
        }).unwrap();
        gpu_rec.execute_packet(&mut bus_rec, &Pm4Packet::Type3 {
            opcode: PM4_INVALIDATE_STATE,
            predicated: false,
            data: vec![0x3F],
        }).unwrap();
        gpu_rec.execute_packet(&mut bus_rec, &Pm4Packet::Type3 {
            opcode: PM4_XE_SWAP,
            predicated: false,
            data: vec![SWAP_SIGNATURE, 0x0040_0000, 1280, 720],
        }).unwrap();

        let bytes = gpu_rec.take_trace().expect("trace active").to_bytes();
        let loaded = GpuTrace::from_bytes(&bytes).unwrap();

        let mut bus_rep = MemoryBus::new();
        let mut gpu_rep = XenosGpu::with_backend(Box::new(NullBackend::default()));
        loaded.replay(&mut gpu_rep, &mut bus_rep).unwrap();

        assert_eq!(bus_rep.gpu_regs.get(0x2000), 0x0000_0500);
        assert_eq!(bus_rep.gpu_regs.get(RB_MODECONTROL), 4);
        assert_eq!(gpu_rep.vertex_shader, vec![0x1111_1111, 0x2222_2222, 0x3333_3333]);
        assert_eq!(gpu_rep.real_draws, 1);
        assert_eq!(gpu_rep.swaps, 1);
        assert_eq!(gpu_rep.last_swap, Some((0x0040_0000, 1280, 720)));
    }
}
