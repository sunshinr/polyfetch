//! Concurrent download workers: claim a work item, stream the HTTP range to
//! disk, report progress into the ledger, classify failures.
//!
//! Writing model: every worker opens the file independently (`create+write`,
//! no truncate) and positions each block with `seek` + `write_all`, so parallel
//! workers write disjoint closed intervals of the same file safely. Before
//! each block the worker re-reads the chunk's current `end` from the ledger —
//! if the scheduler tail-split its chunk meanwhile, the worker stops at the
//! narrowed boundary and finishes early.

use crate::netclassify;
use crate::scheduler::{
    claim_next_work, current_token, handle_outcome, Outcome, TaskCore, WorkItem, WORKER_IDLE_POLL,
};
use std::io::SeekFrom;
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::io::{AsyncSeekExt, AsyncWriteExt};
use tokio_util::sync::CancellationToken;

/// Two-level rate limiting on the disk-write path: every block must pass the
/// task's own token bucket **and** the engine-wide global bucket before any
/// byte of it is written. All workers of a task share the task bucket, and all
/// tasks of the engine share the global bucket, so the effective throughput is
/// `min(task_limit, global_limit)` with no busy-waiting. Returns `false` when
/// the run token was cancelled while waiting (caller stops cleanly).
async fn acquire_budget(core: &TaskCore, token: &CancellationToken, n: u64) -> bool {
    if let Some(bucket) = &core.task_bucket {
        tokio::select! {
            _ = token.cancelled() => return false,
            _ = bucket.acquire(n) => {}
        }
    }
    if let Some(global) = core.global.current() {
        tokio::select! {
            _ = token.cancelled() => return false,
            _ = global.acquire(n) => {}
        }
    }
    true
}

/// Per-worker main loop: claim → execute → settle ledger → repeat.
///
/// When no work is claimable, the worker idles on a short poll while the run
/// token is alive (retries re-arm chunks asynchronously, so new work can
/// appear at any time). A cancelled token exits the loop.
pub(crate) async fn worker_loop(core: Arc<TaskCore>) {
    loop {
        if current_token(&core).is_cancelled() {
            break;
        }
        match claim_next_work(&core) {
            Some(item) => {
                let outcome = execute(&core, &item).await;
                core.active_workers.fetch_sub(1, Ordering::SeqCst);
                handle_outcome(&core, item, outcome).await;
            }
            None => {
                let token = current_token(&core);
                tokio::select! {
                    _ = token.cancelled() => break,
                    _ = tokio::time::sleep(WORKER_IDLE_POLL) => {}
                }
            }
        }
    }
}

/// Transport error → retryable message: Chinese classification
/// (`netclassify::classify_transport_error`), existing `transport: {e}`
/// format preserved for unknown kinds; the restricted-domain proxy hint is
/// appended when the final URL host is frequently blocked (e.g. HuggingFace).
fn transport_outcome(core: &TaskCore, e: &reqwest::Error) -> Outcome {
    let msg = netclassify::classify_transport_error(e).unwrap_or_else(|| format!("transport: {e}"));
    Outcome::Retryable(netclassify::attach_restricted_hint(&core.final_url, msg))
}

/// Body-read error → retryable message, same classification rules
/// (body errors surface as reqwest decode errors → `响应解析失败`).
fn body_outcome(core: &TaskCore, e: reqwest::Error) -> Outcome {
    let msg = netclassify::classify_transport_error(&e).unwrap_or_else(|| format!("body read: {e}"));
    Outcome::Retryable(netclassify::attach_restricted_hint(&core.final_url, msg))
}

