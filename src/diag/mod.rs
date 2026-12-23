//! Diagnostic configuration: every `XENON_*` environment variable is read here, once, into `DiagConfig`.
//! Flags are "set" when the variable exists (any value), matching `std::env::var(..).is_ok()`.

use std::sync::OnceLock;

pub mod hooks;
pub mod profile;
pub mod trace;
pub mod watchdog;

/// Active GPU execution backend selected by `XENON_GPU=sw|wgpu` (default: `Software`).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum GpuBackendKind {
    #[default]
    Software,
    Wgpu,
}

#[derive(Debug, Clone, Default)]
pub struct DiagConfig {
    // ---- Run control / presentation ----
    /// XENON_GPU=wgpu|sw: select hardware `wgpu` backend vs software reference oracle (default: sw).
    pub gpu_backend: GpuBackendKind,
    /// XENON_HEADLESS: no OS window (output via BMP / XENON_MAX_FRAMES).
    pub headless: bool,
    /// XENON_MAX_FRAMES=<n>: stop the frame loop cleanly after n frames.
    pub max_frames: Option<u64>,
    /// XENON_SKIP_BOOTANIM: show the dashboard immediately.
    pub skip_bootanim: bool,
    /// XENON_FB_SOURCE=reference: start on the real-hardware framebuffer dump instead of guest VRAM.
    pub fb_source_reference: bool,
    /// XENON_NET_ONLINE: opt-in real network access for HostReal (default false / offline).
    pub net_online: bool,
    /// XENON_HOST=real or XENON_HOST_REAL=1: use real OS-backed host environment (HostReal).
    pub host_real: bool,

    // ---- Threads / traps ----
    /// XENON_TRAP_TRACE: keep a ring of the last executed instructions and dump it on trap.
    pub trap_trace: bool,
    /// XENON_TRAP_FULL: full trap dump.
    pub trap_full: bool,
    /// XENON_DUMP_RING_FRAME=<n>: dump the instruction ring of the primary thread at frame n.
    pub dump_ring_frame: Option<u64>,
    /// XENON_DUMP_RING_N=<n>: instructions printed per ring dump (default 400).
    pub dump_ring_n: usize,
    /// XENON_WATCHDOG: exit(86) after 4s without progress.
    pub watchdog: bool,
    /// XENON_HEARTBEAT: periodic progress lines.
    pub heartbeat: bool,

    // ---- Watchpoints ----
    /// XENON_WATCH=0xADDR: report writes to this guest address.
    pub watch_addr: Option<u64>,
    /// XENON_WATCH is present (even if not a valid address): verbose restart messages.
    pub watch_set: bool,
    /// XENON_WATCH_MEM: dump memory around the watched address before each write.
    pub watch_mem: bool,
    /// XENON_WATCH_DUMP_HIT=<n>: dump the instruction ring after the n-th watchpoint hit (needs XENON_TRAP_TRACE).
    pub watch_dump_hit: Option<u64>,

    // ---- PC hooks / profiling ----
    /// XENON_PC_HOOK=0xA,0xB: dump registers when the primary thread reaches these PCs.
    pub pc_hooks: Vec<u64>,
    /// XENON_PC_HOOK_ALL: apply PC hooks to every thread.
    pub pc_hook_all: bool,
    /// XENON_PC_HOOK_MIN_FRAME=<n> (default 0).
    pub pc_hook_min_frame: u64,
    /// XENON_PC_HOOK_LIMIT=<n> (default 40).
    pub pc_hook_limit: u64,
    /// XENON_PC_HOOK_MEM="<reg>:<hex off>:<words>".
    pub pc_hook_mem: Option<String>,
    /// XENON_PC_HOOK_LIST="<reg>".
    pub pc_hook_list: Option<String>,
    /// XENON_PC_HOOK_STRREGS="4,3".
    pub pc_hook_strregs: Option<String>,
    /// XENON_PC_HOOK_R3STR.
    pub pc_hook_r3str: bool,
    /// XENON_PC_PROFILE: print hot PCs and syscalls at exit.
    pub pc_profile: bool,

