// Derived from Xenia (BSD-3-Clause), Copyright (c) 2015 Ben Vanik; file headers: Copyright 2026 Xenia Canary.
// See docs/THIRD_PARTY.md. Xenia Canary commit 451f915566d57436555c6eb4ee77bb4717eb01de:
//   src/xenia/gpu/shader_translator.cc  AnalyzeUcode, control-flow/ALU/fetch traversal
//   src/xenia/gpu/ucode.h               CF/ALU/Fetch instruction semantics & export register indices
//
//! API-agnostic Xenos shader Intermediate Representation (`XenosShaderIr`) built directly on top of
//! `crate::gpu::ucode`. Feeds the WGSL translator (`hw::wgsl`) today and is designed to remain
//! decoupled from `wgpu` so a future SPIR-V / `ash` backend can share the same front-end.

use crate::gpu::ucode::{
    control_flow_length, export, shader_hash, unpack_cf_pair, AluInstruction, CfOpcode,
    FetchInstruction, FetchOpcode, ShaderType, SCALAR_OPCODES,
};

/// Predicate condition attached to an `Exec` block.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExecGuard {
    Always,
    BoolConst { addr: u32, condition: bool },
    Predicate { condition: bool },
}

/// One decoded instruction inside an `Exec` block.
#[derive(Debug, Clone, Copy)]
pub enum IrOp {
    Alu(AluInstruction),
    VertexFetch {
        op: FetchInstruction,
        full: FetchInstruction,
    },
    TextureFetch(FetchInstruction),
}

/// One decoded Control Flow node in program order (`pc = 0..blocks.len()`).
#[derive(Debug, Clone)]
pub enum CfBlock {
    Nop,
    Exec {
        guard: ExecGuard,
        ends_shader: bool,
        ops: Vec<IrOp>,
    },
    LoopStart {
        loop_id: u32,
        target_cf: usize,
        is_repeat: bool,
    },
    LoopEnd {
        loop_id: u32,
        target_cf: usize,
        is_predicated_break: bool,
        condition: bool,
    },
    CondJmp {
        unconditional: bool,
        predicated: bool,
        bool_addr: u32,
        condition: bool,
        target_cf: usize,
    },
    CondCall {
        unconditional: bool,
        predicated: bool,
        bool_addr: u32,
        condition: bool,
        target_cf: usize,
    },
    Return,
}

/// Analyzed, API-agnostic IR of a single Xenos vertex or pixel shader.
#[derive(Debug, Clone)]
pub struct XenosShaderIr {
    pub shader_type: ShaderType,
    pub hash: u64,
    pub blocks: Vec<CfBlock>,
    /// Number of temporary registers needed (`1..=64`; 64 when relative addressing is used).
    pub temps_used: usize,
    pub uses_a0: bool,
    pub uses_al: bool,
    pub uses_predicate: bool,
    pub uses_kill: bool,
    pub uses_memexport: bool,
    /// True if the shader contains loops, jumps, or calls (requiring a structured CF switch-loop).
    pub has_non_linear_cf: bool,
    /// Bitmask of interpolators 0..15 exported by a VS, or read as input registers `r0..r15` by a PS.
    pub interpolators_mask: u16,
    /// Highest interpolator index + 1 (0..=16).
    pub interpolator_count: usize,
    pub exports_position: bool,
    pub exported_colors_mask: u8,
    pub exports_depth: bool,
    pub used_vfetch_constants: Vec<u32>,
    pub used_tfetch_constants: Vec<u32>,
    pub used_float_constants: Vec<u32>,
    pub uses_dynamic_float_constants: bool,
    pub used_bool_constants: Vec<u32>,
    pub used_loop_constants: Vec<u32>,
}

