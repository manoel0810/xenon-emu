//! Xbox 360 XMA2 Hardware Audio Context Decoder (inspired by Xenia `apu/xma_decoder.cc`).
//!
//! `dash.xex` (and XAudio2 titles) allocate 64-byte `XMA_CONTEXT_DATA` blocks via
//! `XMACreateContext` (`xboxkrnl.exe!0x0224`), write compressed 2 KB XMA2 packets into
//! physical input buffers, and poll the output ring buffer written by the hardware DSP.
//!
//! This module parses `XMA_CONTEXT_DATA`, decodes XMA2 payloads to big-endian 16-bit PCM
//! via `ffmpeg` (`WAVE_FORMAT_XMA2 = 0x0166`) with a content-hash PCM cache so repeated
//! UI sounds decode instantaneously, and writes decoded PCM blocks back into the guest
//! output ring buffer.

use std::collections::HashMap;
use std::io::Write;
use std::process::{Command, Stdio};

use crate::memory::MemoryBus;

/// Dedicated 32 KB physical memory pool for 64-byte `XMA_CONTEXT_DATA` blocks (up to 512 contexts).
/// Placed at 0x91E0_0000 (above `phys_bump` allocations and below `dash.xex` at 0x9200_0000) so
/// virtual, uncached (`| 0xA000_0000`), and physical (`& 0x1FFF_FFFF`) views all alias the same RAM
/// without colliding with `MmAllocatePhysicalMemoryEx`.
const XMA_CONTEXT_POOL_BASE: u32 = 0x91E0_0000;
const XMA_MAX_CONTEXTS: usize = 512;

/// Each XMA2 packet is 2048 bytes (2 KB).
pub const XMA_PACKET_SIZE: usize = 2048;
/// Each XMA2 output ring buffer block is 256 bytes (128 mono or 64 stereo i16 samples).
pub const XMA_OUTPUT_BLOCK_SIZE: usize = 256;

/// Sample rates indexed by the 2-bit `sample_rate` field in `XMA_CONTEXT_DATA` (Xenia `xma_context.h`).
pub const XMA_SAMPLE_RATES: [u32; 4] = [24_000, 32_000, 44_100, 48_000];

/// Parsed view of the 16 big-endian dwords of `XMA_CONTEXT_DATA` (Xenia `apu/xma_context.h`).
#[derive(Debug, Clone, Copy, Default)]
pub struct XmaContextData {
    pub raw: [u32; 16],
}

impl XmaContextData {
    pub fn read(bus: &MemoryBus, addr: u64) -> Self {
        let mut raw = [0u32; 16];
        for (i, slot) in raw.iter_mut().enumerate() {
            *slot = bus.read_u32(addr + (i as u64) * 4).unwrap_or(0);
        }
        Self { raw }
    }

    pub fn write(&self, bus: &mut MemoryBus, addr: u64) {
        for (i, &word) in self.raw.iter().enumerate() {
            let _ = bus.write_u32(addr + (i as u64) * 4, word);
        }
    }

    // Dword 0 (verified against live dash.xex 17559 contexts 0x07900009 / 0x07D00004):
    //   [0..12]  input_buffer_0_packet_count (12 bits)
    //   [12..20] loop_count (8 bits)
    //   [20]     input_buffer_0_valid (1 bit)
    //   [21]     input_buffer_1_valid (1 bit)
    //   [22..27] output_buffer_block_count (5 bits, in 256-byte blocks)
    //   [27..32] output_buffer_write_offset (5 bits, in 256-byte blocks)
    pub fn input_buffer_0_packet_count(&self) -> u32 {
        self.raw[0] & 0x0FFF
    }
    pub fn loop_count(&self) -> u32 {
        (self.raw[0] >> 12) & 0xFF
    }
    pub fn input_buffer_0_valid(&self) -> bool {
        ((self.raw[0] >> 20) & 1) != 0
    }
    pub fn set_input_buffer_0_valid(&mut self, v: bool) {
        if v {
            self.raw[0] |= 1 << 20;
        } else {
            self.raw[0] &= !(1 << 20);
        }
    }
    pub fn input_buffer_1_valid(&self) -> bool {
        ((self.raw[0] >> 21) & 1) != 0
    }
    pub fn set_input_buffer_1_valid(&mut self, v: bool) {
        if v {
            self.raw[0] |= 1 << 21;
        } else {
            self.raw[0] &= !(1 << 21);
        }
    }
    pub fn output_buffer_block_count(&self) -> u32 {
        (self.raw[0] >> 22) & 0x1F
    }
    pub fn output_buffer_write_offset(&self) -> u32 {
        (self.raw[0] >> 27) & 0x1F
    }
    pub fn set_output_buffer_write_offset(&mut self, v: u32) {
        self.raw[0] = (self.raw[0] & !(0x1F << 27)) | ((v & 0x1F) << 27);
    }

