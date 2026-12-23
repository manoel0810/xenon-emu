//! Xbox 360 USB Gamepad & XInput Controller Integration
//! Supports real USB Xbox 360 / Xbox One gamepads (ports 0..3), XUI keystroke generation
//! (`VK_PAD_*` with keydown/keyup/repeat), vibration, and keyboard mapping.

use std::collections::VecDeque;
use std::time::{Duration, Instant};

#[repr(C)]
#[derive(Default, Clone, Copy, Debug, PartialEq, Eq)]
pub struct XInputGamepad {
    pub w_buttons: u16,
    pub b_left_trigger: u8,
    pub b_right_trigger: u8,
    pub s_thumb_lx: i16,
    pub s_thumb_ly: i16,
    pub s_thumb_rx: i16,
    pub s_thumb_ry: i16,
}

#[repr(C)]
#[derive(Default, Clone, Copy, Debug)]
pub struct XInputState {
    pub dw_packet_number: u32,
    pub gamepad: XInputGamepad,
}

#[repr(C)]
#[derive(Default, Clone, Copy, Debug)]
struct XInputVibration {
    w_left_motor_speed: u16,
    w_right_motor_speed: u16,
}

/// Xbox 360 `XINPUT_KEYSTROKE` event returned by `XamInputGetKeystroke[Ex]`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct XInputKeystroke {
    pub virtual_key: u16,
    pub unicode: u16,
    pub flags: u16,
    pub user_index: u8,
    pub hid_code: u8,
}

pub const XINPUT_KEYSTROKE_KEYDOWN: u16 = 0x0001;
pub const XINPUT_KEYSTROKE_KEYUP: u16 = 0x0002;
pub const XINPUT_KEYSTROKE_REPEAT: u16 = 0x0004;

pub const XUSER_INDEX_ANY: u32 = 0xFF;

pub const XINPUT_GAMEPAD_DPAD_UP: u16 = 0x0001;
pub const XINPUT_GAMEPAD_DPAD_DOWN: u16 = 0x0002;
pub const XINPUT_GAMEPAD_DPAD_LEFT: u16 = 0x0004;
pub const XINPUT_GAMEPAD_DPAD_RIGHT: u16 = 0x0008;
pub const XINPUT_GAMEPAD_START: u16 = 0x0010;
pub const XINPUT_GAMEPAD_BACK: u16 = 0x0020;
pub const XINPUT_GAMEPAD_LEFT_THUMB: u16 = 0x0040;
pub const XINPUT_GAMEPAD_RIGHT_THUMB: u16 = 0x0080;
pub const XINPUT_GAMEPAD_LEFT_SHOULDER: u16 = 0x0100;
pub const XINPUT_GAMEPAD_RIGHT_SHOULDER: u16 = 0x0200;
pub const XINPUT_GAMEPAD_A: u16 = 0x1000;
pub const XINPUT_GAMEPAD_B: u16 = 0x2000;
pub const XINPUT_GAMEPAD_X: u16 = 0x4000;
pub const XINPUT_GAMEPAD_Y: u16 = 0x8000;

// Xbox 360 Virtual Key codes for gamepad buttons/sticks (`xbox.h` / XDK).
pub const VK_PAD_A: u16 = 0x5800;
pub const VK_PAD_B: u16 = 0x5801;
pub const VK_PAD_X: u16 = 0x5802;
pub const VK_PAD_Y: u16 = 0x5803;
pub const VK_PAD_RSHOULDER: u16 = 0x5804;
pub const VK_PAD_LSHOULDER: u16 = 0x5805;
pub const VK_PAD_LTRIGGER: u16 = 0x5806;
pub const VK_PAD_RTRIGGER: u16 = 0x5807;
pub const VK_PAD_DPAD_UP: u16 = 0x5810;
pub const VK_PAD_DPAD_DOWN: u16 = 0x5811;
pub const VK_PAD_DPAD_LEFT: u16 = 0x5812;
pub const VK_PAD_DPAD_RIGHT: u16 = 0x5813;
pub const VK_PAD_START: u16 = 0x5814;
pub const VK_PAD_BACK: u16 = 0x5815;
pub const VK_PAD_LTHUMB_PRESS: u16 = 0x5816;
pub const VK_PAD_RTHUMB_PRESS: u16 = 0x5817;
pub const VK_PAD_LTHUMB_UP: u16 = 0x5820;
pub const VK_PAD_LTHUMB_DOWN: u16 = 0x5821;
pub const VK_PAD_LTHUMB_RIGHT: u16 = 0x5822;
pub const VK_PAD_LTHUMB_LEFT: u16 = 0x5823;
pub const VK_PAD_RTHUMB_UP: u16 = 0x5830;
pub const VK_PAD_RTHUMB_DOWN: u16 = 0x5831;
pub const VK_PAD_RTHUMB_RIGHT: u16 = 0x5832;
pub const VK_PAD_RTHUMB_LEFT: u16 = 0x5833;