impl XenosShaderIr {
    /// Analyzes raw big-endian Xenos microcode dwords into a `XenosShaderIr`.
    pub fn analyze(words: &[u32], shader_type: ShaderType) -> Result<Self, String> {
        if words.len() < 3 {
            return Err("shader microcode too short (< 3 dwords)".into());
        }
        let cf_pairs = control_flow_length(words);
        let cf_count = cf_pairs * 2;
        let mut cf_list = Vec::with_capacity(cf_count);
        for pair in 0..cf_pairs {
            let [a, b] = unpack_cf_pair([words[pair * 3], words[pair * 3 + 1], words[pair * 3 + 2]]);
            cf_list.push(a);
            cf_list.push(b);
        }

        let base_const = if shader_type == ShaderType::Pixel { 256u32 } else { 0u32 };
        let mut blocks = Vec::with_capacity(cf_list.len());
        let mut temps_used = 1usize;
        let mut uses_a0 = false;
        let mut uses_al = false;
        let mut uses_predicate = false;
        let mut uses_kill = false;
        let mut uses_memexport = false;
        let mut has_non_linear_cf = false;
        let mut interpolators_mask = 0u16;
        let mut ps_written_temps = 0u64;
        let mut exports_position = false;
        let mut exported_colors_mask = 0u8;
        let mut exports_depth = false;
        let mut used_vfetch_constants = Vec::new();
        let mut used_tfetch_constants = Vec::new();
        let mut used_float_constants = Vec::new();
        let mut uses_dynamic_float_constants = false;
        let mut used_bool_constants = Vec::new();
        let mut used_loop_constants = Vec::new();

        fn touch_temp(temps_used: &mut usize, uses_al: &mut bool, idx: u32, relative: bool) {
            if relative {
                *temps_used = 64;
                *uses_al = true;
            } else {
                *temps_used = (*temps_used).max(((idx & 63) as usize) + 1);
            }
        }

        let mut last_vfetch_full = FetchInstruction::default();

        for cf in &cf_list {
            let op = cf.opcode();
            match op {
                CfOpcode::Nop | CfOpcode::Alloc | CfOpcode::MarkVsFetchDone => {
                    blocks.push(CfBlock::Nop);
                }
                CfOpcode::Exec
                | CfOpcode::ExecEnd
                | CfOpcode::CondExec
                | CfOpcode::CondExecEnd
                | CfOpcode::CondExecPred
                | CfOpcode::CondExecPredEnd
                | CfOpcode::CondExecPredClean
                | CfOpcode::CondExecPredCleanEnd => {
                    let guard = match op {
                        CfOpcode::Exec | CfOpcode::ExecEnd => ExecGuard::Always,
                        CfOpcode::CondExecPred
                        | CfOpcode::CondExecPredEnd
                        | CfOpcode::CondExecPredClean
                        | CfOpcode::CondExecPredCleanEnd => {
                            uses_predicate = true;
                            ExecGuard::Predicate {
                                condition: cf.condition(),
                            }
                        }
                        _ => {
                            let addr = cf.bool_address();
                            used_bool_constants.push(addr);
                            ExecGuard::BoolConst {
                                addr,
                                condition: cf.condition(),
                            }
                        }
                    };

                    let mut ops = Vec::new();
                    let mut seq = cf.exec_sequence();
                    for offset in cf.exec_address()..cf.exec_address() + cf.exec_count() {
                        let base = offset as usize * 3;
                        let Some(slice) = words.get(base..base + 3) else {
                            return Err(format!("exec instruction {} past shader end", offset));
                        };
                        let w = [slice[0], slice[1], slice[2]];
                        if seq & 1 != 0 {
                            let f = FetchInstruction(w);
                            if f.is_predicated() {
                                uses_predicate = true;
                            }
                            touch_temp(&mut temps_used, &mut uses_al, f.src(), f.is_src_relative());
                            if shader_type == ShaderType::Pixel && !f.is_src_relative() {
                                let s = (f.src() & 63) as usize;
                                if s < 16 && (ps_written_temps & (1u64 << s)) == 0 {
                                    interpolators_mask |= 1u16 << s;
                                }
                            }
                            touch_temp(&mut temps_used, &mut uses_al, f.dest(), f.is_dest_relative());
                            if shader_type == ShaderType::Pixel && !f.is_dest_relative() {
                                ps_written_temps |= 1u64 << (f.dest() & 63);
                            }
                            match f.opcode() {
                                FetchOpcode::VertexFetch => {
                                    if !f.vf_is_mini_fetch() {
                                        last_vfetch_full = f;
                                    }
                                    used_vfetch_constants
                                        .push(last_vfetch_full.vf_fetch_constant_index());
                                    ops.push(IrOp::VertexFetch {
                                        op: f,
                                        full: last_vfetch_full,
                                    });
                                }
                                FetchOpcode::TextureFetch
                                | FetchOpcode::GetTextureBorderColorFrac
                                | FetchOpcode::GetTextureComputedLod
                                | FetchOpcode::GetTextureGradients
                                | FetchOpcode::GetTextureWeights => {
                                    used_tfetch_constants.push(f.tf_fetch_constant_index());
                                    ops.push(IrOp::TextureFetch(f));
                                }
                                FetchOpcode::SetTextureLod
                                | FetchOpcode::SetTextureGradientsHorz
                                | FetchOpcode::SetTextureGradientsVert
                                | FetchOpcode::Unknown(_) => {}
                            }
                        } else {
                            let a = AluInstruction(w);
                            if a.is_predicated() {
                                uses_predicate = true;
                            }
                            let vop = a.vector_opcode();
                            let sop = a.scalar_opcode();
                            if matches!(vop, 20..=23) || matches!(sop, 27..=34) {
                                uses_predicate = true;
                            }
                            if matches!(vop, 24..=27) || matches!(sop, 35..=39) {
                                uses_kill = true;
                            }
                            if vop == 29 || matches!(sop, 23 | 24) {
                                uses_a0 = true;
                            }

                            for i in 1..=3 {
                                if a.src_is_temp(i) {
                                    let r = a.src_reg(i);
                                    let rel = r & 0x40 != 0;
                                    touch_temp(&mut temps_used, &mut uses_al, r & 0x3F, rel);
                                    if shader_type == ShaderType::Pixel && !rel {
                                        let idx = (r & 0x3F) as usize;
                                        if idx < 16 && (ps_written_temps & (1u64 << idx)) == 0 {
                                            interpolators_mask |= 1u16 << idx;
                                        }
                                    }
                                } else if a.src_const_is_addressed(i) {
                                    uses_dynamic_float_constants = true;
                                    if a.is_const_address_register_relative() {
                                        uses_a0 = true;
                                    } else {
                                        uses_al = true;
                                    }
                                } else {
                                    used_float_constants.push(base_const + (a.src_reg(i) & 0xFF));
                                }
                            }
                            let sinfo = &SCALAR_OPCODES[sop as usize];
                            if sinfo.operand_count == 2 {
                                let st = a.scalar_const_reg_op_src_temp_reg() & 63;
                                touch_temp(&mut temps_used, &mut uses_al, st, false);
                                if shader_type == ShaderType::Pixel
                                    && (st as usize) < 16
                                    && (ps_written_temps & (1u64 << st)) == 0
                                {
                                    interpolators_mask |= 1u16 << st;
                                }
                                if a.src_const_is_addressed(3) {
                                    uses_dynamic_float_constants = true;
                                    if a.is_const_address_register_relative() {
                                        uses_a0 = true;
                                    } else {
                                        uses_al = true;
                                    }
                                } else {
                                    used_float_constants.push(base_const + (a.src_reg(3) & 0xFF));
                                }
                            }

                            if a.is_export() {
                                let dst = a.vector_dest();
                                match shader_type {
                                    ShaderType::Vertex => {
                                        if dst == export::VS_POSITION {
                                            exports_position = true;
                                        } else if dst < 16 {
                                            interpolators_mask |= 1u16 << dst;
                                        } else if (export::EXPORT_ADDRESS..=export::EXPORT_DATA_4)
                                            .contains(&dst)
                                        {
                                            uses_memexport = true;
                                        }
                                    }
                                    ShaderType::Pixel => {
                                        if dst < 4 {
                                            exported_colors_mask |= 1u8 << dst;
                                        } else if dst == export::PS_DEPTH {
                                            exports_depth = true;
                                        } else if (export::EXPORT_ADDRESS..=export::EXPORT_DATA_4)
                                            .contains(&dst)
                                        {
                                            uses_memexport = true;
                                        }
                                    }
                                }
                            } else {
                                if a.vector_write_mask() != 0 {
                                    touch_temp(&mut temps_used, &mut uses_al, a.vector_dest(), a.is_vector_dest_relative());
                                    if shader_type == ShaderType::Pixel && !a.is_vector_dest_relative()
                                    {
                                        ps_written_temps |= 1u64 << (a.vector_dest() & 63);
                                    }
                                }
                                if a.scalar_write_mask() != 0 {
                                    touch_temp(&mut temps_used, &mut uses_al, a.scalar_dest(), a.is_scalar_dest_relative());
                                    if shader_type == ShaderType::Pixel && !a.is_scalar_dest_relative()
                                    {
                                        ps_written_temps |= 1u64 << (a.scalar_dest() & 63);
                                    }
                                }
                            }
                            ops.push(IrOp::Alu(a));
                        }
                        seq >>= 2;
                    }
                    blocks.push(CfBlock::Exec {
                        guard,
                        ends_shader: op.ends_shader(),
                        ops,
                    });
                }
                CfOpcode::LoopStart => {
                    has_non_linear_cf = true;
                    uses_al = true;
                    used_loop_constants.push(cf.loop_id());
                    blocks.push(CfBlock::LoopStart {
                        loop_id: cf.loop_id(),
                        target_cf: cf.target_address() as usize,
                        is_repeat: cf.loop_is_repeat(),
                    });
                }
                CfOpcode::LoopEnd => {
                    has_non_linear_cf = true;
                    uses_al = true;
                    used_loop_constants.push(cf.loop_id());
                    if cf.loop_is_predicated_break() {
                        uses_predicate = true;
                    }
                    blocks.push(CfBlock::LoopEnd {
                        loop_id: cf.loop_id(),
                        target_cf: cf.target_address() as usize,
                        is_predicated_break: cf.loop_is_predicated_break(),
                        condition: cf.condition(),
                    });
                }
                CfOpcode::CondJmp => {
                    has_non_linear_cf = true;
                    if cf.is_predicated() {
                        uses_predicate = true;
                    } else if !cf.is_unconditional() {
                        used_bool_constants.push(cf.bool_address());
                    }
                    blocks.push(CfBlock::CondJmp {
                        unconditional: cf.is_unconditional(),
                        predicated: cf.is_predicated(),
                        bool_addr: cf.bool_address(),
                        condition: cf.condition(),
                        target_cf: cf.target_address() as usize,
                    });
                }
                CfOpcode::CondCall => {
                    has_non_linear_cf = true;
                    if cf.is_predicated() {
                        uses_predicate = true;
                    } else if !cf.is_unconditional() {
                        used_bool_constants.push(cf.bool_address());
                    }
                    blocks.push(CfBlock::CondCall {
                        unconditional: cf.is_unconditional(),
                        predicated: cf.is_predicated(),
                        bool_addr: cf.bool_address(),
                        condition: cf.condition(),
                        target_cf: cf.target_address() as usize,
                    });
                }
                CfOpcode::Return => {
                    has_non_linear_cf = true;
                    blocks.push(CfBlock::Return);
                }
            }
        }

        used_vfetch_constants.sort_unstable();
        used_vfetch_constants.dedup();
        used_tfetch_constants.sort_unstable();
        used_tfetch_constants.dedup();
        used_float_constants.sort_unstable();
        used_float_constants.dedup();
        used_bool_constants.sort_unstable();
        used_bool_constants.dedup();
        used_loop_constants.sort_unstable();
        used_loop_constants.dedup();

        let interpolator_count = if interpolators_mask == 0 {
            0
        } else {
            (16 - interpolators_mask.leading_zeros()) as usize
        };

        Ok(Self {
            shader_type,
            hash: shader_hash(words),
            blocks,
            temps_used,
            uses_a0,
            uses_al,
            uses_predicate,
            uses_kill,
            uses_memexport,
            has_non_linear_cf,
            interpolators_mask,
            interpolator_count,
            exports_position,
            exported_colors_mask,
            exports_depth,
            used_vfetch_constants,
            used_tfetch_constants,
            used_float_constants,
            uses_dynamic_float_constants,
            used_bool_constants,
            used_loop_constants,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::gpu::ucode::{export, SCALAR_RETAIN_PREV, VECTOR_MAX};
    use crate::gpu::ucode_test::{alu, alloc, cf, exec, pack, shader, Alu};

    #[test]
    fn analyzes_vs_exports_vfetch_and_constants() {
        // vfetch_full const 1 (index=0, sel=1), FMT_32_32_FLOAT -> r1; export r1 -> VS_POSITION, c5 -> o0
        let vfetch = [(1 << 19) | (1 << 25) | (1 << 12), 37 << 16, 4];
        let exp_pos = alu(Alu {
            vdst: export::VS_POSITION,
            vmask: 0xF,
            vop: VECTOR_MAX,
            sop: SCALAR_RETAIN_PREV,
            export: true,
            reg: [1, 1, 0],
            temp: [true; 3],
            ..Default::default()
        });
        let exp_o0 = alu(Alu {
            vdst: export::VS_INTERPOLATOR_0,
            vmask: 0xF,
            vop: VECTOR_MAX,
            sop: SCALAR_RETAIN_PREV,
            export: true,
            reg: [5, 5, 0],
            temp: [false, false, true],
            ..Default::default()
        });
        // sequence bits: inst 0 = fetch (1), inst 1 = alu (0), inst 2 = alu (0) -> 0b00_00_01
        let words = shader(&[
            pack(alloc(1, 0), exec(2, 1, 3, 0b00_00_01, 0)),
            vfetch,
            exp_pos,
            exp_o0,
        ]);
        let ir = XenosShaderIr::analyze(&words, ShaderType::Vertex).unwrap();
        assert!(ir.exports_position);
        assert_eq!(ir.interpolators_mask, 1);
        assert_eq!(ir.interpolator_count, 1);
        assert_eq!(ir.used_vfetch_constants, vec![1]);
        assert_eq!(ir.used_float_constants, vec![5]);
        assert!(!ir.has_non_linear_cf);
    }

    #[test]
    fn analyzes_ps_kill_loops_and_interpolator_inputs() {
        // loop i0 -> L3; exec { kill_gt r0, c0; add oC0, r0, r1 }; endloop i0 -> L1; exece
        let kill_gt = alu(Alu {
            vop: 25, // kill_gt
            sop: SCALAR_RETAIN_PREV,
            reg: [0, 0, 0],
            temp: [true, false, true],
            ..Default::default()
        });
        let exp_col = alu(Alu {
            vdst: export::PS_COLOR_0,
            vmask: 0xF,
            vop: 0, // add
            sop: SCALAR_RETAIN_PREV,
            export: true,
            reg: [0, 1, 0],
            temp: [true; 3],
            ..Default::default()
        });
        let words = shader(&[
            pack(cf(7, 3, 0), exec(1, 2, 2, 0, 0)),
            pack(cf(8, 1, 0), exec(2, 2, 0, 0, 0)),
            kill_gt,
            exp_col,
        ]);
        let ir = XenosShaderIr::analyze(&words, ShaderType::Pixel).unwrap();
        assert!(ir.uses_kill);
        assert!(ir.has_non_linear_cf);
        assert_eq!(ir.used_loop_constants, vec![0]);
        assert_eq!(ir.used_float_constants, vec![256]);
        assert_eq!(ir.exported_colors_mask, 1);
        assert_eq!(ir.interpolators_mask, 0b11);
        assert_eq!(ir.interpolator_count, 2);
    }
}