    // Dword 1 (verified against live dash.xex 17559 contexts 0xB8800000 / 0x90800000):
    //   [0..12]  input_buffer_1_packet_count
    //   [23]     output_buffer_valid
    //   [27..29] sample_rate (0=24k, 1=32k, 2=44.1k, 3=48k)
    //   [29]     is_stereo
    //   [31]     is_valid
    pub fn input_buffer_1_packet_count(&self) -> u32 {
        self.raw[1] & 0x0FFF
    }
    pub fn output_buffer_valid(&self) -> bool {
        ((self.raw[1] >> 23) & 1) != 0
    }
    pub fn set_output_buffer_valid(&mut self, v: bool) {
        if v {
            self.raw[1] |= 1 << 23;
        } else {
            self.raw[1] &= !(1 << 23);
        }
    }
    pub fn sample_rate(&self) -> u32 {
        XMA_SAMPLE_RATES[((self.raw[1] >> 27) & 3) as usize]
    }
    pub fn is_stereo(&self) -> bool {
        ((self.raw[1] >> 29) & 1) != 0
    }
    pub fn is_valid(&self) -> bool {
        ((self.raw[1] >> 31) & 1) != 0
    }

    // Dword 2:
    //   [0..26]  input_buffer_read_offset (in bits; 0x20 = 32-bit packet header)
    //   [26]     current_buffer (0 or 1)
    pub fn input_buffer_read_offset(&self) -> u32 {
        self.raw[2] & 0x03FF_FFFF
    }
    pub fn set_input_buffer_read_offset(&mut self, bits: u32) {
        self.raw[2] = (self.raw[2] & !0x03FF_FFFF) | (bits & 0x03FF_FFFF);
    }
    pub fn current_buffer(&self) -> u32 {
        (self.raw[2] >> 26) & 1
    }
    pub fn set_current_buffer(&mut self, buf: u32) {
        self.raw[2] = (self.raw[2] & !(1 << 26)) | ((buf & 1) << 26);
    }

    // Dword 5: input_buffer_0_ptr (physical address)
    pub fn input_buffer_0_ptr(&self) -> u32 {
        self.raw[5]
    }
    // Dword 6: input_buffer_1_ptr (physical address)
    pub fn input_buffer_1_ptr(&self) -> u32 {
        self.raw[6]
    }
    // Dword 7: output_buffer_ptr (physical address)
    pub fn output_buffer_ptr(&self) -> u32 {
        self.raw[7]
    }

    // Dword 9:
    //   [0..5]   output_buffer_read_offset (in 256-byte blocks, owned by guest)
    pub fn output_buffer_read_offset(&self) -> u32 {
        self.raw[9] & 0x1F
    }
}

#[derive(Debug, Default)]
struct ContextState {
    guest_addr: u32,
    active: bool,
    /// Decoded big-endian 16-bit PCM bytes queued for the guest output ring buffer.
    pending_pcm: Vec<u8>,
    pending_cursor: usize,
    /// Which input buffer (`Some(0)` or `Some(1)`) owns `pending_pcm`; kept valid until fully drained.
    pending_source_buf: Option<u32>,
    logged_dump: bool,
}

#[derive(Debug, Default)]
pub struct XmaDecoder {
    contexts: Vec<ContextState>,
    /// Cache mapping `(content_hash, channels, sample_rate)` -> decoded big-endian 16-bit PCM bytes.
    pcm_cache: HashMap<(u64, u16, u32), Vec<u8>>,
    ffmpeg_available: Option<bool>,
}

impl XmaDecoder {
    pub fn new() -> Self {
        Self::default()
    }

