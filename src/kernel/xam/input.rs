//! xam.xex HLE: XamInput*: controller input & XUI keystroke delivery.

use super::super::dispatcher::KernelDispatcher;
use crate::kernel::input::XUSER_INDEX_ANY;
use crate::memory::MemoryBus;

const ERROR_SUCCESS: u64 = 0;
const ERROR_DEVICE_NOT_CONNECTED: u64 = 0x0000_0467; // 1167
const ERROR_EMPTY: u64 = 0x0000_0490; // 1168
const XINPUT_FLAG_ANYUSER: u32 = 0x4000_0000;

impl KernelDispatcher {
    fn write_keystroke(bus: &mut MemoryBus, p_keystroke: u64, ks: crate::kernel::input::XInputKeystroke) {
        if p_keystroke != 0 {
            let _ = bus.write_u16(p_keystroke, ks.virtual_key);
            let _ = bus.write_u16(p_keystroke + 2, ks.unicode);
            let _ = bus.write_u16(p_keystroke + 4, ks.flags);
            let _ = bus.write_u8(p_keystroke + 6, ks.user_index);
            let _ = bus.write_u8(p_keystroke + 7, ks.hid_code);
        }
    }

    fn clear_keystroke(bus: &mut MemoryBus, p_keystroke: u64) {
        if p_keystroke != 0 {
            let _ = bus.write_u32(p_keystroke, 0);
            let _ = bus.write_u32(p_keystroke + 4, 0);
        }
    }

    fn get_keystroke_common(
        &mut self,
        user_index: u32,
        flags: u32,
        p_keystroke: u64,
        p_user_index_out: Option<u64>,
        bus: &mut MemoryBus,
    ) -> u64 {
        let effective_user = if (flags & XINPUT_FLAG_ANYUSER) != 0 || (user_index & 0xFF) == XUSER_INDEX_ANY {
            XUSER_INDEX_ANY
        } else {
            user_index & 0xFF
        };
        if effective_user != XUSER_INDEX_ANY && effective_user >= 4 {
            Self::clear_keystroke(bus, p_keystroke);
            return ERROR_DEVICE_NOT_CONNECTED;
        }
        if let Some(ks) = self.keystroke_tracker.pop(effective_user) {
            if let Some(p_u) = p_user_index_out && p_u != 0 {
                let _ = bus.write_u32(p_u, ks.user_index as u32);
            }
            Self::write_keystroke(bus, p_keystroke, ks);
            ERROR_SUCCESS
        } else {
            Self::clear_keystroke(bus, p_keystroke);
            ERROR_EMPTY
        }
    }

