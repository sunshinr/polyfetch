//! PolyFetch download engine.
//!
//! Five sub-modules (see docs/ARCHITECTURE.md §2):
//! - `types`    : public shared types + `EngineError`
//! - `probe`    : URL / server capability probing (HTTP features, ranges, filenames)
//! - `chunker`  : split a resource into downloadable chunks
//! - `scheduler`: dynamic chunk scheduling / tail-splitting / retries (task hub)
//! - `worker`   : concurrent download workers
//! - `persist`  : resumable-download state persistence
//!
//! The public facade is [`EngineHandle`]: create / pause / resume / cancel
//! tasks, query progress or subscribe to a broadcast of [`TaskProgress`].

pub mod chunker;
pub mod persist;
pub mod probe;
pub mod types;
mod scheduler;
mod worker;

pub use chunker::{ChunkPlan, ChunkerConfig, PlanMode};
pub use persist::TaskMeta;
pub use types::{
    Chunk, ChunkStatus, EngineError, ProbeResult, TaskId, TaskOptions, TaskProgress, TaskStatus,
};

use scheduler::TaskCore;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::broadcast;
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

/// Engine version, reported to the frontend through the `app_version` IPC command.
pub fn version() -> &'static str {
    env!("CARGO_PKG_VERSION")
}

pub(crate) struct TaskHandle {
    core: Arc<TaskCore>,
    /// JoinHandles of the workers of the current run (drained on pause/cancel).
    workers: Mutex<Vec<JoinHandle<()>>>,
}

/// Public facade over the download engine.
///
/// Clone-free shared handle: one instance serves every task. Progress frames
/// for all tasks flow through one `broadcast` channel (frames carry the
/// `task_id`); per-task snapshots are available via [`Self::query_progress`].
pub struct EngineHandle {
    client: reqwest::Client,
    tasks: Mutex<HashMap<TaskId, Arc<TaskHandle>>>,
    progress_tx: broadcast::Sender<TaskProgress>,
}

impl EngineHandle {
    /// Build a handle with a default HTTP client (rustls, 10 redirects,
    /// 30 s connect timeout, no overall request timeout — downloads run long).
    pub fn new() -> Result<Self, EngineError> {
        let client = reqwest::Client::builder()
            .user_agent(concat!("PolyFetch/", env!("CARGO_PKG_VERSION")))
            .connect_timeout(Duration::from_secs(30))
            .redirect(reqwest::redirect::Policy::limited(10))
            .build()?;
        Ok(Self::with_client(client))
    }

    pub fn with_client(client: reqwest::Client) -> Self {
        let (progress_tx, _) = broadcast::channel(256);
        Self {
            client,
            tasks: Mutex::new(HashMap::new()),
            progress_tx,
        }
    }

    /// Create and start a download task:
    /// probe → chunk plan → pre-allocate file → persist sidecar → dispatch.
    ///
    /// Returns as soon as the task is registered and workers are running
    /// (the probe happens inside this call); track progress via
    /// [`Self::subscribe`] or [`Self::query_progress`].
    pub async fn create_task(
        &self,
        url: impl Into<String>,
        save_dir: &Path,
        options: TaskOptions,
    ) -> Result<TaskId, EngineError> {
        let url = url.into();
        let probed = probe::probe(&self.client, &url).await?;
        let config = ChunkerConfig::new(options.max_connections, options.min_chunk_size);
        let plan = chunker::plan(&probed, &config);
        let single_stream = plan.mode == PlanMode::SingleStream;

        tokio::fs::create_dir_all(save_dir).await?;
        let save_path = save_dir.join(&probed.filename);
        // First creation: truncate any stale file, then pre-allocate.
        {
            let f = tokio::fs::OpenOptions::new()
                .create(true)
                .write(true)
                .truncate(true)
                .open(&save_path)
                .await?;
            if let Some(total) = probed.content_length {
                f.set_len(total).await?;
            }
        }

        let meta_path = TaskMeta::meta_path_for(&save_path);
        let id = gen_task_id();
        let core = Arc::new(TaskCore {
            id: id.clone(),
            url: url.clone(),
            final_url: probed.final_url.clone(),
            etag: probed.etag.clone(),
            last_modified: probed.last_modified.clone(),
            total: probed.content_length,
            filename: probed.filename.clone(),
            save_path,
            meta_path,
            created_at: TaskMeta::now_epoch(),
            single_stream,
            config: config.clone(),
            retry_base_backoff_ms: options.retry_base_backoff_ms,
            client: self.client.clone(),
            chunks: Mutex::new(plan.chunks),
            status: Mutex::new(TaskStatus::Downloading),
            token: Mutex::new(CancellationToken::new()),
            persist_notify: tokio::sync::Notify::new(),
            progress_tx: self.progress_tx.clone(),
            active_workers: AtomicUsize::new(0),
            pool_size: AtomicUsize::new(0),
            last_speed: Mutex::new(0.0),
        });

        scheduler::save_meta_now(&core);
        let handle = Arc::new(TaskHandle {
            core: core.clone(),
            workers: Mutex::new(Vec::new()),
        });
        self.tasks.lock().unwrap().insert(id.clone(), handle.clone());

        let n = worker_count(&core);
        let workers = scheduler::spawn_workers(&core, n);
        handle.workers.lock().unwrap().extend(workers);
        scheduler::spawn_persist_loop(core.clone());
        scheduler::spawn_progress_loop(core.clone());
        scheduler::broadcast_now(&core);
        Ok(id)
    }

