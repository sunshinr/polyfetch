//! Resumable-download state persistence: task metadata + chunk ledger.
//!
//! Layout: `<download_file>.pfmeta` (JSON sidecar, same directory as the
//! download). Writes are atomic: serialize → `<download_file>.pfmeta.tmp` →
//! fsync → rename. Crash recovery reads the sidecar; a resumed session must
//! pass `check_consistency` against a fresh probe (ETag / Last-Modified /
//! total length) or the resource is reported as changed.

use crate::types::{Chunk, ChunkStatus, EngineError, ProbeResult, TaskOptions};
use serde::{Deserialize, Serialize};
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

/// Serialize-friendly mirror of [`Chunk`] (closed interval `[start, end]`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PersistChunk {
    pub start: u64,
    pub end: u64,
    pub done: u64,
    pub status: ChunkStatus,
}

impl From<&Chunk> for PersistChunk {
    fn from(c: &Chunk) -> Self {
        Self {
            start: c.start,
            end: c.end,
            done: c.done_bytes,
            status: c.status,
        }
    }
}

impl From<&PersistChunk> for Chunk {
    fn from(pc: &PersistChunk) -> Self {
        Chunk {
            start: pc.start,
            end: pc.end,
            done_bytes: pc.done,
            status: pc.status,
        }
    }
}

/// Complete resumable task state.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TaskMeta {
    /// Original URL the task was created with.
    pub url: String,
    /// Final URL after redirects (workers use this).
    pub final_url: String,
    pub etag: Option<String>,
    pub last_modified: Option<String>,
    /// Total resource size; `None` for unknown-length single streams.
    pub total: Option<u64>,
    pub filename: String,
    /// Absolute path of the (partial) download file.
    pub save_path: String,
    /// Creation timestamp, seconds since the Unix epoch.
    pub created_at: u64,
    /// True when the plan is a single open-ended stream.
    pub single_stream: bool,
    /// Snapshot of the creation options (connections / per-task speed limit /
    /// proxy). `#[serde(default)]` keeps sidecars written by older versions
    /// loadable; `resume_from_meta` rebuilds the run from this snapshot.
    #[serde(default)]
    pub options: TaskOptions,
    pub chunks: Vec<PersistChunk>,
}

impl TaskMeta {
    /// `<download_file>.pfmeta` next to the download file.
    pub fn meta_path_for(download_path: &Path) -> PathBuf {
        let mut os = download_path.as_os_str().to_os_string();
        os.push(".pfmeta");
        PathBuf::from(os)
    }

    /// Atomic-write staging path: `<download_file>.pfmeta.tmp`.
    pub fn tmp_path_for(meta_path: &Path) -> PathBuf {
        let mut os = meta_path.as_os_str().to_os_string();
        os.push(".tmp");
        PathBuf::from(os)
    }

    /// Serialize → tmp file → fsync → rename (atomic on the same volume).
    pub fn save(&self, meta_path: &Path) -> Result<(), EngineError> {
        let tmp = Self::tmp_path_for(meta_path);
        let json = serde_json::to_string_pretty(self)?;
        if let Some(parent) = tmp.parent() {
            std::fs::create_dir_all(parent)?;
        }
        {
            let mut f = std::fs::File::create(&tmp)?;
            f.write_all(json.as_bytes())?;
            f.sync_all()?;
        }
        std::fs::rename(&tmp, meta_path)?;
        Ok(())
    }

    pub fn load(meta_path: &Path) -> Result<TaskMeta, EngineError> {
        let s = std::fs::read_to_string(meta_path)?;
        Ok(serde_json::from_str(&s)?)
    }

    pub fn now_epoch() -> u64 {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0)
    }
}

