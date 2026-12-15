use crate::probe::Probe;
use anyhow::Result;
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

/// A half-open byte range [start, end) that still needs downloading.
#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct Seg {
    pub id: u64,
    pub start: u64,
    pub end: u64,
}

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct Sidecar {
    pub version: u32,
    pub url: String,
    pub total: u64,
    pub etag: Option<String>,
    pub last_modified: Option<String>,
    /// Bytes written so far (informational; recomputed on load).
    pub done: u64,
    /// Ranges not yet started.
    pub segments: Vec<Seg>,
    /// Ranges currently in progress; `start` advanced as bytes land.
    #[serde(default)]
    pub inflight: Vec<Seg>,
}

pub fn matches(s: &Sidecar, p: &Probe) -> bool {
    s.version == 1
        && s.url == p.url
        && s.total == p.total
        && s.etag == p.etag
        && s.last_modified == p.last_modified
}

pub fn load(path: &Path) -> Result<Option<Sidecar>> {
    if !path.exists() {
        return Ok(None);
    }
    let data = std::fs::read(path)?;
    let s: Sidecar = serde_json::from_slice(&data)?;
    Ok(Some(s))
}

/// Write the sidecar atomically: temp file then rename over the target.
/// The temp name is unique per call so a late/overlapping save can never
/// interleave with another one, and the data is fsynced before the rename so a
/// power cut cannot leave a truncated sidecar behind.
pub fn save(path: &Path, s: &Sidecar) -> Result<()> {
    use std::io::Write;
    use std::sync::atomic::{AtomicU64, Ordering};
    static SEQ: AtomicU64 = AtomicU64::new(0);
    let seq = SEQ.fetch_add(1, Ordering::Relaxed);
    let mut tmp_os = path.as_os_str().to_owned();
    tmp_os.push(format!(".tmp.{}.{}", std::process::id(), seq));
    let tmp = PathBuf::from(tmp_os);
    let data = serde_json::to_vec_pretty(s)?;
    {
        let mut f = std::fs::File::create(&tmp)?;
        f.write_all(&data)?;
        f.sync_all()?;
    }
    std::fs::rename(&tmp, path)?;
    Ok(())
}
