//! xboxkrnl.exe HLE: XeCrypt*/XeKeys*: crypto and key vault.

use super::super::dispatcher::KernelDispatcher;
use crate::memory::MemoryBus;

impl KernelDispatcher {
    /// Handles the ordinals of this area; `None` means "not handled here".
    pub(super) fn xboxkrnl_xe_crypt(&mut self, ordinal: u16, args: &[u64], bus: &mut MemoryBus) -> Option<u64> {
        Some(match ordinal {
            // 0x0166: XeCryptBnQwBeSigVerify
            0x0166 => 1, // Signature Valid (TRUE)

            // XeCryptDes* exports 0x0174..0x017A
            0x0174 | 0x0175 | 0x0176 | 0x0178 | 0x017A => 0,

            // 0x0182: XeCryptHmacSha | 0x0183: XeCryptHmacShaVerify
            0x0182 | 0x0183 => 1,

            // 0x0187: XeCryptMd5 | 0x018E: XeCryptRotSumSha
            0x0187 | 0x018E => 0,

            // 0x0192: XeCryptSha(pbInp1, cbInp1, pbInp2, cbInp2, pbInp3, cbInp3, pbOut, cbOut)
            // Computes SHA-1 over up to three contiguous guest input buffers and writes up to
            // min(cbOut, 20) bytes of the big-endian digest to pbOut. Used by dash.xex XUI font
            // paging to verify every 4 KB page of .xtt/.xttp1 typeface files.
            0x0192 => {
                use sha1::{Digest, Sha1};
                let arg = |i: usize| args.get(i).copied().unwrap_or(0) & 0xFFFF_FFFF;
                let mut hasher = Sha1::new();
                for pair in 0..3 {
                    let ptr = arg(pair * 2);
                    let len = arg(pair * 2 + 1) as usize;
                    if ptr != 0 && len > 0 {
                        let mut buf = vec![0u8; len];
                        for (i, b) in buf.iter_mut().enumerate() {
                            *b = bus.read_u8(ptr + i as u64).unwrap_or(0);
                        }
                        hasher.update(&buf);
                    }
                }
                let digest = hasher.finalize();
                let out_ptr = arg(6);
                let out_len = (arg(7) as usize).min(digest.len());
                if out_ptr != 0 && out_len > 0 {
                    let _ = bus.load_bytes(out_ptr, &digest[..out_len]);
                }
                0
            }

            // 0x018A: XeCryptRandom (pBuffer, cbBuffer) per the generated export table; the dash calls it 4096x with (buf, 4).
            // (An older comment here called it VeSetHandlers.) Fill the buffer with deterministic xorshift bytes.
            0x018A => {
                let p = args.first().copied().unwrap_or(0);
                let n = (args.get(1).copied().unwrap_or(0) & 0xFFFF_FFFF).min(4096);
                if p != 0 {
                    let mut x = self.rng_state;
                    for i in 0..n {
                        x ^= x << 13; x ^= x >> 7; x ^= x << 17;
                        let _ = bus.write_u8(p + i, (x >> 24) as u8);
                    }
                    self.rng_state = x;
                }
                0
            }

            // 0x0244: XeKeysGetKey (keyIndex, pBuffer)
            0x0244 => {
                if let Some(&p_buf) = args.get(1) {
                    if p_buf != 0 {
                        for off in (0..16).step_by(4) {
                            let _ = bus.write_u32(p_buf + off, 0);
                        }
                    }
                }
                0
            }

            // 0x0246: XeKeysGetConsoleID (pConsoleId)
            0x0246 => {
                if let Some(&p_id) = args.first() {
                    if p_id != 0 {
                        let _ = bus.write_u32(p_id, 0x0020_11B4);
                        let _ = bus.write_u32(p_id + 4, 0x0000_0001);
                    }
                }
                0
            }

            _ => return None,
        })
    }
}

#[cfg(test)]
mod tests {
    use crate::kernel::dispatcher::KernelDispatcher;
    use crate::memory::MemoryBus;

    #[test]
    fn xe_crypt_sha_matches_fips_vectors() {
        let mut k = KernelDispatcher::new();
        let mut bus = MemoryBus::new();

        // Standard SHA-1("abc") = a9993e36 4706816a ba3e2571 7850c26c 9cd0d89d
        let in1 = 0x4100_0000u64;
        let out = 0x4100_0100u64;
        bus.load_bytes(in1, b"abc").unwrap();
        assert_eq!(k.dispatch("xboxkrnl.exe", 0x0192, &[in1, 3, 0, 0, 0, 0, out, 20], &mut bus), 0);
        let got: Vec<u8> = (0..20).map(|i| bus.read_u8(out + i).unwrap()).collect();
        assert_eq!(
            got,
            [
                0xA9, 0x99, 0x3E, 0x36, 0x47, 0x06, 0x81, 0x6A, 0xBA, 0x3E,
                0x25, 0x71, 0x78, 0x50, 0xC2, 0x6C, 0x9C, 0xD0, 0xD8, 0x9D,
            ]
        );

        // Multi-buffer concatenation: "a" + "b" + "c" == SHA-1("abc"), truncated to 8 bytes
        let in2 = 0x4100_0010u64;
        let in3 = 0x4100_0020u64;
        let out2 = 0x4100_0200u64;
        bus.load_bytes(in1, b"a").unwrap();
        bus.load_bytes(in2, b"b").unwrap();
        bus.load_bytes(in3, b"c").unwrap();
        assert_eq!(k.dispatch("xboxkrnl.exe", 0x0192, &[in1, 1, in2, 1, in3, 1, out2, 8], &mut bus), 0);
        let got2: Vec<u8> = (0..8).map(|i| bus.read_u8(out2 + i).unwrap()).collect();
        assert_eq!(got2, [0xA9, 0x99, 0x3E, 0x36, 0x47, 0x06, 0x81, 0x6A]);
        assert_eq!(bus.read_u8(out2 + 8).unwrap(), 0);
    }
}
