//! Task hub: chunk ledger, worker dispatch, dynamic tail-splitting,
//! retry/back-off, persistence triggers and progress broadcasting.
//!
//! ## Concurrency model
//!
//! - The chunk ledger is a `Vec<Chunk>` guarded by a short-critical-section
//!   `std::sync::Mutex` (never held across `.await`).
//! - Workers call [`claim_next_work`], which **atomically** transitions a
//!   chunk `Pending → Running` (or performs a tail-split) inside the same lock
//!   — two workers can never receive overlapping byte ranges.
//! - Pause/finish/cancel operate on a per-run
//!   [`tokio_util::sync::CancellationToken`] (replaced on every resume);
//!   workers poll it between network reads, so in-flight requests are dropped
//!   promptly.
//! - Persistence is centralized: workers only signal a `Notify`; a dedicated
//!   loop saves the sidecar on signal or every 2 s.
//! - Progress aggregates every 500 ms and goes out on a `broadcast` channel.

use crate::chunker::ChunkerConfig;
use crate::persist::{PersistChunk, TaskMeta};
use crate::rate_limit::GlobalLimiter;
use crate::types::{Chunk, ChunkStatus, TaskId, TaskOptions, TaskProgress, TaskStatus};
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::sync::{broadcast, Notify};
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

/// A failed chunk is retried at most this many times before the task fails.
pub(crate) const MAX_RETRIES: u32 = 5;
pub(crate) const WORKER_IDLE_POLL: Duration = Duration::from_millis(150);
pub(crate) const PROGRESS_INTERVAL: Duration = Duration::from_millis(500);
pub(crate) const PERSIST_INTERVAL: Duration = Duration::from_secs(2);

/// Shared per-task state. Everything is cheap-clonable through `Arc`.
pub(crate) struct TaskCore {
    pub id: TaskId,
    pub url: String,
    pub final_url: String,
    pub etag: Option<String>,
    pub last_modified: Option<String>,
    pub total: Option<u64>,
    pub filename: String,
    pub save_path: PathBuf,
    pub meta_path: PathBuf,
    pub created_at: u64,
    pub single_stream: bool,
    pub config: ChunkerConfig,
    /// Full creation-options snapshot (mirrored into `.pfmeta` on every save).
    pub options: TaskOptions,
    pub retry_base_backoff_ms: u64,
    /// HTTP client for this task (built per-task when a proxy is configured).
    pub client: reqwest::Client,
    /// Level-1 rate limiter: bucket shared by this task's workers
    /// (`None` = per-task unlimited).
    pub task_bucket: Option<Arc<crate::rate_limit::TokenBucket>>,
    /// Level-2 rate limiter: engine-wide shared bucket (always present).
    pub global: Arc<GlobalLimiter>,
    /// Global concurrency gate slot; `Some` while the engine owns the task.
    /// Release happens on finalize (terminal state); pause/cancel release via
    /// the engine directly.
    pub slot: Option<Arc<crate::SlotGate>>,
    /// Chunk ledger; short critical sections only.
    pub chunks: Mutex<Vec<Chunk>>,
    /// Retry counts per chunk index. The chunk ledger alone cannot carry the
    /// count across a retry hop: `claim_next_work` flips Pending → Running
    /// (wiping the `Failed { retry_count }` marker), so `handle_outcome` would
    /// read `Running` and reset the counter to 1 forever — a permanently dead
    /// origin would then retry the chunk infinitely instead of failing the
    /// task. The side table is the authoritative counter between attempts;
    /// a resumed task falls back to the sidecar's `Failed { retry_count }`.
    pub retry_counts: Mutex<HashMap<usize, u32>>,
    pub status: Mutex<TaskStatus>,
    /// Token of the *current* run; replaced on every resume.
    pub token: Mutex<CancellationToken>,
    /// Workers signal this to trigger an out-of-band persist.
    pub persist_notify: Notify,
    /// Serializes sidecar writes. `save_meta_now` can be invoked concurrently
    /// (persist loop × pause/finalize/cancel on another thread); without this
    /// lock two saves interleave on the same `.pfmeta.tmp` file and can
    /// produce a corrupt sidecar (valid JSON prefix + trailing bytes) or a
    /// spurious NotFound from the rename.
    pub save_lock: Mutex<()>,
    pub progress_tx: broadcast::Sender<TaskProgress>,
    /// Workers currently holding a work item (claimed but not yet finished).
    pub active_workers: AtomicUsize,
    /// Worker pool size of the current run (0 while paused).
    pub pool_size: AtomicUsize,
    pub last_speed: Mutex<f64>,
}