/// Number of virtual keys tracked per controller slot.
const TRACKED_VK_COUNT: usize = 24;
const TRACKED_VKS: [u16; TRACKED_VK_COUNT] = [
    VK_PAD_A,
    VK_PAD_B,
    VK_PAD_X,
    VK_PAD_Y,
    VK_PAD_RSHOULDER,
    VK_PAD_LSHOULDER,
    VK_PAD_LTRIGGER,
    VK_PAD_RTRIGGER,
    VK_PAD_DPAD_UP,
    VK_PAD_DPAD_DOWN,
    VK_PAD_DPAD_LEFT,
    VK_PAD_DPAD_RIGHT,
    VK_PAD_START,
    VK_PAD_BACK,
    VK_PAD_LTHUMB_PRESS,
    VK_PAD_RTHUMB_PRESS,
    VK_PAD_LTHUMB_UP,
    VK_PAD_LTHUMB_DOWN,
    VK_PAD_LTHUMB_RIGHT,
    VK_PAD_LTHUMB_LEFT,
    VK_PAD_RTHUMB_UP,
    VK_PAD_RTHUMB_DOWN,
    VK_PAD_RTHUMB_RIGHT,
    VK_PAD_RTHUMB_LEFT,
];

const TRIGGER_THRESHOLD: u8 = 30;
const THUMB_THRESHOLD: i16 = 16384;
const REPEAT_INITIAL_DELAY: Duration = Duration::from_millis(400);
const REPEAT_INTERVAL: Duration = Duration::from_millis(110);
const MAX_KEYSTROKE_QUEUE: usize = 64;

/// Converts an `XInputGamepad` snapshot into a 24-bit mask matching `TRACKED_VKS`.
fn gamepad_to_vk_mask(gp: &XInputGamepad) -> u32 {
    let mut mask = 0u32;
    let mut set = |idx: usize, cond: bool| {
        if cond {
            mask |= 1u32 << idx;
        }
    };
    set(0, (gp.w_buttons & XINPUT_GAMEPAD_A) != 0);
    set(1, (gp.w_buttons & XINPUT_GAMEPAD_B) != 0);
    set(2, (gp.w_buttons & XINPUT_GAMEPAD_X) != 0);
    set(3, (gp.w_buttons & XINPUT_GAMEPAD_Y) != 0);
    set(4, (gp.w_buttons & XINPUT_GAMEPAD_RIGHT_SHOULDER) != 0);
    set(5, (gp.w_buttons & XINPUT_GAMEPAD_LEFT_SHOULDER) != 0);
    set(6, gp.b_left_trigger >= TRIGGER_THRESHOLD);
    set(7, gp.b_right_trigger >= TRIGGER_THRESHOLD);
    set(8, (gp.w_buttons & XINPUT_GAMEPAD_DPAD_UP) != 0);
    set(9, (gp.w_buttons & XINPUT_GAMEPAD_DPAD_DOWN) != 0);
    set(10, (gp.w_buttons & XINPUT_GAMEPAD_DPAD_LEFT) != 0);
    set(11, (gp.w_buttons & XINPUT_GAMEPAD_DPAD_RIGHT) != 0);
    set(12, (gp.w_buttons & XINPUT_GAMEPAD_START) != 0);
    set(13, (gp.w_buttons & XINPUT_GAMEPAD_BACK) != 0);
    set(14, (gp.w_buttons & XINPUT_GAMEPAD_LEFT_THUMB) != 0);
    set(15, (gp.w_buttons & XINPUT_GAMEPAD_RIGHT_THUMB) != 0);
    set(16, gp.s_thumb_ly >= THUMB_THRESHOLD);
    set(17, gp.s_thumb_ly <= -THUMB_THRESHOLD);
    set(18, gp.s_thumb_lx >= THUMB_THRESHOLD);
    set(19, gp.s_thumb_lx <= -THUMB_THRESHOLD);
    set(20, gp.s_thumb_ry >= THUMB_THRESHOLD);
    set(21, gp.s_thumb_ry <= -THUMB_THRESHOLD);
    set(22, gp.s_thumb_rx >= THUMB_THRESHOLD);
    set(23, gp.s_thumb_rx <= -THUMB_THRESHOLD);
    mask
}

