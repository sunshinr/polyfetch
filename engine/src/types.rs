//! Public shared types for the PolyFetch download engine.

use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::PathBuf;
use thiserror::Error;

/// Stable identifier of a download task (opaque string).
pub type TaskId = String;

/// Sentinel used for open-ended (unknown-length) single-stream chunks:
/// `end == OPEN_END` means "until EOF".
pub const OPEN_END: u64 = u64::MAX - 1;

/// All engine failures, classified so the scheduler / IPC layer can react.
///
/// Message contract for [`EngineError::Network`] (user-visible layer, see
/// `netclassify` + docs/ARCHITECTURE.md §9):
/// - reqwest transport errors are classified into Chinese text
///   (`连接失败（目标不可达）` / `请求超时` / `响应解析失败`) with the deepest
///   io error of the source chain appended as detail; unknown kinds keep the
///   previous plain-reqwest format;
/// - when the final URL host belongs to the restricted domains
///   (huggingface.co / hf.co / their subdomains, incl. cdn-lfs.huggingface.co),
///   a proxy-setup hint is appended to the message (netclassify::RESTRICTED_HINT).
#[derive(Debug, Error)]
pub enum EngineError {
    #[error("network error: {0}")]
    Network(String),
    #[error("http error: {0}")]
    Http(#[from] reqwest::Error),
    #[error("io error: {0}")]
    Io(#[from] std::io::Error),
    #[error("resource changed since the recorded session: expected {expected}, actual {actual}")]
    ResourceChanged {
        expected: String,
        actual: String,
    },
    #[error("task not found: {0}")]
    TaskNotFound(TaskId),
    #[error("invalid state: {0}")]
    InvalidState(String),
    #[error("serialization error: {0}")]
    Json(#[from] serde_json::Error),
    #[error("unrecoverable: {0}")]
    Unrecoverable(String),
    /// A required external tool (yt-dlp / ffmpeg) was not found — neither at
    /// the configured path, on `PATH`, nor in the standard WinGet locations.
    #[error("required tool not found: {0}")]
    ToolMissing(String),
}

/// Result of the pre-download probe (probe.rs).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProbeResult {
    /// URL after following redirects; workers download from here.
    pub final_url: String,
    /// Total resource size, `None` when the server does not report it.
    pub content_length: Option<u64>,
    /// Server honors `Range` requests (verified, not just advertised).
    pub supports_range: bool,
    pub etag: Option<String>,
    pub last_modified: Option<String>,
    /// Sanitized Windows-safe file name.
    pub filename: String,
    pub content_type: Option<String>,
}

/// Byte interval of one download segment.
///
/// **Interval convention (closed interval):** `start` is the first byte offset
/// and `end` is the **last** byte offset, both inclusive — the HTTP wire
/// equivalent of `Range: bytes={start + done_bytes}-{end}`.
/// `done_bytes` counts bytes already written for this chunk, so the next byte
/// to fetch is `start + done_bytes` and the chunk is complete when
/// `done_bytes == end - start + 1` (see [`Chunk::len`]).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Chunk {
    pub start: u64,
    pub end: u64,
    pub done_bytes: u64,
    pub status: ChunkStatus,
}

impl Chunk {
    /// Total byte count of this chunk (closed interval), 0 only if `end < start`.
    pub fn len(&self) -> u64 {
        if self.end < self.start {
            0
        } else {
            self.end - self.start + 1
        }
    }

    pub fn remaining(&self) -> u64 {
        self.len().saturating_sub(self.done_bytes)
    }

    /// True for the open-ended single-stream chunk (`end == OPEN_END`).
    pub fn is_open_ended(&self) -> bool {
        self.end == OPEN_END
    }

