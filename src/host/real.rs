//! OS-backed real host implementation (Phase 5.1).
//!
//! Provides real filesystem access via `std::fs`, real system time via `SystemTime` and `Instant`,
//! physical gamepad access via XInput on Windows, and real networking capabilities.

use std::collections::HashMap;
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::net::{Ipv4Addr, SocketAddr, SocketAddrV4, TcpListener, TcpStream, ToSocketAddrs, UdpSocket};
use std::path::{Path, PathBuf};
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use super::traits::{
    Host, HostAudio, HostErr, HostFile, HostInput, HostNet, HostProfile, HostStorage, HostTime,
    LinkStatus, OpenMode, PadState, UserInfo,
};

// -------------------------------------------------------------------------------------------------
// Real Network
// -------------------------------------------------------------------------------------------------

#[derive(Debug)]
enum RealSocket {
    Tcp {
        stream: Option<TcpStream>,
        listener: Option<TcpListener>,
    },
    Udp {
        socket: UdpSocket,
    },
}

#[derive(Debug)]
pub struct RealNet {
    pub online: bool,
    pub local_ip: [u8; 4],
    sockets: HashMap<u32, RealSocket>,
    next_socket_id: u32,
}

fn map_io_err(err: std::io::Error) -> HostErr {
    match err.kind() {
        std::io::ErrorKind::NotFound => HostErr::NotFound,
        std::io::ErrorKind::PermissionDenied => HostErr::PermissionDenied,
        std::io::ErrorKind::ConnectionRefused => HostErr::ConnectionRefused,
        std::io::ErrorKind::TimedOut => HostErr::Timeout,
        std::io::ErrorKind::AlreadyExists => HostErr::AlreadyExists,
        std::io::ErrorKind::InvalidInput => HostErr::InvalidInput,
        _ => HostErr::Other(err.to_string()),
    }
}

fn detect_local_ip() -> Option<[u8; 4]> {
    let socket = UdpSocket::bind("0.0.0.0:0").ok()?;
    socket.connect("8.8.8.8:80").ok()?;
    match socket.local_addr().ok()? {
        SocketAddr::V4(v4) => Some(v4.ip().octets()),
        _ => None,
    }
}

impl Default for RealNet {
    fn default() -> Self {
        Self::new()
    }
}

impl RealNet {
    pub fn new() -> Self {
        let online = crate::diag::config().net_online;
        let local_ip = if online {
            detect_local_ip().unwrap_or([127, 0, 0, 1])
        } else {
            [127, 0, 0, 1]
        };
        Self {
            online,
            local_ip,
            sockets: HashMap::new(),
            next_socket_id: 1,
        }
    }

    pub fn with_online(online: bool) -> Self {
        let local_ip = if online {
            detect_local_ip().unwrap_or([127, 0, 0, 1])
        } else {
            [127, 0, 0, 1]
        };
        Self {
            online,
            local_ip,
            sockets: HashMap::new(),
            next_socket_id: 1,
        }
    }

    pub fn set_online(&mut self, online: bool) {
        self.online = online;
        if online {
            self.local_ip = detect_local_ip().unwrap_or([127, 0, 0, 1]);
        }
    }

    pub fn is_online(&self) -> bool {
        self.online
    }

    pub fn local_ip(&self) -> [u8; 4] {
        self.local_ip
    }
}

impl HostNet for RealNet {
    fn link_status(&self) -> LinkStatus {
        if self.online {
            LinkStatus::Connected {
                ip: self.local_ip,
                gateway: [self.local_ip[0], self.local_ip[1], self.local_ip[2], 1],
                subnet: [255, 255, 255, 0],
                dns: [8, 8, 8, 8],
            }
        } else {
            LinkStatus::Disconnected
        }
    }

    fn socket(&mut self, af: i32, ty: i32, _proto: i32) -> Result<u32, HostErr> {
        if !self.online {
            return Err(HostErr::ConnectionRefused);
        }
        if af != 2 {
            return Err(HostErr::InvalidInput);
        }
        let real_sock = match ty {
            1 => RealSocket::Tcp {
                stream: None,
                listener: None,
            },
            2 => {
                let udp = UdpSocket::bind("0.0.0.0:0").map_err(map_io_err)?;
                udp.set_nonblocking(true).ok();
                RealSocket::Udp { socket: udp }
            }
            _ => return Err(HostErr::InvalidInput),
        };
        let id = self.next_socket_id;
        self.next_socket_id = self.next_socket_id.wrapping_add(1).max(1);
        self.sockets.insert(id, real_sock);
        Ok(id)
    }