/// Tracks button/stick state transitions and auto-repeat across all 4 controller ports,
/// producing `XInputKeystroke` events for XUI / Dashboard navigation (`XamInputGetKeystroke[Ex]`).
pub struct KeystrokeTracker {
    prev_mask: [u32; 4],
    next_repeat: [[Option<Instant>; TRACKED_VK_COUNT]; 4],
    queue: VecDeque<XInputKeystroke>,
}

impl Default for KeystrokeTracker {
    fn default() -> Self {
        Self::new()
    }
}

impl KeystrokeTracker {
    pub fn new() -> Self {
        Self {
            prev_mask: [0; 4],
            next_repeat: [[None; TRACKED_VK_COUNT]; 4],
            queue: VecDeque::with_capacity(MAX_KEYSTROKE_QUEUE),
        }
    }

    /// Updates slot `user_index` (`0..4`) with its current `XInputGamepad` state, enqueueing
    /// `KEYDOWN`, `KEYUP`, and held-key `KEYDOWN | REPEAT` events.
    pub fn update(&mut self, user_index: u32, gp: &XInputGamepad, now: Instant) {
        if user_index >= 4 {
            return;
        }
        let slot = user_index as usize;
        let cur = gamepad_to_vk_mask(gp);
        let prev = self.prev_mask[slot];
        self.prev_mask[slot] = cur;

        for (i, &vk) in TRACKED_VKS.iter().enumerate() {
            let bit = 1u32 << i;
            let was_down = (prev & bit) != 0;
            let is_down = (cur & bit) != 0;
            if is_down && !was_down {
                self.push(XInputKeystroke {
                    virtual_key: vk,
                    unicode: 0,
                    flags: XINPUT_KEYSTROKE_KEYDOWN,
                    user_index: slot as u8,
                    hid_code: 0,
                });
                self.next_repeat[slot][i] = Some(now + REPEAT_INITIAL_DELAY);
            } else if !is_down && was_down {
                self.push(XInputKeystroke {
                    virtual_key: vk,
                    unicode: 0,
                    flags: XINPUT_KEYSTROKE_KEYUP,
                    user_index: slot as u8,
                    hid_code: 0,
                });
                self.next_repeat[slot][i] = None;
            } else if is_down
                && let Some(deadline) = self.next_repeat[slot][i]
                && now >= deadline
            {
                self.push(XInputKeystroke {
                    virtual_key: vk,
                    unicode: 0,
                    flags: XINPUT_KEYSTROKE_KEYDOWN | XINPUT_KEYSTROKE_REPEAT,
                    user_index: slot as u8,
                    hid_code: 0,
                });
                self.next_repeat[slot][i] = Some(now + REPEAT_INTERVAL);
            }
        }
    }

    fn push(&mut self, ks: XInputKeystroke) {
        if self.queue.len() >= MAX_KEYSTROKE_QUEUE {
            self.queue.pop_front();
        }
        self.queue.push_back(ks);
    }

    /// Pops the oldest keystroke matching `user_index` (`0..4` or `XUSER_INDEX_ANY = 0xFF`).
    pub fn pop(&mut self, user_index: u32) -> Option<XInputKeystroke> {
        if user_index == XUSER_INDEX_ANY {
            return self.queue.pop_front();
        }
        let target = user_index as u8;
        let pos = self.queue.iter().position(|k| k.user_index == target)?;
        self.queue.remove(pos)
    }
}

type XInputGetStateFn = unsafe extern "system" fn(u32, *mut XInputState) -> u32;
type XInputSetStateFn = unsafe extern "system" fn(u32, *const XInputVibration) -> u32;

pub struct GamepadManager {
    get_state_fn: Option<XInputGetStateFn>,
    set_state_fn: Option<XInputSetStateFn>,
    pub controller_connected: bool,
}

