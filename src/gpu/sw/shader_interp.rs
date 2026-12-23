// Derived from Xenia (BSD-3-Clause), Copyright (c) 2013 Ben Vanik; file headers: Copyright 2022 Ben Vanik.
// See docs/THIRD_PARTY.md. Xenia Canary commit 451f915566d57436555c6eb4ee77bb4717eb01de:
//   src/xenia/gpu/ucode.h                       semantics of every ALU opcode (pseudo-code comments), exports
//   src/xenia/gpu/spirv_shader_translator_alu.cc  Shader Model 3 multiplication (+0 * anything = +0), max/maxa,
//                                                cube operand components, dot product order, mad as mul + add
//   src/xenia/gpu/spirv_shader_translator.cc     loop start/end (count, aL, step), predicated break, call/return
//   src/xenia/gpu/shader_translator.cc           operand and result decoding (see gpu/ucode_disasm.rs)
//
//! CPU interpreter for Xenos shader microcode. It runs one vertex or one pixel at a time: control flow, ALU
//! (vector + scalar), predicates, the address and loop registers, exports and pixel kill. Constants and fetches go
//! through a `ShaderEnv` (the GPU register file and guest memory in the emulator, a mock in tests).

use std::collections::HashMap;

use crate::gpu::ucode::*;

pub type Vec4 = [f32; 4];

/// Where constants and fetched data come from.
pub trait ShaderEnv {
    /// Float constant `index` (0..511; pixel shaders use 256..511).
    fn float_constant(&self, index: u32) -> Vec4;
    /// Boolean constant `index` (0..255).
    fn bool_constant(&self, index: u32) -> bool;
    /// Loop constant `index` (0..31): count in bits 0..7, initial aL in 8..15, signed step in 16..23.
    fn loop_constant(&self, index: u32) -> u32;
    /// A vertex fetch: `op` is the instruction (format, offset, ...), `full` the full fetch it takes the fetch
    /// constant and stride from (itself unless `op` is a mini fetch), `index` the source register value.
    fn vertex_fetch(&mut self, op: &FetchInstruction, full: &FetchInstruction, index: f32) -> Vec4;
    /// A texture fetch (tfetch*, getters): `coords` as read from the source register (unused components 0).
    fn texture_fetch(&mut self, op: &FetchInstruction, coords: Vec4) -> Vec4;
}

/// Values exported by a shader run; `None` = never written.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Exports {
    pub position: Option<Vec4>,
    pub point_size_edge_flag_kill_vertex: Option<Vec4>,
    pub interpolators: [Option<Vec4>; 16],
    pub colors: [Option<Vec4>; 4],
    pub depth: Option<f32>,
    /// Memory export (eA / eM#) writes seen; not executed.
    pub memexport_writes: u32,
}

/// The state of one shader thread.
#[derive(Debug, Clone)]
pub struct ShaderState {
    pub r: [Vec4; 64],
    /// Previous scalar result (ps).
    pub ps: f32,
    pub p0: bool,
    pub a0: i32,
    /// aL of the innermost loop.
    pub al: i32,
    pub killed: bool,
    pub exports: Exports,
    loop_stack: Vec<(u32, i32)>,
    call_stack: Vec<usize>,
}

impl ShaderState {
    /// The default state again, with only the first `temps` registers cleared (a shader that never addresses
    /// registers past them cannot observe the others).
    pub fn reset(&mut self, temps: usize) {
        for r in &mut self.r[..temps.min(64)] {
            *r = [0.0; 4];
        }
        self.ps = 0.0;
        self.p0 = false;
        self.a0 = 0;
        self.al = 0;
        self.killed = false;
        self.exports = Exports::default();
        self.loop_stack.clear();
        self.call_stack.clear();
    }

    /// `reset` for a pixel shader thread: a pixel shader exports only colors, depth and memory (see `alu`), so the
    /// other exports of a state that only ever ran pixel shaders are still unset.
    pub fn reset_pixel(&mut self, temps: usize) {
        for r in &mut self.r[..temps.min(64)] {
            *r = [0.0; 4];
        }
        self.ps = 0.0;
        self.p0 = false;
        self.a0 = 0;
        self.al = 0;
        self.killed = false;
        self.exports.colors = [None; 4];
        self.exports.depth = None;
        self.exports.memexport_writes = 0;
        self.loop_stack.clear();
        self.call_stack.clear();
    }
}

impl Default for ShaderState {
    fn default() -> Self {
        Self { r: [[0.0; 4]; 64], ps: 0.0, p0: false, a0: 0, al: 0, killed: false, exports: Exports::default(), loop_stack: Vec::new(), call_stack: Vec::new() }
    }
}

/// Control flow and ALU/fetch instructions executed before giving up (a shader stuck in a loop).
pub const STEP_LIMIT: u32 = 1_000_000;

/// Shader Model 3 multiplication: +0 or a denormal times anything (even NaN or infinity) is +0.
pub fn mul_sm3(a: f32, b: f32) -> f32 {
    if a.abs() < f32::MIN_POSITIVE || b.abs() < f32::MIN_POSITIVE {
        0.0
    } else {
        a * b
    }
}

fn clamp01(v: f32) -> f32 {
    // NClamp: NaN becomes 0
    if v >= 1.0 { 1.0 } else if v > 0.0 { v } else { 0.0 }
}

fn bool_f(b: bool) -> f32 {
    if b { 1.0 } else { 0.0 }
}

/// a0 = (int)clamp(floor(v), -256, 255) (NaN -> -256, as in the MSDN clamp).
fn address_from(v: f32) -> i32 {
    let f = v.floor();
    if !(f >= -256.0) { -256 } else if f > 255.0 { 255 } else { f as i32 }
}

/// Runs a shader on `state` until it ends. `words` is the whole microcode.
pub fn run(words: &[u32], shader_type: ShaderType, state: &mut ShaderState, env: &mut dyn ShaderEnv) -> Result<(), String> {
    CompiledShader::compile(words, shader_type, env).run(state, env)
}

/// A source operand decoded once.
#[derive(Debug, Clone, Copy)]
enum Operand {
    /// A constant at a fixed index: its final value (swizzle, abs and negate applied), read when compiling.
    Constant(Vec4),
    /// A temporary register (relative to aL when `relative`) or a constant indexed by a0 / aL, read at run time.
    Register { temp: bool, index: u32, relative: bool, a0: bool, base: u32, abs: bool, swizzle: [u8; 4], negate: bool },
}

impl Operand {
    /// read_source for ALU source `i` (1..=3).
    fn decode(op: &AluInstruction, i: u32, shader_type: ShaderType, env: &dyn ShaderEnv) -> Self {
        let reg = op.src_reg(i);
        let swizzle_bits = op.src_swizzle(i);
        let swizzle: [u8; 4] = std::array::from_fn(|c| swizzled_component_index(swizzle_bits, c as u32) as u8);
        let negate = op.src_negate(i);
        let base = if shader_type == ShaderType::Pixel { 256 } else { 0 };
        if op.src_is_temp(i) {
            return Operand::Register { temp: true, index: reg & 0x3F, relative: reg & 0x40 != 0, a0: false, base, abs: reg & 0x80 != 0, swizzle, negate };
        }
        let abs = op.abs_constants();
        if op.src_const_is_addressed(i) {
            return Operand::Register { temp: false, index: reg, relative: true, a0: op.is_const_address_register_relative(), base, abs, swizzle, negate };
        }
        let value = env.float_constant(base + (reg & 0xFF));
        Operand::Constant(std::array::from_fn(|c| {
            let v = value[swizzle[c] as usize];
            let v = if abs { v.abs() } else { v };
            if negate { -v } else { v }
        }))
    }

    #[inline(always)]
    fn read(&self, state: &ShaderState, env: &dyn ShaderEnv) -> Vec4 {
        match *self {
            Operand::Constant(v) => v,
            Operand::Register { temp, index, relative, a0, base, abs, swizzle, negate } => {
                let value = if temp {
                    state.r[temp_index(index, relative, state)]
                } else {
                    let index = index as i32 + if a0 { state.a0 } else { state.al };
                    env.float_constant(base + (index & 0xFF) as u32)
                };
                let mut out = [value[swizzle[0] as usize], value[swizzle[1] as usize], value[swizzle[2] as usize], value[swizzle[3] as usize]];
                if abs {
                    out = out.map(f32::abs);
                }
                if negate {
                    out = out.map(|v| -v);
                }
                out
            }
        }
    }
}

/// Where the scalar operation's operands come from (scalar_operands).
#[derive(Debug, Clone, Copy)]
enum ScalarSource {
    None,
    /// `a` = W and `b` = component `second` of source 3.
    Source3 { second: usize },
    /// The constant-register forms: `a` from a constant (fixed value, or indexed by a0 / aL) and `b` from a temporary.
    ConstTemp { constant: ConstScalar, temp: usize, temp_component: usize, abs: bool, negate: bool },
}

#[derive(Debug, Clone, Copy)]
enum ConstScalar {
    Fixed(f32),
    Indexed { index: u32, a0: bool, base: u32, component: usize },
}

/// Where an ALU instruction writes, decoded once.
#[derive(Debug, Clone, Copy)]
enum AluDest {
    /// Temporaries: the vector result to (index, relative) under its mask, the scalar result likewise.
    Temps { vector: (u32, bool), vector_mask: u32, scalar: (u32, bool), scalar_mask: u32 },
    /// An export to register `reg`: vector / scalar result components, constant 1 components, all written ones.
    Export { reg: u32, vector_mask: u32, scalar_mask: u32, one_mask: u32, mask: u32 },
}

/// An ALU instruction decoded once.
#[derive(Debug, Clone, Copy)]
struct CompiledAlu {
    predicate: Option<bool>,
    vector_clamp: bool,
    scalar_clamp: bool,
    dest: AluDest,
    vector_opcode: u32,
    vector_operands: usize,
    scalar_opcode: u32,
    sources: [Operand; 3],
    scalar: ScalarSource,
}

impl CompiledAlu {
    fn decode(op: AluInstruction, shader_type: ShaderType, env: &dyn ShaderEnv) -> Self {
        let vector_opcode = op.vector_opcode();
        let scalar_opcode = op.scalar_opcode();
        let sources = [1, 2, 3].map(|i| Operand::decode(&op, i, shader_type, env));
        let info = &SCALAR_OPCODES[scalar_opcode as usize];
        let scalar = if info.operand_count == 0 {
            ScalarSource::None
        } else if info.operand_count == 2 {
            let swizzle = op.src_swizzle(3);
            let (abs, negate) = (op.abs_constants(), op.src_negate(3));
            let base = if shader_type == ShaderType::Pixel { 256 } else { 0 };
            let component = swizzled_component_index(swizzle, 3) as usize;
            let constant = if op.src_const_is_addressed(3) {
                ConstScalar::Indexed { index: op.src_reg(3), a0: op.is_const_address_register_relative(), base, component }
            } else {
                let v = env.float_constant(base + (op.src_reg(3) & 0xFF))[component];
                let v = if abs { v.abs() } else { v };
                ConstScalar::Fixed(if negate { -v } else { v })
            };
            ScalarSource::ConstTemp {
                constant,
                temp: (op.scalar_const_reg_op_src_temp_reg() & 63) as usize,
                temp_component: swizzled_component_index(swizzle, 0) as usize,
                abs,
                negate,
            }
        } else {
            ScalarSource::Source3 { second: if VECTOR_OPCODES[vector_opcode as usize].operand_count() == 3 { 2 } else { 0 } }
        };
        let dest = if op.is_export() {
            let (vector_mask, scalar_mask) = (op.vector_op_result_write_mask(), op.scalar_op_result_write_mask());
            let (zero_mask, one_mask) = (op.constant_0_write_mask(), op.constant_1_write_mask());
            AluDest::Export { reg: op.vector_dest(), vector_mask, scalar_mask, one_mask, mask: vector_mask | scalar_mask | zero_mask | one_mask }
        } else {
            AluDest::Temps {
                vector: (op.vector_dest(), op.is_vector_dest_relative()),
                vector_mask: op.vector_write_mask(),
                scalar: (op.scalar_dest(), op.is_scalar_dest_relative()),
                scalar_mask: op.scalar_write_mask(),
            }
        };
        Self {
            predicate: op.is_predicated().then(|| op.predicate_condition()),
            vector_clamp: op.vector_clamp(),
            scalar_clamp: op.scalar_clamp(),
            dest,
            vector_opcode,
            vector_operands: VECTOR_OPCODES[vector_opcode as usize].operand_count() as usize,
            scalar_opcode,
            sources,
            scalar,
        }
    }