    // ---- Logs ----
    /// XENON_SYSCALL_LOG: log syscalls from the frame loop.
    pub syscall_log: bool,
    /// XENON_SYSCALL_SUMMARY: aggregated syscall table at exit.
    pub syscall_summary: bool,
    /// XENON_LOG_SYSCALLS: log every HLE dispatch inside the kernel.
    pub log_syscalls: bool,
    /// XENON_GPU_MMIO_LOG: log GPU MMIO accesses.
    pub gpu_mmio_log: bool,
    /// XENON_PM4_LOG: print every PM4 packet the Command Processor executes.
    pub pm4_log: bool,
    /// XENON_DRAW_LOG: print every draw packet with its render-target/viewport/shader/resolve state (gpu/draw_log.rs).
    pub draw_log: bool,
    /// XENON_MMIO_WRITE_LOG: print every CPU store into the GPU register window (register, value, pc, thread).
    pub mmio_write_log: bool,
    /// XENON_LIST_IMPORTS: print the dash's imported functions (library, ordinal, export name) at boot.
    pub list_imports: bool,
    /// XENON_STARTUP_NOTIFICATIONS: deliver Xenia's startup notifications to the first notification listeners
    /// (kernel/notify.rs). On by default, as in Xenia; XENON_STARTUP_NOTIFICATIONS=0 turns them off.
    pub startup_notifications: bool,
    /// XENON_SHADER_DISASM: print the disassembly of every distinct shader the guest loads (gpu/shader_log.rs).
    pub shader_disasm: bool,
    /// XENON_SHADER_DUMP=<dir>: write every distinct shader as raw dwords to <dir> (outside the repository).
    pub shader_dump: Option<String>,
    /// XENON_SHADER_EXEC=<n>: run the shaders of the first n draws on their first vertices (gpu/shader_exec.rs).
    pub shader_exec: Option<u32>,
    /// XENON_FB_DUMP=<file>: at the end of the run, write the raw bytes of the last swapped frontbuffer (tiled,
    /// pitch and height aligned to 32) to <file> (outside the repository).
    pub fb_dump: Option<String>,
    /// XENON_RASTER=0: skip rasterizing draws (resolves still copy the EDRAM); on by default.
    pub raster: bool,
    /// XENON_FLASH_DIR=<dir>: host directory mounted read-only as the flash (\Device\Flash, media:, flash:);
    /// default `console_flash` (next to dash.xex, outside the repository). Ignored when it does not exist.
    pub flash_dir: Option<String>,
    /// XENON_SLICE=<n>: guest instructions each runnable thread may execute per frame (default 25000). The console
    /// runs ~53 million per hardware thread per 60 Hz frame; larger values shorten CPU-bound waits in guest time.
    pub slice: u32,
    /// XENON_RASTER_PROFILE: every 100 swaps, print the host time spent rasterizing per pixel shader and resolving.
    pub raster_profile: bool,

    // ---- Frame capture & GPU telemetry ----
    /// XENON_CAPTURE_DIR=<dir>: save rendered frames from the active GpuBackend as PNGs into <dir>.
    pub capture_dir: Option<String>,
    /// XENON_CAPTURE_FILE=<path>: save the final rendered frame (.png or .bmp) directly to <path>.
    pub capture_file: Option<String>,
    /// XENON_CAPTURE_EVERY=<n>: when XENON_CAPTURE_DIR is set, capture a PNG every n XE_SWAPs (0 = first swap + final only).
    pub capture_every: u64,
    /// XENON_CAPTURE_FRAMES=100,200,400: specific frame numbers to capture into XENON_CAPTURE_DIR.
    pub capture_frames: Vec<u64>,
    /// XENON_GPU_METRICS: print structured GPU backend metrics at exit (auto-enabled when capture is configured).
    pub gpu_metrics: bool,
    /// XENON_SHADER_CACHE_DIR=<dir>: persistent versioned WGSL/PSO disk cache directory for WgpuBackend.
    pub shader_cache_dir: Option<String>,
    /// XENON_SCRIPT_INPUT=300:RB,340:A,420:B: scripted button presses (start_frame, duration_frames, button_mask) for headless testing.
    pub script_input: Vec<(u64, u64, u16)>,
}