    /// Pause a running task: stop dispatching, cancel in-flight workers, park
    /// their ledger state (`Running → Pending`, offsets preserved) and persist.
    pub async fn pause(&self, task_id: &str) -> Result<(), EngineError> {
        let handle = self.get(task_id)?;
        let core = &handle.core;
        {
            let mut st = core.status.lock().unwrap();
            match &*st {
                TaskStatus::Paused => return Ok(()),
                TaskStatus::Downloading => *st = TaskStatus::Paused,
                other => {
                    return Err(EngineError::InvalidState(format!(
                        "cannot pause task in state {other:?}"
                    )))
                }
            }
        }
        scheduler::current_token(core).cancel();
        let workers: Vec<JoinHandle<()>> = handle.workers.lock().unwrap().drain(..).collect();
        for w in workers {
            let _ = w.await;
        }
        {
            let mut chunks = core.chunks.lock().unwrap();
            for c in chunks.iter_mut() {
                if c.status == ChunkStatus::Running {
                    c.status = ChunkStatus::Pending;
                }
            }
        }
        core.pool_size.store(0, Ordering::SeqCst);
        scheduler::save_meta_now(core);
        scheduler::broadcast_now(core);
        Ok(())
    }

    /// Resume a paused (or failed) task: re-verify the remote resource
    /// (ETag / Last-Modified / length) against the ledger, re-arm chunks and
    /// dispatch a fresh worker pool.
    pub async fn resume(&self, task_id: &str) -> Result<(), EngineError> {
        let handle = self.get(task_id)?;
        let core = &handle.core;
        {
            let st = core.status.lock().unwrap();
            match &*st {
                TaskStatus::Paused | TaskStatus::Failed(_) => {}
                other => {
                    return Err(EngineError::InvalidState(format!(
                        "cannot resume task in state {other:?}"
                    )))
                }
            }
        }

        // Consistency re-check: the remote resource must still match the ledger.
        let fresh = probe::probe(&self.client, &core.final_url).await?;
        let recorded = {
            let chunks = core.chunks.lock().unwrap();
            scheduler::build_meta(core, &chunks)
        };
        persist::check_consistency(&recorded, &fresh)?;

        // Fresh run: replace the token, re-arm paused/failed chunks (offsets
        // are preserved in `done_bytes`), restart loops, dispatch workers.
        *core.token.lock().unwrap() = CancellationToken::new();
        {
            let mut chunks = core.chunks.lock().unwrap();
            for c in chunks.iter_mut() {
                if matches!(
                    c.status,
                    ChunkStatus::Running | ChunkStatus::Failed { .. }
                ) {
                    c.status = ChunkStatus::Pending;
                }
            }
        }
        *core.last_speed.lock().unwrap() = 0.0;
        *core.status.lock().unwrap() = TaskStatus::Downloading;

        let n = worker_count(core);
        let workers = scheduler::spawn_workers(core, n);
        handle.workers.lock().unwrap().extend(workers);
        scheduler::spawn_persist_loop(core.clone());
        scheduler::spawn_progress_loop(core.clone());
        scheduler::save_meta_now(core);
        scheduler::broadcast_now(core);
        Ok(())
    }

    /// Cancel a task and clean up: stop workers, delete the sidecar and —
    /// unless the task had already completed — the partial download file.
    pub async fn cancel(&self, task_id: &str) -> Result<(), EngineError> {
        let handle = self.get(task_id)?;
        let core = &handle.core;
        let was_completed = {
            let mut st = core.status.lock().unwrap();
            let was_completed = *st == TaskStatus::Completed;
            if *st != TaskStatus::Cancelled {
                *st = TaskStatus::Cancelled;
            }
            was_completed
        };
        scheduler::current_token(core).cancel();
        let workers: Vec<JoinHandle<()>> = handle.workers.lock().unwrap().drain(..).collect();
        for w in workers {
            let _ = w.await;
        }
        core.pool_size.store(0, Ordering::SeqCst);
        scheduler::save_meta_now(core);
        let _ = tokio::fs::remove_file(&core.meta_path).await;
        if !was_completed {
            let _ = tokio::fs::remove_file(&core.save_path).await;
        }
        scheduler::broadcast_now(core);
        Ok(())
    }