    /// Allocates a 64-byte aligned `XMA_CONTEXT_DATA` in the dedicated physical XMA pool (`0x91E0_0000+`).
    pub fn allocate_context(&mut self, bus: &mut MemoryBus) -> Option<u32> {
        if let Some(slot) = self.contexts.iter_mut().find(|c| !c.active) {
            slot.active = true;
            slot.pending_pcm.clear();
            slot.pending_cursor = 0;
            slot.pending_source_buf = None;
            slot.logged_dump = false;
            for off in (0..64u64).step_by(4) {
                let _ = bus.write_u32(slot.guest_addr as u64 + off, 0);
            }
            return Some(slot.guest_addr);
        }
        if self.contexts.len() >= XMA_MAX_CONTEXTS {
            return None;
        }
        let ctx_addr = XMA_CONTEXT_POOL_BASE + (self.contexts.len() as u32) * 64;
        for off in (0..64u64).step_by(4) {
            let _ = bus.write_u32(ctx_addr as u64 + off, 0);
        }
        self.contexts.push(ContextState {
            guest_addr: ctx_addr,
            active: true,
            pending_pcm: Vec::new(),
            pending_cursor: 0,
            pending_source_buf: None,
            logged_dump: false,
        });
        Some(ctx_addr)
    }

    pub fn release_context(&mut self, guest_addr: u32) {
        if let Some(slot) = self.contexts.iter_mut().find(|c| c.guest_addr == guest_addr) {
            slot.active = false;
            slot.pending_pcm.clear();
            slot.pending_cursor = 0;
            slot.pending_source_buf = None;
        }
    }

    /// Pumps all active XMA2 contexts, decoding valid input buffers and filling guest output ring buffers.
    pub fn pump(&mut self, bus: &mut MemoryBus) {
        let log = std::env::var("XENON_AUDIO_LOG").is_ok();
        let count = self.contexts.len();
        for i in 0..count {
            if !self.contexts[i].active {
                continue;
            }
            let addr = self.contexts[i].guest_addr as u64;
            let mut ctx = XmaContextData::read(bus, addr);
            let any_nonzero = ctx.raw.iter().any(|&w| w != 0);
            if log && any_nonzero && !self.contexts[i].logged_dump {
                self.contexts[i].logged_dump = true;
                println!("  [XMA] Context @0x{:08X} dwords:", addr);
                for row in 0..4 {
                    println!(
                        "    +{:02X}: {:08X} {:08X} {:08X} {:08X}",
                        row * 16,
                        ctx.raw[row * 4],
                        ctx.raw[row * 4 + 1],
                        ctx.raw[row * 4 + 2],
                        ctx.raw[row * 4 + 3]
                    );
                }
            }

            if !ctx.is_valid() {
                continue;
            }

            // If pending PCM is exhausted and no buffer is currently draining, decode the active input buffer.
            if self.contexts[i].pending_source_buf.is_none() {
                let cur = ctx.current_buffer();
                let (in_valid, in_ptr, pkt_count) = if cur == 0 {
                    (ctx.input_buffer_0_valid(), ctx.input_buffer_0_ptr(), ctx.input_buffer_0_packet_count())
                } else {
                    (ctx.input_buffer_1_valid(), ctx.input_buffer_1_ptr(), ctx.input_buffer_1_packet_count())
                };
                if in_valid && in_ptr != 0 && pkt_count > 0 {
                    let byte_len = (pkt_count as usize).min(256) * XMA_PACKET_SIZE;
                    let phys = (in_ptr & 0x1FFF_FFFF) as u64;
                    let mut xma_bytes = vec![0u8; byte_len];
                    for (k, b) in xma_bytes.iter_mut().enumerate() {
                        *b = bus.read_u8(phys + k as u64).unwrap_or(0);
                    }
                    let channels: u16 = if ctx.is_stereo() { 2 } else { 1 };
                    let sample_rate = ctx.sample_rate();
                    let decoded = self.decode_xma2_cached(&xma_bytes, channels, sample_rate);
                    if log {
                        let dec_peak = decoded
                            .chunks_exact(2)
                            .map(|c| i16::from_be_bytes([c[0], c[1]]).unsigned_abs())
                            .max()
                            .unwrap_or(0);
                        println!(
                            "  [XMA] Decoded ctx 0x{:08X} buf{} ({} pkts, {}ch, {} Hz) -> {} PCM bytes (peak={})",
                            addr, cur, pkt_count, channels, sample_rate, decoded.len(), dec_peak
                        );
                    }
                    self.contexts[i].pending_pcm = decoded;
                    self.contexts[i].pending_cursor = 0;
                    self.contexts[i].pending_source_buf = Some(cur);
                }
            }

            // Copy decoded PCM blocks into the guest output ring buffer while space is available.
            let out_ptr = ctx.output_buffer_ptr();
            let block_count = ctx.output_buffer_block_count();
            if out_ptr != 0
                && block_count > 0
                && ctx.output_buffer_valid()
                && self.contexts[i].pending_cursor < self.contexts[i].pending_pcm.len()
            {
                let out_phys = (out_ptr & 0x1FFF_FFFF) as u64;
                let mut write_off = ctx.output_buffer_write_offset();
                let read_off = ctx.output_buffer_read_offset();
                while self.contexts[i].pending_cursor < self.contexts[i].pending_pcm.len() {
                    let next_write = (write_off + 1) % block_count;
                    if next_write == read_off {
                        break; // Output ring full; wait for guest to advance read_offset
                    }
                    let start = self.contexts[i].pending_cursor;
                    let end = (start + XMA_OUTPUT_BLOCK_SIZE).min(self.contexts[i].pending_pcm.len());
                    let block_addr = out_phys + (write_off as u64) * (XMA_OUTPUT_BLOCK_SIZE as u64);
                    for (k, &b) in self.contexts[i].pending_pcm[start..end].iter().enumerate() {
                        let _ = bus.write_u8(block_addr + k as u64, b);
                    }
                    for k in (end - start)..XMA_OUTPUT_BLOCK_SIZE {
                        let _ = bus.write_u8(block_addr + k as u64, 0);
                    }
                    self.contexts[i].pending_cursor = end;
                    write_off = next_write;
                }
                ctx.set_output_buffer_write_offset(write_off);
                if log {
                    println!(
                        "  [XMA] Streamed ctx 0x{:08X}: cursor={}/{} rd={} wr={} dw9=0x{:08X}",
                        addr, self.contexts[i].pending_cursor, self.contexts[i].pending_pcm.len(), read_off, write_off, ctx.raw[9]
                    );
                }
            }

            // Only mark the input buffer consumed once all of its decoded PCM has been written to the output ring.
            if let Some(src_buf) = self.contexts[i].pending_source_buf
                && self.contexts[i].pending_cursor >= self.contexts[i].pending_pcm.len()
            {
                self.contexts[i].pending_source_buf = None;
                if src_buf == 0 {
                    ctx.set_input_buffer_0_valid(false);
                    if ctx.input_buffer_1_valid() {
                        ctx.set_current_buffer(1);
                    }
                } else {
                    ctx.set_input_buffer_1_valid(false);
                    if ctx.input_buffer_0_valid() {
                        ctx.set_current_buffer(0);
                    }
                }
                ctx.set_input_buffer_read_offset(0);
            }

            ctx.write(bus, addr);
        }
    }