    fn connect(&mut self, sock: u32, addr: [u8; 4], port: u16) -> Result<(), HostErr> {
        if !self.online {
            return Err(HostErr::ConnectionRefused);
        }
        let target = SocketAddr::V4(SocketAddrV4::new(
            Ipv4Addr::new(addr[0], addr[1], addr[2], addr[3]),
            port,
        ));
        let entry = self.sockets.get_mut(&sock).ok_or(HostErr::NotFound)?;
        match entry {
            RealSocket::Tcp { stream, .. } => {
                let s = TcpStream::connect_timeout(&target, std::time::Duration::from_secs(4))
                    .map_err(map_io_err)?;
                s.set_nonblocking(true).ok();
                *stream = Some(s);
                Ok(())
            }
            RealSocket::Udp { socket } => socket.connect(target).map_err(map_io_err),
        }
    }

    fn bind(&mut self, sock: u32, addr: [u8; 4], port: u16) -> Result<(), HostErr> {
        if !self.online {
            return Err(HostErr::ConnectionRefused);
        }
        let target = SocketAddr::V4(SocketAddrV4::new(
            Ipv4Addr::new(addr[0], addr[1], addr[2], addr[3]),
            port,
        ));
        let entry = self.sockets.get_mut(&sock).ok_or(HostErr::NotFound)?;
        match entry {
            RealSocket::Tcp { listener, .. } => {
                let l = TcpListener::bind(target).map_err(map_io_err)?;
                l.set_nonblocking(true).ok();
                *listener = Some(l);
                Ok(())
            }
            RealSocket::Udp { socket } => {
                let new_udp = UdpSocket::bind(target).map_err(map_io_err)?;
                new_udp.set_nonblocking(true).ok();
                *socket = new_udp;
                Ok(())
            }
        }
    }

    fn send(&mut self, sock: u32, buf: &[u8]) -> Result<usize, HostErr> {
        if !self.online {
            return Err(HostErr::ConnectionRefused);
        }
        let entry = self.sockets.get_mut(&sock).ok_or(HostErr::NotFound)?;
        match entry {
            RealSocket::Tcp { stream, .. } => {
                if let Some(s) = stream {
                    s.write(buf).map_err(map_io_err)
                } else {
                    Err(HostErr::Other("Socket not connected".to_string()))
                }
            }
            RealSocket::Udp { socket } => socket.send(buf).map_err(map_io_err),
        }
    }

    fn recv(&mut self, sock: u32, buf: &mut [u8]) -> Result<usize, HostErr> {
        if !self.online {
            return Err(HostErr::ConnectionRefused);
        }
        let entry = self.sockets.get_mut(&sock).ok_or(HostErr::NotFound)?;
        match entry {
            RealSocket::Tcp { stream, .. } => {
                if let Some(s) = stream {
                    s.read(buf).map_err(map_io_err)
                } else {
                    Err(HostErr::Other("Socket not connected".to_string()))
                }
            }
            RealSocket::Udp { socket } => socket.recv(buf).map_err(map_io_err),
        }
    }

    fn close_socket(&mut self, sock: u32) -> Result<(), HostErr> {
        self.sockets.remove(&sock);
        Ok(())
    }

    fn dns_resolve(&mut self, name: &str) -> Result<Vec<[u8; 4]>, HostErr> {
        if !self.online {
            return Err(HostErr::NotFound);
        }
        let formatted = format!("{}:80", name);
        if let Ok(iter) = formatted.to_socket_addrs() {
            let mut ips = Vec::new();
            for addr in iter {
                if let SocketAddr::V4(v4) = addr {
                    ips.push(v4.ip().octets());
                }
            }
            if !ips.is_empty() {
                return Ok(ips);
            }
        }
        Err(HostErr::NotFound)
    }
}

// -------------------------------------------------------------------------------------------------
// Real Storage & File
// -------------------------------------------------------------------------------------------------

pub struct RealFile {
    file: File,
}

impl HostFile for RealFile {
    fn read(&mut self, buf: &mut [u8]) -> Result<usize, HostErr> {
        self.file.read(buf).map_err(|e| HostErr::Other(e.to_string()))
    }

