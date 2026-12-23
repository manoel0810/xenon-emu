//! Versioned on-disk shader & PSO cache for `WgpuBackend` (Phase 4).
//!
//! Stores translated WGSL shader modules and observed `PipelineKey`s in a compact,
//! self-contained binary file (`xenon_shader_cache.bin`) keyed by translator version.
//! On subsequent runs, `WgpuBackend` pre-warms cached shader modules and render pipelines
//! at startup to eliminate runtime compilation stutter while safely invalidating whenever
//! the translator version changes.

use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};

use crate::gpu::ucode::ShaderType;

const CACHE_MAGIC: &[u8; 4] = b"XNSC";
const CACHE_FORMAT_VERSION: u32 = 1;
/// Bump whenever `wgsl.rs` or `PipelineKey` layout semantics change to invalidate stale caches.
pub const TRANSLATOR_VERSION: u32 = 5;
const CACHE_FILENAME: &str = "xenon_shader_cache.bin";

/// Serializable representation of `PipelineKey` stored on disk for startup PSO warm-up.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct CachedPipelineKey {
    pub vs_hash: u64,
    pub ps_hash: u64,
    pub interp_count: u8,
    pub blend_control: u32,
    pub color_mask: u8,
    pub depth_control: u32,
    pub stencil_masks: u16,
    pub cull_face_bits: u8,
    pub depth_only: bool,
    pub uses_memexport: bool,
}

/// Key for a cached WGSL module: `(stage_byte, ucode_hash, interp_count)`.
pub type ShaderDiskKey = (u8, u64, u8);

/// In-memory + on-disk shader/PSO cache.
#[derive(Debug)]
pub struct ShaderDiskCache {
    path: PathBuf,
    translator_version: u32,
    pub shaders: HashMap<ShaderDiskKey, String>,
    pub pipelines: Vec<CachedPipelineKey>,
    pipeline_set: HashSet<CachedPipelineKey>,
    dirty: bool,
}

impl ShaderDiskCache {
    /// Opens (or initializes) a cache inside `dir` using the current `TRANSLATOR_VERSION`.
    pub fn open(dir: &Path) -> Self {
        Self::open_with_version(dir, TRANSLATOR_VERSION)
    }

    /// Opens a cache with an explicit translator version (used in unit tests to verify invalidation).
    pub fn open_with_version(dir: &Path, translator_version: u32) -> Self {
        let path = dir.join(CACHE_FILENAME);
        let mut cache = Self {
            path,
            translator_version,
            shaders: HashMap::new(),
            pipelines: Vec::new(),
            pipeline_set: HashSet::new(),
            dirty: false,
        };
        if let Ok(bytes) = fs::read(&cache.path) {
            let _ = cache.decode(&bytes);
        }
        cache
    }

    #[inline]
    pub fn stage_byte(stage: ShaderType) -> u8 {
        match stage {
            ShaderType::Vertex => 0,
            ShaderType::Pixel => 1,
        }
    }

    #[inline]
    pub fn byte_to_stage(b: u8) -> Option<ShaderType> {
        match b {
            0 => Some(ShaderType::Vertex),
            1 => Some(ShaderType::Pixel),
            _ => None,
        }
    }

    pub fn get_wgsl(&self, stage: ShaderType, hash: u64, interp_count: usize) -> Option<&str> {
        let key = (Self::stage_byte(stage), hash, interp_count as u8);
        self.shaders.get(&key).map(String::as_str)
    }

    pub fn insert_wgsl(&mut self, stage: ShaderType, hash: u64, interp_count: usize, wgsl: String) {
        let key = (Self::stage_byte(stage), hash, interp_count as u8);
        if self.shaders.get(&key).map(String::as_str) != Some(wgsl.as_str()) {
            self.shaders.insert(key, wgsl);
            self.dirty = true;
        }
    }

    pub fn insert_pipeline(&mut self, pso: CachedPipelineKey) {
        if self.pipeline_set.insert(pso) {
            self.pipelines.push(pso);
            self.dirty = true;
        }
    }