    #[inline(always)]
    fn scalar_operands(&self, state: &ShaderState, env: &dyn ShaderEnv, source3: &Vec4) -> (f32, f32) {
        match self.scalar {
            ScalarSource::None => (0.0, 0.0),
            ScalarSource::Source3 { second } => {
                // source 3 was just read when the vector operation takes three operands (nothing written since)
                let v = if self.vector_operands == 3 { *source3 } else { self.sources[2].read(state, env) };
                (v[3], v[second])
            }
            ScalarSource::ConstTemp { constant, temp, temp_component, abs, negate } => {
                let fix = |v: f32| {
                    let v = if abs { v.abs() } else { v };
                    if negate { -v } else { v }
                };
                let a = match constant {
                    ConstScalar::Fixed(v) => v,
                    ConstScalar::Indexed { index, a0, base, component } => {
                        let index = index as i32 + if a0 { state.a0 } else { state.al };
                        fix(env.float_constant(base + (index & 0xFF) as u32)[component])
                    }
                };
                (a, fix(state.r[temp][temp_component]))
            }
        }
    }
}

/// Static microcode decoding cached once per `(ShaderType, shader_hash)`: unpacked control flow,
/// temporary register high-water mark, ALU slot offsets, and the exact fixed float/bool constant
/// indices this shader reads (so per-draw constant hashing checks only referenced constants).
pub struct DecodedShader {
    shader_type: ShaderType,
    words: Vec<u32>,
    cf: Vec<CfInstruction>,
    alu_offsets: Vec<usize>,
    temps: usize,
    used_float_consts: Vec<u32>,
    used_bool_consts: Vec<u32>,
}

impl DecodedShader {
    pub fn decode(words: &[u32], shader_type: ShaderType) -> Self {
        let cf: Vec<CfInstruction> = (0..control_flow_length(words) * 2)
            .map(|index| {
                let pair = index / 2;
                unpack_cf_pair([words[pair * 3], words[pair * 3 + 1], words[pair * 3 + 2]])[index % 2]
            })
            .collect();
        let base_const = if shader_type == ShaderType::Pixel { 256u32 } else { 0u32 };
        let mut alu_offsets = Vec::new();
        let mut used_float_consts = Vec::new();
        let mut used_bool_consts = Vec::new();
        let mut temps = 0usize;
        let mut name = |index: u32, relative: bool| {
            temps = if relative { 64 } else { temps.max((index & 63) as usize + 1) };
        };

        for c in &cf {
            let cf_op = c.opcode();
            if matches!(cf_op, CfOpcode::CondExec | CfOpcode::CondExecEnd) {
                used_bool_consts.push(c.bool_address());
            }
            if !cf_op.is_exec() {
                continue;
            }
            let mut sequence = c.exec_sequence();
            for offset in c.exec_address()..c.exec_address() + c.exec_count() {
                let base = offset as usize * 3;
                if base + 3 <= words.len() {
                    let w = [words[base], words[base + 1], words[base + 2]];
                    if sequence & 1 == 0 {
                        let op = AluInstruction(w);
                        for i in 1..=3 {
                            if op.src_is_temp(i) {
                                name(op.src_reg(i) & 0x3F, op.src_reg(i) & 0x40 != 0);
                            } else if !op.src_const_is_addressed(i) {
                                used_float_consts.push(base_const + (op.src_reg(i) & 0xFF));
                            }
                        }
                        let scalar_info = &SCALAR_OPCODES[op.scalar_opcode() as usize];
                        if scalar_info.operand_count == 2 && !op.src_const_is_addressed(3) {
                            used_float_consts.push(base_const + (op.src_reg(3) & 0xFF));
                        }
                        name(op.scalar_const_reg_op_src_temp_reg(), false);
                        if !op.is_export() {
                            name(op.vector_dest(), op.is_vector_dest_relative());
                        }
                        name(op.scalar_dest(), op.is_scalar_dest_relative());
                        alu_offsets.push(offset as usize);
                    } else {
                        let op = FetchInstruction(w);
                        name(op.src(), op.is_src_relative());
                        name(op.dest(), op.is_dest_relative());
                    }
                }
                sequence >>= 2;
            }
        }
        alu_offsets.sort_unstable();
        alu_offsets.dedup();
        used_float_consts.sort_unstable();
        used_float_consts.dedup();
        used_bool_consts.sort_unstable();
        used_bool_consts.dedup();

        Self {
            shader_type,
            words: words.to_vec(),
            cf,
            alu_offsets,
            temps,
            used_float_consts,
            used_bool_consts,
        }
    }

    /// 64-bit FNV-1a digest of only the fixed float and bool constants referenced by this shader.
    pub fn constant_digest(&self, env: &dyn ShaderEnv) -> u64 {
        let mut h = 0xCBF2_9CE4_8422_2325u64;
        for &idx in &self.used_float_consts {
            let v = env.float_constant(idx);
            for comp in v {
                for b in comp.to_bits().to_le_bytes() {
                    h = (h ^ b as u64).wrapping_mul(0x0100_0000_01B3);
                }
            }
        }
        for &b_idx in &self.used_bool_consts {
            let b = u8::from(env.bool_constant(b_idx));
            h = (h ^ b as u64).wrapping_mul(0x0100_0000_01B3);
        }
        h
    }

    /// Produces a `CompiledShader` bound to `env`'s current constants without re-unpacking CF.
    pub fn compile_with_env(&self, env: &dyn ShaderEnv) -> CompiledShader {
        let mut alu = vec![None; self.words.len() / 3];
        for &offset in &self.alu_offsets {
            let base = offset * 3;
            let op = AluInstruction([self.words[base], self.words[base + 1], self.words[base + 2]]);
            alu[offset] = Some(CompiledAlu::decode(op, self.shader_type, env));
        }
        CompiledShader {
            shader_type: self.shader_type,
            words: self.words.clone(),
            cf: self.cf.clone(),
            alu,
            temps: self.temps,
        }
    }
}

/// A compiled software shader (and its optional 16-lane `BatchShader`) bound to a constant snapshot.
pub struct BoundShader {
    pub compiled: CompiledShader,
    pub batch: Option<BatchShader>,
}

const MAX_BOUND_SHADER_ENTRIES: usize = 512;

/// Two-level software shader cache:
/// 1. `decoded` caches static CF/ALU structure per `(ShaderType, shader_hash)`.
/// 2. `bound` caches constant-folded `(CompiledShader, Option<BatchShader>)` per `(ShaderType, shader_hash, const_digest)`.
#[derive(Default)]
pub struct ShaderCache {
    decoded: HashMap<(ShaderType, u64), DecodedShader>,
    bound: HashMap<(ShaderType, u64, u64), BoundShader>,
    pub hits: u64,
    pub misses: u64,
}

impl ShaderCache {
    pub fn new() -> Self {
        Self::default()
    }

    /// Pre-decodes static shader structure on `IM_LOAD*` so the first draw skips CF unpacking.
    pub fn predecode(&mut self, stage: ShaderType, hash: u64, words: &[u32]) {
        if words.is_empty() {
            return;
        }
        self.decoded
            .entry((stage, hash))
            .or_insert_with(|| DecodedShader::decode(words, stage));
    }

    pub fn decoded_count(&self) -> usize {
        self.decoded.len()
    }

    pub fn bound_count(&self) -> usize {
        self.bound.len()
    }

    /// Returns a cached `(CompiledShader, Option<BatchShader>)` matching `words` and the draw's
    /// referenced float/bool constants, compiling on miss.
    pub fn get_or_compile(
        &mut self,
        stage: ShaderType,
        hash: u64,
        words: &[u32],
        env: &dyn ShaderEnv,
    ) -> &BoundShader {
        let decoded = self
            .decoded
            .entry((stage, hash))
            .or_insert_with(|| DecodedShader::decode(words, stage));
        let digest = decoded.constant_digest(env);
        let key = (stage, hash, digest);
        if self.bound.contains_key(&key) {
            self.hits += 1;
            return self.bound.get(&key).expect("key just checked");
        }
        self.misses += 1;
        if self.bound.len() >= MAX_BOUND_SHADER_ENTRIES {
            self.bound.clear();
        }
        let compiled = decoded.compile_with_env(env);
        let batch = compiled.batch(env);
        self.bound.entry(key).or_insert(BoundShader { compiled, batch })
    }
}

/// A shader decoded once for a draw: control flow, and the ALU instructions with the constants they read at fixed
/// indices already resolved. Running it is the same as `run` on the same microcode and constants.
pub struct CompiledShader {
    shader_type: ShaderType,
    words: Vec<u32>,
    cf: Vec<CfInstruction>,
    alu: Vec<Option<CompiledAlu>>,
    /// Temporary registers the shader can address: one past the highest index it names, all 64 when it addresses
    /// any relatively.
    temps: usize,
}

impl CompiledShader {
    pub fn compile(words: &[u32], shader_type: ShaderType, env: &dyn ShaderEnv) -> Self {
        let cf: Vec<CfInstruction> = (0..control_flow_length(words) * 2)
            .map(|index| {
                let pair = index / 2;
                unpack_cf_pair([words[pair * 3], words[pair * 3 + 1], words[pair * 3 + 2]])[index % 2]
            })
            .collect();
        let mut alu = vec![None; words.len() / 3];
        let mut temps = 0usize;
        let mut name = |index: u32, relative: bool| temps = if relative { 64 } else { temps.max((index & 63) as usize + 1) };
        for c in cf.iter().filter(|c| c.opcode().is_exec()) {
            let mut sequence = c.exec_sequence();
            for offset in c.exec_address()..c.exec_address() + c.exec_count() {
                let base = offset as usize * 3;
                if base + 3 <= words.len() {
                    let w = [words[base], words[base + 1], words[base + 2]];
                    if sequence & 1 == 0 {
                        let op = AluInstruction(w);
                        for i in 1..=3 {
                            if op.src_is_temp(i) {
                                name(op.src_reg(i) & 0x3F, op.src_reg(i) & 0x40 != 0);
                            }
                        }
                        name(op.scalar_const_reg_op_src_temp_reg(), false);
                        if !op.is_export() {
                            name(op.vector_dest(), op.is_vector_dest_relative());
                        }
                        name(op.scalar_dest(), op.is_scalar_dest_relative());
                        alu[offset as usize] = Some(CompiledAlu::decode(op, shader_type, env));
                    } else {
                        let op = FetchInstruction(w);
                        name(op.src(), op.is_src_relative());
                        name(op.dest(), op.is_dest_relative());
                    }
                }
                sequence >>= 2;
            }
        }
        Self { shader_type, words: words.to_vec(), cf, alu, temps }
    }

    /// See `ShaderState::reset`.
    pub fn temps(&self) -> usize {
        self.temps
    }