    fn write(&mut self, buf: &[u8]) -> Result<usize, HostErr> {
        self.file.write(buf).map_err(|e| HostErr::Other(e.to_string()))
    }

    fn seek(&mut self, pos: SeekFrom) -> Result<u64, HostErr> {
        self.file.seek(pos).map_err(|e| HostErr::Other(e.to_string()))
    }

    fn size(&self) -> u64 {
        self.file.metadata().map(|m| m.len()).unwrap_or(0)
    }
}

#[derive(Debug)]
pub struct RealStorage {
    root_dir: PathBuf,
}

impl Default for RealStorage {
    fn default() -> Self {
        Self {
            root_dir: PathBuf::from("."),
        }
    }
}

impl RealStorage {
    pub fn new<P: AsRef<Path>>(root: P) -> Self {
        Self {
            root_dir: root.as_ref().to_path_buf(),
        }
    }

    fn resolve_path(&self, guest_path: &str) -> PathBuf {
        let clean = guest_path.trim_start_matches(['/', '\\']);
        self.root_dir.join(clean)
    }
}

impl HostStorage for RealStorage {
    fn open(&mut self, path: &str, mode: OpenMode) -> Result<Box<dyn HostFile>, HostErr> {
        let target = self.resolve_path(path);
        let mut opts = OpenOptions::new();
        match mode {
            OpenMode::Read => {
                opts.read(true);
            }
            OpenMode::Write => {
                opts.write(true).create(true);
            }
            OpenMode::ReadWrite => {
                opts.read(true).write(true).create(true);
            }
            OpenMode::Create => {
                opts.read(true).write(true).create(true).truncate(true);
            }
            OpenMode::CreateNew => {
                opts.read(true).write(true).create_new(true);
            }
        }

        let file = opts.open(&target).map_err(|e| match e.kind() {
            std::io::ErrorKind::NotFound => HostErr::NotFound,
            std::io::ErrorKind::PermissionDenied => HostErr::PermissionDenied,
            std::io::ErrorKind::AlreadyExists => HostErr::AlreadyExists,
            _ => HostErr::Other(e.to_string()),
        })?;

        Ok(Box::new(RealFile { file }))
    }

    fn exists(&self, path: &str) -> bool {
        self.resolve_path(path).exists()
    }

    fn create_dir(&mut self, path: &str) -> Result<(), HostErr> {
        fs::create_dir_all(self.resolve_path(path)).map_err(|e| HostErr::Other(e.to_string()))
    }

    fn remove_file(&mut self, path: &str) -> Result<(), HostErr> {
        fs::remove_file(self.resolve_path(path)).map_err(|e| HostErr::Other(e.to_string()))
    }

    fn list_dir(&self, path: &str) -> Result<Vec<String>, HostErr> {
        let entries = fs::read_dir(self.resolve_path(path)).map_err(|e| HostErr::Other(e.to_string()))?;
        let mut list = Vec::new();
        for entry in entries.flatten() {
            if let Ok(name) = entry.file_name().into_string() {
                list.push(name);
            }
        }
        Ok(list)
    }
}

// -------------------------------------------------------------------------------------------------
// Real Time (System Clock & High-Res Instant)
// -------------------------------------------------------------------------------------------------

/// Windows FILETIME epoch offset: 11644473600 seconds from 1601-01-01 to 1970-01-01.
pub const FILETIME_UNIX_DIFF_SECS: u64 = 11_644_473_600;

pub struct RealTime {
    start_instant: Instant,
}

impl Default for RealTime {
    fn default() -> Self {
        Self {
            start_instant: Instant::now(),
        }
    }
}

impl RealTime {
    pub fn new() -> Self {
        Self::default()
    }
}

impl HostTime for RealTime {
    fn now_filetime(&self) -> u64 {
        match SystemTime::now().duration_since(UNIX_EPOCH) {
            Ok(dur) => {
                let unix_100ns = dur.as_secs() * 10_000_000 + dur.subsec_nanos() as u64 / 100;
                unix_100ns + (FILETIME_UNIX_DIFF_SECS * 10_000_000)
            }
            Err(_) => 130_000_000_000_000_000,
        }
    }