    /// Recover a task from an existing `.pfmeta` sidecar: load, verify the
    /// remote resource is unchanged, restore the ledger and start downloading.
    /// Returns a **new** task id for the recovered instance.
    pub async fn resume_from_meta(&self, meta_path: &Path) -> Result<TaskId, EngineError> {
        let meta = TaskMeta::load(meta_path)?;
        let fresh = probe::probe(&self.client, &meta.url).await?;
        persist::check_consistency(&meta, &fresh)?;

        let save_path = PathBuf::from(&meta.save_path);
        {
            let f = tokio::fs::OpenOptions::new()
                .create(true)
                .write(true)
                .open(&save_path)
                .await?;
            if let Some(total) = meta.total {
                let current_len = f.metadata().await?.len();
                if current_len < total {
                    f.set_len(total).await?;
                }
            }
        }

        let config = ChunkerConfig::default();
        let chunks: Vec<Chunk> = meta
            .chunks
            .iter()
            .map(|pc| {
                let mut c = Chunk::from(pc);
                // Interrupted states restart from their recorded offsets.
                if matches!(c.status, ChunkStatus::Running | ChunkStatus::Failed { .. }) {
                    c.status = ChunkStatus::Pending;
                }
                c
            })
            .collect();

        let id = gen_task_id();
        let core = Arc::new(TaskCore {
            id: id.clone(),
            url: meta.url.clone(),
            final_url: fresh.final_url.clone(),
            etag: fresh.etag.clone(),
            last_modified: fresh.last_modified.clone(),
            total: meta.total,
            filename: meta.filename.clone(),
            save_path,
            meta_path: meta_path.to_path_buf(),
            created_at: meta.created_at,
            single_stream: meta.single_stream,
            config,
            retry_base_backoff_ms: TaskOptions::default().retry_base_backoff_ms,
            client: self.client.clone(),
            chunks: Mutex::new(chunks),
            status: Mutex::new(TaskStatus::Downloading),
            token: Mutex::new(CancellationToken::new()),
            persist_notify: tokio::sync::Notify::new(),
            progress_tx: self.progress_tx.clone(),
            active_workers: AtomicUsize::new(0),
            pool_size: AtomicUsize::new(0),
            last_speed: Mutex::new(0.0),
        });

        scheduler::save_meta_now(&core);
        let handle = Arc::new(TaskHandle {
            core: core.clone(),
            workers: Mutex::new(Vec::new()),
        });
        self.tasks.lock().unwrap().insert(id.clone(), handle.clone());

        let n = worker_count(&core);
        let workers = scheduler::spawn_workers(&core, n);
        handle.workers.lock().unwrap().extend(workers);
        scheduler::spawn_persist_loop(core.clone());
        scheduler::spawn_progress_loop(core.clone());
        scheduler::broadcast_now(&core);
        Ok(id)
    }

    /// Subscribe to progress frames (all tasks; frames carry `task_id`).
    pub fn subscribe(&self) -> broadcast::Receiver<TaskProgress> {
        self.progress_tx.subscribe()
    }

    /// Point-in-time snapshot of one task's progress.
    pub fn query_progress(&self, task_id: &str) -> Result<TaskProgress, EngineError> {
        let handle = self.get(task_id)?;
        Ok(scheduler::snapshot(&handle.core))
    }

    fn get(&self, task_id: &str) -> Result<Arc<TaskHandle>, EngineError> {
        self.tasks
            .lock()
            .unwrap()
            .get(task_id)
            .cloned()
            .ok_or_else(|| EngineError::TaskNotFound(task_id.to_string()))
    }
}

/// One worker per chunk, capped by `max_connections`; single-stream plans get
/// exactly one worker.
fn worker_count(core: &TaskCore) -> usize {
    if core.single_stream {
        return 1;
    }
    let chunks = core.chunks.lock().unwrap().len().max(1);
    core.config.max_connections.min(chunks)
}

fn gen_task_id() -> TaskId {
    static SEQ: AtomicU64 = AtomicU64::new(0);
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let seq = SEQ.fetch_add(1, Ordering::SeqCst);
    format!("t{nanos:016x}-{seq:04x}")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn version_matches_cargo() {
        assert_eq!(version(), env!("CARGO_PKG_VERSION"));
    }

    #[test]
    fn engine_handle_builds() {
        let handle = EngineHandle::new().unwrap();
        let mut rx = handle.subscribe();
        assert!(rx.try_recv().is_err(), "no frames before any task");
        assert!(matches!(
            handle.query_progress("missing"),
            Err(EngineError::TaskNotFound(_))
        ));
    }

    #[test]
    fn task_ids_are_unique() {
        let a = gen_task_id();
        let b = gen_task_id();
        assert_ne!(a, b);
    }
}