    /// Runs the shader on `state` until it ends.
    pub fn run(&self, state: &mut ShaderState, env: &mut dyn ShaderEnv) -> Result<(), String> {
        let words = &self.words[..];
        let shader_type = self.shader_type;
        let cf_count = self.cf.len();
        let mut previous_vfetch_full = FetchInstruction::default();
        let mut steps = 0u32;
        let mut pc = 0usize;
        while pc < cf_count {
            steps += 1;
            if steps > STEP_LIMIT {
                return Err(format!("shader did not end after {} steps", STEP_LIMIT));
            }
            let cf = self.cf[pc];
            let mut next = pc + 1;
            let op = cf.opcode();
            match op {
                CfOpcode::Nop | CfOpcode::Alloc | CfOpcode::MarkVsFetchDone => {}
                _ if op.is_exec() => {
                    let run_body = match op {
                        CfOpcode::Exec | CfOpcode::ExecEnd => true,
                        CfOpcode::CondExecPred | CfOpcode::CondExecPredEnd => state.p0 == cf.condition(),
                        _ => env.bool_constant(cf.bool_address()) == cf.condition(),
                    };
                    if run_body {
                        let mut sequence = cf.exec_sequence();
                        for offset in cf.exec_address()..cf.exec_address() + cf.exec_count() {
                            let base = offset as usize * 3;
                            let w = words.get(base..base + 3).ok_or_else(|| format!("exec instruction {} past the end", offset))?;
                            if sequence & 1 != 0 {
                                fetch(&FetchInstruction([w[0], w[1], w[2]]), state, env, &mut previous_vfetch_full);
                            } else if let Some(alu_op) = &self.alu[offset as usize] {
                                alu(alu_op, shader_type, state, env);
                            }
                            sequence >>= 2;
                            steps += 1;
                        }
                    }
                    // the end of the shader does not depend on the condition
                    if op.ends_shader() {
                        return Ok(());
                    }
                }
                CfOpcode::LoopStart => {
                    let constant = env.loop_constant(cf.loop_id());
                    let count = constant & 0xFF;
                    if !cf.loop_is_repeat() {
                        // push: the outer aL comes back on endloop
                        state.loop_stack.push((count, state.al));
                        state.al = ((constant >> 8) & 0xFF) as i32;
                    } else {
                        state.loop_stack.push((count, state.al));
                    }
                    if count == 0 {
                        // skip the loop (the counter is checked at its end) to the instruction after endloop; Xenia
                        // leaves this loop's entry on its stack, here it is popped as endloop would
                        let (_, al) = state.loop_stack.pop().unwrap();
                        state.al = al;
                        next = cf.target_address() as usize;
                    }
                }
                CfOpcode::LoopEnd => {
                    let constant = env.loop_constant(cf.loop_id());
                    let (count, outer_al) = state.loop_stack.last().copied().unwrap_or((1, state.al));
                    let count = count.saturating_sub(1);
                    let break_now = count == 0 || (cf.loop_is_predicated_break() && state.p0 == cf.condition());
                    if break_now {
                        state.loop_stack.pop();
                        state.al = outer_al;
                    } else {
                        if let Some(top) = state.loop_stack.last_mut() {
                            top.0 = count;
                        }
                        state.al += ((constant >> 16) & 0xFF) as u8 as i8 as i32;
                        next = cf.target_address() as usize;
                    }
                }
                CfOpcode::CondCall | CfOpcode::CondJmp => {
                    let taken = if cf.is_unconditional() {
                        true
                    } else if cf.is_predicated() {
                        state.p0 == cf.condition()
                    } else {
                        env.bool_constant(cf.bool_address()) == cf.condition()
                    };
                    if taken {
                        if op == CfOpcode::CondCall {
                            state.call_stack.push(pc + 1);
                        }
                        next = cf.target_address() as usize;
                    }
                }
                CfOpcode::Return => match state.call_stack.pop() {
                    Some(r) => next = r,
                    None => return Ok(()),
                },
                _ => return Err(format!("unhandled control flow opcode {:?}", op)),
            }
            pc = next;
        }
        Ok(())
    }
}

/// The number of control flow pairs (Shader::AnalyzeUcode): up to the first exec's address.
pub fn control_flow_length(words: &[u32]) -> usize {
    let mut bound = words.len() / 3;
    let mut i = 0;
    while i < bound {
        for cf in unpack_cf_pair([words[i * 3], words[i * 3 + 1], words[i * 3 + 2]]) {
            if cf.opcode().is_exec() {
                bound = bound.min(cf.exec_address() as usize);
            }
        }
        i += 1;
    }
    bound
}

fn temp_index(index: u32, relative: bool, state: &ShaderState) -> usize {
    if relative { ((index as i32 + state.al) & 63) as usize } else { (index & 63) as usize }
}

/// One vector ALU operation. Returns the result and updates p0 / a0 / kill as the opcode does.
fn vector_op(opcode: u32, s: &[Vec4; 3], state: &mut ShaderState) -> Vec4 {
    let [a, b, c] = s;
    #[inline(always)]
    fn per_component(a: &Vec4, b: &Vec4, c: &Vec4, f: impl Fn(f32, f32, f32) -> f32) -> Vec4 {
        [f(a[0], b[0], c[0]), f(a[1], b[1], c[1]), f(a[2], b[2], c[2]), f(a[3], b[3], c[3])]
    }

    let splat = |v: f32| [v; 4];
    match opcode {
        0 => per_component(a, b, c, |x, y, _| x + y),
        1 => per_component(a, b, c, |x, y, _| mul_sm3(x, y)),
        2 => per_component(a, b, c, |x, y, _| if x >= y { x } else { y }),
        3 => per_component(a, b, c, |x, y, _| if x < y { x } else { y }),
        4 => per_component(a, b, c, |x, y, _| bool_f(x == y)),
        5 => per_component(a, b, c, |x, y, _| bool_f(x > y)),
        6 => per_component(a, b, c, |x, y, _| bool_f(x >= y)),
        7 => per_component(a, b, c, |x, y, _| bool_f(x != y)),
        8 => per_component(a, b, c, |x, _, _| x - x.floor()),
        9 => per_component(a, b, c, |x, _, _| x.trunc()),
        10 => per_component(a, b, c, |x, _, _| x.floor()),
        11 => per_component(a, b, c, |x, y, z| mul_sm3(x, y) + z),
        12 => per_component(a, b, c, |x, y, z| if x == 0.0 { y } else { z }),
        13 => per_component(a, b, c, |x, y, z| if x >= 0.0 { y } else { z }),
        14 => per_component(a, b, c, |x, y, z| if x > 0.0 { y } else { z }),
        15 => splat(((mul_sm3(a[0], b[0]) + mul_sm3(a[1], b[1])) + mul_sm3(a[2], b[2])) + mul_sm3(a[3], b[3])),
        16 => splat((mul_sm3(a[0], b[0]) + mul_sm3(a[1], b[1])) + mul_sm3(a[2], b[2])),
        17 => splat((mul_sm3(a[0], b[0]) + mul_sm3(a[1], b[1])) + c[0]),
        18 => {
            // operand 0 is .z_xy: z, x, y of the cube vector are its components 0, 2 and 3
            let (z, x, y) = (a[0], a[2], a[3]);
            if z.abs() >= x.abs() && z.abs() >= y.abs() {
                [-y, if z < 0.0 { -x } else { x }, 2.0 * z, if z < 0.0 { 5.0 } else { 4.0 }]
            } else if y.abs() >= x.abs() {
                [if y < 0.0 { -z } else { z }, x, 2.0 * y, if y < 0.0 { 3.0 } else { 2.0 }]
            } else {
                [-y, if x < 0.0 { z } else { -z }, 2.0 * x, if x < 0.0 { 1.0 } else { 0.0 }]
            }
        }
        19 => {
            let v = if a[0] > a[1] && a[0] > a[2] && a[0] > a[3] {
                a[0]
            } else if a[1] > a[2] && a[1] > a[3] {
                a[1]
            } else if a[2] > a[3] {
                a[2]
            } else {
                a[3]
            };
            splat(v)
        }
        20..=23 => {
            let test = |x: f32, y: f32| match opcode {
                20 => x == 0.0 && y == 0.0,
                21 => x == 0.0 && y != 0.0,
                22 => x == 0.0 && y > 0.0,
                _ => x == 0.0 && y >= 0.0,
            };
            state.p0 = test(a[3], b[3]);
            splat(if test(a[0], b[0]) { 0.0 } else { a[0] + 1.0 })
        }
        24..=27 => {
            let test = |x: f32, y: f32| match opcode {
                24 => x == y,
                25 => x > y,
                26 => x >= y,
                _ => x != y,
            };
            let kill = (0..4).any(|i| test(a[i], b[i]));
            state.killed |= kill;
            splat(bool_f(kill))
        }
        28 => [1.0, mul_sm3(a[1], b[1]), a[2], b[3]],
        29 => {
            state.a0 = address_from(a[3] + 0.5);
            per_component(a, b, c, |x, y, _| if x >= y { x } else { y })
        }
        // opcode_30 / opcode_31: no operation defined
        _ => splat(0.0),
    }
}

/// One scalar ALU operation; updates p0 / a0 / kill as the opcode does.
fn scalar_op(opcode: u32, a: f32, b: f32, state: &mut ShaderState) -> f32 {
    let ps = state.ps;
    let setp = |state: &mut ShaderState, cond: bool, else_value: f32| -> f32 {
        state.p0 = cond;
        if cond { 0.0 } else { else_value }
    };
    let kill = |state: &mut ShaderState, cond: bool| -> f32 {
        state.killed |= cond;
        bool_f(cond)
    };
    let clamp_inf = |t: f32, neg: f32, pos: f32| if t == f32::NEG_INFINITY { neg } else if t == f32::INFINITY { pos } else { t };
    let rcp = |x: f32| if x == 1.0 { 1.0 } else { 1.0 / x };
    let rsq = |x: f32| if x == 1.0 { 1.0 } else { 1.0 / x.sqrt() };
    match opcode {
        0 => a + b,
        1 => a + ps,
        2 => mul_sm3(a, b),
        3 => mul_sm3(a, ps),
        4 => {
            if ps == -f32::MAX || !ps.is_finite() || !b.is_finite() || b <= 0.0 { -f32::MAX } else { mul_sm3(a, ps) }
        }
        5 => if a >= b { a } else { b },
        6 => if a < b { a } else { b },
        7 => bool_f(a == 0.0),
        8 => bool_f(a > 0.0),
        9 => bool_f(a >= 0.0),
        10 => bool_f(a != 0.0),
        11 => a - a.floor(),
        12 => a.trunc(),
        13 => a.floor(),
        14 => if a == 0.0 { 1.0 } else { a.exp2() },
        15 => {
            let t = if a == 1.0 { 0.0 } else { a.log2() };
            if t == f32::NEG_INFINITY { -f32::MAX } else { t }
        }
        16 => if a == 1.0 { 0.0 } else { a.log2() },
        17 => clamp_inf(rcp(a), -f32::MAX, f32::MAX),
        18 => clamp_inf(rcp(a), -0.0, 0.0),
        19 => rcp(a),
        20 => clamp_inf(rsq(a), -f32::MAX, f32::MAX),
        21 => clamp_inf(rsq(a), -0.0, 0.0),
        22 => rsq(a),
        23 | 24 => {
            state.a0 = address_from(if opcode == 23 { a + 0.5 } else { a });
            if a >= b { a } else { b }
        }
        25 => a - b,
        26 => a - ps,
        27 => setp(state, a == 0.0, 1.0),
        28 => setp(state, a != 0.0, 1.0),
        29 => setp(state, a > 0.0, 1.0),
        30 => setp(state, a >= 0.0, 1.0),
        31 => {
            if a == 1.0 {
                setp(state, true, 0.0)
            } else {
                setp(state, false, if a == 0.0 { 1.0 } else { a })
            }
        }
        32 => setp(state, a - 1.0 <= 0.0, a - 1.0),
        33 => {
            state.p0 = false;
            f32::MAX
        }
        34 => setp(state, a == 0.0, a),
        35 => kill(state, a == 0.0),
        36 => kill(state, a > 0.0),
        37 => kill(state, a >= 0.0),
        38 => kill(state, a != 0.0),
        39 => kill(state, a == 1.0),
        40 => a.sqrt(),
        42 | 43 => mul_sm3(a, b),
        44 | 45 => a + b,
        46 | 47 => a - b,
        48 => a.sin(),
        49 => a.cos(),
        50 => ps,
        // opcode_41, opcode_51..63: no operation defined
        _ => 0.0,
    }
}

/// Writes `value` to temporary register `index` under `mask`.
fn write_temp(state: &mut ShaderState, index: usize, mask: u32, value: Vec4) {
    match mask {
        0 => return,
        0xF => {
            state.r[index] = value;
            return;
        }
        _ => {}
    }
    for (c, v) in value.iter().enumerate() {
        if mask & (1 << c) != 0 {
            state.r[index][c] = *v;
        }
    }
}

/// Merges `value` into an export under `mask` (components never written stay 0).
fn write_export(slot: &mut Option<Vec4>, mask: u32, value: Vec4) {
    if mask == 0 {
        return;
    }
    let out = slot.get_or_insert([0.0; 4]);
    for (c, v) in value.iter().enumerate() {
        if mask & (1 << c) != 0 {
            out[c] = *v;
        }
    }
}