#[cfg(windows)]
#[link(name = "kernel32")]
unsafe extern "system" {
    fn LoadLibraryA(lpLibFileName: *const u8) -> *mut std::ffi::c_void;
    fn GetProcAddress(hModule: *mut std::ffi::c_void, lpProcName: *const u8) -> *mut std::ffi::c_void;
}

impl Default for GamepadManager {
    fn default() -> Self {
        Self::new()
    }
}

impl GamepadManager {
    pub fn new() -> Self {
        let mut get_state_fn = None;
        let mut set_state_fn = None;

        #[cfg(windows)]
        {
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
        }

        let mut mgr = Self {
            get_state_fn,
            set_state_fn,
            controller_connected: false,
        };

        // Probe ports 0..4
        let mut found_any = false;
        for port in 0..4 {
            if let Some(state) = mgr.poll(port) {
                found_any = true;
                println!(
                    "  [USB INPUT] Xbox 360 / XInput Gamepad detected on Port {}! (Buttons: 0x{:04X})",
                    port, state.gamepad.w_buttons
                );
            }
        }
        mgr.controller_connected = found_any;
        if !found_any {
            println!("  [USB INPUT] No physical gamepad detected on Ports 0..3; Keyboard emulation active.");
        }

        mgr
    }

    /// Polls physical Xbox controller on user_index (0..3).
    pub fn poll(&mut self, user_index: u32) -> Option<XInputState> {
        if let Some(func) = self.get_state_fn {
            let mut state = XInputState::default();
            let res = unsafe { func(user_index, &mut state) };
            if res == 0 {
                if user_index == 0 {
                    self.controller_connected = true;
                }
                return Some(state);
            }
        }
        if user_index == 0 {
            self.controller_connected = false;
        }
        None
    }

    /// Sends motor vibration speeds to physical Xbox controller on `user_index` (0..3).
    pub fn set_vibration(&self, user_index: u32, left: u16, right: u16) {
        if let Some(func) = self.set_state_fn {
            let vib = XInputVibration {
                w_left_motor_speed: left,
                w_right_motor_speed: right,
            };
            unsafe {
                let _ = func(user_index, &vib);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keystroke_tracker_emits_keydown_repeat_and_keyup() {
        let mut tracker = KeystrokeTracker::new();
        let t0 = Instant::now();

        // Press D-Pad Right and Left Thumb Up
        let gp_down = XInputGamepad {
            w_buttons: XINPUT_GAMEPAD_DPAD_RIGHT,
            s_thumb_ly: 25000,
            ..Default::default()
        };
        tracker.update(0, &gp_down, t0);
        let k1 = tracker.pop(XUSER_INDEX_ANY).unwrap();
        let k2 = tracker.pop(0).unwrap();
        assert_eq!((k1.virtual_key, k1.flags, k1.user_index), (VK_PAD_DPAD_RIGHT, XINPUT_KEYSTROKE_KEYDOWN, 0));
        assert_eq!((k2.virtual_key, k2.flags, k2.user_index), (VK_PAD_LTHUMB_UP, XINPUT_KEYSTROKE_KEYDOWN, 0));
        assert!(tracker.pop(XUSER_INDEX_ANY).is_none());

        // Hold past initial repeat delay
        tracker.update(0, &gp_down, t0 + Duration::from_millis(450));
        let r1 = tracker.pop(0).unwrap();
        assert_eq!(r1.virtual_key, VK_PAD_DPAD_RIGHT);
        assert_eq!(r1.flags, XINPUT_KEYSTROKE_KEYDOWN | XINPUT_KEYSTROKE_REPEAT);
        let _ = tracker.pop(0); // repeat for LTHUMB_UP

        // Release
        tracker.update(0, &XInputGamepad::default(), t0 + Duration::from_millis(500));
        let u1 = tracker.pop(0).unwrap();
        let u2 = tracker.pop(0).unwrap();
        assert_eq!((u1.virtual_key, u1.flags), (VK_PAD_DPAD_RIGHT, XINPUT_KEYSTROKE_KEYUP));
        assert_eq!((u2.virtual_key, u2.flags), (VK_PAD_LTHUMB_UP, XINPUT_KEYSTROKE_KEYUP));
        assert!(tracker.pop(0).is_none());
    }
}