    /// Handles the ordinals of this area; `None` means "not handled here".
    pub(super) fn xam_input(&mut self, ordinal: u16, args: &[u64], bus: &mut MemoryBus) -> Option<u64> {
        Some(match ordinal {
            // 0x0190: XamInputGetCapabilities (userIndex, flags, pCaps)
            0x0190 => {
                let user_index = args.first().copied().unwrap_or(0) as u32;
                if user_index >= 4 {
                    return Some(ERROR_DEVICE_NOT_CONNECTED);
                }
                let pad = self.host.input().poll_pad(user_index);
                if !pad.connected {
                    return Some(ERROR_DEVICE_NOT_CONNECTED);
                }
                if let Some(&p_caps) = args.get(2) && p_caps != 0 {
                    let _ = bus.write_u8(p_caps, 1); // XINPUT_DEVTYPE_GAMEPAD
                    let _ = bus.write_u8(p_caps + 1, 1); // XINPUT_DEVSUBTYPE_GAMEPAD
                    let _ = bus.write_u16(p_caps + 2, 0); // Flags
                    let _ = bus.write_u16(p_caps + 4, 0xF3FF); // wButtons supported mask
                    let _ = bus.write_u8(p_caps + 6, 0xFF); // bLeftTrigger
                    let _ = bus.write_u8(p_caps + 7, 0xFF); // bRightTrigger
                    let _ = bus.write_u16(p_caps + 8, 0xFFC0); // sThumbLX
                    let _ = bus.write_u16(p_caps + 10, 0xFFC0); // sThumbLY
                    let _ = bus.write_u16(p_caps + 12, 0xFFC0); // sThumbRX
                    let _ = bus.write_u16(p_caps + 14, 0xFFC0); // sThumbRY
                    let _ = bus.write_u16(p_caps + 16, 0xFF); // wLeftMotorSpeed
                    let _ = bus.write_u16(p_caps + 18, 0xFF); // wRightMotorSpeed
                }
                ERROR_SUCCESS
            }

            // 0x0191: XamInputGetState (userIndex, flags, pState)
            0x0191 => {
                let user_index = args.first().copied().unwrap_or(0) as u32;
                if user_index >= 4 {
                    return Some(ERROR_DEVICE_NOT_CONNECTED);
                }
                let pad = self.host.input().poll_pad(user_index);
                if !pad.connected {
                    return Some(ERROR_DEVICE_NOT_CONNECTED);
                }
                if let Some(&p_state) = args.get(2) {
                    if p_state != 0 {
                        self.gamepad_packet_number = self.gamepad_packet_number.wrapping_add(1);
                        let _ = bus.write_u32(p_state + 0, self.gamepad_packet_number);
                        let _ = bus.write_u16(p_state + 4, pad.w_buttons);
                        let _ = bus.write_u8(p_state + 6, pad.b_left_trigger);
                        let _ = bus.write_u8(p_state + 7, pad.b_right_trigger);
                        let _ = bus.write_u16(p_state + 8, pad.s_thumb_lx as u16);
                        let _ = bus.write_u16(p_state + 10, pad.s_thumb_ly as u16);
                        let _ = bus.write_u16(p_state + 12, pad.s_thumb_rx as u16);
                        let _ = bus.write_u16(p_state + 14, pad.s_thumb_ry as u16);
                    }
                }
                ERROR_SUCCESS
            }

            // 0x0192: XamInputSetState (userIndex, flags, pVibration)
            0x0192 => {
                let user_index = args.first().copied().unwrap_or(0) as u32;
                if user_index < 4 {
                    if let Some(&p_vib) = args.get(2) {
                        if p_vib != 0 {
                            let left = bus.read_u16(p_vib).unwrap_or(0);
                            let right = bus.read_u16(p_vib + 2).unwrap_or(0);
                            self.host.input().set_vibration(user_index, left, right);
                        }
                    }
                    ERROR_SUCCESS
                } else {
                    ERROR_DEVICE_NOT_CONNECTED
                }
            }

            // 0x0193: XamInputGetKeystroke(userIndex, flags, pKeystroke)
            // 0x0199: XamInputGetKeystrokeHud(userIndex, flags, pKeystroke)
            0x0193 | 0x0199 => {
                let user_index = args.first().copied().unwrap_or(XUSER_INDEX_ANY as u64) as u32;
                let flags = args.get(1).copied().unwrap_or(0) as u32;
                let p_ks = args.get(2).copied().unwrap_or(0);
                self.get_keystroke_common(user_index, flags, p_ks, None, bus)
            }

            // 0x0196: XamEnableSystemAppInput
            0x0196 => ERROR_SUCCESS,

            // 0x0198: XamInputGetKeystrokeEx(pUserIndex, flags, pKeystroke)
            // 0x019D: XamInputGetKeystrokeHudEx(pUserIndex, flags, pKeystroke)
            0x0198 | 0x019D => {
                let p_user = args.first().copied().unwrap_or(0);
                let flags = args.get(1).copied().unwrap_or(0) as u32;
                let p_ks = args.get(2).copied().unwrap_or(0);
                let req_user = if p_user != 0 {
                    bus.read_u32(p_user).unwrap_or(XUSER_INDEX_ANY)
                } else {
                    XUSER_INDEX_ANY
                };
                self.get_keystroke_common(req_user, flags, p_ks, Some(p_user), bus)
            }

            // 0x01B9: XamInputSendStayAliveRequest
            0x01B9 => ERROR_SUCCESS,

            _ => return None,
        })
    }
}

#[cfg(test)]
mod tests {
    use crate::kernel::dispatcher::KernelDispatcher;
    use crate::kernel::input::{
        VK_PAD_A, VK_PAD_DPAD_RIGHT, XINPUT_GAMEPAD_A, XINPUT_GAMEPAD_DPAD_RIGHT,
        XINPUT_GAMEPAD_DPAD_UP, XINPUT_KEYSTROKE_KEYDOWN, XINPUT_KEYSTROKE_KEYUP,
    };
    use crate::memory::MemoryBus;

    #[test]
    fn test_xam_input_get_state() {
        let mut k = KernelDispatcher::new();
        let mut bus = MemoryBus::new();

        let state_ptr = 0x4000_0000;
        // Port 0 is connected in offline default
        assert_eq!(k.dispatch("xam.xex", 0x0191, &[0, 0, state_ptr], &mut bus), 0);
        let packet_num = bus.read_u32(state_ptr).unwrap();
        assert!(packet_num > 0);

        // Port 1 is disconnected
        assert_eq!(k.dispatch("xam.xex", 0x0191, &[1, 0, state_ptr], &mut bus), 0x0000_0467);
    }