/// Compare recorded metadata against a fresh probe; any mismatch means the
/// remote resource changed and a resume would corrupt the file.
pub fn check_consistency(meta: &TaskMeta, probe: &ProbeResult) -> Result<(), EngineError> {
    if let (Some(a), Some(b)) = (&meta.etag, &probe.etag) {
        if a != b {
            return Err(EngineError::ResourceChanged {
                expected: format!("etag {a}"),
                actual: format!("etag {b}"),
            });
        }
    }
    if let (Some(a), Some(b)) = (&meta.last_modified, &probe.last_modified) {
        if a != b {
            return Err(EngineError::ResourceChanged {
                expected: format!("last-modified {a}"),
                actual: format!("last-modified {b}"),
            });
        }
    }
    if let (Some(a), Some(b)) = (meta.total, probe.content_length) {
        if a != b {
            return Err(EngineError::ResourceChanged {
                expected: format!("content-length {a}"),
                actual: format!("content-length {b}"),
            });
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::OPEN_END;

    fn sample_meta() -> TaskMeta {
        TaskMeta {
            url: "http://test/file.bin".into(),
            final_url: "http://cdn.test/file.bin".into(),
            etag: Some("\"abc\"".into()),
            last_modified: Some("Wed, 21 Oct 2026 07:28:00 GMT".into()),
            total: Some(1000),
            filename: "file.bin".into(),
            save_path: "/tmp/file.bin".into(),
            created_at: 1_800_000_000,
            single_stream: false,
            options: TaskOptions::default(),
            chunks: vec![
                PersistChunk { start: 0, end: 499, done: 250, status: ChunkStatus::Running },
                PersistChunk { start: 500, end: 999, done: 0, status: ChunkStatus::Pending },
            ],
        }
    }

    #[test]
    fn save_load_roundtrip() {
        let dir = tempfile::tempdir().unwrap();
        let meta_path = dir.path().join("file.bin.pfmeta");
        let meta = sample_meta();
        meta.save(&meta_path).unwrap();
        let loaded = TaskMeta::load(&meta_path).unwrap();
        assert_eq!(loaded, meta);
    }

    #[test]
    fn save_is_atomic_no_tmp_left_behind() {
        let dir = tempfile::tempdir().unwrap();
        let meta_path = dir.path().join("file.bin.pfmeta");
        sample_meta().save(&meta_path).unwrap();
        let tmp = TaskMeta::tmp_path_for(&meta_path);
        assert!(!tmp.exists(), "staging file must be renamed away");
        assert!(meta_path.exists());
    }

    #[test]
    fn save_overwrites_previous_state() {
        let dir = tempfile::tempdir().unwrap();
        let meta_path = dir.path().join("file.bin.pfmeta");
        let mut meta = sample_meta();
        meta.save(&meta_path).unwrap();
        meta.chunks[0].done = 499;
        meta.chunks[0].status = ChunkStatus::Done;
        meta.save(&meta_path).unwrap();
        let loaded = TaskMeta::load(&meta_path).unwrap();
        assert_eq!(loaded.chunks[0].done, 499);
        assert_eq!(loaded.chunks[0].status, ChunkStatus::Done);
    }

    #[test]
    fn meta_path_convention() {
        let p = TaskMeta::meta_path_for(Path::new("/x/y/file.bin"));
        assert_eq!(p, PathBuf::from("/x/y/file.bin.pfmeta"));
        let t = TaskMeta::tmp_path_for(&p);
        assert_eq!(t, PathBuf::from("/x/y/file.bin.pfmeta.tmp"));
    }

    #[test]
    fn chunk_conversion_preserves_open_end() {
        let chunk = Chunk { start: 0, end: OPEN_END, done_bytes: 42, status: ChunkStatus::Running };
        let pc = PersistChunk::from(&chunk);
        let back = Chunk::from(&pc);
        assert_eq!(back, chunk);
    }

    #[test]
    fn options_snapshot_roundtrip_including_proxy() {
        let dir = tempfile::tempdir().unwrap();
        let meta_path = dir.path().join("file.bin.pfmeta");
        let mut meta = sample_meta();
        meta.options = TaskOptions {
            max_connections: Some(16),
            min_chunk_size: 262_144,
            retry_base_backoff_ms: 77,
            speed_limit_bps: Some(987_654),
            proxy: Some("socks5://127.0.0.1:1080".into()),
            headers: std::collections::BTreeMap::from([
                ("Referer".to_string(), "http://page.test/v".to_string()),
                ("User-Agent".to_string(), "PfSnapshot/1".to_string()),
            ]),
        };
        meta.save(&meta_path).unwrap();
        let loaded = TaskMeta::load(&meta_path).unwrap();
        assert_eq!(loaded.options, meta.options);

        // Backward compatibility: a sidecar without the options field still
        // loads (defaults applied by serde).
        let legacy = r#"{
            "url": "http://test/file.bin",
            "final_url": "http://cdn.test/file.bin",
            "etag": null,
            "last_modified": null,
            "total": 1000,
            "filename": "file.bin",
            "save_path": "/tmp/file.bin",
            "created_at": 1,
            "single_stream": false,
            "chunks": []
        }"#;
        std::fs::write(&meta_path, legacy).unwrap();
        let old = TaskMeta::load(&meta_path).unwrap();
        assert_eq!(old.options, TaskOptions::default());
    }

    #[test]
    fn consistency_passes_on_match() {
        let meta = sample_meta();
        let probe = ProbeResult {
            final_url: "http://cdn.test/file.bin".into(),
            content_length: Some(1000),
            supports_range: true,
            etag: Some("\"abc\"".into()),
            last_modified: Some("Wed, 21 Oct 2026 07:28:00 GMT".into()),
            filename: "file.bin".into(),
            content_type: None,
        };
        assert!(check_consistency(&meta, &probe).is_ok());
    }

    #[test]
    fn consistency_flags_etag_change() {
        let meta = sample_meta();
        let probe = ProbeResult {
            etag: Some("\"changed\"".into()),
            content_length: Some(1000),
            ..probe_fixture()
        };
        let err = check_consistency(&meta, &probe).unwrap_err();
        assert!(matches!(err, EngineError::ResourceChanged { .. }));
    }

    #[test]
    fn consistency_flags_length_change() {
        let meta = sample_meta();
        let probe = ProbeResult {
            content_length: Some(999),
            ..probe_fixture()
        };
        assert!(check_consistency(&meta, &probe).is_err());
    }

    #[test]
    fn consistency_ignores_missing_validators() {
        let mut meta = sample_meta();
        meta.etag = None;
        meta.last_modified = None;
        let probe = ProbeResult { etag: None, last_modified: None, ..probe_fixture() };
        assert!(check_consistency(&meta, &probe).is_ok());
    }

    fn probe_fixture() -> ProbeResult {
        ProbeResult {
            final_url: "http://cdn.test/file.bin".into(),
            content_length: Some(1000),
            supports_range: true,
            etag: Some("\"abc\"".into()),
            last_modified: Some("Wed, 21 Oct 2026 07:28:00 GMT".into()),
            filename: "file.bin".into(),
            content_type: None,
        }
    }
}