    /// Ledger-level completion: bounded chunk whose bytes are all accounted for.
    pub fn is_done(&self) -> bool {
        self.status == ChunkStatus::Done
            || (!self.is_open_ended() && self.done_bytes >= self.len())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ChunkStatus {
    /// Awaiting dispatch.
    Pending,
    /// Currently held by a worker.
    Running,
    /// Fully written.
    Done,
    /// Last attempt failed; `retry_count` counts used retries.
    Failed { retry_count: u32 },
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TaskStatus {
    Probing,
    /// Queued behind the global concurrency gate: the engine already accepted
    /// the task (probed, file pre-allocated, sidecar written) but the global
    /// `max_concurrent_tasks` budget is exhausted. The dispatcher starts it as
    /// soon as a running task reaches a terminal state, is paused or cancelled.
    /// (`Paused` is user-initiated; `Waiting` is engine-initiated.)
    Waiting,
    Downloading,
    Paused,
    Completed,
    Failed(String),
    Cancelled,
}

/// Aggregated snapshot broadcast every 500 ms by the scheduler.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TaskProgress {
    pub task_id: TaskId,
    pub total: Option<u64>,
    pub downloaded: u64,
    pub speed_bps: f64,
    pub status: TaskStatus,
    /// Chunk ledger summary (grows when the scheduler tail-splits chunks).
    pub chunks: Vec<Chunk>,
}

/// Creation options for a download task.
///
/// Serialized on the wire with camelCase keys and `#[serde(default)]`, so an
/// empty/absent object resolves to the engine defaults (`{}` is valid).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct TaskOptions {
    /// Parallel connections for a ranged download (clamped to 1..=64).
    /// `None` = engine default ([`crate::chunker::DEFAULT_MAX_CONNECTIONS`], 8).
    pub max_connections: Option<usize>,
    /// Below this size a chunk is not split further (bytes).
    pub min_chunk_size: u64,
    /// Exponential back-off base for chunk retries (first retry waits this long).
    pub retry_base_backoff_ms: u64,
    /// Per-task speed limit in bytes/second (token bucket shared by all
    /// workers of the task). `None` or `0` = unlimited.
    pub speed_limit_bps: Option<u64>,
    /// Proxy URL for this task, `http://` / `https://` / `socks5://` /
    /// `socks5h://` (reqwest intercepts all protocols). `None` = fall back to
    /// the engine's `default_proxy`, itself `None` = direct connection.
    pub proxy: Option<String>,
    /// Custom HTTP request headers applied **at the request level** to this
    /// task's probe and download requests (e.g. `Referer` / `User-Agent` /
    /// `Cookie` — video-site direct links usually 403 without them).
    /// Request-level values replace client-level defaults (such as the
    /// engine `User-Agent`); combinable with `proxy`. Invalid header
    /// names/values are rejected when the task is created.
    pub headers: BTreeMap<String, String>,
}

impl Default for TaskOptions {
    fn default() -> Self {
        Self {
            max_connections: None,
            min_chunk_size: 4 * 1024 * 1024,
            retry_base_backoff_ms: 500,
            speed_limit_bps: None,
            proxy: None,
            headers: BTreeMap::new(),
        }
    }
}

impl TaskOptions {
    /// Effective connection count used for chunk planning (None → 8).
    pub fn effective_max_connections(&self) -> usize {
        self.max_connections
            .unwrap_or(crate::chunker::DEFAULT_MAX_CONNECTIONS)
    }
}

/// Process-wide engine configuration (global budget shared by every task of
/// one [`crate::EngineHandle`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EngineConfig {
    /// Aggregate speed limit in bytes/second enforced by a second-level token
    /// bucket shared by **all** tasks. `None` or `0` = unlimited.
    pub global_speed_limit_bps: Option<u64>,
    /// Maximum number of tasks that download simultaneously; extras queue in
    /// `TaskStatus::Waiting` (FIFO) until a slot frees up.
    pub max_concurrent_tasks: usize,
    /// Default proxy applied to tasks whose `TaskOptions::proxy` is `None`.
    pub default_proxy: Option<String>,
    /// Explicit path to the yt-dlp executable used by the media pipeline
    /// ([`crate::media`]). `None` = search `PATH`, then the standard WinGet
    /// install locations. A configured path that does not exist is a hard
    /// error (`EngineError::ToolMissing`), not a silent fallback.
    pub media_yt_dlp_path: Option<PathBuf>,
    /// Explicit path to the ffmpeg executable used by the media pipeline.
    /// Same resolution rule as [`Self::media_yt_dlp_path`].
    pub media_ffmpeg_path: Option<PathBuf>,
}

impl Default for EngineConfig {
    fn default() -> Self {
        Self {
            global_speed_limit_bps: None,
            max_concurrent_tasks: 3,
            default_proxy: None,
            media_yt_dlp_path: None,
            media_ffmpeg_path: None,
        }
    }
}