    #[test]
    fn test_xam_input_set_state() {
        let mut k = KernelDispatcher::new();
        let mut bus = MemoryBus::new();

        let vib_ptr = 0x4000_0100;
        bus.write_u16(vib_ptr, 1000).unwrap();
        bus.write_u16(vib_ptr + 2, 2000).unwrap();
        assert_eq!(k.dispatch("xam.xex", 0x0192, &[0, 0, vib_ptr], &mut bus), 0);
    }

    #[test]
    fn test_xam_input_live_update() {
        let mut k = KernelDispatcher::new();
        let mut bus = MemoryBus::new();

        let state_ptr = 0x4000_0200;
        let gp = crate::kernel::input::XInputGamepad {
            w_buttons: XINPUT_GAMEPAD_A | XINPUT_GAMEPAD_DPAD_UP,
            b_left_trigger: 200,
            b_right_trigger: 100,
            s_thumb_lx: -10000,
            s_thumb_ly: 20000,
            s_thumb_rx: 5000,
            s_thumb_ry: -5000,
        };
        k.update_gamepad(gp);

        assert_eq!(k.dispatch("xam.xex", 0x0191, &[0, 0, state_ptr], &mut bus), 0);
        let buttons = bus.read_u16(state_ptr + 4).unwrap();
        assert_eq!(buttons, XINPUT_GAMEPAD_A | XINPUT_GAMEPAD_DPAD_UP);
        assert_eq!(bus.read_u8(state_ptr + 6).unwrap(), 200);
        assert_eq!(bus.read_u8(state_ptr + 7).unwrap(), 100);
        assert_eq!(bus.read_u16(state_ptr + 8).unwrap() as i16, -10000);
        assert_eq!(bus.read_u16(state_ptr + 10).unwrap() as i16, 20000);
    }

    #[test]
    fn test_xam_input_get_keystroke_ex_delivers_press_and_release() {
        let mut k = KernelDispatcher::new();
        let mut bus = MemoryBus::new();
        let p_user = 0x4000_0300;
        let p_ks = 0x4000_0310;
        bus.write_u32(p_user, 0xFF).unwrap(); // XUSER_INDEX_ANY

        // Empty initially
        assert_eq!(k.dispatch("xam.xex", 0x0198, &[p_user, 0x4000_0001, p_ks], &mut bus), 0x0490);

        // Press D-Pad Right + A
        k.update_gamepad(crate::kernel::input::XInputGamepad {
            w_buttons: XINPUT_GAMEPAD_DPAD_RIGHT | XINPUT_GAMEPAD_A,
            ..Default::default()
        });

        assert_eq!(k.dispatch("xam.xex", 0x0198, &[p_user, 0x4000_0001, p_ks], &mut bus), 0);
        assert_eq!(bus.read_u32(p_user).unwrap(), 0);
        assert_eq!(bus.read_u16(p_ks).unwrap(), VK_PAD_A);
        assert_eq!(bus.read_u16(p_ks + 4).unwrap(), XINPUT_KEYSTROKE_KEYDOWN);
        assert_eq!(bus.read_u8(p_ks + 6).unwrap(), 0);

        assert_eq!(k.dispatch("xam.xex", 0x0198, &[p_user, 0x4000_0001, p_ks], &mut bus), 0);
        assert_eq!(bus.read_u16(p_ks).unwrap(), VK_PAD_DPAD_RIGHT);
        assert_eq!(bus.read_u16(p_ks + 4).unwrap(), XINPUT_KEYSTROKE_KEYDOWN);

        // Release
        k.update_gamepad(crate::kernel::input::XInputGamepad::default());
        assert_eq!(k.dispatch("xam.xex", 0x0193, &[0, 1, p_ks], &mut bus), 0);
        assert_eq!(bus.read_u16(p_ks).unwrap(), VK_PAD_A);
        assert_eq!(bus.read_u16(p_ks + 4).unwrap(), XINPUT_KEYSTROKE_KEYUP);
        assert_eq!(k.dispatch("xam.xex", 0x0193, &[0, 1, p_ks], &mut bus), 0);
        assert_eq!(bus.read_u16(p_ks).unwrap(), VK_PAD_DPAD_RIGHT);
        assert_eq!(bus.read_u16(p_ks + 4).unwrap(), XINPUT_KEYSTROKE_KEYUP);
        assert_eq!(k.dispatch("xam.xex", 0x0193, &[0, 1, p_ks], &mut bus), 0x0490);
    }
}