/// A boolean variable: unset -> `default`; "0", "false", "off" or "no" (any case) -> false; any other value -> true.
fn flag_value(value: Option<&str>, default: bool) -> bool {
    match value {
        None => default,
        Some(v) => !matches!(v.trim().to_ascii_lowercase().as_str(), "0" | "false" | "off" | "no"),
    }
}

fn flag(name: &str) -> bool {
    flag_or(name, false)
}

fn flag_or(name: &str, default: bool) -> bool {
    flag_value(std::env::var(name).ok().as_deref(), default)
}

fn string(name: &str) -> Option<String> {
    std::env::var(name).ok()
}

fn parse<T: std::str::FromStr>(name: &str) -> Option<T> {
    string(name).and_then(|s| s.parse().ok())
}

fn hex(s: &str) -> Option<u64> {
    u64::from_str_radix(s.trim_start_matches("0x").trim_start_matches("0X"), 16).ok()
}

impl DiagConfig {
    pub fn from_env() -> Self {
        Self {
            gpu_backend: match string("XENON_GPU").as_deref().map(str::trim) {
                Some(v) if v.eq_ignore_ascii_case("wgpu") || v.eq_ignore_ascii_case("hw") => {
                    GpuBackendKind::Wgpu
                }
                _ => GpuBackendKind::Software,
            },
            headless: flag("XENON_HEADLESS"),
            max_frames: parse("XENON_MAX_FRAMES"),
            skip_bootanim: flag("XENON_SKIP_BOOTANIM"),
            fb_source_reference: string("XENON_FB_SOURCE").map(|v| v.eq_ignore_ascii_case("reference")).unwrap_or(false),
            net_online: flag("XENON_NET_ONLINE"),
            host_real: string("XENON_HOST").map(|v| v.eq_ignore_ascii_case("real")).unwrap_or(false) || flag("XENON_HOST_REAL"),

            trap_trace: flag("XENON_TRAP_TRACE"),
            trap_full: flag("XENON_TRAP_FULL"),
            dump_ring_frame: parse("XENON_DUMP_RING_FRAME"),
            dump_ring_n: parse("XENON_DUMP_RING_N").unwrap_or(400),
            watchdog: flag("XENON_WATCHDOG"),
            heartbeat: flag("XENON_HEARTBEAT"),

            watch_addr: string("XENON_WATCH").and_then(|s| hex(&s)),
            watch_set: flag("XENON_WATCH"),
            watch_mem: flag("XENON_WATCH_MEM"),
            watch_dump_hit: parse("XENON_WATCH_DUMP_HIT"),

            pc_hooks: string("XENON_PC_HOOK").map(|s| s.split(',').filter_map(|p| hex(p.trim())).collect()).unwrap_or_default(),
            pc_hook_all: flag("XENON_PC_HOOK_ALL"),
            pc_hook_min_frame: parse("XENON_PC_HOOK_MIN_FRAME").unwrap_or(0),
            pc_hook_limit: parse("XENON_PC_HOOK_LIMIT").unwrap_or(40),
            pc_hook_mem: string("XENON_PC_HOOK_MEM"),
            pc_hook_list: string("XENON_PC_HOOK_LIST"),
            pc_hook_strregs: string("XENON_PC_HOOK_STRREGS"),
            pc_hook_r3str: flag("XENON_PC_HOOK_R3STR"),
            pc_profile: flag("XENON_PC_PROFILE"),

            syscall_log: flag("XENON_SYSCALL_LOG"),
            syscall_summary: flag("XENON_SYSCALL_SUMMARY"),
            log_syscalls: flag("XENON_LOG_SYSCALLS"),
            gpu_mmio_log: flag("XENON_GPU_MMIO_LOG"),
            pm4_log: flag("XENON_PM4_LOG"),
            draw_log: flag("XENON_DRAW_LOG"),
            mmio_write_log: flag("XENON_MMIO_WRITE_LOG"),
            list_imports: flag("XENON_LIST_IMPORTS"),
            startup_notifications: flag_or("XENON_STARTUP_NOTIFICATIONS", true),
            shader_disasm: flag("XENON_SHADER_DISASM"),
            shader_dump: string("XENON_SHADER_DUMP"),
            shader_exec: parse("XENON_SHADER_EXEC"),
            fb_dump: string("XENON_FB_DUMP"),
            raster: flag_or("XENON_RASTER", true),
            flash_dir: Some(string("XENON_FLASH_DIR").unwrap_or_else(|| "console_flash".to_string())),
            slice: parse::<u32>("XENON_SLICE").filter(|&n| n > 0).unwrap_or(25_000),
            raster_profile: flag("XENON_RASTER_PROFILE"),
            capture_dir: string("XENON_CAPTURE_DIR").filter(|s| !s.trim().is_empty()),
            capture_file: string("XENON_CAPTURE_FILE").filter(|s| !s.trim().is_empty()),
            capture_every: parse("XENON_CAPTURE_EVERY").unwrap_or(0),
            capture_frames: string("XENON_CAPTURE_FRAMES")
                .map(|s| s.split(',').filter_map(|p| p.trim().parse().ok()).collect())
                .unwrap_or_default(),
            gpu_metrics: flag("XENON_GPU_METRICS"),
            shader_cache_dir: string("XENON_SHADER_CACHE_DIR").filter(|s| !s.trim().is_empty()),
            script_input: parse_script_input(string("XENON_SCRIPT_INPUT").as_deref()),
        }
    }
}