    fn query_performance_counter(&self) -> u64 {
        let elapsed = self.start_instant.elapsed();
        // Scale to 50 MHz (50 ticks per microsecond)
        let secs_part = elapsed.as_secs().saturating_mul(50_000_000);
        let nanos_part = (elapsed.subsec_nanos() as u64).saturating_mul(50) / 1_000;
        secs_part.saturating_add(nanos_part)
    }

    fn query_performance_frequency(&self) -> u64 {
        50_000_000
    }
}

// -------------------------------------------------------------------------------------------------
// Real Input (Physical XInput Gamepad on Windows)
// -------------------------------------------------------------------------------------------------

#[repr(C)]
#[derive(Default, Clone, Copy, Debug)]
struct RawXInputGamepad {
    w_buttons: u16,
    b_left_trigger: u8,
    b_right_trigger: u8,
    s_thumb_lx: i16,
    s_thumb_ly: i16,
    s_thumb_rx: i16,
    s_thumb_ry: i16,
}

#[repr(C)]
#[derive(Default, Clone, Copy, Debug)]
struct RawXInputState {
    dw_packet_number: u32,
    gamepad: RawXInputGamepad,
}

#[repr(C)]
#[derive(Default, Clone, Copy, Debug)]
struct RawXInputVibration {
    w_left_motor_speed: u16,
    w_right_motor_speed: u16,
}

type XInputGetStateFn = unsafe extern "system" fn(u32, *mut RawXInputState) -> u32;
type XInputSetStateFn = unsafe extern "system" fn(u32, *const RawXInputVibration) -> u32;

#[cfg(windows)]
#[link(name = "kernel32")]
unsafe extern "system" {
    fn LoadLibraryA(lpLibFileName: *const u8) -> *mut std::ffi::c_void;
    fn GetProcAddress(hModule: *mut std::ffi::c_void, lpProcName: *const u8) -> *mut std::ffi::c_void;
}

pub struct RealInput {
    get_state_fn: Option<XInputGetStateFn>,
    set_state_fn: Option<XInputSetStateFn>,
    virtual_pads: [PadState; 4],
}

impl Default for RealInput {
    fn default() -> Self {
        Self::new()
    }
}

impl RealInput {
    pub fn new() -> Self {
        let mut virtual_pads = [PadState::default(); 4];
        virtual_pads[0].connected = true; // Virtual gamepad 0 connected by default (keyboard mapping)

        #[cfg(windows)]
        {
            let mut get_state_fn = None;
            let mut set_state_fn = None;
            let dll_names: &[&[u8]] = &[b"xinput1_4.dll\0", b"xinput1_3.dll\0", b"xinput9_1_0.dll\0"];

            for &dll in dll_names {
                unsafe {
                    let handle = LoadLibraryA(dll.as_ptr());
                    if !handle.is_null() {
                        let proc_get = GetProcAddress(handle, b"XInputGetState\0".as_ptr());
                        if !proc_get.is_null() {
                            get_state_fn = Some(std::mem::transmute::<*mut std::ffi::c_void, XInputGetStateFn>(proc_get));
                        }
                        let proc_set = GetProcAddress(handle, b"XInputSetState\0".as_ptr());
                        if !proc_set.is_null() {
                            set_state_fn = Some(std::mem::transmute::<*mut std::ffi::c_void, XInputSetStateFn>(proc_set));
                        }
                        if get_state_fn.is_some() {
                            break;
                        }
                    }
                }
            }

            Self {
                get_state_fn,
                set_state_fn,
                virtual_pads,
            }
        }
        #[cfg(not(windows))]
        {
            Self {
                get_state_fn: None,
                set_state_fn: None,
                virtual_pads,
            }
        }
    }
}