/// One ALU instruction: both operations read their sources first, then write.
fn alu(compiled: &CompiledAlu, shader_type: ShaderType, state: &mut ShaderState, env: &dyn ShaderEnv) {
    if compiled.predicate.is_some_and(|condition| state.p0 != condition) {
        return;
    }
    let (vector_opcode, scalar_opcode) = (compiled.vector_opcode, compiled.scalar_opcode);
    let mut sources = [[0.0f32; 4]; 3];
    for (i, source) in sources.iter_mut().enumerate().take(compiled.vector_operands) {
        *source = compiled.sources[i].read(state, env);
    }
    let (a, b) = compiled.scalar_operands(state, env, &sources[2]);

    let mut vector = vector_op(vector_opcode, &sources, state);
    let mut scalar = scalar_op(scalar_opcode, a, b, state);
    state.ps = scalar;
    if compiled.vector_clamp {
        vector = vector.map(clamp01);
    }
    if compiled.scalar_clamp {
        scalar = clamp01(scalar);
    }

    let (reg, vmask, smask, one_mask, mask) = match compiled.dest {
        AluDest::Temps { vector: (vd, vrel), vector_mask, scalar: (sd, srel), scalar_mask } => {
            write_temp(state, temp_index(vd, vrel, state), vector_mask, vector);
            write_temp(state, temp_index(sd, srel, state), scalar_mask, [scalar; 4]);
            return;
        }
        AluDest::Export { reg, vector_mask, scalar_mask, one_mask, mask } => (reg, vector_mask, scalar_mask, one_mask, mask),
    };
    // an export: vector and scalar components, constant 0 and 1 components, into the register in vector_dest
    let mut value = [0.0; 4];
    for c in 0..4 {
        value[c] = if vmask & (1 << c) != 0 {
            vector[c]
        } else if smask & (1 << c) != 0 {
            scalar
        } else if one_mask & (1 << c) != 0 {
            1.0
        } else {
            0.0
        };
    }
    let ex = &mut state.exports;
    match (shader_type, reg) {
        (_, export::EXPORT_ADDRESS) | (_, export::EXPORT_DATA_0..=export::EXPORT_DATA_4) => ex.memexport_writes += 1,
        (ShaderType::Vertex, export::VS_INTERPOLATOR_0..=export::VS_INTERPOLATOR_15) => write_export(&mut ex.interpolators[reg as usize], mask, value),
        (ShaderType::Vertex, export::VS_POSITION) => write_export(&mut ex.position, mask, value),
        (ShaderType::Vertex, export::VS_POINT_SIZE_EDGE_FLAG_KILL_VERTEX) => write_export(&mut ex.point_size_edge_flag_kill_vertex, mask, value),
        (ShaderType::Pixel, export::PS_COLOR_0..=export::PS_COLOR_3) => write_export(&mut ex.colors[reg as usize], mask, value),
        (ShaderType::Pixel, export::PS_DEPTH) => {
            if mask & 1 != 0 {
                ex.depth = Some(value[0]);
            }
        }
        _ => {}
    }
}

/// One fetch instruction: the result goes to a temporary register through the destination swizzle.
fn fetch(op: &FetchInstruction, state: &mut ShaderState, env: &mut dyn ShaderEnv, previous_vfetch_full: &mut FetchInstruction) {
    if op.is_predicated() && state.p0 != op.predicate_condition() {
        return;
    }
    let value = match op.opcode() {
        FetchOpcode::VertexFetch => {
            let full = if op.vf_is_mini_fetch() { *previous_vfetch_full } else { *op };
            if !op.vf_is_mini_fetch() {
                *previous_vfetch_full = *op;
            }
            let src = state.r[temp_index(full.src(), full.is_src_relative(), state)];
            env.vertex_fetch(op, &full, src[(full.vf_src_swizzle() & 3) as usize])
        }
        FetchOpcode::SetTextureLod | FetchOpcode::SetTextureGradientsHorz | FetchOpcode::SetTextureGradientsVert => {
            // texture LOD / gradient state for later fetches: not modeled
            return;
        }
        FetchOpcode::Unknown(_) => return,
        _ => {
            let src = state.r[temp_index(op.src(), op.is_src_relative(), state)];
            let count = fetch_dimension_component_count(op.tf_dimension()) as usize;
            let swizzle = op.tf_src_swizzle();
            let mut coords = [0.0; 4];
            for (j, c) in coords.iter_mut().enumerate().take(count.max(2)) {
                *c = src[((swizzle >> (2 * j)) & 3) as usize];
            }
            env.texture_fetch(op, coords)
        }
    };
    let dest = temp_index(op.dest(), op.is_dest_relative(), state);
    let swizzle = op.dest_swizzle();
    for c in 0..4 {
        match fetch_dest_component_swizzle(swizzle, c as u32) {
            s @ 0..=3 => state.r[dest][c] = value[s as usize],
            5 => state.r[dest][c] = 1.0,
            7 => {}
            _ => state.r[dest][c] = 0.0,
        }
    }
}

/// Pixels a `BatchShader` runs together.
pub const LANES: usize = 16;

/// One instruction of a batched shader.
enum BatchOp {
    Alu(CompiledAlu),
    TextureFetch(FetchInstruction),
}

/// A pixel shader flattened for running on `LANES` pixels at once: straight-line code whose control flow depends
/// only on the draw's boolean constants (resolved here), ALU instructions without predication or relative
/// addressing, texture fetches. Each instruction goes over all the pixels before the next one, through the same
/// `vector_op` / `scalar_op` as `CompiledShader::run`, so every pixel gets the same result as a run of its own.
pub struct BatchShader {
    ops: Vec<BatchOp>,
    temps: usize,
}

/// The state of `LANES` pixel shader threads: registers by index then pixel, and what `ShaderState` keeps per
/// thread that a batched shader can observe (ps) or export (kill, colors, depth). p0 and a0 are only read by
/// predication and relative addressing, which a batched shader has none of.
pub struct BatchState {
    pub r: Vec<[Vec4; LANES]>,
    ps: [f32; LANES],
    pub killed: [bool; LANES],
    pub colors: [[Option<Vec4>; 4]; LANES],
    pub depth: [Option<f32>; LANES],
}

impl Default for BatchState {
    fn default() -> Self {
        Self { r: vec![[[0.0; 4]; LANES]; 64], ps: [0.0; LANES], killed: [false; LANES], colors: [[None; 4]; LANES], depth: [None; LANES] }
    }
}

impl BatchState {
    /// `ShaderState::reset_pixel` for the first `lanes` pixels.
    pub fn reset(&mut self, temps: usize, lanes: usize) {
        for r in &mut self.r[..temps.min(64)] {
            r[..lanes].fill([0.0; 4]);
        }
        self.ps[..lanes].fill(0.0);
        self.killed[..lanes].fill(false);
        self.colors[..lanes].fill([None; 4]);
        self.depth[..lanes].fill(None);
    }
}

impl Operand {
    /// A temporary or constant operand a batched shader can read without per-thread addressing.
    fn is_batchable(&self) -> bool {
        matches!(*self, Operand::Constant(_) | Operand::Register { temp: true, relative: false, .. })
    }

    /// `read` for the first `lanes` pixels of a batch.
    #[inline(always)]
    fn read_batch(&self, st: &BatchState, lanes: usize, out: &mut [Vec4; LANES]) {
        match *self {
            Operand::Constant(v) => out[..lanes].fill(v),
            Operand::Register { index, abs, swizzle, negate, .. } => {
                let reg = &st.r[(index & 63) as usize];
                if swizzle == [0, 1, 2, 3] {
                    out[..lanes].copy_from_slice(&reg[..lanes]);
                } else {
                    let [x, y, z, w] = swizzle.map(usize::from);
                    for lane in 0..lanes {
                        let value = &reg[lane];
                        out[lane] = [value[x], value[y], value[z], value[w]];
                    }
                }
                if abs {
                    for v in &mut out[..lanes] {
                        *v = v.map(f32::abs);
                    }
                }
                if negate {
                    for v in &mut out[..lanes] {
                        *v = v.map(|x| -x);
                    }
                }
            }
        }
    }
}

impl CompiledShader {
    /// The shader as a `BatchShader` when it has nothing that differs between pixels in its control flow or
    /// addressing; None otherwise (it then runs one pixel at a time).
    pub fn batch(&self, env: &dyn ShaderEnv) -> Option<BatchShader> {
        if self.shader_type != ShaderType::Pixel {
            return None;
        }
        let mut ops = Vec::new();
        for cf in &self.cf {
            let op = cf.opcode();
            match op {
                CfOpcode::Nop | CfOpcode::Alloc | CfOpcode::MarkVsFetchDone => continue,
                CfOpcode::CondExecPred | CfOpcode::CondExecPredEnd => return None,
                _ if op.is_exec() => {}
                _ => return None,
            }
            let run_body = match op {
                CfOpcode::Exec | CfOpcode::ExecEnd => true,
                _ => env.bool_constant(cf.bool_address()) == cf.condition(),
            };
            if run_body {
                let mut sequence = cf.exec_sequence();
                for offset in cf.exec_address()..cf.exec_address() + cf.exec_count() {
                    let base = offset as usize * 3;
                    let w = self.words.get(base..base + 3)?;
                    if sequence & 1 != 0 {
                        let f = FetchInstruction([w[0], w[1], w[2]]);
                        match f.opcode() {
                            FetchOpcode::VertexFetch => return None,
                            FetchOpcode::SetTextureLod | FetchOpcode::SetTextureGradientsHorz | FetchOpcode::SetTextureGradientsVert | FetchOpcode::Unknown(_) => {}
                            _ if f.is_predicated() || f.is_src_relative() || f.is_dest_relative() => return None,
                            _ => ops.push(BatchOp::TextureFetch(f)),
                        }
                    } else if let Some(alu) = &self.alu[offset as usize] {
                        let reads_third = matches!(alu.scalar, ScalarSource::Source3 { .. }) && alu.vector_operands < 3;
                        let sources_ok = alu.sources.iter().take(if reads_third { 3 } else { alu.vector_operands }).all(Operand::is_batchable);
                        let scalar_ok = !matches!(alu.scalar, ScalarSource::ConstTemp { constant: ConstScalar::Indexed { .. }, .. });
                        let dest_ok = !matches!(alu.dest, AluDest::Temps { vector: (_, true), .. } | AluDest::Temps { scalar: (_, true), .. });
                        if alu.predicate.is_some() || !sources_ok || !scalar_ok || !dest_ok {
                            return None;
                        }
                        ops.push(BatchOp::Alu(*alu));
                    }
                    sequence >>= 2;
                }
            }
            if op.ends_shader() {
                return Some(BatchShader { ops, temps: self.temps });
            }
        }
        Some(BatchShader { ops, temps: self.temps })
    }
}

impl BatchShader {
    /// See `ShaderState::reset`.
    pub fn temps(&self) -> usize {
        self.temps
    }