    pub fn is_dirty(&self) -> bool {
        self.dirty
    }

    /// Persists the cache atomically (`*.tmp` -> rename) if modified. Returns number of entries written.
    pub fn flush(&mut self) -> Result<usize, String> {
        if !self.dirty {
            return Ok(0);
        }
        if let Some(parent) = self.path.parent() {
            fs::create_dir_all(parent).map_err(|e| format!("create cache dir: {e}"))?;
        }
        let encoded = self.encode();
        let tmp_path = self.path.with_extension("bin.tmp");
        fs::write(&tmp_path, &encoded).map_err(|e| format!("write temp cache: {e}"))?;
        if let Err(e) = fs::rename(&tmp_path, &self.path) {
            // Fallback on Windows if destination exists and rename fails
            let _ = fs::remove_file(&self.path);
            fs::rename(&tmp_path, &self.path).map_err(|_| format!("rename cache: {e}"))?;
        }
        self.dirty = false;
        Ok(self.shaders.len() + self.pipelines.len())
    }

    fn encode(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(4096);
        out.extend_from_slice(CACHE_MAGIC);
        out.extend_from_slice(&CACHE_FORMAT_VERSION.to_le_bytes());
        out.extend_from_slice(&self.translator_version.to_le_bytes());

        // Shaders
        out.extend_from_slice(&(self.shaders.len() as u32).to_le_bytes());
        let mut sorted_shaders: Vec<(&ShaderDiskKey, &String)> = self.shaders.iter().collect();
        sorted_shaders.sort_by_key(|(k, _)| *k);
        for (&(stage, hash, interp), wgsl) in sorted_shaders {
            out.push(stage);
            out.push(interp);
            out.extend_from_slice(&hash.to_le_bytes());
            let bytes = wgsl.as_bytes();
            out.extend_from_slice(&(bytes.len() as u32).to_le_bytes());
            out.extend_from_slice(bytes);
        }

        // Pipelines
        out.extend_from_slice(&(self.pipelines.len() as u32).to_le_bytes());
        for p in &self.pipelines {
            out.extend_from_slice(&p.vs_hash.to_le_bytes());
            out.extend_from_slice(&p.ps_hash.to_le_bytes());
            out.push(p.interp_count);
            out.extend_from_slice(&p.blend_control.to_le_bytes());
            out.push(p.color_mask);
            out.extend_from_slice(&p.depth_control.to_le_bytes());
            out.extend_from_slice(&p.stencil_masks.to_le_bytes());
            out.push(p.cull_face_bits);
            out.push(u8::from(p.depth_only));
            out.push(u8::from(p.uses_memexport));
        }
        out
    }

    fn decode(&mut self, data: &[u8]) -> Result<(), ()> {
        let mut pos = 0usize;
        let read_exact = |p: &mut usize, n: usize| -> Result<&[u8], ()> {
            let end = p.checked_add(n).ok_or(())?;
            if end > data.len() {
                return Err(());
            }
            let slice = &data[*p..end];
            *p = end;
            Ok(slice)
        };
        let read_u8 = |p: &mut usize| -> Result<u8, ()> { Ok(read_exact(p, 1)?[0]) };
        let read_u16 = |p: &mut usize| -> Result<u16, ()> {
            let b = read_exact(p, 2)?;
            Ok(u16::from_le_bytes([b[0], b[1]]))
        };
        let read_u32 = |p: &mut usize| -> Result<u32, ()> {
            let b = read_exact(p, 4)?;
            Ok(u32::from_le_bytes([b[0], b[1], b[2], b[3]]))
        };
        let read_u64 = |p: &mut usize| -> Result<u64, ()> {
            let b = read_exact(p, 8)?;
            Ok(u64::from_le_bytes([b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7]]))
        };

        if read_exact(&mut pos, 4)? != CACHE_MAGIC {
            return Err(());
        }
        if read_u32(&mut pos)? != CACHE_FORMAT_VERSION {
            return Err(());
        }
        if read_u32(&mut pos)? != self.translator_version {
            return Err(());
        }