/// A unit of work handed to one worker.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum WorkItem {
    /// Bounded segment: fetch `bytes={start+done}-{end}`.
    Range { chunk_index: usize, start: u64, end: u64, done: u64 },
    /// Open-ended single stream: fetch from `done` until EOF.
    Stream { chunk_index: usize, done: u64 },
}

impl WorkItem {
    pub fn chunk_index(&self) -> usize {
        match self {
            WorkItem::Range { chunk_index, .. } | WorkItem::Stream { chunk_index, .. } => {
                *chunk_index
            }
        }
    }

    /// Bytes already accounted for when the item was claimed.
    pub fn base_done(&self) -> u64 {
        match self {
            WorkItem::Range { done, .. } | WorkItem::Stream { done, .. } => *done,
        }
    }
}

/// Worker execution result.
#[derive(Debug)]
pub(crate) enum Outcome {
    /// Chunk fully written (possibly narrowed by a tail-split).
    Done,
    /// Stopped because the run token was cancelled (pause/cancel/finalize).
    Cancelled,
    /// Transient failure — back off and retry.
    Retryable(String),
    /// Permanent failure — fail the whole task.
    Fatal(String),
}

pub(crate) fn current_token(core: &TaskCore) -> CancellationToken {
    core.token.lock().unwrap().clone()
}

fn item_for(index: usize, chunk: &Chunk) -> WorkItem {
    if chunk.is_open_ended() {
        WorkItem::Stream { chunk_index: index, done: chunk.done_bytes }
    } else {
        WorkItem::Range { chunk_index: index, start: chunk.start, end: chunk.end, done: chunk.done_bytes }
    }
}

/// Atomically pick the next work item under the ledger lock.
///
/// Order of preference:
/// 1. Any `Pending` chunk → transition to `Running` and hand it out.
/// 2. **Dynamic tail-split**: with an idle worker in the pool and a `Running`
///    chunk whose remaining span is at least `2 × min_chunk_size`, cut a
///    `min_chunk_size`-wide sub-chunk off its tail and hand that out. The
///    ledger mutation and the hand-out happen under the same lock, so no two
///    workers can ever claim overlapping ranges. The `2 ×` threshold keeps at
///    least `min_chunk_size` of slack for the original worker (its in-flight
///    block is ≪ `min_chunk_size`), guaranteeing the cut region has not been
///    written yet.
/// 3. Otherwise `None` (workers idle-poll while the run token is alive).
pub(crate) fn claim_next_work(core: &Arc<TaskCore>) -> Option<WorkItem> {
    let mut chunks = core.chunks.lock().unwrap();

    if let Some(i) = chunks.iter().position(|c| c.status == ChunkStatus::Pending) {
        chunks[i].status = ChunkStatus::Running;
        core.active_workers.fetch_add(1, Ordering::SeqCst);
        return Some(item_for(i, &chunks[i]));
    }

    let idle_worker = core.active_workers.load(Ordering::SeqCst)
        < core.pool_size.load(Ordering::SeqCst);
    if idle_worker && !core.single_stream {
        let min_chunk = core.config.min_chunk_size;
        let mut best: Option<usize> = None;
        for (i, c) in chunks.iter().enumerate() {
            if c.status == ChunkStatus::Running && !c.is_open_ended() && c.remaining() >= 2 * min_chunk
            {
                let better = match best {
                    None => true,
                    Some(b) => chunks[b].remaining() < c.remaining(),
                };
                if better {
                    best = Some(i);
                }
            }
        }
        if let Some(i) = best {
            let take = min_chunk;
            let new_start = chunks[i].end - take + 1;
            let sub = Chunk {
                start: new_start,
                end: chunks[i].end,
                done_bytes: 0,
                status: ChunkStatus::Running,
            };
            let sub_index = chunks.len();
            chunks[i].end = new_start - 1;
            chunks.push(sub);
            core.active_workers.fetch_add(1, Ordering::SeqCst);
            return Some(item_for(sub_index, &chunks[sub_index]));
        }
    }

    None
}