impl HostInput for RealInput {
    fn poll_pad(&mut self, slot: u32) -> PadState {
        let mut physical = None;
        if let Some(func) = self.get_state_fn {
            let mut state = RawXInputState::default();
            let res = unsafe { func(slot, &mut state) };
            if res == 0 {
                physical = Some(PadState {
                    w_buttons: state.gamepad.w_buttons,
                    b_left_trigger: state.gamepad.b_left_trigger,
                    b_right_trigger: state.gamepad.b_right_trigger,
                    s_thumb_lx: state.gamepad.s_thumb_lx,
                    s_thumb_ly: state.gamepad.s_thumb_ly,
                    s_thumb_rx: state.gamepad.s_thumb_rx,
                    s_thumb_ry: state.gamepad.s_thumb_ry,
                    connected: true,
                });
            }
        }

        let virt = self.virtual_pads.get(slot as usize).copied().unwrap_or_default();

        match (physical, virt) {
            (Some(phys), v) if v.connected => PadState {
                w_buttons: phys.w_buttons | v.w_buttons,
                b_left_trigger: phys.b_left_trigger.max(v.b_left_trigger),
                b_right_trigger: phys.b_right_trigger.max(v.b_right_trigger),
                s_thumb_lx: if phys.s_thumb_lx != 0 { phys.s_thumb_lx } else { v.s_thumb_lx },
                s_thumb_ly: if phys.s_thumb_ly != 0 { phys.s_thumb_ly } else { v.s_thumb_ly },
                s_thumb_rx: if phys.s_thumb_rx != 0 { phys.s_thumb_rx } else { v.s_thumb_rx },
                s_thumb_ry: if phys.s_thumb_ry != 0 { phys.s_thumb_ry } else { v.s_thumb_ry },
                connected: true,
            },
            (Some(phys), _) => phys,
            (None, v) if v.connected => v,
            (None, _) => PadState {
                connected: false,
                ..Default::default()
            },
        }
    }

    fn set_vibration(&mut self, slot: u32, left_motor: u16, right_motor: u16) {
        if let Some(func) = self.set_state_fn {
            let vib = RawXInputVibration {
                w_left_motor_speed: left_motor,
                w_right_motor_speed: right_motor,
            };
            unsafe {
                func(slot, &vib);
            }
        }
    }

    fn set_virtual_pad(&mut self, slot: u32, pad: PadState) {
        if let Some(p) = self.virtual_pads.get_mut(slot as usize) {
            *p = pad;
        }
    }
}

// -------------------------------------------------------------------------------------------------
// Real Audio (Windows `winmm.dll` waveOut 48 kHz 16-bit Stereo + 5.1 downmix)
// -------------------------------------------------------------------------------------------------

#[cfg(windows)]
#[cfg_attr(test, allow(dead_code))]
mod winmm_audio {
    use std::ffi::c_void;

    const WAVE_MAPPER: u32 = 0xFFFF_FFFF;
    const WAVE_FORMAT_PCM: u16 = 1;
    const CALLBACK_NULL: u32 = 0;
    const WHDR_DONE: u32 = 0x0000_0001;
    const WHDR_PREPARED: u32 = 0x0000_0002;
    const WHDR_INQUEUE: u32 = 0x0000_0010;
    const NUM_BUFFERS: usize = 24;

    #[repr(C)]
    struct WaveFormatEx {
        w_format_tag: u16,
        n_channels: u16,
        n_samples_per_sec: u32,
        n_avg_bytes_per_sec: u32,
        n_block_align: u16,
        w_bits_per_sample: u16,
        cb_size: u16,
    }

    #[repr(C)]
    struct WaveHdr {
        lp_data: *mut u8,
        dw_buffer_length: u32,
        dw_bytes_recorded: u32,
        dw_user: usize,
        dw_flags: u32,
        dw_loops: u32,
        lp_next: *mut WaveHdr,
        reserved: usize,
    }

    impl Default for WaveHdr {
        fn default() -> Self {
            Self {
                lp_data: std::ptr::null_mut(),
                dw_buffer_length: 0,
                dw_bytes_recorded: 0,
                dw_user: 0,
                dw_flags: 0,
                dw_loops: 0,
                lp_next: std::ptr::null_mut(),
                reserved: 0,
            }
        }
    }

    #[link(name = "winmm")]
    unsafe extern "system" {
        fn waveOutOpen(
            phwo: *mut *mut c_void,
            u_device_id: u32,
            pwfx: *const WaveFormatEx,
            dw_callback: usize,
            dw_instance: usize,
            fdw_open: u32,
        ) -> u32;
        fn waveOutPrepareHeader(hwo: *mut c_void, pwh: *mut WaveHdr, cbwh: u32) -> u32;
        fn waveOutUnprepareHeader(hwo: *mut c_void, pwh: *mut WaveHdr, cbwh: u32) -> u32;
        fn waveOutWrite(hwo: *mut c_void, pwh: *mut WaveHdr, cbwh: u32) -> u32;
        fn waveOutSetVolume(hwo: *mut c_void, dw_volume: u32) -> u32;
        fn waveOutReset(hwo: *mut c_void) -> u32;
        fn waveOutClose(hwo: *mut c_void) -> u32;
    }

