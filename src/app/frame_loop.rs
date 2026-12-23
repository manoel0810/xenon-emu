//! Frame loop: spawns pending guest threads, interleaves their timeslices, feeds the Xenos command processor,
//! fires the VBlank callback and presents the frontbuffer.

use std::collections::HashMap;
use std::path::PathBuf;
use xenon_emu::cpu::{Cpu, StepResult};
use xenon_emu::diag::{self, profile::Profiler, trace::TrapRing};
use xenon_emu::gpu::display::resolve_path;
use xenon_emu::gpu::{capture_backend_frame, GpuDisplay, RingBuffer, XenosGpu, XENOS_HEIGHT, XENOS_WIDTH};
use xenon_emu::host::PadState;
use xenon_emu::kernel::input::{GamepadManager, XInputGamepad};

use super::boot::Boot;
use super::threads::{audio_callback_thread, begin_dpc_call, begin_entry_call, end_entry_call, EntryFrame, ENTRY_RETURN_ORDINAL, bind_kthread, timer_dpc_thread, callback_stack_top, dynamic_thread_stack_top, end_dpc_call, interrupt_callback_thread, setup_kpcr, DpcFrame, GuestThread, DPC_RETURN_ORDINAL, DYNAMIC_STACK_SIZE};
use crate::ui::wgpu_window::WgpuWindow;

