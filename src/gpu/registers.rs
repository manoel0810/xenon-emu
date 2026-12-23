// Derived from Xenia (BSD-3-Clause), Copyright (c) 2013 Ben Vanik; file headers: Copyright 2026 Xenia Canary.
// See docs/THIRD_PARTY.md. Xenia Canary commit 451f915566d57436555c6eb4ee77bb4717eb01de:
//   src/xenia/gpu/register_table.inc   Xenos register indices
//   src/xenia/gpu/registers.h          Register field definitions
//
//! Canonical Xenos GPU register indices shared across the Command Processor, software oracle,
//! diagnostics, and hardware GPU backend.

// Command processor scratch / writeback / coherence
pub const SCRATCH_UMSK: u32 = 0x01DC;
pub const SCRATCH_ADDR: u32 = 0x01DD;
pub const SCRATCH_REG0: u32 = 0x0578;
pub const WRITEBACK_START: u32 = 0x0A04;
pub const WRITEBACK_SIZE: u32 = 0x0A05;
pub const COHER_STATUS_HOST: u32 = 0x0A31;

// Render backend / surface / scissor / viewport / clipper / shader program
pub const RB_SURFACE_INFO: u32 = 0x2000;
pub const RB_COLOR_INFO: u32 = 0x2001;
pub const RB_DEPTH_INFO: u32 = 0x2002;
/// `RB_COLOR_INFO` of render targets 0..3.
pub const RB_COLOR_INFOS: [u32; 4] = [0x2001, 0x2003, 0x2004, 0x2005];

pub const PA_SC_SCREEN_SCISSOR_TL: u32 = 0x200E;
pub const PA_SC_SCREEN_SCISSOR_BR: u32 = 0x200F;
pub const PA_SC_WINDOW_OFFSET: u32 = 0x2080;
pub const PA_SC_WINDOW_SCISSOR_TL: u32 = 0x2081;
pub const PA_SC_WINDOW_SCISSOR_BR: u32 = 0x2082;

pub const VGT_INDX_OFFSET: u32 = 0x2102;
pub const VGT_MULTI_PRIM_IB_RESET_INDX: u32 = 0x2103;
pub const RB_COLOR_MASK: u32 = 0x2104;
pub const RB_BLEND_RED: u32 = 0x2105;
pub const RB_STENCILREFMASK_BF: u32 = 0x210C;
pub const RB_STENCILREFMASK: u32 = 0x210D;
pub const RB_ALPHA_REF: u32 = 0x210E;

pub const PA_CL_VPORT_XSCALE: u32 = 0x210F;
pub const PA_CL_VPORT_XOFFSET: u32 = 0x2110;
pub const PA_CL_VPORT_YSCALE: u32 = 0x2111;
pub const PA_CL_VPORT_YOFFSET: u32 = 0x2112;
pub const PA_CL_VPORT_ZSCALE: u32 = 0x2113;
pub const PA_CL_VPORT_ZOFFSET: u32 = 0x2114;

pub const SQ_PROGRAM_CNTL: u32 = 0x2180;
pub const SQ_CONTEXT_MISC: u32 = 0x2181;
pub const VGT_EVENT_INITIATOR: u32 = 0x21F9;

pub const RB_DEPTHCONTROL: u32 = 0x2200;
/// `RB_BLENDCONTROL` of render targets 0..3.
pub const RB_BLENDCONTROLS: [u32; 4] = [0x2201, 0x2209, 0x220A, 0x220B];
pub const RB_COLORCONTROL: u32 = 0x2202;
pub const PA_CL_CLIP_CNTL: u32 = 0x2204;
pub const PA_SU_SC_MODE_CNTL: u32 = 0x2205;
pub const PA_CL_VTE_CNTL: u32 = 0x2206;
pub const RB_MODECONTROL: u32 = 0x2208;
pub const PA_SU_VTX_CNTL: u32 = 0x2302;

pub const RB_COPY_CONTROL: u32 = 0x2318;
pub const RB_COPY_DEST_BASE: u32 = 0x2319;
pub const RB_COPY_DEST_PITCH: u32 = 0x231A;
pub const RB_COPY_DEST_INFO: u32 = 0x231B;
pub const RB_DEPTH_CLEAR: u32 = 0x231D;
pub const RB_COLOR_CLEAR: u32 = 0x231E;
pub const RB_COLOR_CLEAR_LO: u32 = 0x231F;
pub const RB_COPY_FUNC: u32 = 0x2320;

// Shader constants
/// `SHADER_CONSTANT_000_X`: float constants, 4 registers each (vertex 0..255, pixel 256..511).
pub const FLOAT_CONSTANTS: u32 = 0x4000;
/// `SHADER_CONSTANT_FETCH_00_0`: 32 texture fetch constants of 6 dwords, or 96 vertex fetch constants of 2.
pub const FETCH_CONSTANTS: u32 = 0x4800;
/// `SHADER_CONSTANT_BOOL_000_031`: 256 boolean constants, one bit each.
pub const BOOL_CONSTANTS: u32 = 0x4900;
/// `SHADER_CONSTANT_LOOP_00`: 32 loop constants.
pub const LOOP_CONSTANTS: u32 = 0x4908;