    struct WaveSlot {
        hdr: Box<WaveHdr>,
        pcm: Vec<i16>,
    }

    pub struct WaveOutPlayer {
        handle: *mut c_void,
        slots: Vec<WaveSlot>,
        cursor: usize,
    }

    // SAFETY: WaveOutPlayer is only ever accessed via `&mut self` through HostAudio.
    unsafe impl Send for WaveOutPlayer {}
    unsafe impl Sync for WaveOutPlayer {}

    impl std::fmt::Debug for WaveOutPlayer {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.debug_struct("WaveOutPlayer")
                .field("open", &(!self.handle.is_null()))
                .field("slots", &self.slots.len())
                .finish()
        }
    }

    impl WaveOutPlayer {
        pub fn open() -> Option<Self> {
            let fmt = WaveFormatEx {
                w_format_tag: WAVE_FORMAT_PCM,
                n_channels: 2,
                n_samples_per_sec: 48_000,
                n_avg_bytes_per_sec: 48_000 * 2 * 2,
                n_block_align: 4,
                w_bits_per_sample: 16,
                cb_size: 0,
            };
            let mut handle: *mut c_void = std::ptr::null_mut();
            let rc = unsafe { waveOutOpen(&mut handle, WAVE_MAPPER, &fmt, 0, 0, CALLBACK_NULL) };
            if rc != 0 || handle.is_null() {
                return None;
            }
            unsafe {
                let _ = waveOutSetVolume(handle, 0xFFFF_FFFF);
            }
            let mut slots = Vec::with_capacity(NUM_BUFFERS);
            for _ in 0..NUM_BUFFERS {
                slots.push(WaveSlot {
                    hdr: Box::new(WaveHdr::default()),
                    pcm: Vec::with_capacity(512),
                });
            }
            println!("  [AUDIO] Windows waveOut opened (48000 Hz, 16-bit Stereo, 5.1->2.0 downmix)");
            Some(Self { handle, slots, cursor: 0 })
        }

        pub fn submit_stereo(&mut self, stereo_pcm: &[i16]) {
            if self.handle.is_null() || stereo_pcm.is_empty() {
                return;
            }
            let hdr_size = std::mem::size_of::<WaveHdr>() as u32;
            // Find the next slot that is not currently queued in the driver.
            let mut chosen = None;
            for offset in 0..self.slots.len() {
                let idx = (self.cursor + offset) % self.slots.len();
                let flags = self.slots[idx].hdr.dw_flags;
                if (flags & WHDR_INQUEUE) == 0 {
                    chosen = Some(idx);
                    break;
                }
            }
            let Some(idx) = chosen else {
                return; // All buffers full; drop oldest frame gracefully rather than stalling CPU
            };
            self.cursor = (idx + 1) % self.slots.len();
            let slot = &mut self.slots[idx];
            unsafe {
                if (slot.hdr.dw_flags & WHDR_PREPARED) != 0 {
                    waveOutUnprepareHeader(self.handle, slot.hdr.as_mut(), hdr_size);
                }
                slot.pcm.clear();
                slot.pcm.extend_from_slice(stereo_pcm);
                slot.hdr.lp_data = slot.pcm.as_mut_ptr() as *mut u8;
                slot.hdr.dw_buffer_length = (slot.pcm.len() * std::mem::size_of::<i16>()) as u32;
                slot.hdr.dw_flags = 0;
                slot.hdr.dw_loops = 0;
                if waveOutPrepareHeader(self.handle, slot.hdr.as_mut(), hdr_size) == 0 {
                    let _ = waveOutWrite(self.handle, slot.hdr.as_mut(), hdr_size);
                }
            }
        }
    }

    impl Drop for WaveOutPlayer {
        fn drop(&mut self) {
            if !self.handle.is_null() {
                let hdr_size = std::mem::size_of::<WaveHdr>() as u32;
                unsafe {
                    let _ = waveOutReset(self.handle);
                    for slot in &mut self.slots {
                        if (slot.hdr.dw_flags & (WHDR_PREPARED | WHDR_DONE)) != 0 {
                            let _ = waveOutUnprepareHeader(self.handle, slot.hdr.as_mut(), hdr_size);
                        }
                    }
                    let _ = waveOutClose(self.handle);
                }
                self.handle = std::ptr::null_mut();
            }
        }
    }
}

