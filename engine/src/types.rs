//! Public shared types for the PolyFetch download engine.

use serde::{Deserialize, Serialize};
use thiserror::Error;

/// Stable identifier of a download task (opaque string).
pub type TaskId = String;

/// Sentinel used for open-ended (unknown-length) single-stream chunks:
/// `end == OPEN_END` means "until EOF".
pub const OPEN_END: u64 = u64::MAX - 1;

/// All engine failures, classified so the scheduler / IPC layer can react.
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
#[derive(Debug, Clone)]
pub struct TaskOptions {
    /// Parallel connections for a ranged download (clamped to 1..=64).
    pub max_connections: usize,
    /// Below this size a chunk is not split further (bytes).
    pub min_chunk_size: u64,
    /// Exponential back-off base for chunk retries (first retry waits this long).
    pub retry_base_backoff_ms: u64,
}

impl Default for TaskOptions {
    fn default() -> Self {
        Self {
            max_connections: 8,
            min_chunk_size: 4 * 1024 * 1024,
            retry_base_backoff_ms: 500,
        }
    }
}