/// Apply a worker outcome to the ledger and drive task-level state.
pub(crate) async fn handle_outcome(core: &Arc<TaskCore>, item: WorkItem, outcome: Outcome) {
    match outcome {
        Outcome::Cancelled => { /* pause/cancel flow settles the ledger */ }
        Outcome::Done => {
            let all_done = {
                let mut chunks = core.chunks.lock().unwrap();
                let c = &mut chunks[item.chunk_index()];
                c.status = ChunkStatus::Done;
                if !c.is_open_ended() {
                    c.done_bytes = c.len();
                }
                chunks.iter().all(|c| c.is_done())
            };
            core.retry_counts
                .lock()
                .unwrap()
                .remove(&item.chunk_index());
            core.persist_notify.notify_one();
            if all_done {
                finalize(core, TaskStatus::Completed);
            }
        }
        Outcome::Retryable(msg) => {
            let exhausted = {
                let mut chunks = core.chunks.lock().unwrap();
                let c = &mut chunks[item.chunk_index()];
                // Claim flipped the marker to Running, so the authoritative
                // count lives in the side table; fall back to the ledger's
                // Failed marker only when the table has no entry (fresh
                // failure of a resumed chunk).
                let mut counts = core.retry_counts.lock().unwrap();
                let retry_count = {
                    let from_ledger = match c.status {
                        ChunkStatus::Failed { retry_count } => retry_count,
                        _ => 0,
                    };
                    counts
                        .get(&item.chunk_index())
                        .copied()
                        .unwrap_or(from_ledger)
                        + 1
                };
                counts.insert(item.chunk_index(), retry_count);
                c.status = ChunkStatus::Failed { retry_count };
                retry_count > MAX_RETRIES
            };
            core.persist_notify.notify_one();
            if exhausted {
                finalize(
                    core,
                    TaskStatus::Failed(format!(
                        "chunk {} exhausted {MAX_RETRIES} retries: {msg}",
                        item.chunk_index()
                    )),
                );
            } else {
                schedule_retry(core.clone(), item.chunk_index());
            }
        }
        Outcome::Fatal(msg) => {
            {
                let mut chunks = core.chunks.lock().unwrap();
                let c = &mut chunks[item.chunk_index()];
                let retry_count = match c.status {
                    ChunkStatus::Failed { retry_count } => retry_count,
                    _ => 0,
                };
                c.status = ChunkStatus::Failed { retry_count };
            }
            finalize(core, TaskStatus::Failed(msg));
        }
    }
}

/// Exponential back-off: `base × 2^(retry_count-1)`, capped at 30 s.
pub(crate) fn backoff_delay(base_ms: u64, retry_count: u32) -> Duration {
    let exp = retry_count.saturating_sub(1).min(20);
    let ms = base_ms
        .saturating_mul(1u64 << exp)
        .min(30_000);
    Duration::from_millis(ms)
}

/// Re-arm a failed chunk as `Pending` after its back-off elapses.
fn schedule_retry(core: Arc<TaskCore>, chunk_index: usize) {
    let retry_count = match core.chunks.lock().unwrap().get(chunk_index).map(|c| c.status) {
        Some(ChunkStatus::Failed { retry_count }) => retry_count,
        _ => return,
    };
    let delay = backoff_delay(core.retry_base_backoff_ms, retry_count);
    tokio::spawn(async move {
        let token = current_token(&core);
        tokio::select! {
            _ = token.cancelled() => {}
            _ = tokio::time::sleep(delay) => {
                let mut chunks = core.chunks.lock().unwrap();
                if let Some(c) = chunks.get_mut(chunk_index) {
                    if matches!(c.status, ChunkStatus::Failed { retry_count: rc } if rc == retry_count) {
                        c.status = ChunkStatus::Pending;
                    }
                }
            }
        }
    });
}

/// Enter a terminal state exactly once: cancel the run token, persist the
/// final ledger, broadcast the final frame, release the concurrency slot.
pub(crate) fn finalize(core: &Arc<TaskCore>, status: TaskStatus) {
    {
        let mut st = core.status.lock().unwrap();
        if matches!(
            *st,
            TaskStatus::Completed | TaskStatus::Failed(_) | TaskStatus::Cancelled
        ) {
            return;
        }
        *st = status;
        *core.last_speed.lock().unwrap() = 0.0;
    }
    current_token(core).cancel();
    save_meta_now(core);
    broadcast_now(core);
    // Terminal state frees a global-concurrency slot → the engine dispatcher
    // starts the next Waiting task (slot release also emits the wake signal).
    if let Some(gate) = &core.slot {
        gate.release();
    }
}