/// Default host audio output gain (+12 dB) to compensate for Xbox 360 Dashboard UI sounds
/// mastered around -20 dB; overridable via `XENON_AUDIO_GAIN=<float>`.
#[cfg_attr(test, allow(dead_code))]
const DEFAULT_AUDIO_GAIN: f32 = 4.0;

#[cfg_attr(test, allow(dead_code))]
fn audio_gain() -> f32 {
    static GAIN: std::sync::OnceLock<f32> = std::sync::OnceLock::new();
    *GAIN.get_or_init(|| {
        std::env::var("XENON_AUDIO_GAIN")
            .ok()
            .and_then(|s| s.trim().parse::<f32>().ok())
            .filter(|&v| v.is_finite() && v >= 0.0)
            .unwrap_or(DEFAULT_AUDIO_GAIN)
    })
}

/// Applies gain with a smooth soft-clipper so boosted UI sounds stay punchy without harsh clipping.
#[inline]
fn apply_gain_soft_clip(sample: f32, gain: f32) -> i16 {
    let norm = (sample * gain) / 32768.0;
    let limited = if norm.abs() <= 0.85 {
        norm
    } else {
        // Smoothly compress peaks above 0.85 into [0.85, 1.0)
        norm.signum() * (0.85 + 0.15 * ((norm.abs() - 0.85) / 0.15).tanh())
    };
    (limited * 32767.0).clamp(-32768.0, 32767.0) as i16
}

/// Downmixes 6-channel 5.1 interleaved PCM (`[FL, FR, FC, LFE, BL, BR]`) to 2-channel stereo
/// with output gain and soft limiting. If `samples.len()` is not a multiple of 6, applies gain as-is.
pub fn downmix_51_to_stereo_with_gain(samples: &[i16], gain: f32) -> Vec<i16> {
    if samples.len() % 6 != 0 {
        return samples.iter().map(|&s| apply_gain_soft_clip(s as f32, gain)).collect();
    }
    let frames = samples.len() / 6;
    let mut out = Vec::with_capacity(frames * 2);
    for ch in samples.chunks_exact(6) {
        let fl = ch[0] as f32;
        let fr = ch[1] as f32;
        let fc = ch[2] as f32;
        let lfe = ch[3] as f32;
        let bl = ch[4] as f32;
        let br = ch[5] as f32;
        let l = fl + 0.707 * fc + 0.5 * lfe + 0.707 * bl;
        let r = fr + 0.707 * fc + 0.5 * lfe + 0.707 * br;
        out.push(apply_gain_soft_clip(l, gain));
        out.push(apply_gain_soft_clip(r, gain));
    }
    out
}

/// Downmixes 6-channel 5.1 interleaved PCM (`[FL, FR, FC, LFE, BL, BR]`) to 2-channel stereo at unity gain.
pub fn downmix_51_to_stereo(samples: &[i16]) -> Vec<i16> {
    downmix_51_to_stereo_with_gain(samples, 1.0)
}

#[derive(Debug, Default)]
#[cfg_attr(test, allow(dead_code))]
pub struct RealAudio {
    pub total_samples_written: usize,
    buffer: Vec<i16>,
    #[cfg(windows)]
    player: Option<winmm_audio::WaveOutPlayer>,
    #[cfg(windows)]
    player_init_attempted: bool,
    dump_pcm: Vec<i16>,
}

impl Drop for RealAudio {
    fn drop(&mut self) {
        if !self.dump_pcm.is_empty()
            && let Ok(path) = std::env::var("XENON_AUDIO_DUMP")
            && !path.trim().is_empty()
        {
            let data_bytes = (self.dump_pcm.len() * 2) as u32;
            let riff_size = 36 + data_bytes;
            let mut wav = Vec::with_capacity(44 + data_bytes as usize);
            wav.extend_from_slice(b"RIFF");
            wav.extend_from_slice(&riff_size.to_le_bytes());
            wav.extend_from_slice(b"WAVEfmt ");
            wav.extend_from_slice(&16u32.to_le_bytes());
            wav.extend_from_slice(&1u16.to_le_bytes()); // PCM
            wav.extend_from_slice(&2u16.to_le_bytes()); // Stereo
            wav.extend_from_slice(&48_000u32.to_le_bytes());
            wav.extend_from_slice(&(48_000u32 * 4).to_le_bytes());
            wav.extend_from_slice(&4u16.to_le_bytes());
            wav.extend_from_slice(&16u16.to_le_bytes());
            wav.extend_from_slice(b"data");
            wav.extend_from_slice(&data_bytes.to_le_bytes());
            for &s in &self.dump_pcm {
                wav.extend_from_slice(&s.to_le_bytes());
            }
            if std::fs::write(&path, &wav).is_ok() {
                println!(
                    "  [AUDIO] Dumped {} stereo samples ({:.2}s @ 48 kHz) to {}",
                    self.dump_pcm.len() / 2,
                    (self.dump_pcm.len() / 2) as f64 / 48_000.0,
                    path
                );
            }
        }
    }
}