    fn decode_xma2_cached(&mut self, xma_bytes: &[u8], channels: u16, sample_rate: u32) -> Vec<u8> {
        let key = (fnv1a_64(xma_bytes), channels, sample_rate);
        if let Some(cached) = self.pcm_cache.get(&key) {
            return cached.clone();
        }
        let decoded = self.decode_xma2_via_ffmpeg(xma_bytes, channels, sample_rate);
        if self.pcm_cache.len() < 256 {
            self.pcm_cache.insert(key, decoded.clone());
        }
        decoded
    }

    fn decode_xma2_via_ffmpeg(&mut self, xma_bytes: &[u8], channels: u16, sample_rate: u32) -> Vec<u8> {
        if self.ffmpeg_available == Some(false) || xma_bytes.is_empty() {
            return Vec::new();
        }
        let wav = build_xma2_wav(xma_bytes, channels, sample_rate);
        let child = Command::new("ffmpeg")
            .args([
                "-hide_banner",
                "-loglevel",
                "error",
                "-f",
                "wav",
                "-i",
                "pipe:0",
                "-f",
                "s16be",
                "-ac",
                &channels.to_string(),
                "-ar",
                &sample_rate.to_string(),
                "pipe:1",
            ])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn();
        let mut child = match child {
            Ok(c) => {
                self.ffmpeg_available = Some(true);
                c
            }
            Err(_) => {
                self.ffmpeg_available = Some(false);
                return Vec::new();
            }
        };
        if let Some(mut stdin) = child.stdin.take() {
            let _ = stdin.write_all(&wav);
        }
        match child.wait_with_output() {
            Ok(out) if !out.stdout.is_empty() => out.stdout,
            _ => Vec::new(),
        }
    }
}

