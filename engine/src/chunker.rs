//! Chunk planning: turn a `ProbeResult` into the initial download plan.
//!
//! Rules:
//! - Range unsupported, length unknown, or zero-length resource → a single
//!   open-ended chunk downloaded as one stream (`end == OPEN_END`).
//! - Known length + range support → `segments = min(max_connections,
//!   ceil(size / min_chunk_size))` equal-sized closed intervals covering
//!   `[0, size-1]` seamlessly.

use crate::types::{Chunk, ChunkStatus, ProbeResult, OPEN_END};
use serde::{Deserialize, Serialize};

pub const DEFAULT_MAX_CONNECTIONS: usize = 8;
pub const MAX_CONNECTIONS_CAP: usize = 64;
pub const DEFAULT_MIN_CHUNK_SIZE: u64 = 4 * 1024 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PlanMode {
    /// Multiple workers, one per chunk, random-access writes via seek.
    Parallel,
    /// One worker appending sequentially (no usable Range support).
    SingleStream,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChunkPlan {
    pub mode: PlanMode,
    pub chunks: Vec<Chunk>,
}

#[derive(Debug, Clone)]
pub struct ChunkerConfig {
    /// Parallel connections for a ranged download (clamped to 1..=64).
    pub max_connections: usize,
    /// Segments smaller than this are not created (bytes).
    pub min_chunk_size: u64,
}

impl Default for ChunkerConfig {
    fn default() -> Self {
        Self {
            max_connections: DEFAULT_MAX_CONNECTIONS,
            min_chunk_size: DEFAULT_MIN_CHUNK_SIZE,
        }
    }
}

impl ChunkerConfig {
    pub fn new(max_connections: usize, min_chunk_size: u64) -> Self {
        Self {
            max_connections: max_connections.clamp(1, MAX_CONNECTIONS_CAP),
            min_chunk_size: min_chunk_size.max(1),
        }
    }
}

/// Build the initial chunk plan for a probed resource.
pub fn plan(probe: &ProbeResult, cfg: &ChunkerConfig) -> ChunkPlan {
    match probe.content_length {
        Some(size) if probe.supports_range && size > 0 => {
            let segments = size.div_ceil(cfg.min_chunk_size);
            let n = segments.min(cfg.max_connections as u64).max(1);
            let base = size / n;
            let rem = size % n;
            let mut chunks = Vec::with_capacity(n as usize);
            let mut offset = 0u64;
            for i in 0..n {
                let len = base + if i < rem { 1 } else { 0 };
                chunks.push(Chunk {
                    start: offset,
                    end: offset + len - 1,
                    done_bytes: 0,
                    status: ChunkStatus::Pending,
                });
                offset += len;
            }
            debug_assert_eq!(offset, size);
            ChunkPlan {
                mode: PlanMode::Parallel,
                chunks,
            }
        }
        // Unknown length, no range support, or empty resource: single stream
        // reading until EOF. For an empty resource the server answers with an
        // empty body and the worker completes immediately.
        _ => ChunkPlan {
            mode: PlanMode::SingleStream,
            chunks: vec![Chunk {
                start: 0,
                end: OPEN_END,
                done_bytes: 0,
                status: ChunkStatus::Pending,
            }],
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::OPEN_END;

    fn probe_of(length: Option<u64>, range: bool) -> ProbeResult {
        ProbeResult {
            final_url: "http://test/file".into(),
            content_length: length,
            supports_range: range,
            etag: None,
            last_modified: None,
            filename: "file".into(),
            content_type: None,
        }
    }

    #[test]
    fn small_file_single_segment() {
        let p = plan(&probe_of(Some(8 * 1024 * 1024), true), &ChunkerConfig::default());
        assert_eq!(p.mode, PlanMode::Parallel);
        assert_eq!(p.chunks.len(), 2); // 8 MiB / 4 MiB min chunk
        assert_seamless(&p.chunks, 8 * 1024 * 1024);
    }

    #[test]
    fn huge_file_caps_at_max_connections() {
        let cfg = ChunkerConfig::new(8, 1024 * 1024);
        let p = plan(&probe_of(Some(100 * 1024 * 1024), true), &cfg);
        assert_eq!(p.mode, PlanMode::Parallel);
        assert_eq!(p.chunks.len(), 8); // 100 segments would be possible, capped
        assert_seamless(&p.chunks, 100 * 1024 * 1024);
    }

    #[test]
    fn max_connections_one_gives_single_segment() {
        let cfg = ChunkerConfig::new(1, 1024);
        let p = plan(&probe_of(Some(10 * 1024 * 1024), true), &cfg);
        assert_eq!(p.chunks.len(), 1);
        assert_seamless(&p.chunks, 10 * 1024 * 1024);
    }

    #[test]
    fn uneven_size_distributes_remainder() {
        let cfg = ChunkerConfig::new(4, 1024 * 1024);
        let size = 4 * 1024 * 1024 + 3;
        let p = plan(&probe_of(Some(size), true), &cfg);
        assert_eq!(p.chunks.len(), 4);
        assert_seamless(&p.chunks, size);
    }

    #[test]
    fn no_range_support_downgrades_to_single_stream() {
        let p = plan(&probe_of(Some(100 * 1024 * 1024), false), &ChunkerConfig::default());
        assert_eq!(p.mode, PlanMode::SingleStream);
        assert_eq!(p.chunks.len(), 1);
        assert!(p.chunks[0].is_open_ended());
        assert_eq!(p.chunks[0].start, 0);
    }

    #[test]
    fn unknown_length_single_stream() {
        let p = plan(&probe_of(None, true), &ChunkerConfig::default());
        assert_eq!(p.mode, PlanMode::SingleStream);
        assert_eq!(p.chunks[0].end, OPEN_END);
    }

    #[test]
    fn zero_length_single_stream_eof_immediate() {
        let p = plan(&probe_of(Some(0), true), &ChunkerConfig::default());
        assert_eq!(p.mode, PlanMode::SingleStream);
        assert!(p.chunks[0].is_open_ended());
    }

    #[test]
    fn config_clamps_inputs() {
        let cfg = ChunkerConfig::new(1000, 0);
        assert_eq!(cfg.max_connections, MAX_CONNECTIONS_CAP);
        assert_eq!(cfg.min_chunk_size, 1);
        let cfg = ChunkerConfig::new(0, 1);
        assert_eq!(cfg.max_connections, 1);
    }

    fn assert_seamless(chunks: &[Chunk], total: u64) {
        let mut expected_start = 0u64;
        for c in chunks {
            assert_eq!(c.start, expected_start, "chunks must cover [0, size-1] seamlessly");
            assert!(c.end >= c.start);
            assert_eq!(c.done_bytes, 0);
            assert_eq!(c.status, ChunkStatus::Pending);
            expected_start = c.end + 1;
        }
        assert_eq!(expected_start, total);
    }
}