impl HostAudio for RealAudio {
    fn submit_pcm(&mut self, samples: &[i16]) {
        self.total_samples_written += samples.len();
        if self.buffer.len() < 96_000 {
            let take = samples.len().min(96_000 - self.buffer.len());
            self.buffer.extend_from_slice(&samples[..take]);
        }
        let stereo = downmix_51_to_stereo_with_gain(samples, audio_gain());
        if std::env::var("XENON_AUDIO_DUMP").is_ok()
            && self.dump_pcm.len() < 48_000 * 2 * 10
            && (!self.dump_pcm.is_empty() || stereo.iter().any(|&s| s != 0))
        {
            self.dump_pcm.extend_from_slice(&stereo);
        }
        #[cfg(all(windows, not(test)))]
        {
            if !self.player_init_attempted {
                self.player_init_attempted = true;
                if !crate::diag::config().headless {
                    self.player = winmm_audio::WaveOutPlayer::open();
                }
            }
            if let Some(player) = self.player.as_mut() {
                player.submit_stereo(&stereo);
            }
        }
    }

    fn drain_pcm(&mut self) -> Vec<i16> {
        std::mem::take(&mut self.buffer)
    }
}

// -------------------------------------------------------------------------------------------------
// Real Profile
// -------------------------------------------------------------------------------------------------

pub struct RealProfile {
    gamertag: String,
    xuid: u64,
}

impl Default for RealProfile {
    fn default() -> Self {
        let user_name = std::env::var("USERNAME").unwrap_or_else(|_| "Xbox Player".to_string());
        Self {
            gamertag: user_name,
            xuid: 0x0009_0000_0000_0001,
        }
    }
}

impl HostProfile for RealProfile {
    fn signed_in_users(&self) -> Vec<UserInfo> {
        vec![UserInfo {
            slot: 0,
            xuid: self.xuid,
            gamertag: self.gamertag.clone(),
            signin_state: 1, // SignedInLocally
        }]
    }

    fn get_user(&self, slot: u32) -> Option<UserInfo> {
        if slot == 0 {
            Some(UserInfo {
                slot: 0,
                xuid: self.xuid,
                gamertag: self.gamertag.clone(),
                signin_state: 1,
            })
        } else {
            None
        }
    }
}

// -------------------------------------------------------------------------------------------------
// Master HostReal
// -------------------------------------------------------------------------------------------------

pub struct HostReal {
    pub net: RealNet,
    pub storage: RealStorage,
    pub time: RealTime,
    pub input: RealInput,
    pub audio: RealAudio,
    pub profile: RealProfile,
}

impl Default for HostReal {
    fn default() -> Self {
        Self {
            net: RealNet::default(),
            storage: RealStorage::default(),
            time: RealTime::default(),
            input: RealInput::default(),
            audio: RealAudio::default(),
            profile: RealProfile::default(),
        }
    }
}

impl HostReal {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn with_storage_root<P: AsRef<Path>>(root: P) -> Self {
        let mut host = Self::default();
        host.storage = RealStorage::new(root);
        host
    }
}

impl Host for HostReal {
    fn net(&mut self) -> &mut dyn HostNet {
        &mut self.net
    }

    fn storage(&mut self) -> &mut dyn HostStorage {
        &mut self.storage
    }

    fn time(&self) -> &dyn HostTime {
        &self.time
    }

    fn input(&mut self) -> &mut dyn HostInput {
        &mut self.input
    }

    fn audio(&mut self) -> &mut dyn HostAudio {
        &mut self.audio
    }

    fn profile(&self) -> &dyn HostProfile {
        &self.profile
    }
}