pub(crate) fn build_meta(core: &TaskCore, chunks: &[Chunk]) -> TaskMeta {
    TaskMeta {
        url: core.url.clone(),
        final_url: core.final_url.clone(),
        etag: core.etag.clone(),
        last_modified: core.last_modified.clone(),
        total: core.total,
        filename: core.filename.clone(),
        save_path: core.save_path.to_string_lossy().into_owned(),
        created_at: core.created_at,
        single_stream: core.single_stream,
        options: core.options.clone(),
        chunks: chunks.iter().map(PersistChunk::from).collect(),
    }
}

/// Snapshot the ledger to a sidecar (atomic write, serialized per task).
pub(crate) fn save_meta_now(core: &TaskCore) {
    let _guard = core.save_lock.lock().unwrap();
    let meta = {
        let chunks = core.chunks.lock().unwrap();
        build_meta(core, &chunks)
    };
    if let Err(e) = meta.save(&core.meta_path) {
        eprintln!("[engine] persist {}: {e}", core.id);
    }
}

pub(crate) fn snapshot(core: &TaskCore) -> TaskProgress {
    let (chunks, downloaded) = {
        let chunks = core.chunks.lock().unwrap();
        let downloaded = chunks.iter().map(|c| c.done_bytes).sum();
        (chunks.clone(), downloaded)
    };
    let status = core.status.lock().unwrap().clone();
    let speed_bps = *core.last_speed.lock().unwrap();
    TaskProgress {
        task_id: core.id.clone(),
        total: core.total,
        downloaded,
        speed_bps,
        status,
        chunks,
    }
}

pub(crate) fn broadcast_now(core: &TaskCore) {
    let _ = core.progress_tx.send(snapshot(core));
}

pub(crate) fn spawn_workers(core: &Arc<TaskCore>, n: usize) -> Vec<JoinHandle<()>> {
    core.pool_size.store(n, Ordering::SeqCst);
    (0..n)
        .map(|_| {
            let c = core.clone();
            tokio::spawn(crate::worker::worker_loop(c))
        })
        .collect()
}

/// Persist the ledger on worker signals or every 2 s, until the run ends.
pub(crate) fn spawn_persist_loop(core: Arc<TaskCore>) -> JoinHandle<()> {
    tokio::spawn(async move {
        let token = current_token(&core);
        loop {
            tokio::select! {
                _ = token.cancelled() => break,
                _ = core.persist_notify.notified() => {}
                _ = tokio::time::sleep(PERSIST_INTERVAL) => {}
            }
            let finished = matches!(
                *core.status.lock().unwrap(),
                TaskStatus::Completed | TaskStatus::Failed(_) | TaskStatus::Cancelled
            );
            if finished {
                break;
            }
            save_meta_now(&core);
        }
    })
}

/// Aggregate + broadcast `TaskProgress` every 500 ms while the run is alive.
pub(crate) fn spawn_progress_loop(core: Arc<TaskCore>) -> JoinHandle<()> {
    tokio::spawn(async move {
        let token = current_token(&core);
        let mut last_downloaded = snapshot(&core).downloaded;
        let mut last_instant = Instant::now();
        loop {
            tokio::select! {
                _ = token.cancelled() => break,
                _ = tokio::time::sleep(PROGRESS_INTERVAL) => {}
            }
            let now = Instant::now();
            let downloaded: u64 = {
                let chunks = core.chunks.lock().unwrap();
                chunks.iter().map(|c| c.done_bytes).sum()
            };
            let dt = now.duration_since(last_instant).as_secs_f64();
            let speed = if dt > 0.0 {
                downloaded.saturating_sub(last_downloaded) as f64 / dt
            } else {
                0.0
            };
            last_downloaded = downloaded;
            last_instant = now;
            *core.last_speed.lock().unwrap() = speed;
            broadcast_now(&core);
        }
    })
}

/// Test-only constructor shared by scheduler and worker unit tests.
#[cfg(test)]
pub(crate) mod test_support {
    use super::*;