    /// Runs the shader on the first `lanes` pixels of `st`.
    pub fn run(&self, st: &mut BatchState, lanes: usize, env: &mut dyn ShaderEnv) {
        // the scratch thread vector_op / scalar_op read ps from and report kills to
        let mut scratch = ShaderState::default();
        let mut sources = [[[0.0f32; 4]; LANES]; 3];
        let mut scalar_a = [0.0f32; LANES];
        let mut scalar_b = [0.0f32; LANES];
        let mut third = [[0.0f32; 4]; LANES];
        let mut vectors = [[0.0f32; 4]; LANES];
        let mut scalars = [0.0f32; LANES];
        for op in &self.ops {
            let alu = match op {
                BatchOp::Alu(alu) => alu,
                BatchOp::TextureFetch(f) => {
                    batch_texture_fetch(f, st, lanes, env);
                    continue;
                }
            };
            // as in `alu`: the operands the vector operation does not take are 0
            for (i, source) in sources.iter_mut().enumerate() {
                if i < alu.vector_operands {
                    alu.sources[i].read_batch(st, lanes, source);
                } else {
                    source[..lanes].fill([0.0; 4]);
                }
            }
            match alu.scalar {
                ScalarSource::None => {
                    scalar_a[..lanes].fill(0.0);
                    scalar_b[..lanes].fill(0.0);
                }
                ScalarSource::Source3 { second } => {
                    let source3 = if alu.vector_operands == 3 {
                        &sources[2]
                    } else {
                        alu.sources[2].read_batch(st, lanes, &mut third);
                        &third
                    };
                    for lane in 0..lanes {
                        scalar_a[lane] = source3[lane][3];
                        scalar_b[lane] = source3[lane][second];
                    }
                }
                ScalarSource::ConstTemp { constant, temp, temp_component, abs, negate } => {
                    let ConstScalar::Fixed(a) = constant else { unreachable!("indexed constants are not batched") };
                    for lane in 0..lanes {
                        let v = st.r[temp][lane][temp_component];
                        let v = if abs { v.abs() } else { v };
                        scalar_a[lane] = a;
                        scalar_b[lane] = if negate { -v } else { v };
                    }
                }
            }
            // the common operations over all the pixels at once; the others (and those that set p0 / a0 / kill) one
            // pixel at a time through vector_op / scalar_op
            let vector_done = vector_batch(alu.vector_opcode, &sources, lanes, &mut vectors);
            let scalar_done = scalar_batch(alu.scalar_opcode, &scalar_a, &scalar_b, &st.ps, lanes, &mut scalars);
            if !(vector_done && scalar_done) {
                for lane in 0..lanes {
                    scratch.ps = st.ps[lane];
                    scratch.killed = false;
                    let operands = [sources[0][lane], sources[1][lane], sources[2][lane]];
                    if !vector_done {
                        vectors[lane] = vector_op(alu.vector_opcode, &operands, &mut scratch);
                    }
                    if !scalar_done {
                        scalars[lane] = scalar_op(alu.scalar_opcode, scalar_a[lane], scalar_b[lane], &mut scratch);
                    }
                    st.killed[lane] |= scratch.killed;
                }
            }
            // as in `alu`: ps takes the scalar result before the clamp, then the vector result is written before the
            // scalar one
            st.ps[..lanes].copy_from_slice(&scalars[..lanes]);
            if alu.vector_clamp {
                for v in &mut vectors[..lanes] {
                    *v = v.map(clamp01);
                }
            }
            if alu.scalar_clamp {
                for v in &mut scalars[..lanes] {
                    *v = clamp01(*v);
                }
            }
            match alu.dest {
                AluDest::Temps { vector: (vd, _), vector_mask, scalar: (sd, _), scalar_mask } => {
                    write_vector_lanes(&mut st.r[(vd & 63) as usize], vector_mask, &vectors, lanes);
                    write_scalar_lanes(&mut st.r[(sd & 63) as usize], scalar_mask, &scalars, lanes);
                }
                AluDest::Export { reg, vector_mask, scalar_mask, one_mask, mask } => {
                    for lane in 0..lanes {
                        let mut value = [0.0; 4];
                        for c in 0..4 {
                            value[c] = if vector_mask & (1 << c) != 0 {
                                vectors[lane][c]
                            } else if scalar_mask & (1 << c) != 0 {
                                scalars[lane]
                            } else if one_mask & (1 << c) != 0 {
                                1.0
                            } else {
                                0.0
                            };
                        }
                        match reg {
                            export::PS_COLOR_0..=export::PS_COLOR_3 => write_export(&mut st.colors[lane][reg as usize], mask, value),
                            export::PS_DEPTH if mask & 1 != 0 => st.depth[lane] = Some(value[0]),
                            // memory exports are only counted by `run`; other registers are not pixel exports
                            _ => {}
                        }
                    }
                }
            }
        }
    }
}

/// `write_temp` of the vector results of the first `lanes` pixels into one register.
#[inline(always)]
fn write_vector_lanes(reg: &mut [Vec4; LANES], mask: u32, values: &[Vec4; LANES], lanes: usize) {
    match mask {
        0 => {}
        0xF => reg[..lanes].copy_from_slice(&values[..lanes]),
        _ => {
            for c in (0..4).filter(|c| mask & (1 << c) != 0) {
                for lane in 0..lanes {
                    reg[lane][c] = values[lane][c];
                }
            }
        }
    }
}

/// `write_temp` of the scalar results (replicated) of the first `lanes` pixels into one register.
#[inline(always)]
fn write_scalar_lanes(reg: &mut [Vec4; LANES], mask: u32, values: &[f32; LANES], lanes: usize) {
    for c in (0..4).filter(|c| mask & (1 << c) != 0) {
        for lane in 0..lanes {
            reg[lane][c] = values[lane];
        }
    }
}

/// `vector_op` over the first `lanes` pixels for the opcodes that only compute (no p0 / a0 / kill): the same
/// operations in the same order, so the same results. False for the other opcodes.
#[inline(always)]
fn vector_batch(opcode: u32, s: &[[Vec4; LANES]; 3], lanes: usize, out: &mut [Vec4; LANES]) -> bool {
    #[inline(always)]
    fn each(s: &[[Vec4; LANES]; 3], lanes: usize, out: &mut [Vec4; LANES], f: impl Fn(f32, f32, f32) -> f32) {
        for lane in 0..lanes {
            let (a, b, c) = (&s[0][lane], &s[1][lane], &s[2][lane]);
            out[lane] = [f(a[0], b[0], c[0]), f(a[1], b[1], c[1]), f(a[2], b[2], c[2]), f(a[3], b[3], c[3])];
        }
    }
    #[inline(always)]
    fn splat(s: &[[Vec4; LANES]; 3], lanes: usize, out: &mut [Vec4; LANES], f: impl Fn(&Vec4, &Vec4, &Vec4) -> f32) {
        for lane in 0..lanes {
            out[lane] = [f(&s[0][lane], &s[1][lane], &s[2][lane]); 4];
        }
    }
    match opcode {
        0 => each(s, lanes, out, |x, y, _| x + y),
        1 => each(s, lanes, out, |x, y, _| mul_sm3(x, y)),
        2 => each(s, lanes, out, |x, y, _| if x >= y { x } else { y }),
        3 => each(s, lanes, out, |x, y, _| if x < y { x } else { y }),
        4 => each(s, lanes, out, |x, y, _| bool_f(x == y)),
        5 => each(s, lanes, out, |x, y, _| bool_f(x > y)),
        6 => each(s, lanes, out, |x, y, _| bool_f(x >= y)),
        7 => each(s, lanes, out, |x, y, _| bool_f(x != y)),
        8 => each(s, lanes, out, |x, _, _| x - x.floor()),
        10 => each(s, lanes, out, |x, _, _| x.floor()),
        11 => each(s, lanes, out, |x, y, z| mul_sm3(x, y) + z),
        12 => each(s, lanes, out, |x, y, z| if x == 0.0 { y } else { z }),
        13 => each(s, lanes, out, |x, y, z| if x >= 0.0 { y } else { z }),
        14 => each(s, lanes, out, |x, y, z| if x > 0.0 { y } else { z }),
        15 => splat(s, lanes, out, |a, b, _| ((mul_sm3(a[0], b[0]) + mul_sm3(a[1], b[1])) + mul_sm3(a[2], b[2])) + mul_sm3(a[3], b[3])),
        16 => splat(s, lanes, out, |a, b, _| (mul_sm3(a[0], b[0]) + mul_sm3(a[1], b[1])) + mul_sm3(a[2], b[2])),
        17 => splat(s, lanes, out, |a, b, c| (mul_sm3(a[0], b[0]) + mul_sm3(a[1], b[1])) + c[0]),
        _ => return false,
    }
    true
}

/// `scalar_op` over the first `lanes` pixels for the opcodes that only compute; `ps` is each pixel's previous
/// scalar result. False for the other opcodes.
#[inline(always)]
fn scalar_batch(opcode: u32, a: &[f32; LANES], b: &[f32; LANES], ps: &[f32; LANES], lanes: usize, out: &mut [f32; LANES]) -> bool {
    #[inline(always)]
    fn each(a: &[f32; LANES], b: &[f32; LANES], ps: &[f32; LANES], lanes: usize, out: &mut [f32; LANES], f: impl Fn(f32, f32, f32) -> f32) {
        for lane in 0..lanes {
            out[lane] = f(a[lane], b[lane], ps[lane]);
        }
    }
    match opcode {
        0 | 44 | 45 => each(a, b, ps, lanes, out, |a, b, _| a + b),
        1 => each(a, b, ps, lanes, out, |a, _, ps| a + ps),
        2 | 42 | 43 => each(a, b, ps, lanes, out, |a, b, _| mul_sm3(a, b)),
        3 => each(a, b, ps, lanes, out, |a, _, ps| mul_sm3(a, ps)),
        5 => each(a, b, ps, lanes, out, |a, b, _| if a >= b { a } else { b }),
        6 => each(a, b, ps, lanes, out, |a, b, _| if a < b { a } else { b }),
        25 | 46 | 47 => each(a, b, ps, lanes, out, |a, b, _| a - b),
        26 => each(a, b, ps, lanes, out, |a, _, ps| a - ps),
        40 => each(a, b, ps, lanes, out, |a, _, _| a.sqrt()),
        50 => out[..lanes].copy_from_slice(&ps[..lanes]),
        _ => return false,
    }
    true
}