pub fn run(
    boot: Boot,
    mut guest_threads: Vec<GuestThread>,
    mut display: Option<GpuDisplay>,
    mut wgpu_window: Option<WgpuWindow>,
    mut ring_buffer: RingBuffer,
    mut xenos_gpu: XenosGpu,
) -> Result<(), Box<dyn std::error::Error>> {
    let Boot { mut bus, mut kernel, mut thunk_map, is_metro, mut next_kpcr_slot, .. } = boot;

    let diag = diag::config();
    let initial_fb = kernel.active_frontbuffer();
    println!("[*] Guest VRAM Framebuffer Ativo inicial: 0x{:08X}", initial_fb);
    println!("[*] Fonte de Vídeo inicial: {} (tecla [B] alterna; XENON_FB_SOURCE=reference inicia no dump)", if diag.fb_source_reference { "DUMP DE REFERÊNCIA" } else { "VRAM Guest Ao Vivo" });

    let max_frames: Option<u64> = diag.max_frames;
    // Trap diagnostics: XENON_TRAP_TRACE keeps a ring of the last executed instructions of the
    // Metro primary thread and dumps it on trap. A trapped thread stops; threads are never restarted.
    let trap_trace = diag.trap_trace;
    let trap_full = diag.trap_full;
    // XENON_WATCH_DUMP_HIT=<n>: dump the instruction ring right after the n-th watchpoint hit (needs XENON_TRAP_TRACE=1)
    let watch_dump_hit: Option<u64> = diag.watch_dump_hit;
    let mut watch_dump_done = false;
    let dump_ring_frame: Option<u64> = diag.dump_ring_frame;
    let heartbeat = diag.heartbeat;
    let gpu_mmio_log = diag.gpu_mmio_log;
    let syscall_log = diag.syscall_log;
    let syscall_summary = diag.syscall_summary;
    let watchdog = diag.watchdog;
    if watchdog {
        diag::watchdog::spawn();
    }
    // XENON_PC_HOOK=0xADDR,0xADDR: dump registers whenever the Metro primary thread reaches these PCs
    let hook_all_threads = diag.pc_hook_all;
    let mut pc_hook_hits: u64 = 0;
    let pc_hook_min_frame: u64 = diag.pc_hook_min_frame;
    let pc_hook_limit: u64 = diag.pc_hook_limit;
    let pc_hooks: &[u64] = &diag.pc_hooks;
    let mut trap_ring = TrapRing::new();
    let pc_profile = diag.pc_profile;
    let mut profiler = Profiler::new();

    let mut next_callback_slot: u64 = 0;
    let mut dynamic_threads_created: u64 = 0;
    let mut deadlock_reported = false;
    // DPC routines running inline on a guest thread (KeInsertQueueDpc), by thread name
    let mut dpc_frames: HashMap<String, Vec<DpcFrame>> = HashMap::new();
    // module entry points (DllMain) in progress per thread, run by XexLoadImage before it returns
    let mut entry_frames: HashMap<String, Vec<EntryFrame>> = HashMap::new();
    let run_start = std::time::Instant::now();
    let capture_dir: Option<PathBuf> = diag.capture_dir.as_ref().map(PathBuf::from);
    let capture_file: Option<PathBuf> = diag.capture_file.as_ref().map(PathBuf::from);
    let mut last_captured_swap = 0u64;
    let mut captures_written = 0u64;
    // Physical XInput controller manager when running in `wgpu` or headless mode
    // (`sw` mode already owns one inside `GpuDisplay`).
    let mut standalone_gamepad_mgr = if display.is_none() {
        Some(GamepadManager::new())
    } else {
        None
    };
    let mut last_audio_pump = std::time::Instant::now();
    let mut audio_accum = std::time::Duration::ZERO;
    let mut frame = 0u64;
    while wgpu_window
        .as_ref()
        .map_or_else(|| display.as_ref().is_some_and(GpuDisplay::is_open), WgpuWindow::is_open)
    {
        frame += 1;
        diag::watchdog::set_frame(frame);
        if kernel.title_terminated {
            println!("[*] Title terminated (XamLoaderTerminateTitle) at frame {} - stopping emulation.", frame);
            break;
        }
        if let Some(mf) = max_frames {
            if frame > mf {
                println!("[*] Reached XENON_MAX_FRAMES limit ({} frames) - terminating loop cleanly.", mf);
                if let (Some(path), Some((address, width, height))) = (diag.fb_dump.as_ref(), xenos_gpu.last_swap) {
                    let len = (width.next_multiple_of(32) * height.next_multiple_of(32) * 4) as u64;
                    let start = (address & 0x1FFF_FFFF) as u64;
                    let bytes: Vec<u8> = (start..start + len).map(|a| bus.read_u8(a).unwrap_or(0)).collect();
                    match std::fs::write(path, &bytes) {
                        Ok(()) => println!("[*] Frontbuffer {:08X} {}x{} written to {}", address, width, height, path),
                        Err(e) => println!("[*] Frontbuffer dump failed: {}", e),
                    }
                }
                break;
            }
        }
        if let Some(win) = wgpu_window.as_mut() {
            if let Some((rw, rh)) = win.poll_events() {
                xenos_gpu.backend.on_resize(rw, rh);
            }
            if win.take_capture_request() {
                let (cw, ch) = xenos_gpu
                    .last_swap
                    .filter(|&(_, w, h)| w > 0 && h > 0)
                    .map_or((XENOS_WIDTH as u32, XENOS_HEIGHT as u32), |(_, w, h)| (w, h));
                let dir = capture_dir
                    .clone()
                    .unwrap_or_else(|| PathBuf::from("."));
                let out_path = dir.join(format!("capture_f{:05}_s{:04}.png", frame, xenos_gpu.swaps));
                match capture_backend_frame(xenos_gpu.backend.as_ref(), &bus, &out_path, cw, ch) {
                    Ok(st) => {
                        captures_written += 1;
                        println!(
                            "  [CAPTURE] F12 saved {} ({}x{}, non_black={}/{}, unique_colors={}, mean_rgb=({:.1},{:.1},{:.1}))",
                            out_path.display(), st.width, st.height, st.non_black_pixels, st.total_pixels,
                            st.unique_colors, st.mean_rgb[0], st.mean_rgb[1], st.mean_rgb[2]
                        );
                    }
                    Err(e) => println!("  [CAPTURE] F12 failed: {}", e),
                }
            }
        }
        if let Some(d) = display.as_mut() {
            d.handle_input();
        }

        // 1. Process any pending dynamic thread creations from ExCreateThread
        while let Some(pending) = kernel.pending_threads.pop() {
            let thread_stack = dynamic_thread_stack_top(dynamic_threads_created);
            dynamic_threads_created += 1;
            let _ = bus.write_u32(thread_stack - 8, 0x80001000);
            let _ = bus.write_u32(thread_stack + 0x100 - 8, 0x80001000);
            let routine = (pending.start_routine & 0xFFFF_FFFF) as u64;
            let mut thread_cpu = Cpu::new(routine);
            thread_cpu.regs.gpr[1] = thread_stack;
            thread_cpu.regs.gpr[3] = pending.start_context;
            let stack_limit = thread_stack - (DYNAMIC_STACK_SIZE - 0x1000);
            let kpcr = { let s = 8 + (next_kpcr_slot % 40); next_kpcr_slot += 1; setup_kpcr(&mut bus, s, thread_stack, stack_limit) };
            thread_cpu.regs.gpr[13] = kpcr;
            // the thread's X_KTHREAD (created by ExCreateThread) becomes the KPCR's current thread
            bind_kthread(&mut bus, kpcr, pending.kthread as u64);
            xenon_emu::kernel::objects::set_kthread_stack(&mut bus, pending.kthread as u64, thread_stack as u32, stack_limit as u32);
            thread_cpu.regs.lr = 0x80001000;
            println!("  [SCHEDULER] Spawning dynamic guest thread TID=0x{:X} (@0x{:08X})",
                pending.tid, routine
            );
            let is_worker_or_render = true; // Dashboard dynamic worker/UI threads should run continuously
            guest_threads.push(GuestThread {
                handle: pending.handle,
                wait: None,
                name: format!("Dynamic Thread 0x{:X}", pending.tid),
                cpu: thread_cpu,
                active: true,
                total_steps: 0,
                continuous: is_worker_or_render,
            });
        }

        // 2. Feed live unified gamepad state (physical XInput ports 0..4 + keyboard fallback on port 0) into HLE Kernel
        let script_buttons: u16 = diag
            .script_input
            .iter()
            .filter(|&&(start, dur, _)| frame >= start && frame < start + dur)
            .fold(0u16, |acc, &(_, _, mask)| acc | mask);
        if let Some(d) = display.as_mut() {
            let mut gp0 = d.get_current_gamepad_state();
            gp0.w_buttons |= script_buttons;
            kernel.update_gamepad(gp0);
            for slot in 1..4u32 {
                let pad = match d.gamepad_mgr.poll(slot) {
                    Some(st) => PadState {
                        w_buttons: st.gamepad.w_buttons,
                        b_left_trigger: st.gamepad.b_left_trigger,
                        b_right_trigger: st.gamepad.b_right_trigger,
                        s_thumb_lx: st.gamepad.s_thumb_lx,
                        s_thumb_ly: st.gamepad.s_thumb_ly,
                        s_thumb_rx: st.gamepad.s_thumb_rx,
                        s_thumb_ry: st.gamepad.s_thumb_ry,
                        connected: true,
                    },
                    None => PadState::default(),
                };
                kernel.update_pad_state(slot, pad);
            }
        } else {
            let kb_gp = wgpu_window
                .as_ref()
                .map_or_else(XInputGamepad::default, WgpuWindow::keyboard_gamepad_state);
            for slot in 0..4u32 {
                let phys = standalone_gamepad_mgr
                    .as_mut()
                    .and_then(|mgr| mgr.poll(slot))
                    .map(|st| st.gamepad);
                let pad = if slot == 0 {
                    let base = phys.unwrap_or_default();
                    PadState {
                        w_buttons: base.w_buttons | kb_gp.w_buttons | script_buttons,
                        b_left_trigger: base.b_left_trigger.max(kb_gp.b_left_trigger),
                        b_right_trigger: base.b_right_trigger.max(kb_gp.b_right_trigger),
                        s_thumb_lx: if base.s_thumb_lx != 0 { base.s_thumb_lx } else { kb_gp.s_thumb_lx },
                        s_thumb_ly: if base.s_thumb_ly != 0 { base.s_thumb_ly } else { kb_gp.s_thumb_ly },
                        s_thumb_rx: if base.s_thumb_rx != 0 { base.s_thumb_rx } else { kb_gp.s_thumb_rx },
                        s_thumb_ry: if base.s_thumb_ry != 0 { base.s_thumb_ry } else { kb_gp.s_thumb_ry },
                        connected: true,
                    }
                } else {
                    match phys {
                        Some(gp) => PadState {
                            w_buttons: gp.w_buttons,
                            b_left_trigger: gp.b_left_trigger,
                            b_right_trigger: gp.b_right_trigger,
                            s_thumb_lx: gp.s_thumb_lx,
                            s_thumb_ly: gp.s_thumb_ly,
                            s_thumb_rx: gp.s_thumb_rx,
                            s_thumb_ry: gp.s_thumb_ry,
                            connected: true,
                        },
                        None => PadState::default(),
                    }
                };
                kernel.update_pad_state(slot, pad);
            }
        }

        // 3. Interleave continuous guest execution of genuine dashboard threads
        // kernel timers due now: signaled (their waiters wake below); each DPC runs on a short-lived guest thread
        for call in kernel.fire_timers(&mut bus) {
            let slot = 48 + (next_callback_slot % 16);
            next_callback_slot += 1;
            guest_threads.push(timer_dpc_thread(&mut bus, call, callback_stack_top(slot - 48), slot, format!("Timer DPC #{} 0x{:08X}", frame, call.routine)));
        }

        // threads parked in a kernel wait run no instructions, so they do not count toward the frame's time slices
        let runnable_threads = guest_threads.iter().filter(|t| t.active && t.wait.is_none()).count().max(1) as u64;
        bus.timebase.begin_frame(frame, runnable_threads * diag.slice as u64);
        let parked_without_timeout = guest_threads.iter().filter(|t| t.active && t.wait.as_ref().is_some_and(|w| w.deadline.is_none())).count();
        if parked_without_timeout > 0 && parked_without_timeout == guest_threads.iter().filter(|t| t.active).count() && !deadlock_reported {
            println!("  [SCHED] frame {}: every thread waits without a timeout (deadlock)", frame);
            deadlock_reported = true;
        }
        for thread in &mut guest_threads {
            if !thread.active || kernel.title_terminated {
                continue;
            }
            // a suspended thread (KTHREAD suspend count, e.g. created with CREATE_SUSPENDED) waits for NtResumeThread
            if bus.read_u8(bus.read_u32(thread.cpu.regs.gpr[13] + 0x100).unwrap_or(0) as u64 + 0xBC).unwrap_or(0) != 0 {
                continue;
            }
            // a parked thread resumes only when its wait completes (kernel/scheduler.rs)
            if let Some(wait) = &thread.wait {
                let now = bus.timebase.now();
                match xenon_emu::kernel::scheduler::evaluate(&mut bus, wait, now) {
                    xenon_emu::kernel::scheduler::WaitOutcome::Pending => continue,
                    xenon_emu::kernel::scheduler::WaitOutcome::Done(status) => {
                        let wait = thread.wait.take().unwrap();
                        thread.cpu.regs.gpr[3] = kernel.complete_wait(&mut bus, &wait, status);
                    }
                }
            }
            if heartbeat {
                use std::io::Write;
                eprintln!("[HB] frame {} thread '{}' pc=0x{:08X} lr=0x{:08X}", frame, thread.name, thread.cpu.regs.pc & 0xFFFF_FFFF, thread.cpu.regs.lr & 0xFFFF_FFFF);
                let _ = std::io::stderr().flush();
            }
            bus.current_thread.clear();
            bus.current_thread.push_str(&thread.name);
            // KeTimeStampBundle advances between time slices (kernel/time_stamp.rs)
            let now = bus.timebase.now();
            xenon_emu::kernel::time_stamp::update(&mut bus, now);
            // Execute a timeslice of up to XENON_SLICE (default 25,000) instructions per thread per frame
            let slice_start = std::time::Instant::now();
            for step_i in 0..diag.slice {
                if watchdog && (step_i & 0x1FF) == 0 && slice_start.elapsed().as_secs() >= 3 {
                    eprintln!("[WATCHDOG] slice > 3s: frame {} thread '{}' step {} pc=0x{:08X} lr=0x{:08X} ctr=0x{:X} r1=0x{:X} r3=0x{:X} r4=0x{:X} r5=0x{:X}",
                        frame, thread.name, step_i, thread.cpu.regs.pc & 0xFFFF_FFFF, thread.cpu.regs.lr & 0xFFFF_FFFF, thread.cpu.regs.ctr,
                        thread.cpu.regs.gpr[1], thread.cpu.regs.gpr[3], thread.cpu.regs.gpr[4], thread.cpu.regs.gpr[5]);
                    std::process::exit(86);
                }
                let current_pc = thread.cpu.regs.pc;
                if watchdog {
                    diag::watchdog::on_step(current_pc, thread.cpu.regs.lr);
                }
                bus.current_pc = current_pc;
                bus.current_lr = thread.cpu.regs.lr;
                bus.current_sp = thread.cpu.regs.gpr[1];
                match bus.read_u32(current_pc) {
                    Ok(op_raw) => {
                        if !pc_hooks.is_empty() && (hook_all_threads || thread.name.starts_with("Metro")) && pc_hooks.contains(&(current_pc & 0xFFFF_FFFF)) && frame >= pc_hook_min_frame {
                            pc_hook_hits += 1;
                            if pc_hook_hits <= pc_hook_limit {
                                diag::hooks::dump(diag, &bus, &thread.cpu.regs, pc_hook_hits, frame, &thread.name, current_pc);
                            }
                        }
                        if trap_trace && thread.name.starts_with("Metro") {
                            trap_ring.record(current_pc, op_raw, &thread.cpu.regs);
                        }
                        match thread.cpu.execute(&mut bus, op_raw) {
                            Ok(StepResult::Ok) => {
                                thread.total_steps += 1;
                                if let Some(h) = watch_dump_hit {
                                    if !watch_dump_done && bus.watch_hits >= h {
                                        watch_dump_done = true;
                                        trap_ring.dump_watch_hit(bus.watch_hits, current_pc, diag.dump_ring_n);
                                    }
                                }
                                if pc_profile && !thread.name.starts_with("VBlank") && !thread.name.starts_with("CP Interrupt") {
                                    profiler.record_pc(&thread.name, current_pc);
                                }
                            }
                            Ok(StepResult::Syscall { lev: _, pc }) => {
                                let thunk = thunk_map.get(&pc).or_else(|| thunk_map.get(&(pc & 0xFFFF_FFFF)));
                                if pc_profile {
                                    if let Some((l, o)) = thunk {
                                        profiler.record_syscall(&thread.name, l, *o);
                                    }
                                }
                                if let Some((_, ordinal)) = thunk {
                                    if *ordinal == DPC_RETURN_ORDINAL {
                                        // a DPC routine returned: resume the KeInsertQueueDpc caller
                                        end_dpc_call(&mut thread.cpu, &mut bus, dpc_frames.entry(thread.name.clone()).or_default());
                                        continue;
                                    }
                                    if *ordinal == ENTRY_RETURN_ORDINAL {
                                        // a module's DllMain returned: resume the XexLoadImage caller
                                        end_entry_call(&mut thread.cpu, entry_frames.entry(thread.name.clone()).or_default());
                                        continue;
                                    }
                                }
                                if let Some((lib, ordinal)) = thunk {
                                    let is_term = *ordinal == 0x0019 && lib.eq_ignore_ascii_case("xboxkrnl.exe");
                                    let is_yield = (*ordinal == 0x0101 && lib.eq_ignore_ascii_case("xboxkrnl.exe"))
                                        || (*ordinal == 0x005A && lib.eq_ignore_ascii_case("xboxkrnl.exe"));

                                    let args = [
                                        thread.cpu.regs.gpr[3], thread.cpu.regs.gpr[4], thread.cpu.regs.gpr[5],
                                        thread.cpu.regs.gpr[6], thread.cpu.regs.gpr[7], thread.cpu.regs.gpr[8],
                                        thread.cpu.regs.gpr[9], thread.cpu.regs.gpr[10],
                                    ];
                                    if syscall_summary {
                                        profiler.record_call(&thread.name, lib, *ordinal, thread.cpu.regs.lr, frame, &args);
                                    }
                                    if syscall_log {
                                        use std::io::Write;
                                        eprintln!("[SYS] f{} {} {}!0x{:04X} a=[{:X},{:X},{:X},{:X},{:X},{:X}] lr=0x{:08X}", frame, thread.name, lib, ordinal, args[0], args[1], args[2], args[3], args[4], args[5], thread.cpu.regs.lr & 0xFFFF_FFFF);
                                        let _ = std::io::stderr().flush();
                                    }
                                    if watchdog {
                                        diag::watchdog::enter_syscall(lib, *ordinal, &args);
                                    }
                                    kernel.current_thread = thread.handle;
                                    kernel.current_kthread = bus.read_u32(thread.cpu.regs.gpr[13] + 0x100).unwrap_or(0);
                                    kernel.current_pcr = thread.cpu.regs.gpr[13] as u32;
                                    kernel.pending_wait = None;
                                    let ret = kernel.dispatch(lib, *ordinal, &args, &mut bus);
                                    if watchdog { diag::watchdog::leave_syscall(); }
                                    thread.cpu.regs.gpr[3] = ret;
                                    thread.cpu.regs.pc = thread.cpu.regs.lr;
                                    if let Some(call) = kernel.pending_dpc_call.take() {
                                        // KeInsertQueueDpc: run the DPC routine inline on this thread before returning
                                        begin_dpc_call(&mut thread.cpu, &mut bus, dpc_frames.entry(thread.name.clone()).or_default(), call);
                                    }
                                    // a module loaded by this call: its import thunks, then its DllMain before the call returns
                                    thunk_map.extend(kernel.user_modules.new_thunks.drain(..));
                                    if let Some(call) = kernel.user_modules.pending_entry_call.take() {
                                        begin_entry_call(&mut thread.cpu, entry_frames.entry(thread.name.clone()).or_default(), call, ret);
                                    }
                                    if kernel.title_terminated {
                                        // XamLoaderTerminateTitle does not return
                                        break;
                                    }
                                    if let Some(wait) = kernel.pending_wait.take() {
                                        // the call blocks: park the thread (r3 is set when the wait completes)
                                        thread.wait = Some(wait);
                                        break;
                                    }

                                    if is_term {
                                        // ExTerminateThread(exit_code) (XThread::Exit): the thread ends for good; its
                                        // KTHREAD is marked terminated and signaled with the exit code
                                        let kthread = bus.read_u32(thread.cpu.regs.gpr[13] + 0x100).unwrap_or(0);
                                        if kthread != 0 {
                                            xenon_emu::kernel::objects::exit_kthread(&mut bus, kthread as u64, args[0] as u32);
                                        }
                                        if thread.continuous {
                                            println!("  [THREAD EXIT] '{}' frame {} exit code 0x{:X} (from 0x{:08X})", thread.name, frame, args[0] as u32, thread.cpu.regs.lr & 0xFFFF_FFFF);
                                        }
                                        thread.continuous = false;
                                        thread.active = false;
                                        break;
                                    }
                                    if is_yield {
                                        // Yield timeslice to next thread or frame
                                        break;
                                    }
                                } else {
                                    thread.active = false;
                                    break;
                                }
                            }
                            Ok(StepResult::Halted) => {
                                thread.active = false;
                                break;
                            }
                            Err(e) => {
                                // a trap stops the thread (no restart)
                                if trap_trace && thread.name.starts_with("Metro") {
                                    trap_ring.dump_trap(&e, thread.cpu.regs.lr, thread.cpu.regs.ctr, trap_full);
                                }
                                println!("  [THREAD TRAP] '{}' trapped at frame {} pc=0x{:08X} SP=0x{:08X}: {} -- thread stopped",
                                    thread.name, frame, current_pc, thread.cpu.regs.gpr[1], e);
                                thread.continuous = false;
                                thread.active = false;
                                break;
                            }
                        }
                    }
                    Err(_) => {
                        thread.active = false;
                        break;
                    }
                }
            }
            if let Some(df) = dump_ring_frame {
                if frame == df && thread.name.starts_with("Metro") && !trap_ring.is_empty() {
                    trap_ring.dump_frame(frame, diag.dump_ring_n);
                }
            }
        }

        // Retain only active or continuous threads to prevent vector bloat
        guest_threads.retain(|t| t.active || t.continuous);

        // 4. Synchronize & Execute PM4 packets in Primary Ring Buffer with Xenos GPU CP
        if kernel.ring_buffer_ptr != 0 && kernel.ring_buffer_ptr != ring_buffer.base_addr {
            let sz = if kernel.ring_buffer_size <= 32 {
                let comp = (1usize << kernel.ring_buffer_size) * 4;
                comp.max(32 * 1024)
            } else if kernel.ring_buffer_size != 0 {
                kernel.ring_buffer_size as usize
            } else {
                32 * 1024
            };
            println!("  [GPU] Re-binding RingBuffer to guest configured address 0x{:08X} (Size: {} KB)", kernel.ring_buffer_ptr, sz / 1024);
            ring_buffer = RingBuffer::new(kernel.ring_buffer_ptr, sz);
        }

        // The dash signals new commands by storing the ring write pointer (in dwords) to CP_RB_WPTR in the GPU MMIO
        // window; until it does, the CP has nothing to execute.
        if let Some(w) = bus.cp_rb_wptr {
            if gpu_mmio_log && w as usize != ring_buffer.wptr {
                println!("  [GPU MMIO] frame {} CP_RB_WPTR = {} (was {}) ring={:#X} size={} dwords, total mmio writes={}", frame, w, ring_buffer.wptr, ring_buffer.base_addr, ring_buffer.num_dwords, bus.gpu_mmio_writes);
            }
            ring_buffer.wptr = (w as usize) % ring_buffer.num_dwords.max(1);
        }
        let executed_pkts = xenos_gpu
            .execute_ring_with_writeback(&mut bus, &mut ring_buffer, kernel.rptr_writeback_ptr)
            .unwrap_or(0);

        if executed_pkts > 0 {
            println!(
                "  [GPU CP] Frame {:05} | Processed {} PM4 packets (Total: {}, Draws: {}, Swaps: {}, IB decode errors: {}, wait blocks: {}, blocked: {}) | WPTR: {}, RPTR: {}",
                frame, executed_pkts, xenos_gpu.packets_executed, xenos_gpu.real_draws, xenos_gpu.swaps, xenos_gpu.ib_decode_errors, xenos_gpu.wait_blocks, xenos_gpu.waiting, ring_buffer.wptr, ring_buffer.rptr
            );
        }

        // 5. Frontbuffer to present: prefer the physical address executed by the CP's last XE_SWAP packet
        // (Xenia IssueSwap), falling back to the kernel's active frontbuffer before the first swap executes.
        let frontbuffer = xenos_gpu
            .last_swap
            .map(|(addr, _, _)| (addr & 0x1FFF_FFFF) as u64)
            .unwrap_or_else(|| kernel.active_frontbuffer());

        // 5b. Graphics interrupts (VdSetGraphicsInterruptCallback, #0x01D5), as Xenia: every vblank advances the GPU
        // counter and calls callback(0, context) on cpu 2; each PM4 INTERRUPT queued a callback(1, context) on its cpu.
        xenos_gpu.mark_vblank();
        let cp_interrupts = std::mem::take(&mut xenos_gpu.pending_cp_interrupts);
        if kernel.graphics_interrupt_callback != 0 {
            let sources = std::iter::once((0u64, 2u8)).chain(cp_interrupts.iter().map(|&n| (1u64, n as u8)));
            for (source, cpu) in sources {
                let name = if source == 0 { format!("VBlank Interrupt Callback #{}", frame) } else { format!("CP Interrupt Callback #{}.{}", frame, cpu) };
                let slot = 48 + (next_callback_slot % 16);
                next_callback_slot += 1;
                guest_threads.push(interrupt_callback_thread(
                    &mut bus,
                    kernel.graphics_interrupt_callback,
                    kernel.graphics_interrupt_context,
                    source,
                    cpu,
                    callback_stack_top(slot - 48),
                    slot,
                    name,
                ));
            }
        }

        // 5c. XMA2 hardware context decoder + XAudio2 render driver callbacks (enabled by default;
        // XENON_AUDIO=0 disables).
        // Each XAudio2 frame is 256 samples @ 48 kHz = 5.333 ms (~3.125 callbacks per 60 Hz frame).
        // Accumulate wall-clock time and run each due callback inline so 60 FPS VSync never starves
        // the Windows waveOut queue (which previously caused 60 Hz underrun static/crackling).
        const AUDIO_FRAME_PERIOD: std::time::Duration = std::time::Duration::from_micros(5_333);
        const MAX_AUDIO_CATCHUP: std::time::Duration = std::time::Duration::from_micros(21_332); // up to 4 frames/tick
        let audio_enabled = std::env::var("XENON_AUDIO")
            .ok()
            .is_none_or(|v| !matches!(v.trim().to_ascii_lowercase().as_str(), "0" | "false" | "off" | "no"));
        let audio_ticks: u32 = if !audio_enabled {
            0
        } else if diag.headless {
            3 // 3 * 256 = 768 samples per 60 Hz headless frame
        } else {
            let now = std::time::Instant::now();
            audio_accum = (audio_accum + now.duration_since(last_audio_pump)).min(MAX_AUDIO_CATCHUP);
            last_audio_pump = now;
            let mut n = 0u32;
            while audio_accum >= AUDIO_FRAME_PERIOD {
                audio_accum -= AUDIO_FRAME_PERIOD;
                n += 1;
            }
            n
        };
        for tick in 0..audio_ticks {
            kernel.xma_decoder.pump(&mut bus);
            for idx in 0..kernel.audio_clients.len() {
                let Some((callback, argument)) = kernel.audio_clients[idx] else { continue };
                if callback == 0 {
                    continue;
                }
                let prefix = format!("XAudio Client #{} Callback", idx);
                if guest_threads.iter().any(|t| t.active && t.name.starts_with(&prefix)) {
                    continue;
                }
                let slot = 48 + (next_callback_slot % 16);
                next_callback_slot += 1;
                let mut cb = audio_callback_thread(
                    &mut bus,
                    callback as u64,
                    argument as u64,
                    callback_stack_top(slot - 48),
                    slot,
                    format!("{} #{}.{}", prefix, frame, tick),
                );
                // Execute the short audio callback inline until it returns or parks on a lock.
                bus.current_thread.clear();
                bus.current_thread.push_str(&cb.name);
                for _ in 0..200_000 {
                    let current_pc = cb.cpu.regs.pc;
                    bus.current_pc = current_pc;
                    bus.current_lr = cb.cpu.regs.lr;
                    bus.current_sp = cb.cpu.regs.gpr[1];
                    let Ok(op_raw) = bus.read_u32(current_pc) else {
                        cb.active = false;
                        break;
                    };
                    match cb.cpu.execute(&mut bus, op_raw) {
                        Ok(StepResult::Ok) => {
                            cb.total_steps += 1;
                        }
                        Ok(StepResult::Syscall { lev: _, pc }) => {
                            let thunk = thunk_map.get(&pc).or_else(|| thunk_map.get(&(pc & 0xFFFF_FFFF)));
                            if let Some((lib, ordinal)) = thunk {
                                let is_term = *ordinal == 0x0019 && lib.eq_ignore_ascii_case("xboxkrnl.exe");
                                let args = [
                                    cb.cpu.regs.gpr[3], cb.cpu.regs.gpr[4], cb.cpu.regs.gpr[5],
                                    cb.cpu.regs.gpr[6], cb.cpu.regs.gpr[7], cb.cpu.regs.gpr[8],
                                    cb.cpu.regs.gpr[9], cb.cpu.regs.gpr[10],
                                ];
                                kernel.current_thread = cb.handle;
                                kernel.current_kthread = bus.read_u32(cb.cpu.regs.gpr[13] + 0x100).unwrap_or(0);
                                kernel.current_pcr = cb.cpu.regs.gpr[13] as u32;
                                kernel.pending_wait = None;
                                let ret = kernel.dispatch(lib, *ordinal, &args, &mut bus);
                                cb.cpu.regs.gpr[3] = ret;
                                cb.cpu.regs.pc = cb.cpu.regs.lr;
                                if let Some(wait) = kernel.pending_wait.take() {
                                    cb.wait = Some(wait);
                                    break;
                                }
                                if is_term {
                                    cb.active = false;
                                    break;
                                }
                            } else {
                                cb.active = false;
                                break;
                            }
                        }
                        Ok(StepResult::Halted) => {
                            cb.active = false;
                            break;
                        }
                        Err(e) => {
                            println!(
                                "  [THREAD TRAP] '{}' trapped at frame {} pc=0x{:08X} SP=0x{:08X}: {} -- thread stopped",
                                cb.name, frame, current_pc, cb.cpu.regs.gpr[1], e
                            );
                            cb.active = false;
                            break;
                        }
                    }
                }
                if cb.active {
                    // Parked on a lock/event: hand off to the normal scheduler to wake later.
                    guest_threads.push(cb);
                }
            }
        }

        // 6. Direct Presentation: when using WgpuWindow, XE_SWAP already presented GPU-side;
        // otherwise present through legacy GpuDisplay.
        if let Some(dir) = capture_dir.as_ref() {
            let (cw, ch) = xenos_gpu
                .last_swap
                .filter(|&(_, w, h)| w > 0 && h > 0)
                .map_or((XENOS_WIDTH as u32, XENOS_HEIGHT as u32), |(_, w, h)| (w, h));
            let swap_due = xenos_gpu.swaps > last_captured_swap
                && (xenos_gpu.swaps == 1
                    || (diag.capture_every > 0 && xenos_gpu.swaps.is_multiple_of(diag.capture_every)));
            if swap_due {
                last_captured_swap = xenos_gpu.swaps;
                let out_path = dir.join(format!("swap_{:04}_f{:05}.png", xenos_gpu.swaps, frame));
                match capture_backend_frame(xenos_gpu.backend.as_ref(), &bus, &out_path, cw, ch) {
                    Ok(st) => {
                        captures_written += 1;
                        println!(
                            "  [CAPTURE] {} ({}x{}, non_black={}/{}, unique={}, mean_rgb=({:.1},{:.1},{:.1}))",
                            out_path.display(), st.width, st.height, st.non_black_pixels, st.total_pixels,
                            st.unique_colors, st.mean_rgb[0], st.mean_rgb[1], st.mean_rgb[2]
                        );
                    }
                    Err(e) => println!("  [CAPTURE] swap {} skipped: {}", xenos_gpu.swaps, e),
                }
            }
            if diag.capture_frames.contains(&frame) {
                let out_path = dir.join(format!("frame_{:05}.png", frame));
                match capture_backend_frame(xenos_gpu.backend.as_ref(), &bus, &out_path, cw, ch) {
                    Ok(st) => {
                        captures_written += 1;
                        println!(
                            "  [CAPTURE] {} ({}x{}, non_black={}/{}, unique={}, mean_rgb=({:.1},{:.1},{:.1}))",
                            out_path.display(), st.width, st.height, st.non_black_pixels, st.total_pixels,
                            st.unique_colors, st.mean_rgb[0], st.mean_rgb[1], st.mean_rgb[2]
                        );
                    }
                    Err(e) => println!("  [CAPTURE] frame {} skipped: {}", frame, e),
                }
            }
        }
        if let Some(d) = display.as_mut() {
            let needs_present = d.window.is_some() || frame == 70 || frame == 180 || frame == 290;
            if needs_present {
                d.present_guest_memory_framebuffer(&bus, frontbuffer, &xenos_gpu.color_buffer);
                d.update()?;

                if frame == 70 {
                    let _ = d.save_bmp(resolve_path("bootanim_ribbons.bmp"));
                } else if frame == 180 {
                    let _ = d.save_bmp(resolve_path("bootanim_sphere.bmp"));
                } else if frame == 290 {
                    let out_name = if is_metro { resolve_path("dash_17559_framebuffer.bmp") } else { resolve_path("dash_framebuffer.bmp") };
                    let _ = d.save_bmp(&out_name);
                }
            }
        }

        if frame % 180 == 0 {
            let total_guest_steps: u64 = guest_threads.iter().map(|t| t.total_steps).sum();
            println!(
                "  [GPU] Frame {:05} | FrontBuffer: 0x{:08X} | Ring Executed: {} pkts | 60 FPS | Guest Code: {} insns",
                frame, frontbuffer, executed_pkts, total_guest_steps
            );
            for t in &guest_threads {
                println!(
                    "    -> [THREAD] \"{}\" | PC: 0x{:08X} | LR: 0x{:08X} | Steps: {} | Active: {} | Cont: {}",
                    t.name, t.cpu.regs.pc, t.cpu.regs.lr, t.total_steps, t.active, t.continuous
                );
                if let Some(w) = &t.wait {
                    // each object: address, type, signal state
                    let objects: Vec<String> = w.objects.iter().map(|&o| format!("0x{:08X}(type {}, state {})", o,
                        bus.read_u8(o as u64).unwrap_or(0xFF), bus.read_u32(o as u64 + 4).unwrap_or(0) as i32)).collect();
                    println!("       waiting ({}) on [{}] deadline {:?} {:?}", if w.wait_all { "all" } else { "any" }, objects.join(", "), w.deadline, w.on_wake);
                }
            }
        }
    }

    if syscall_summary {
        profiler.print_syscall_summary();
    }

    if pc_profile {
        for t in &guest_threads {
            if t.name.starts_with("Metro") {
                let r = &t.cpu.regs.gpr;
                println!("[PROFILE] Primary regs: pc=0x{:08X} r3=0x{:08X} r11=0x{:08X} r28=0x{:08X} r30=0x{:08X} r31=0x{:08X}",
                    t.cpu.regs.pc, r[3], r[11], r[28], r[30], r[31]);
                let mut node = r[30] & 0xFFFF_FFFF;
                for i in 0..8 {
                    let next = bus.read_u32(node).unwrap_or(0);
                    let prev = bus.read_u32(node + 4).unwrap_or(0);
                    let cb = bus.read_u32(node + 8).unwrap_or(0);
                    println!("  node[{}] @0x{:08X}: next=0x{:08X} prev=0x{:08X} +8=0x{:08X}", i, node, next, prev, cb);
                    node = next as u64;
                }
                let h = r[31] & 0xFFFF_FFFF;
                println!("  head @0x{:08X}: next=0x{:08X} prev=0x{:08X}", h, bus.read_u32(h).unwrap_or(0), bus.read_u32(h + 4).unwrap_or(0));
            }
        }
        profiler.print_hot();
    }

    // Final backend capture & structured GPU metrics summary.
    let (cw, ch) = xenos_gpu
        .last_swap
        .filter(|&(_, w, h)| w > 0 && h > 0)
        .map_or((XENOS_WIDTH as u32, XENOS_HEIGHT as u32), |(_, w, h)| (w, h));
    if let Some(path) = capture_file.as_ref() {
        match capture_backend_frame(xenos_gpu.backend.as_ref(), &bus, path, cw, ch) {
            Ok(st) => {
                captures_written += 1;
                println!(
                    "[CAPTURE] Final -> {} ({}x{}, non_black={}/{}, unique={}, mean_rgb=({:.1},{:.1},{:.1}))",
                    path.display(), st.width, st.height, st.non_black_pixels, st.total_pixels,
                    st.unique_colors, st.mean_rgb[0], st.mean_rgb[1], st.mean_rgb[2]
                );
            }
            Err(e) => println!("[CAPTURE] Final capture failed: {}", e),
        }
    }
    if let Some(dir) = capture_dir.as_ref() {
        let out_path = dir.join(format!("final_f{:05}.png", frame));
        match capture_backend_frame(xenos_gpu.backend.as_ref(), &bus, &out_path, cw, ch) {
            Ok(st) => {
                captures_written += 1;
                println!(
                    "[CAPTURE] Final -> {} ({}x{}, non_black={}/{}, unique={}, mean_rgb=({:.1},{:.1},{:.1}))",
                    out_path.display(), st.width, st.height, st.non_black_pixels, st.total_pixels,
                    st.unique_colors, st.mean_rgb[0], st.mean_rgb[1], st.mean_rgb[2]
                );
            }
            Err(e) => println!("[CAPTURE] Final capture skipped: {}", e),
        }
    }

    if diag.gpu_metrics || capture_dir.is_some() || capture_file.is_some() {
        let wall_s = run_start.elapsed().as_secs_f64();
        let fps = if wall_s > 0.0 { frame as f64 / wall_s } else { 0.0 };
        let m = xenos_gpu.backend.metrics();
        println!("================ [GPU METRICS SUMMARY] ================");
        println!("  Backend            : {}", m.backend_name);
        println!("  Frames / Wall time : {} frames in {:.2}s ({:.1} FPS)", frame, wall_s, fps);
        println!(
            "  CP Packets         : {} (real_draws={}, swaps={}, ib_errors={}, wait_blocks={})",
            xenos_gpu.packets_executed, xenos_gpu.real_draws, xenos_gpu.swaps,
            xenos_gpu.ib_decode_errors, xenos_gpu.wait_blocks
        );
        println!(
            "  Backend Ops        : draws={}, copies={}, swaps={}",
            m.draws, m.copies, m.swaps
        );
        let total_lookups = m.shader_cache_hits + m.shader_cache_misses;
        let hit_pct = if total_lookups > 0 {
            (m.shader_cache_hits as f64 / total_lookups as f64) * 100.0
        } else {
            100.0
        };
        println!(
            "  Shaders / Cache    : compiled_shaders={}, compiled_pipelines={}, hits={}, misses={} ({:.2}%), disk_hits={}, warmed_psos={}, validation_errors={}",
            m.compiled_shaders, m.compiled_pipelines, m.shader_cache_hits, m.shader_cache_misses,
            hit_pct, m.disk_cache_hits, m.warmed_pipelines, m.validation_errors
        );
        println!(
            "  Backend Timings    : draw={:.2}ms, copy={:.2}ms, swap={:.2}ms, shader_compile={:.2}ms",
            m.draw_time_ms, m.copy_time_ms, m.swap_time_ms, m.shader_compile_time_ms
        );
        println!("  Captures written   : {}", captures_written);
        println!("=======================================================");
    }

    if let Some(d) = display.as_ref() {
        crate::ui::window::finish(d, is_metro)?;
    }
    Ok(())
}