fn parse_script_input(spec: Option<&str>) -> Vec<(u64, u64, u16)> {
    use crate::kernel::input::*;
    let Some(s) = spec else { return Vec::new() };
    let mut out = Vec::new();
    for entry in s.split(',') {
        let entry = entry.trim();
        if entry.is_empty() {
            continue;
        }
        let mut parts = entry.split(':');
        let Some(frame) = parts.next().and_then(|p| p.trim().parse::<u64>().ok()) else { continue };
        let Some(btn) = parts.next().map(|p| p.trim().to_ascii_uppercase()) else { continue };
        let dur = parts.next().and_then(|p| p.trim().parse::<u64>().ok()).unwrap_or(4);
        let mask = match btn.as_str() {
            "A" => XINPUT_GAMEPAD_A,
            "B" => XINPUT_GAMEPAD_B,
            "X" => XINPUT_GAMEPAD_X,
            "Y" => XINPUT_GAMEPAD_Y,
            "UP" => XINPUT_GAMEPAD_DPAD_UP,
            "DOWN" => XINPUT_GAMEPAD_DPAD_DOWN,
            "LEFT" => XINPUT_GAMEPAD_DPAD_LEFT,
            "RIGHT" => XINPUT_GAMEPAD_DPAD_RIGHT,
            "LB" => XINPUT_GAMEPAD_LEFT_SHOULDER,
            "RB" => XINPUT_GAMEPAD_RIGHT_SHOULDER,
            "START" => XINPUT_GAMEPAD_START,
            "BACK" => XINPUT_GAMEPAD_BACK,
            _ => continue,
        };
        out.push((frame, dur, mask));
    }
    out
}

/// Process-wide configuration, read from the environment on first use.
pub fn config() -> &'static DiagConfig {
    static CONFIG: OnceLock<DiagConfig> = OnceLock::new();
    CONFIG.get_or_init(DiagConfig::from_env)
}

#[cfg(test)]
mod tests {
    use super::flag_value;

    #[test]
    fn flags_treat_zero_and_false_as_off() {
        assert!(!flag_value(None, false));
        assert!(flag_value(None, true));
        for off in ["0", "false", "OFF", "No", " 0 "] {
            assert!(!flag_value(Some(off), true), "{off:?}");
        }
        for on in ["1", "true", "yes", "on", "anything"] {
            assert!(flag_value(Some(on), false), "{on:?}");
        }
    }
}