/// `fetch` (texture fetches) for the first `lanes` pixels of a batch.
fn batch_texture_fetch(op: &FetchInstruction, st: &mut BatchState, lanes: usize, env: &mut dyn ShaderEnv) {
    let (src, dest) = ((op.src() & 63) as usize, (op.dest() & 63) as usize);
    let count = fetch_dimension_component_count(op.tf_dimension()) as usize;
    let swizzle = op.tf_src_swizzle();
    let dest_swizzle = op.dest_swizzle();
    for lane in 0..lanes {
        let s = st.r[src][lane];
        let mut coords = [0.0; 4];
        for (j, c) in coords.iter_mut().enumerate().take(count.max(2)) {
            *c = s[((swizzle >> (2 * j)) & 3) as usize];
        }
        let value = env.texture_fetch(op, coords);
        let d = &mut st.r[dest][lane];
        for c in 0..4 {
            match fetch_dest_component_swizzle(dest_swizzle, c as u32) {
                s @ 0..=3 => d[c] = value[s as usize],
                5 => d[c] = 1.0,
                7 => {}
                _ => d[c] = 0.0,
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::gpu::ucode_test::{alu as enc, cf, exec, pack, shader, Alu};

    struct Mock {
        c: Vec<Vec4>,
        bools: [bool; 256],
        loops: [u32; 32],
        vertex_fetches: Vec<(u32, f32)>,
        texture_coords: Vec<Vec4>,
    }

    impl Mock {
        fn new() -> Self {
            Self { c: vec![[0.0; 4]; 512], bools: [false; 256], loops: [0; 32], vertex_fetches: Vec::new(), texture_coords: Vec::new() }
        }
    }

    impl ShaderEnv for Mock {
        fn float_constant(&self, index: u32) -> Vec4 {
            self.c[index as usize]
        }
        fn bool_constant(&self, index: u32) -> bool {
            self.bools[index as usize]
        }
        fn loop_constant(&self, index: u32) -> u32 {
            self.loops[index as usize]
        }
        fn vertex_fetch(&mut self, op: &FetchInstruction, full: &FetchInstruction, index: f32) -> Vec4 {
            self.vertex_fetches.push((full.vf_fetch_constant_index(), index));
            [index * 10.0, op.vf_offset() as f32, 2.0, 3.0]
        }
        fn texture_fetch(&mut self, _op: &FetchInstruction, coords: Vec4) -> Vec4 {
            self.texture_coords.push(coords);
            [0.25, 0.5, 0.75, 1.0]
        }
    }

    const EXEC: u32 = 1;
    const EXEC_END: u32 = 2;
    const CLEAN: u32 = 1 << 9;

    /// exece over `body` (ALU unless the sequence says fetch), starting at instruction 1.
    fn run_body(ty: ShaderType, body: &[[u32; 3]], sequence: u32, env: &mut Mock, setup: impl FnOnce(&mut ShaderState)) -> ShaderState {
        let mut parts = vec![pack(exec(EXEC_END, 1, body.len() as u32, sequence, CLEAN), cf(0, 0, 0))];
        parts.extend_from_slice(body);
        let mut state = ShaderState::default();
        setup(&mut state);
        run(&shader(&parts), ty, &mut state, env).unwrap();
        state
    }

    /// r1 = vector opcode (r2, r3, r4).
    fn vector(opcode: u32, a: Vec4, b: Vec4, c: Vec4) -> (Vec4, ShaderState) {
        let i = enc(Alu { vdst: 1, vmask: 0xF, vop: opcode, sop: SCALAR_RETAIN_PREV, reg: [2, 3, 4], temp: [true; 3], ..Default::default() });
        let s = run_body(ShaderType::Vertex, &[i], 0, &mut Mock::new(), |s| {
            s.r[2] = a;
            s.r[3] = b;
            s.r[4] = c;
        });
        (s.r[1], s)
    }

    /// r5 = scalar opcode (a = r4.w, b = r4.x), with ps preset.
    fn scalar(opcode: u32, a: f32, b: f32, ps: f32) -> (f32, ShaderState) {
        let i = enc(Alu { vop: VECTOR_MAX, sop: opcode, sdst: 5, smask: 0xF, reg: [0, 0, 4], temp: [true; 3], ..Default::default() });
        let s = run_body(ShaderType::Vertex, &[i], 0, &mut Mock::new(), |s| {
            s.r[4] = [b, 0.0, 0.0, a];
            s.ps = ps;
        });
        assert_eq!(s.r[5], [s.r[5][0]; 4], "scalar results are replicated");
        (s.r[5][0], s)
    }

    #[test]
    fn vector_opcodes_follow_the_ucode_pseudocode() {
        let a = [1.5, -2.0, 0.0, 4.0];
        let b = [2.0, -2.0, 3.0, -1.0];
        let c = [0.5, 1.0, -1.0, 2.0];
        let cases: [(u32, Vec4); 22] = [
            (0, [3.5, -4.0, 3.0, 3.0]),   // add
            (1, [3.0, 4.0, 0.0, -4.0]),   // mul
            (2, [2.0, -2.0, 3.0, 4.0]),   // max
            (3, [1.5, -2.0, 0.0, -1.0]),  // min
            (4, [0.0, 1.0, 0.0, 0.0]),    // seq
            (5, [0.0, 0.0, 0.0, 1.0]),    // sgt
            (6, [0.0, 1.0, 0.0, 1.0]),    // sge
            (7, [1.0, 0.0, 1.0, 1.0]),    // sne
            (8, [0.5, 0.0, 0.0, 0.0]),    // frc
            (9, [1.0, -2.0, 0.0, 4.0]),   // trunc
            (10, [1.0, -2.0, 0.0, 4.0]),  // floor
            (11, [3.5, 5.0, -1.0, -2.0]), // mad
            (12, [0.5, 1.0, 3.0, 2.0]),   // cndeq
            (13, [2.0, 1.0, 3.0, -1.0]),  // cndge
            (14, [2.0, 1.0, -1.0, -1.0]), // cndgt
            (15, [3.0; 4]),               // dp4
            (16, [7.0; 4]),               // dp3
            (17, [7.5; 4]),               // dp2add = a.x*b.x + a.y*b.y + c.x
            (19, [4.0; 4]),               // max4
            (28, [1.0, 4.0, 0.0, -1.0]),  // dst
            (29, [2.0, -2.0, 3.0, 4.0]),  // maxa
            (30, [0.0; 4]),               // opcode_30: undefined
        ];
        for (opcode, expected) in cases {
            assert_eq!(vector(opcode, a, b, c).0, expected, "{}", VECTOR_OPCODES[opcode as usize].name);
        }
        assert_eq!(vector(9, [-1.5, 2.5, -0.5, 0.0], b, c).0, [-1.0, 2.0, 0.0, 0.0], "trunc rounds toward zero");
    }

    #[test]
    fn multiplication_follows_shader_model_3() {
        let (r, _) = vector(1, [0.0, -0.0, f32::INFINITY, 1e-40], [f32::INFINITY, f32::NAN, 0.0, 5.0], [0.0; 4]);
        assert!(r.iter().all(|v| *v == 0.0 && v.is_sign_positive()), "{:?}", r);
        assert_eq!(vector(11, [0.0; 4], [f32::INFINITY; 4], [2.0; 4]).0, [2.0; 4], "mad");
        assert_eq!(vector(15, [0.0, 1.0, 1.0, 1.0], [f32::NAN, 1.0, 1.0, 1.0], [0.0; 4]).0, [3.0; 4], "dp4");
        assert_eq!(scalar(2, 0.0, f32::INFINITY, 0.0).0, 0.0, "muls");
    }

    #[test]
    fn cube_maps_the_major_axis() {
        // operand 0 is .z_xy of the direction (1, 2, -5): Z major, negative
        assert_eq!(vector(18, [-5.0, 0.0, 1.0, 2.0], [0.0; 4], [0.0; 4]).0, [-2.0, -1.0, -10.0, 5.0]);
        // (3, 1, 2): X major, positive
        assert_eq!(vector(18, [2.0, 0.0, 3.0, 1.0], [0.0; 4], [0.0; 4]).0, [-1.0, -2.0, 6.0, 0.0]);
    }

    #[test]
    fn vector_predicates_kills_and_address_register() {
        let (r, s) = vector(20, [0.0; 4], [0.0; 4], [0.0; 4]);
        assert_eq!((r, s.p0), ([0.0; 4], true), "setp_eq_push");
        let (r, s) = vector(20, [3.0, 0.0, 0.0, 1.0], [0.0; 4], [0.0; 4]);
        assert_eq!((r, s.p0), ([4.0; 4], false));
        let (r, s) = vector(26, [0.0; 4], [1.0, 1.0, 1.0, 0.0], [0.0; 4]);
        assert_eq!((r, s.killed), ([1.0; 4], true), "kill_ge");
        let (_, s) = vector(25, [0.0; 4], [1.0; 4], [0.0; 4]);
        assert!(!s.killed, "kill_gt not taken");
        let (_, s) = vector(29, [0.0, 0.0, 0.0, 2.6], [0.0; 4], [0.0; 4]);
        assert_eq!(s.a0, 3, "maxa: floor(w + 0.5)");
        let (_, s) = vector(29, [0.0, 0.0, 0.0, 1000.0], [0.0; 4], [0.0; 4]);
        assert_eq!(s.a0, 255);
    }

    #[test]
    fn scalar_opcodes_follow_the_ucode_pseudocode() {
        let max = f32::MAX;
        let cases: &[(u32, f32, f32, f32, f32)] = &[
            // (opcode, a, b, ps, expected)
            (0, 1.5, 2.0, 0.0, 3.5),
            (1, 1.0, 9.0, 2.0, 3.0),
            (2, 2.0, 3.0, 0.0, 6.0),
            (3, 2.0, 9.0, 4.0, 8.0),
            (4, 3.0, 1.0, 2.0, 6.0),
            (4, 3.0, 0.0, 2.0, -max),
            (5, 1.0, 2.0, 0.0, 2.0),
            (6, 1.0, 2.0, 0.0, 1.0),
            (7, 0.0, 0.0, 0.0, 1.0),
            (8, 0.0, 0.0, 0.0, 0.0),
            (9, 0.0, 0.0, 0.0, 1.0),
            (10, 2.0, 0.0, 0.0, 1.0),
            (11, -1.25, 0.0, 0.0, 0.75),
            (12, -1.5, 0.0, 0.0, -1.0),
            (13, -1.5, 0.0, 0.0, -2.0),
            (14, 3.0, 0.0, 0.0, 8.0),
            (14, 0.0, 0.0, 0.0, 1.0),
            (15, 0.0, 0.0, 0.0, -max),
            (16, 8.0, 0.0, 0.0, 3.0),
            (17, 0.0, 0.0, 0.0, max),
            (18, 0.0, 0.0, 0.0, 0.0),
            (19, 4.0, 0.0, 0.0, 0.25),
            (20, 0.0, 0.0, 0.0, max),
            (22, 4.0, 0.0, 0.0, 0.5),
            (25, 5.0, 2.0, 0.0, 3.0),
            (26, 5.0, 0.0, 2.0, 3.0),
            (40, 9.0, 0.0, 0.0, 3.0),
            (48, 0.0, 0.0, 0.0, 0.0),
            (49, 0.0, 0.0, 0.0, 1.0),
            (50, 0.0, 0.0, 7.0, 7.0),
        ];
        for &(opcode, a, b, ps, expected) in cases {
            assert_eq!(scalar(opcode, a, b, ps).0, expected, "{} a={} b={} ps={}", SCALAR_OPCODES[opcode as usize].name, a, b, ps);
        }
        let r = scalar(21, -0.0, 0.0, 0.0).0;
        assert!(r == 0.0 && r.is_sign_negative(), "rsqf: -inf becomes -0");
    }

    #[test]
    fn scalar_predicates_kills_and_address_register() {
        let p = |opcode, a| {
            let (r, s) = scalar(opcode, a, 0.0, 0.0);
            (r, s.p0)
        };
        assert_eq!(p(27, 0.0), (0.0, true), "setp_eq");
        assert_eq!(p(27, 2.0), (1.0, false));
        assert_eq!(p(28, 2.0), (0.0, true), "setp_ne");
        assert_eq!(p(29, -1.0), (1.0, false), "setp_gt");
        assert_eq!(p(30, 0.0), (0.0, true), "setp_ge");
        assert_eq!(p(31, 1.0), (0.0, true), "setp_inv");
        assert_eq!(p(31, 0.0), (1.0, false));
        assert_eq!(p(31, 3.0), (3.0, false));
        assert_eq!(p(32, 1.0), (0.0, true), "setp_pop");
        assert_eq!(p(32, 3.0), (2.0, false));
        assert_eq!(p(33, 5.0), (f32::MAX, false), "setp_clr");
        assert_eq!(p(34, 0.0), (0.0, true), "setp_rstr");
        assert_eq!(p(34, 5.0), (5.0, false));
        let (r, s) = scalar(39, 1.0, 0.0, 0.0);
        assert_eq!((r, s.killed), (1.0, true), "kills_one");
        let (r, s) = scalar(35, 2.0, 0.0, 0.0);
        assert_eq!((r, s.killed), (0.0, false), "kills_eq not taken");
        let (r, s) = scalar(23, 2.4, 1.0, 0.0);
        assert_eq!((r, s.a0), (2.4, 2), "maxas: round");
        let (_, s) = scalar(24, 2.9, 1.0, 0.0);
        assert_eq!(s.a0, 2, "maxasf: floor");
    }

    #[test]
    fn previous_scalar_and_predicated_instructions() {
        // adds r5 = 1 + 2 (ps = 3); adds_prev r6 = 1 + ps; setp_eq p0 = (0 == 0); (!p0) add r7; (p0) add r8
        let s_op = |sop, sdst| enc(Alu { vop: VECTOR_MAX, sop, sdst, smask: 0xF, reg: [0, 0, 4], temp: [true; 3], ..Default::default() });
        let pred = |vdst, cond| enc(Alu { vdst, vmask: 0xF, vop: 0, sop: SCALAR_RETAIN_PREV, reg: [2, 2, 0], temp: [true; 3], predicated: true, pred_condition: cond, ..Default::default() });
        let s = run_body(ShaderType::Vertex, &[s_op(0, 5), s_op(1, 6), s_op(27, 9), pred(7, false), pred(8, true)], 0, &mut Mock::new(), |s| {
            s.r[4] = [2.0, 0.0, 0.0, 1.0];
            s.r[2] = [1.0; 4];
        });
        assert_eq!((s.r[5][0], s.r[6][0]), (3.0, 4.0), "adds_prev uses the previous scalar result");
        assert!(!s.p0, "setp_eq(1): p0 = 0");
        assert_eq!((s.r[7], s.r[8]), ([2.0; 4], [0.0; 4]));
    }

    #[test]
    fn constants_negate_abs_clamp_and_relative_addressing() {
        let mut env = Mock::new();
        env.c[7] = [1.0, 2.0, 3.0, 4.0];
        env.c[256 + 7] = [10.0, 20.0, 30.0, 40.0];
        // max r1, c7, c7 (vertex) and (pixel: c7 is constant 263)
        let mov_c7 = enc(Alu { vdst: 1, vmask: 0xF, vop: VECTOR_MAX, sop: SCALAR_RETAIN_PREV, reg: [7, 7, 0], ..Default::default() });
        assert_eq!(run_body(ShaderType::Vertex, &[mov_c7], 0, &mut env, |_| {}).r[1], [1.0, 2.0, 3.0, 4.0]);
        assert_eq!(run_body(ShaderType::Pixel, &[mov_c7], 0, &mut env, |_| {}).r[1], [10.0, 20.0, 30.0, 40.0]);
        // add r1, c[5+a0], r0 with a0 = 2 (maxas before it)
        let set_a0 = enc(Alu { vop: VECTOR_MAX, sop: 23, reg: [0, 0, 4], temp: [true; 3], ..Default::default() });
        let rel = enc(Alu { vdst: 1, vmask: 0xF, vop: 0, sop: SCALAR_RETAIN_PREV, reg: [5, 0, 0], temp: [false, true, true], const_0_rel: true, a0_relative: true, ..Default::default() });
        let s = run_body(ShaderType::Vertex, &[set_a0, rel], 0, &mut env, |s| s.r[4] = [0.0, 0.0, 0.0, 2.0]);
        assert_eq!((s.a0, s.r[1]), (2, [1.0, 2.0, 3.0, 4.0]));
        // add_sat r1, -r_abs[2], r3 and a swizzle: r3.wzyx
        let wzyx: u32 = (0..4u32).map(|c| ((3 - c + 4 - c) & 3) << (2 * c)).sum();
        let i = enc(Alu { vdst: 1, vmask: 0xF, vclamp: true, vop: 0, sop: SCALAR_RETAIN_PREV, reg: [2 | 0x80, 3, 0], temp: [true; 3], neg: [true, false, false], swz: [0, wzyx, 0], ..Default::default() });
        let s = run_body(ShaderType::Vertex, &[i], 0, &mut env, |s| {
            s.r[2] = [-0.5, 0.25, -2.0, 0.0];
            s.r[3] = [0.1, 0.2, 3.0, 0.75];
        });
        assert_eq!(s.r[1], [0.25, 1.0, 0.0, 0.1]);
        // abs_constants applies to constants
        let i = enc(Alu { vdst: 1, vmask: 0xF, vop: VECTOR_MAX, sop: SCALAR_RETAIN_PREV, reg: [8, 8, 0], abs_constants: true, ..Default::default() });
        env.c[8] = [-1.0, 2.0, -3.0, 0.0];
        assert_eq!(run_body(ShaderType::Vertex, &[i], 0, &mut env, |_| {}).r[1], [1.0, 2.0, 3.0, 0.0]);
    }

    #[test]
    fn scalar_constant_register_forms() {
        // mulsc (opcode 43): c7.w * r1.x (the register index: opcode bit 0 | src3_sel << 1 | swizzle & 0x3C)
        let mut env = Mock::new();
        env.c[7] = [0.0, 0.0, 0.0, 3.0];
        let i = |sop| enc(Alu { vop: VECTOR_MAX, sop, sdst: 5, smask: 0xF, reg: [0, 0, 7], temp: [true, true, false], ..Default::default() });
        let setup = |s: &mut ShaderState| {
            s.r[0] = [2.0, 0.0, 0.0, 0.0];
            s.r[1] = [5.0, 0.0, 0.0, 0.0];
        };
        assert_eq!(run_body(ShaderType::Vertex, &[i(43)], 0, &mut env, setup).r[5][0], 15.0);
        assert_eq!(run_body(ShaderType::Vertex, &[i(44)], 0, &mut env, setup).r[5][0], 5.0, "addsc: c7.w + r0.x");
        assert_eq!(run_body(ShaderType::Vertex, &[i(46)], 0, &mut env, setup).r[5][0], 1.0, "subsc: c7.w - r0.x");
    }

    #[test]
    fn exports_and_constant_components() {
        let mut env = Mock::new();
        // vertex: oPos.x001 (vector x, constant 0 for y z via scalar_dest_rel, constant 1 for w); o3 = r2
        let pos = enc(Alu { vdst: 62, export: true, sdst_rel: true, vmask: 0b1001, smask: 0b1000, vop: VECTOR_MAX, sop: SCALAR_RETAIN_PREV, reg: [2, 2, 0], temp: [true; 3], ..Default::default() });
        let o3 = enc(Alu { vdst: 3, export: true, vmask: 0xF, vop: VECTOR_MAX, sop: SCALAR_RETAIN_PREV, reg: [2, 2, 0], temp: [true; 3], ..Default::default() });
        let s = run_body(ShaderType::Vertex, &[pos, o3], 0, &mut env, |s| s.r[2] = [5.0, 6.0, 7.0, 8.0]);
        assert_eq!(s.exports.position, Some([5.0, 0.0, 0.0, 1.0]));
        assert_eq!(s.exports.interpolators[3], Some([5.0, 6.0, 7.0, 8.0]));
        assert_eq!(s.exports.interpolators[0], None);
        // pixel: oC0.xyz from the vector op, .w from the scalar op (both in one instruction)
        let c0 = enc(Alu { export: true, vmask: 0b0111, smask: 0b1000, vop: VECTOR_MAX, sop: 5, reg: [2, 2, 4], temp: [true; 3], ..Default::default() });
        let s = run_body(ShaderType::Pixel, &[c0], 0, &mut env, |s| {
            s.r[2] = [0.1, 0.2, 0.3, 0.4];
            s.r[4] = [0.0, 0.0, 0.0, 0.9];
        });
        assert_eq!(s.exports.colors[0], Some([0.1, 0.2, 0.3, 0.9]));
        // memory export is only counted
        let ea = enc(Alu { vdst: 32, export: true, vmask: 0xF, vop: VECTOR_MAX, sop: SCALAR_RETAIN_PREV, temp: [true; 3], ..Default::default() });
        assert_eq!(run_body(ShaderType::Vertex, &[ea], 0, &mut env, |_| {}).exports.memexport_writes, 1);
    }

    #[test]
    fn fetches_write_through_the_destination_swizzle() {
        let mut env = Mock::new();
        // vfetch_full r1.xy01 from r0.y, constant 2 (index 0, sel 2); vfetch_mini r2.x__w offset 4; tfetch2D r3 from r5.zw
        let full = [(1 << 12) | (1 << 19) | (2 << 25) | (1 << 30), (1 << 3) | (4 << 6) | (5 << 9) | (57 << 16), 3];
        let mini = [(2 << 12) | (1 << 19), (7 << 3) | (7 << 6) | (3 << 9) | (1 << 30), 4 << 8];
        let tfetch = [1 | (5 << 5) | (3 << 12) | (1 << 19) | ((2 | (3 << 2)) << 26), 1 << 3 | (2 << 6) | (3 << 9), 1 << 14];
        let s = run_body(ShaderType::Vertex, &[full, mini, tfetch], 0b01_01_01, &mut env, |s| {
            s.r[0] = [0.0, 6.0, 0.0, 0.0];
            s.r[2] = [9.0; 4];
            s.r[5] = [0.0, 0.0, 0.5, 0.75];
        });
        assert_eq!(s.r[1], [60.0, 0.0, 0.0, 1.0]);
        assert_eq!(s.r[2], [60.0, 9.0, 9.0, 3.0], "mini: keep y z, inherits the source and constant");
        assert_eq!(env.vertex_fetches, [(2, 6.0), (2, 6.0)]);
        assert_eq!(s.r[3], [0.25, 0.5, 0.75, 1.0]);
        assert_eq!(env.texture_coords, [[0.5, 0.75, 0.0, 0.0]]);
    }

    #[test]
    fn conditional_exec_uses_the_boolean_constant() {
        // cexece b3 over one ALU writing r1; the shader ends either way
        let body = enc(Alu { vdst: 1, vmask: 0xF, vop: 0, sop: SCALAR_RETAIN_PREV, reg: [2, 2, 0], temp: [true; 3], ..Default::default() });
        let words = shader(&[pack(exec(4, 1, 1, 0, (3 << 2) | (1 << 10)), cf(0, 0, 0)), body]);
        for taken in [false, true] {
            let mut env = Mock::new();
            env.bools[3] = taken;
            let mut s = ShaderState::default();
            s.r[2] = [1.0; 4];
            run(&words, ShaderType::Vertex, &mut s, &mut env).unwrap();
            assert_eq!(s.r[1], if taken { [2.0; 4] } else { [0.0; 4] });
        }
    }

    #[test]
    fn loops_count_and_step_the_loop_register() {
        // 0 loop i0, L3 | 1 exec {add r1, r1, c0; max r[10+aL], c1, c1} | 2 endloop i0, L1 | 3 exece {}
        let add = enc(Alu { vdst: 1, vmask: 0xF, vop: 0, sop: SCALAR_RETAIN_PREV, reg: [1, 0, 0], temp: [true, false, true], ..Default::default() });
        let store = enc(Alu { vdst: 10, vdst_rel: true, vmask: 0xF, vop: VECTOR_MAX, sop: SCALAR_RETAIN_PREV, reg: [1, 1, 0], ..Default::default() });
        let words = shader(&[
            pack(cf(7, 3, 0), exec(EXEC, 2, 2, 0, CLEAN)),
            pack(cf(8, 1, 0), exec(EXEC_END, 2, 0, 0, CLEAN)),
            add,
            store,
        ]);
        let mut env = Mock::new();
        env.c[0] = [1.0; 4];
        env.c[1] = [7.0; 4];
        env.loops[0] = 3 | (5 << 8) | (2 << 16); // 3 iterations, aL = 5, step 2
        let mut s = ShaderState::default();
        run(&words, ShaderType::Vertex, &mut s, &mut env).unwrap();
        assert_eq!(s.r[1], [3.0; 4]);
        assert_eq!([s.r[15], s.r[17], s.r[19], s.r[16]], [[7.0; 4], [7.0; 4], [7.0; 4], [0.0; 4]]);
        assert_eq!(s.al, 0, "the outer aL comes back");
        // a count of 0 skips the body
        env.loops[0] = 0;
        let mut s = ShaderState::default();
        run(&words, ShaderType::Vertex, &mut s, &mut env).unwrap();
        assert_eq!(s.r[1], [0.0; 4]);
    }

    #[test]
    fn calls_returns_jumps_and_the_step_limit() {
        // 0 call L2 | 1 exece {r2 = 1} | 2 exec {r1 = 1} | 3 ret
        let set = |vdst| enc(Alu { vdst, vmask: 0xF, vop: VECTOR_MAX, sop: SCALAR_RETAIN_PREV, reg: [0, 0, 0], ..Default::default() });
        let call = cf(9, 2 | (1 << 13), 0);
        let words = shader(&[pack(call, exec(EXEC_END, 2, 1, 0, CLEAN)), pack(exec(EXEC, 3, 1, 0, CLEAN), cf(10, 0, 0)), set(2), set(1)]);
        let mut env = Mock::new();
        env.c[0] = [1.0; 4];
        let mut s = ShaderState::default();
        run(&words, ShaderType::Vertex, &mut s, &mut env).unwrap();
        assert_eq!((s.r[1], s.r[2]), ([1.0; 4], [1.0; 4]));
        // an unconditional jump to itself never ends
        let words = shader(&[pack(cf(11, 0 | (1 << 13), 0), exec(EXEC_END, 1, 0, 0, CLEAN)), [0; 3]]);
        let err = run(&words, ShaderType::Vertex, &mut ShaderState::default(), &mut env).unwrap_err();
        assert!(err.contains("did not end"), "{}", err);
        // a predicated jump is taken only when p0 matches
        let words = shader(&[pack(cf(11, 2 | (1 << 14) | 0, 1 << 10), exec(EXEC, 2, 1, 0, CLEAN)), pack(exec(EXEC_END, 2, 0, 0, CLEAN), cf(0, 0, 0)), set(1)]);
        let mut s = ShaderState::default();
        run(&words, ShaderType::Vertex, &mut s, &mut env).unwrap();
        assert_eq!(s.r[1], [1.0; 4], "p0 = 0: (p0) jmp not taken");
    }

    /// Runs the shaders dumped with XENON_SHADER_DUMP (guest data outside the repository) on the mock environment:
    /// `XENON_SHADER_DIR=<dir> cargo test --release --lib dumped_shaders -- --ignored --nocapture`.
    #[test]
    #[ignore]
    fn dumped_shaders_run_to_their_end() {
        let dir = std::env::var("XENON_SHADER_DIR").expect("XENON_SHADER_DIR");
        for entry in std::fs::read_dir(&dir).unwrap() {
            let path = entry.unwrap().path();
            let name = path.file_name().unwrap().to_string_lossy().to_string();
            let ty = if name.starts_with("vs_") { ShaderType::Vertex } else if name.starts_with("ps_") { ShaderType::Pixel } else { continue };
            let words: Vec<u32> = std::fs::read(&path).unwrap().chunks_exact(4).map(|c| u32::from_be_bytes([c[0], c[1], c[2], c[3]])).collect();
            let mut env = Mock::new();
            env.c.iter_mut().enumerate().for_each(|(i, c)| *c = [0.5 + (i % 7) as f32 * 0.1; 4]);
            let mut s = ShaderState::default();
            run(&words, ty, &mut s, &mut env).unwrap_or_else(|e| panic!("{}: {}", name, e));
            println!("{}: position {:?} o0 {:?} oC0 {:?}", name, s.exports.position, s.exports.interpolators[0], s.exports.colors[0]);
            match ty {
                ShaderType::Vertex => assert!(s.exports.position.is_some(), "{}: no position", name),
                ShaderType::Pixel => assert!(s.exports.colors[0].is_some(), "{}: no color", name),
            }
        }
    }

    /// Pixel shader cost: `XENON_SHADER_DIR=<dir> cargo test --release --lib bench_dumped_pixel_shaders -- --ignored --nocapture`.
    #[test]
    #[ignore]
    fn bench_dumped_pixel_shaders() {
        let dir = std::env::var("XENON_SHADER_DIR").expect("XENON_SHADER_DIR");
        let mut env = Mock::new();
        env.c.iter_mut().enumerate().for_each(|(i, c)| *c = [0.5 + (i % 7) as f32 * 0.1; 4]);
        for entry in std::fs::read_dir(&dir).unwrap() {
            let path = entry.unwrap().path();
            let name = path.file_name().unwrap().to_string_lossy().to_string();
            if !name.starts_with("ps_") {
                continue;
            }
            let words: Vec<u32> = std::fs::read(&path).unwrap().chunks_exact(4).map(|c| u32::from_be_bytes([c[0], c[1], c[2], c[3]])).collect();
            let n = 200_000;
            let start = std::time::Instant::now();
            let mut sum = 0.0f32;
            let compiled = CompiledShader::compile(&words, ShaderType::Pixel, &env);
            for i in 0..n {
                let mut s = ShaderState::default();
                s.r[0] = [i as f32 / n as f32, 0.25, 0.5, 1.0];
                compiled.run(&mut s, &mut env).unwrap();
                sum += s.exports.colors[0].map_or(0.0, |c| c[0]);
            }
            println!("{}: {:.0} ns/pixel (checksum {})", name, start.elapsed().as_nanos() as f64 / n as f64, sum);
        }
    }

    #[test]
    fn batches_give_every_pixel_its_own_result() {
        // tfetch2D r3 from r5.zw; r1 = mad(r0, r3, r2); r2 = dp4(r1, r0) with r6 = rcp(r4.w); r8 = kill_gt(r0, r7) with
        // r9.x = r6.w + ps; r10 = cndeq(r5, r0, r2) with r11 = sqrt(r2.w); r12.xyw = dp2add(r10, r1, r11) with r12.z =
        // max(r11.w, r11.?); r13 = sge(r12, r2) with r13.y = r0.w - ps; oC0 = max(r12, r13) and oDepth = r9 + r6
        let tfetch = [1 | (5 << 5) | (3 << 12) | (1 << 19) | ((2 | (3 << 2)) << 26), 1 << 3 | (2 << 6) | (3 << 9), 1 << 14];
        let t = [true; 3];
        let body = [
            tfetch,
            enc(Alu { vdst: 1, vmask: 0xF, vop: 11, sop: SCALAR_RETAIN_PREV, reg: [0, 3, 2], temp: t, ..Default::default() }),
            enc(Alu { vdst: 2, vmask: 0xF, vop: 15, sop: 19, sdst: 6, smask: 0xF, reg: [1, 0, 4], temp: t, ..Default::default() }),
            enc(Alu { vdst: 8, vmask: 0, vop: 25, sop: 1, sdst: 9, smask: 1, reg: [0, 7, 6], temp: t, ..Default::default() }),
            enc(Alu { vdst: 10, vmask: 0xF, vop: 12, sop: 40, sdst: 11, smask: 0xF, reg: [5, 0, 2], temp: t, ..Default::default() }),
            enc(Alu { vdst: 12, vmask: 0xB, vop: 17, sop: 5, sdst: 12, smask: 0x4, reg: [10, 1, 11], temp: t, ..Default::default() }),
            enc(Alu { vdst: 13, vmask: 0xF, vop: 6, sop: 26, sdst: 13, smask: 0x2, reg: [12, 2, 0], temp: t, ..Default::default() }),
            enc(Alu { export: true, vdst: export::PS_COLOR_0, vmask: 0xF, vop: VECTOR_MAX, sop: SCALAR_RETAIN_PREV, reg: [12, 13, 0], temp: t, ..Default::default() }),
            enc(Alu { export: true, vdst: export::PS_DEPTH, vmask: 1, vop: 0, sop: SCALAR_RETAIN_PREV, reg: [9, 6, 0], temp: t, ..Default::default() }),
        ];
        // two execs: the fetch and four ALU instructions, then the rest
        let mut parts = vec![pack(exec(EXEC, 1, 5, 0b01, CLEAN), exec(EXEC_END, 6, body.len() as u32 - 5, 0, CLEAN))];
        parts.extend_from_slice(&body);
        let words = shader(&parts);
        let pixel = |i: usize| -> [Vec4; 5] {
            let f = i as f32;
            [
                [f * 0.25 - 3.0, 1.0 - f * 0.5, 0.0, f.sin()],
                [f * 0.1, -0.5, 2.0, 0.0],
                [0.0, 0.0, 0.0, if i % 5 == 0 { 0.0 } else { f - 7.0 }],
                [0.0, 0.0, f / 37.0, 1.0 - f / 37.0],
                [0.5; 4].map(|v| if i % 3 == 0 { 10.0 } else { v }),
            ]
        };
        let registers = [0usize, 2, 4, 5, 7];
        let n = 37;
        let mut scalar_env = Mock::new();
        let compiled = CompiledShader::compile(&words, ShaderType::Pixel, &scalar_env);
        let expected: Vec<(bool, [Option<Vec4>; 4], Option<f32>)> = (0..n)
            .map(|i| {
                let mut st = ShaderState::default();
                for (k, v) in registers.into_iter().zip(pixel(i)) {
                    st.r[k] = v;
                }
                compiled.run(&mut st, &mut scalar_env).unwrap();
                (st.killed, st.exports.colors, st.exports.depth)
            })
            .collect();
        assert!(expected.iter().any(|e| e.0) && expected.iter().any(|e| !e.0), "some pixels killed, some not");
        let mut batch_env = Mock::new();
        let batch = compiled.batch(&batch_env).expect("straight-line shader");
        let mut st = BatchState::default();
        let mut got = Vec::new();
        for chunk in (0..n).collect::<Vec<_>>().chunks(LANES) {
            st.reset(batch.temps(), LANES);
            for (lane, &i) in chunk.iter().enumerate() {
                for (k, v) in registers.into_iter().zip(pixel(i)) {
                    st.r[k][lane] = v;
                }
            }
            batch.run(&mut st, chunk.len(), &mut batch_env);
            got.extend((0..chunk.len()).map(|lane| (st.killed[lane], st.colors[lane], st.depth[lane])));
        }
        type Bits = Vec<(bool, Vec<Option<[u32; 4]>>, Option<u32>)>;
        let bits = |v: &Vec<(bool, [Option<Vec4>; 4], Option<f32>)>| -> Bits {
            v.iter().map(|(k, c, d)| (*k, c.iter().map(|c| c.map(|c| c.map(f32::to_bits))).collect(), d.map(f32::to_bits))).collect()
        };
        assert_eq!(bits(&got), bits(&expected));
        assert_eq!(batch_env.texture_coords, scalar_env.texture_coords);
        // what differs between pixels in control flow or addressing is not batched
        let predicated = enc(Alu { vdst: 1, vmask: 0xF, vop: 0, sop: SCALAR_RETAIN_PREV, reg: [0, 0, 0], temp: t, predicated: true, ..Default::default() });
        let words = shader(&[pack(exec(EXEC_END, 1, 1, 0, CLEAN), cf(0, 0, 0)), predicated]);
        assert!(CompiledShader::compile(&words, ShaderType::Pixel, &batch_env).batch(&batch_env).is_none());
        let relative = enc(Alu { vdst: 1, vdst_rel: true, vmask: 0xF, vop: 0, sop: SCALAR_RETAIN_PREV, reg: [0, 0, 0], temp: t, ..Default::default() });
        let words = shader(&[pack(exec(EXEC_END, 1, 1, 0, CLEAN), cf(0, 0, 0)), relative]);
        assert!(CompiledShader::compile(&words, ShaderType::Pixel, &batch_env).batch(&batch_env).is_none());
    }

    #[test]
    fn shader_cache_reuses_identical_constants_and_rebinds_on_change() {
        // Pixel shader: add oC0, r0, c0 (c256 in PS space), conditionally executed on b0.
        let alu_add = enc(Alu {
            vdst: 0,
            vmask: 0xF,
            vop: 0, // add
            sop: SCALAR_RETAIN_PREV,
            export: true,
            reg: [0, 0, 0],
            temp: [true, false, false], // r0 + c0
            ..Default::default()
        });
        let cond_exec_end = exec(4, 1, 1, 0, 1 << 10); // CondExecEnd: bool_addr=0, condition=true
        let words = shader(&[pack(cond_exec_end, cf(0, 0, 0)), alu_add]);
        let hash = shader_hash(&words);

        let mut env = Mock::new();
        env.c[256] = [0.25, 0.5, 0.75, 1.0];
        env.bools[0] = true;

        let mut cache = ShaderCache::new();
        // First lookup: miss
        {
            let bound = cache.get_or_compile(ShaderType::Pixel, hash, &words, &env);
            let mut st = ShaderState::default();
            st.r[0] = [0.1, 0.2, 0.3, 0.0];
            bound.compiled.run(&mut st, &mut env).unwrap();
            assert_eq!(st.exports.colors[0], Some([0.35, 0.7, 1.05, 1.0]));
            assert!(bound.batch.is_some());
        }
        assert_eq!((cache.hits, cache.misses, cache.decoded_count()), (0, 1, 1));

        // Changing an UNREFERENCED constant (c257) still hits the cache!
        env.c[257] = [9.0, 9.0, 9.0, 9.0];
        {
            let _bound = cache.get_or_compile(ShaderType::Pixel, hash, &words, &env);
        }
        assert_eq!((cache.hits, cache.misses), (1, 1));

        // Changing the referenced float constant (c256) misses and rebinds cleanly.
        env.c[256] = [1.0, 0.0, 0.0, 0.5];
        {
            let bound = cache.get_or_compile(ShaderType::Pixel, hash, &words, &env);
            let mut st = ShaderState::default();
            st.r[0] = [0.0, 0.2, 0.3, 0.0];
            bound.compiled.run(&mut st, &mut env).unwrap();
            assert_eq!(st.exports.colors[0], Some([1.0, 0.2, 0.3, 0.5]));
        }
        assert_eq!((cache.hits, cache.misses), (1, 2));

        // Flipping referenced bool constant (b0 = false) misses and skips the body.
        env.bools[0] = false;
        {
            let bound = cache.get_or_compile(ShaderType::Pixel, hash, &words, &env);
            let mut st = ShaderState::default();
            bound.compiled.run(&mut st, &mut env).unwrap();
            assert_eq!(st.exports.colors[0], None);
        }
        assert_eq!((cache.hits, cache.misses, cache.decoded_count()), (1, 3, 1));
    }
}