        let shader_count = read_u32(&mut pos)? as usize;
        if shader_count > 65_536 {
            return Err(());
        }
        let mut shaders = HashMap::with_capacity(shader_count);
        for _ in 0..shader_count {
            let stage = read_u8(&mut pos)?;
            let interp = read_u8(&mut pos)?;
            let hash = read_u64(&mut pos)?;
            let len = read_u32(&mut pos)? as usize;
            if len > 4 * 1024 * 1024 {
                return Err(());
            }
            let wgsl_bytes = read_exact(&mut pos, len)?;
            let wgsl = std::str::from_utf8(wgsl_bytes).map_err(|_| ())?.to_string();
            shaders.insert((stage, hash, interp), wgsl);
        }

        let pso_count = read_u32(&mut pos)? as usize;
        if pso_count > 65_536 {
            return Err(());
        }
        let mut pipelines = Vec::with_capacity(pso_count);
        let mut pipeline_set = HashSet::with_capacity(pso_count);
        for _ in 0..pso_count {
            let pso = CachedPipelineKey {
                vs_hash: read_u64(&mut pos)?,
                ps_hash: read_u64(&mut pos)?,
                interp_count: read_u8(&mut pos)?,
                blend_control: read_u32(&mut pos)?,
                color_mask: read_u8(&mut pos)?,
                depth_control: read_u32(&mut pos)?,
                stencil_masks: read_u16(&mut pos)?,
                cull_face_bits: read_u8(&mut pos)?,
                depth_only: read_u8(&mut pos)? != 0,
                uses_memexport: read_u8(&mut pos)? != 0,
            };
            if pipeline_set.insert(pso) {
                pipelines.push(pso);
            }
        }

        self.shaders = shaders;
        self.pipelines = pipelines;
        self.pipeline_set = pipeline_set;
        self.dirty = false;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn disk_cache_roundtrip_and_version_invalidation() {
        let tmp = std::env::temp_dir().join(format!(
            "xenon_emu_disk_cache_test_{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&tmp);

        let pso = CachedPipelineKey {
            vs_hash: 0x1111_2222_3333_4444,
            ps_hash: 0x5555_6666_7777_8888,
            interp_count: 2,
            blend_control: 0x0701_0706,
            color_mask: 0x0F,
            depth_control: 0x0070_0734,
            stencil_masks: 0xFFFF,
            cull_face_bits: 0,
            depth_only: false,
            uses_memexport: false,
        };

        {
            let mut c = ShaderDiskCache::open(&tmp);
            assert!(c.shaders.is_empty());
            c.insert_wgsl(ShaderType::Vertex, pso.vs_hash, 2, "@vertex fn vs_main() {}".into());
            c.insert_wgsl(ShaderType::Pixel, pso.ps_hash, 2, "@fragment fn fs_main() {}".into());
            c.insert_pipeline(pso);
            assert!(c.is_dirty());
            let written = c.flush().unwrap();
            assert_eq!(written, 3);
            assert!(!c.is_dirty());
        }

        // Reload with matching version: all entries preserved
        {
            let c = ShaderDiskCache::open(&tmp);
            assert_eq!(
                c.get_wgsl(ShaderType::Vertex, pso.vs_hash, 2),
                Some("@vertex fn vs_main() {}")
            );
            assert_eq!(
                c.get_wgsl(ShaderType::Pixel, pso.ps_hash, 2),
                Some("@fragment fn fs_main() {}")
            );
            assert_eq!(c.pipelines, vec![pso]);
        }

        // Reload with bumped translator version: invalidated cleanly
        {
            let c = ShaderDiskCache::open_with_version(&tmp, TRANSLATOR_VERSION + 1);
            assert!(c.shaders.is_empty());
            assert!(c.pipelines.is_empty());
        }

        let _ = fs::remove_dir_all(&tmp);
    }
}