/// Execute one claimed work item.
pub(crate) async fn execute(core: &Arc<TaskCore>, item: &WorkItem) -> Outcome {
    let idx = item.chunk_index();
    let token = current_token(core);
    let base = item.base_done();

    let mut request = core.client.get(&core.final_url);
    // `TaskOptions::headers` ride at the request level (not the shared
    // client): they override client-level defaults such as the engine
    // User-Agent and stack freely with per-task proxies. Names/values were
    // validated at task creation, so `.header()` cannot panic here.
    for (k, v) in &core.options.headers {
        request = request.header(k.as_str(), v.as_str());
    }
    request = match item {
        WorkItem::Range { start, end, done, .. } => request.header(
            reqwest::header::RANGE,
            format!("bytes={}-{}", start + done, end),
        ),
        WorkItem::Stream { done, .. } => {
            if *done > 0 {
                // Resumed single stream: fetch from the recorded offset.
                request.header(reqwest::header::RANGE, format!("bytes={}-", done))
            } else {
                request
            }
        }
    };

    let mut response = match request.send().await {
        Ok(r) => r,
        Err(e) => return transport_outcome(core, &e),
    };
    let code = response.status().as_u16();

    if code == 416 {
        return handle_416(core, item);
    }
    if (400..500).contains(&code) {
        return Outcome::Fatal(format!("HTTP {code}: client error"));
    }
    if code >= 500 {
        return Outcome::Retryable(format!("HTTP {code}: server error"));
    }
    if response.status() != reqwest::StatusCode::OK
        && response.status() != reqwest::StatusCode::PARTIAL_CONTENT
    {
        return Outcome::Retryable(format!("HTTP {code}: unexpected status"));
    }

    // A ranged/resumed request that is answered with a full 200 body means the
    // server ignored the Range header — continuing would corrupt the file.
    let wants_range = match item {
        WorkItem::Range { .. } => true,
        WorkItem::Stream { done, .. } => *done > 0,
    };
    if code == 200 && wants_range {
        return Outcome::Fatal("server ignored Range header; resume impossible".into());
    }

    let is_open_ended = matches!(item, WorkItem::Stream { .. });

    let mut file = match tokio::fs::OpenOptions::new()
        .create(true)
        .write(true)
        .open(&core.save_path)
        .await
    {
        Ok(f) => f,
        Err(e) => return Outcome::Retryable(format!("open file: {e}")),
    };

    let mut pos: u64 = match item {
        WorkItem::Range { start, done, .. } => start + done,
        WorkItem::Stream { done, .. } => *done,
    };
    let mut written: u64 = 0;
    let mut last_persist_signal = Instant::now();

    loop {
        let next_block = tokio::select! {
            _ = token.cancelled() => return Outcome::Cancelled,
            block = response.chunk() => block,
        };
        let block = match next_block {
            Ok(Some(b)) => b,
            Ok(None) => break, // EOF
            Err(e) => return body_outcome(core, e),
        };

        let mut buf: &[u8] = &block;
        while !buf.is_empty() {
            // Re-read the current (possibly tail-split-narrowed) upper bound.
            let write_limit = {
                let chunks = core.chunks.lock().unwrap();
                let c = &chunks[idx];
                if is_open_ended {
                    u64::MAX
                } else {
                    c.end.saturating_add(1) // exclusive bound
                }
            };
            if pos >= write_limit {
                // Our chunk was narrowed by a tail-split and is now complete;
                // drop the rest of the body (it belongs to the split chunk).
                return Outcome::Done;
            }
            let take = (buf.len() as u64).min(write_limit - pos) as usize;
            // Rate limiting: gate the actual bytes about to hit the disk
            // through both token buckets (task-level × global-level).
            if !acquire_budget(core, &token, take as u64).await {
                return Outcome::Cancelled;
            }
            if let Err(e) = file.seek(SeekFrom::Start(pos)).await {
                return Outcome::Retryable(format!("seek: {e}"));
            }
            if let Err(e) = file.write_all(&buf[..take]).await {
                return Outcome::Retryable(format!("write: {e}"));
            }
            pos += take as u64;
            written += take as u64;
            {
                let mut chunks = core.chunks.lock().unwrap();
                chunks[idx].done_bytes = base + written;
            }
            buf = &buf[take..];
        }

        // Periodic persist trigger (the persist loop rate-limits actual writes).
        if last_persist_signal.elapsed() >= Duration::from_secs(2) {
            core.persist_notify.notify_one();
            last_persist_signal = Instant::now();
        }
    }

    // Completion check against the *current* ledger entry (a tail-split may
    // have shrunk it below the originally claimed range).
    let complete = {
        let chunks = core.chunks.lock().unwrap();
        let c = &chunks[idx];
        if is_open_ended {
            true // EOF reached: single stream is done
        } else {
            pos >= c.end.saturating_add(1)
        }
    };
    if complete {
        Outcome::Done
    } else {
        Outcome::Retryable(format!(
            "connection closed early at byte {pos} (expected {})",
            {
                let chunks = core.chunks.lock().unwrap();
                chunks[idx].end.saturating_add(1)
            }
        ))
    }
}

/// HTTP 416 (Range Not Satisfiable): reconcile with the ledger.
/// - Ledger already full → the chunk is actually complete, mark it done.
/// - Ledger still needs bytes → the server no longer matches the ledger
///   (resource changed or ledger wrong) → unrecoverable.
fn handle_416(core: &Arc<TaskCore>, item: &WorkItem) -> Outcome {
    let chunks = core.chunks.lock().unwrap();
    let c = &chunks[item.chunk_index()];
    if c.is_open_ended() {
        return Outcome::Fatal("HTTP 416 on open-ended stream".into());
    }
    if c.done_bytes >= c.len() {
        Outcome::Done
    } else {
        Outcome::Fatal(format!(
            "HTTP 416 with {} bytes remaining; ledger does not match server",
            c.remaining()
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::scheduler::test_support::test_core;
    use crate::types::{ChunkStatus, OPEN_END};

    #[tokio::test]
    async fn four16_with_full_ledger_reports_done() {
        let core = test_core(vec![crate::types::Chunk {
            start: 0,
            end: 999,
            done_bytes: 1000,
            status: ChunkStatus::Running,
        }], false);
        let item = WorkItem::Range { chunk_index: 0, start: 0, end: 999, done: 1000 };
        assert!(matches!(handle_416(&core, &item), Outcome::Done));
    }

    #[tokio::test]
    async fn four16_with_missing_bytes_is_fatal() {
        let core = test_core(vec![crate::types::Chunk {
            start: 0,
            end: 999,
            done_bytes: 400,
            status: ChunkStatus::Running,
        }], false);
        let item = WorkItem::Range { chunk_index: 0, start: 0, end: 999, done: 400 };
        assert!(matches!(handle_416(&core, &item), Outcome::Fatal(_)));
    }

    #[tokio::test]
    async fn four16_on_open_stream_is_fatal() {
        let core = test_core(vec![crate::types::Chunk {
            start: 0,
            end: OPEN_END,
            done_bytes: 10,
            status: ChunkStatus::Running,
        }], true);
        let item = WorkItem::Stream { chunk_index: 0, done: 10 };
        assert!(matches!(handle_416(&core, &item), Outcome::Fatal(_)));
    }
}