/// Wraps raw XMA2 packets in a minimal RIFF/WAVE container (`WAVE_FORMAT_XMA2 = 0x0166`)
/// so FFmpeg's `xma2` decoder can decode them directly from stdin.
pub fn build_xma2_wav(xma_bytes: &[u8], channels: u16, sample_rate: u32) -> Vec<u8> {
    let block_count = (xma_bytes.len().div_ceil(XMA_PACKET_SIZE)).max(1) as u16;
    let bytes_per_block: u32 = (block_count as u32) * (XMA_PACKET_SIZE as u32);
    let num_streams: u16 = channels.div_ceil(2).max(1);
    let channel_mask: u32 = if channels >= 2 { 0x0000_0003 } else { 0x0000_0004 };
    let fmt_size: u32 = 52; // 18-byte WAVEFORMATEX + 34-byte XMA2WAVEFORMATEX extension
    let data_size: u32 = xma_bytes.len() as u32;
    let riff_size: u32 = 4 + (8 + fmt_size) + (8 + data_size);

    let mut buf = Vec::with_capacity(riff_size as usize + 8);
    buf.extend_from_slice(b"RIFF");
    buf.extend_from_slice(&riff_size.to_le_bytes());
    buf.extend_from_slice(b"WAVE");

    // fmt chunk (XMA2WAVEFORMATEX, 52 bytes)
    buf.extend_from_slice(b"fmt ");
    buf.extend_from_slice(&fmt_size.to_le_bytes());
    buf.extend_from_slice(&0x0166u16.to_le_bytes()); // WAVE_FORMAT_XMA2
    buf.extend_from_slice(&channels.to_le_bytes());
    buf.extend_from_slice(&sample_rate.to_le_bytes());
    buf.extend_from_slice(&(sample_rate * channels as u32 * 2).to_le_bytes()); // nAvgBytesPerSec
    buf.extend_from_slice(&(channels * 2).to_le_bytes()); // nBlockAlign
    buf.extend_from_slice(&16u16.to_le_bytes()); // wBitsPerSample
    buf.extend_from_slice(&34u16.to_le_bytes()); // cbSize
    buf.extend_from_slice(&num_streams.to_le_bytes()); // NumStreams
    buf.extend_from_slice(&channel_mask.to_le_bytes()); // ChannelMask
    buf.extend_from_slice(&0u32.to_le_bytes()); // SamplesEncoded
    buf.extend_from_slice(&bytes_per_block.to_le_bytes()); // BytesPerBlock
    buf.extend_from_slice(&0u32.to_le_bytes()); // PlayBegin
    buf.extend_from_slice(&0u32.to_le_bytes()); // PlayLength
    buf.extend_from_slice(&0u32.to_le_bytes()); // LoopBegin
    buf.extend_from_slice(&0u32.to_le_bytes()); // LoopLength
    buf.push(0); // LoopCount
    buf.push(4); // EncoderVersion (XMA2)
    buf.extend_from_slice(&block_count.to_le_bytes()); // BlockCount

    // data chunk
    buf.extend_from_slice(b"data");
    buf.extend_from_slice(&data_size.to_le_bytes());
    buf.extend_from_slice(xma_bytes);
    buf
}

fn fnv1a_64(bytes: &[u8]) -> u64 {
    let mut h: u64 = 0xcbf29ce484222325;
    for &b in bytes {
        h ^= b as u64;
        h = h.wrapping_mul(0x100000001b3);
    }
    h
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn xma2_wav_header_has_valid_riff_and_xma2_format() {
        let dummy = vec![0u8; XMA_PACKET_SIZE];
        let wav = build_xma2_wav(&dummy, 2, 48_000);
        assert_eq!(&wav[0..4], b"RIFF");
        assert_eq!(&wav[8..12], b"WAVE");
        assert_eq!(&wav[12..16], b"fmt ");
        assert_eq!(u16::from_le_bytes([wav[20], wav[21]]), 0x0166);
        assert_eq!(u16::from_le_bytes([wav[22], wav[23]]), 2);
        assert_eq!(u32::from_le_bytes([wav[24], wav[25], wav[26], wav[27]]), 48_000);
        assert_eq!(&wav[72..76], b"data");
        assert_eq!(wav.len(), 80 + XMA_PACKET_SIZE);
    }
}