    #[allow(dead_code)]
    pub(crate) fn test_core(chunks: Vec<Chunk>, single_stream: bool) -> Arc<TaskCore> {
        let (tx, _rx) = broadcast::channel(16);
        Arc::new(TaskCore {
            id: "t-test".into(),
            url: "http://test/f".into(),
            final_url: "http://test/f".into(),
            etag: None,
            last_modified: None,
            total: Some(1000),
            filename: "f".into(),
            save_path: PathBuf::from("/tmp/f"),
            meta_path: PathBuf::from("/tmp/f.pfmeta"),
            created_at: 0,
            single_stream,
            config: ChunkerConfig::default(),
            options: TaskOptions::default(),
            retry_base_backoff_ms: 1,
            client: reqwest::Client::new(),
            task_bucket: None,
            global: Arc::new(GlobalLimiter::new(None)),
            slot: None,
            chunks: Mutex::new(chunks),
            retry_counts: Mutex::new(HashMap::new()),
            status: Mutex::new(TaskStatus::Downloading),
            token: Mutex::new(CancellationToken::new()),
            persist_notify: Notify::new(),
            save_lock: Mutex::new(()),
            progress_tx: tx,
            active_workers: AtomicUsize::new(0),
            pool_size: AtomicUsize::new(2),
            last_speed: Mutex::new(0.0),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use super::test_support::test_core;
    use crate::chunker::DEFAULT_MIN_CHUNK_SIZE;
    use crate::types::OPEN_END;

    fn chunk(start: u64, end: u64, done: u64, status: ChunkStatus) -> Chunk {
        Chunk { start, end, done_bytes: done, status }
    }

    #[test]
    fn claim_hands_out_pending_and_marks_running() {
        let core = test_core(vec![chunk(0, 999, 0, ChunkStatus::Pending)], false);
        let item = claim_next_work(&core).unwrap();
        assert_eq!(item, WorkItem::Range { chunk_index: 0, start: 0, end: 999, done: 0 });
        assert_eq!(core.chunks.lock().unwrap()[0].status, ChunkStatus::Running);
        assert_eq!(core.active_workers.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn claim_returns_none_when_ledger_empty() {
        let core = test_core(vec![], false);
        assert!(claim_next_work(&core).is_none());
        assert!(claim_next_work(&core).is_none());
        assert_eq!(core.active_workers.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn claim_does_not_hand_out_same_chunk_twice() {
        let core = test_core(vec![chunk(0, 999, 0, ChunkStatus::Pending)], false);
        let first = claim_next_work(&core).unwrap();
        // No idle worker left (active == pool): no tail-split either.
        assert!(claim_next_work(&core).is_none());
        assert_eq!(first.chunk_index(), 0);
    }

    #[test]
    fn claim_never_yields_running_or_failed() {
        let core = test_core(
            vec![
                chunk(0, 499, 100, ChunkStatus::Running),
                chunk(500, 999, 0, ChunkStatus::Failed { retry_count: 1 }),
            ],
            false,
        );
        assert!(claim_next_work(&core).is_none());
    }

    #[test]
    fn tail_split_cuts_from_largest_remaining_running_chunk() {
        // One Running chunk with lots left, pool has an idle worker.
        let core = test_core(vec![chunk(0, DEFAULT_MIN_CHUNK_SIZE * 5 - 1, 0, ChunkStatus::Running)], false);
        let item = claim_next_work(&core).unwrap();
        match item {
            WorkItem::Range { chunk_index, start, end, done } => {
                assert_eq!(chunk_index, 1, "split sub-chunk is appended to the ledger");
                assert_eq!(done, 0);
                // Tail cut: last min_chunk bytes.
                assert_eq!(start, DEFAULT_MIN_CHUNK_SIZE * 4);
                assert_eq!(end, DEFAULT_MIN_CHUNK_SIZE * 5 - 1);
                let chunks = core.chunks.lock().unwrap();
                assert_eq!(chunks.len(), 2);
                assert_eq!(chunks[0].end, DEFAULT_MIN_CHUNK_SIZE * 4 - 1);
                assert_eq!(chunks[0].status, ChunkStatus::Running);
                assert_eq!(chunks[1].status, ChunkStatus::Running);
            }
            other => panic!("expected Range item, got {other:?}"),
        }
    }

    #[test]
    fn tail_split_requires_idle_worker_and_big_remaining() {
        // Remaining exactly min_chunk (below 2× threshold): no split.
        let core = test_core(
            vec![chunk(0, DEFAULT_MIN_CHUNK_SIZE - 1, 0, ChunkStatus::Running)],
            false,
        );
        assert!(claim_next_work(&core).is_none());

        // Idle worker but single-stream task: never split.
        let core = test_core(vec![chunk(0, OPEN_END, 0, ChunkStatus::Running)], true);
        assert!(claim_next_work(&core).is_none());
    }

    #[test]
    fn split_ranges_never_overlap() {
        // Split repeatedly; each cut must stay inside the original chunk's
        // unwritten tail and the union must stay seamless.
        let core = test_core(
            vec![chunk(0, DEFAULT_MIN_CHUNK_SIZE * 10 - 1, 0, ChunkStatus::Running)],
            false,
        );
        core.pool_size.store(64, Ordering::SeqCst);
        let mut pieces: Vec<(u64, u64)> = Vec::new();
        while let Some(WorkItem::Range { start, end, .. }) = claim_next_work(&core) {
            pieces.push((start, end));
        }
        // All pieces are disjoint (sorted by start; piece.end < next.start).
        pieces.sort();
        for w in pieces.windows(2) {
            assert!(w[0].1 < w[1].0, "pieces overlap: {w:?}");
        }
        let chunks = core.chunks.lock().unwrap();
        // Ledger covers [0, size-1] seamlessly when sorted by start (the Vec
        // itself appends split sub-chunks, so its order is not byte order).
        let mut ledger: Vec<(u64, u64)> =
            chunks.iter().map(|c| (c.start, c.end)).collect();
        ledger.sort();
        let mut expected = 0u64;
        for (s, e) in ledger {
            assert_eq!(s, expected, "ledger must cover the range seamlessly");
            expected = e + 1;
        }
        assert_eq!(expected, DEFAULT_MIN_CHUNK_SIZE * 10);
    }

    #[test]
    fn backoff_delay_grows_and_caps() {
        assert_eq!(backoff_delay(500, 1), Duration::from_millis(500));
        assert_eq!(backoff_delay(500, 2), Duration::from_millis(1000));
        assert_eq!(backoff_delay(500, 3), Duration::from_millis(2000));
        assert_eq!(backoff_delay(500, 10), Duration::from_millis(30_000));
    }

    #[tokio::test(start_paused = true)]
    async fn retry_rearms_chunk_after_backoff() {
        let core = test_core(vec![chunk(0, 999, 100, ChunkStatus::Failed { retry_count: 1 })], false);
        schedule_retry(core.clone(), 0);
        // Back-off for retry_count=1 with base 1ms → 1ms; advance past it and
        // yield so the spawned retry task gets polled by the paused runtime.
        tokio::time::advance(Duration::from_millis(50)).await;
        tokio::task::yield_now().await;
        tokio::time::advance(Duration::from_millis(50)).await;
        tokio::task::yield_now().await;
        let c = core.chunks.lock().unwrap()[0].clone();
        assert_eq!(c.status, ChunkStatus::Pending);
        assert_eq!(c.done_bytes, 100, "resume offset must survive the retry");
    }

    #[tokio::test]
    async fn handle_outcome_done_finalizes_completed_task() {
        let core = test_core(
            vec![chunk(0, 999, 999, ChunkStatus::Running)],
            false,
        );
        let item = WorkItem::Range { chunk_index: 0, start: 0, end: 999, done: 999 };
        handle_outcome(&core, item, Outcome::Done).await;
        assert_eq!(*core.status.lock().unwrap(), TaskStatus::Completed);
        assert!(core.token.lock().unwrap().is_cancelled());
        assert!(core.chunks.lock().unwrap()[0].is_done());
    }

    #[tokio::test]
    async fn handle_outcome_fatal_fails_task() {
        let core = test_core(vec![chunk(0, 999, 0, ChunkStatus::Running)], false);
        let item = WorkItem::Range { chunk_index: 0, start: 0, end: 999, done: 0 };
        handle_outcome(&core, item, Outcome::Fatal("http 403".into())).await;
        let st = core.status.lock().unwrap().clone();
        match &st {
            TaskStatus::Failed(msg) => assert!(msg.contains("http 403")),
            other => panic!("expected Failed, got {other:?}"),
        }
    }

    #[tokio::test(start_paused = true)]
    async fn retry_exhaustion_fails_task() {
        let core = test_core(vec![chunk(0, 999, 0, ChunkStatus::Failed { retry_count: 5 })], false);
        let item = WorkItem::Range { chunk_index: 0, start: 0, end: 999, done: 0 };
        // retry_count 5 → this failure is retry #6 → exhausted.
        handle_outcome(&core, item, Outcome::Retryable("boom".into())).await;
        assert!(matches!(*core.status.lock().unwrap(), TaskStatus::Failed(_)));
        // No retry timer should re-arm anything.
        tokio::time::advance(Duration::from_secs(60)).await;
        assert!(matches!(*core.status.lock().unwrap(), TaskStatus::Failed(_)));
    }
}
