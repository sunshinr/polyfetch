//! PolyFetch download engine.
//!
//! Five sub-modules (see docs/ARCHITECTURE.md §2):
//! - `types`     : public shared types + `EngineError` + `EngineConfig`
//! - `probe`     : URL / server capability probing (HTTP features, ranges, filenames)
//! - `chunker`   : split a resource into downloadable chunks
//! - `scheduler` : dynamic chunk scheduling / tail-splitting / retries (task hub)
//! - `worker`    : concurrent download workers
//! - `rate_limit`: two-level token buckets (per-task + engine-global)
//! - `persist`   : resumable-download state persistence
//!
//! The public facade is [`EngineHandle`]: create / pause / resume / cancel
//! tasks, query progress or subscribe to a broadcast of [`TaskProgress`].
//! On top of the per-task pipeline it adds a **global concurrency gate**
//! (extra tasks queue in `TaskStatus::Waiting`) and **two-level rate
//! limiting** (task bucket × global bucket on the disk-write path).

pub mod chunker;
mod netclassify;
pub mod media;
pub mod persist;
pub mod probe;
pub mod rate_limit;
pub mod types;
mod scheduler;
mod worker;

pub use chunker::{ChunkPlan, ChunkerConfig, PlanMode};
pub use media::{
    merge_tracks, parse_video, parse_video_json, ffprobe_path, clear_tool_cache, download_video,
    download_video_with, find_ffmpeg, find_ffmpeg_with, find_yt_dlp, find_yt_dlp_with,
    winget_ffmpeg_candidates, winget_yt_dlp_candidates, MediaTool, VideoFormat, VideoInfo,
    VideoProgress, VideoRequest, VideoTask, VideoTaskStatus,
};
pub use persist::TaskMeta;
pub use rate_limit::TokenBucket;
pub use types::{
    Chunk, ChunkStatus, EngineConfig, EngineError, ProbeResult, TaskId, TaskOptions, TaskProgress,
    TaskStatus,
};

use media::VideoShared;
use rate_limit::GlobalLimiter;
use scheduler::TaskCore;
use std::collections::{BTreeMap, HashMap, VecDeque};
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

/// Global concurrency gate: `active` counts tasks currently holding a slot
/// (Downloading/Probing); `max` is read live so config changes apply at once.
/// Releasing a slot emits a wake signal on `freed_tx` for the dispatcher loop.
pub(crate) struct SlotGate {
    max: AtomicUsize,
    active: AtomicUsize,
    freed_tx: tokio::sync::mpsc::UnboundedSender<()>,
}

impl SlotGate {
    pub(crate) fn new(max: usize, freed_tx: tokio::sync::mpsc::UnboundedSender<()>) -> Self {
        Self {
            max: AtomicUsize::new(max.max(1)),
            active: AtomicUsize::new(0),
            freed_tx,
        }
    }

    pub(crate) fn set_max(&self, max: usize) {
        self.max.store(max.max(1), Ordering::SeqCst);
    }

    #[allow(dead_code)]
    pub(crate) fn max(&self) -> usize {
        self.max.load(Ordering::SeqCst)
    }

    #[allow(dead_code)]
    pub(crate) fn active(&self) -> usize {
        self.active.load(Ordering::SeqCst)
    }

    /// Try to claim one slot (CAS against the live max).
    pub(crate) fn try_acquire(&self) -> bool {
        loop {
            let a = self.active.load(Ordering::SeqCst);
            if a >= self.max.load(Ordering::SeqCst) {
                return false;
            }
            if self
                .active
                .compare_exchange_weak(a, a + 1, Ordering::SeqCst, Ordering::SeqCst)
                .is_ok()
            {
                return true;
            }
        }
    }

    /// Give a slot back and wake the dispatcher. Only call from paths that
    /// actually held a slot (finalize / pause / cancel-of-downloading).
    pub(crate) fn release(&self) {
        if self.active.load(Ordering::SeqCst) > 0 {
            self.active.fetch_sub(1, Ordering::SeqCst);
        }
        let _ = self.freed_tx.send(());
    }

    /// Wake the dispatcher without changing the count (config change may have
    /// raised `max` above `active`).
    #[allow(dead_code)]
    pub(crate) fn notify(&self) {
        let _ = self.freed_tx.send(());
    }
}

/// Engine-wide state shared between the facade and the dispatcher loop
/// (kept Arc-separated so the dispatcher never pins `EngineHandle` itself).
pub(crate) struct GateShared {
    tasks: Mutex<HashMap<TaskId, Arc<TaskHandle>>>,
    /// FIFO of task ids whose status is `Waiting`.
    queue: Mutex<VecDeque<TaskId>>,
    /// Media pipeline video tasks (engine::media orchestration registry).
    pub(crate) videos: Mutex<HashMap<String, Arc<VideoShared>>>,
    slot: Arc<SlotGate>,
    config: std::sync::RwLock<EngineConfig>,
    global: Arc<GlobalLimiter>,
    /// Dispatcher wake receiver; `Some` until the dispatcher task starts.
    dispatcher_rx: Mutex<Option<tokio::sync::mpsc::UnboundedReceiver<()>>>,
    self_ref: std::sync::OnceLock<std::sync::Weak<GateShared>>,
}

impl GateShared {
    /// Start the dispatcher task once, from a context that owns a tokio
    /// runtime (create_task / resume_from_meta / set_config are all async or
    /// async-command call sites). Events sent before startup stay buffered.
    fn ensure_dispatcher(&self) {
        let mut guard = self.dispatcher_rx.lock().unwrap();
        if guard.is_none() {
            return;
        }
        if let Ok(rt) = tokio::runtime::Handle::try_current() {
            let rx = guard.take().unwrap();
            if let Some(shared) = self.self_ref.get().and_then(|w| w.upgrade()) {
                rt.spawn(dispatcher_loop(shared, rx));
            }
        }
    }

    /// Pop Waiting tasks (FIFO) while slots are free and start their runs.
    fn dispatch_waiting(&self) {
        loop {
            if self.slot.active() >= self.slot.max() {
                return;
            }
            let next = self.queue.lock().unwrap().pop_front();
            let Some(id) = next else { return };
            let handle = match self.tasks.lock().unwrap().get(&id).cloned() {
                Some(h) => h,
                None => continue, // stale entry (cancelled while queued)
            };
            if *handle.core.status.lock().unwrap() != TaskStatus::Waiting {
                continue; // state moved on (e.g. cancelled between events)
            }
            if !self.slot.try_acquire() {
                self.queue.lock().unwrap().push_front(id);
                return;
            }
            *handle.core.status.lock().unwrap() = TaskStatus::Downloading;
            start_run(&handle);
            scheduler::broadcast_now(&handle.core);
        }
    }
}

async fn dispatcher_loop(shared: Arc<GateShared>, mut rx: tokio::sync::mpsc::UnboundedReceiver<()>) {
    while rx.recv().await.is_some() {
        shared.dispatch_waiting();
    }
}

/// Public facade over the download engine.
///
/// Clone-free shared handle: one instance serves every task. Progress frames
/// for all tasks flow through one `broadcast` channel (frames carry the
/// `task_id`); per-task snapshots are available via [`Self::query_progress`].
pub struct EngineHandle {
    client: reqwest::Client,
    shared: Arc<GateShared>,
    progress_tx: broadcast::Sender<TaskProgress>,
    /// Dedicated channel for media-pipeline video events (task channel
    /// payload stays `TaskProgress` so existing consumers are untouched).
    video_tx: broadcast::Sender<VideoProgress>,
}

impl Clone for EngineHandle {
    fn clone(&self) -> Self {
        Self {
            client: self.client.clone(),
            shared: self.shared.clone(),
            progress_tx: self.progress_tx.clone(),
            video_tx: self.video_tx.clone(),
        }
    }
}

/// Build the task HTTP client; when `proxy` is set, reqwest intercepts all
/// protocols (plain `http://` targets are sent in absolute-URI form through
/// the proxy, `https://` targets via CONNECT; `socks5://` needs the `socks`
/// cargo feature, which this crate enables).
pub(crate) fn build_client(proxy: Option<&str>) -> Result<reqwest::Client, EngineError> {
    let mut builder = reqwest::Client::builder()
        .user_agent(concat!("PolyFetch/", env!("CARGO_PKG_VERSION")))
        .connect_timeout(Duration::from_secs(30))
        .redirect(reqwest::redirect::Policy::limited(10));
    if let Some(p) = proxy {
        builder = builder.proxy(reqwest::Proxy::all(p)?);
    }
    Ok(builder.build()?)
}

/// Validate custom request headers eagerly: reqwest panics on invalid
/// names/values at request-build time, so reject them at task creation.
pub(crate) fn validate_headers(headers: &BTreeMap<String, String>) -> Result<(), EngineError> {
    for (k, v) in headers {
        reqwest::header::HeaderName::try_from(k.as_str()).map_err(|e| {
            EngineError::InvalidState(format!("invalid custom header name {k:?}: {e}"))
        })?;
        reqwest::header::HeaderValue::try_from(v.as_str()).map_err(|e| {
            EngineError::InvalidState(format!("invalid custom header value for {k:?}: {e}"))
        })?;
    }
    Ok(())
}

impl EngineHandle {
    /// Build a handle with the default [`EngineConfig`] (no limits, 3
    /// concurrent tasks, direct connections).
    pub fn new() -> Result<Self, EngineError> {
        Self::new_with_config(EngineConfig::default())
    }

    /// Build a handle with an explicit global configuration: aggregate speed
    /// limit, concurrency gate size and default proxy.
    pub fn new_with_config(config: EngineConfig) -> Result<Self, EngineError> {
        let client = build_client(None)?;
        Ok(Self::with_client_and_config(client, config))
    }

    pub fn with_client(client: reqwest::Client) -> Self {
        Self::with_client_and_config(client, EngineConfig::default())
    }

    pub fn with_client_and_config(client: reqwest::Client, config: EngineConfig) -> Self {
        let (progress_tx, _) = broadcast::channel(256);
        let (video_tx, _) = broadcast::channel(256);
        let (freed_tx, freed_rx) = tokio::sync::mpsc::unbounded_channel();
        let global = Arc::new(GlobalLimiter::new(config.global_speed_limit_bps));
        let slot = Arc::new(SlotGate::new(config.max_concurrent_tasks, freed_tx));
        let shared = Arc::new(GateShared {
            tasks: Mutex::new(HashMap::new()),
            queue: Mutex::new(VecDeque::new()),
            videos: Mutex::new(HashMap::new()),
            slot,
            config: std::sync::RwLock::new(config),
            global,
            dispatcher_rx: Mutex::new(Some(freed_rx)),
            self_ref: std::sync::OnceLock::new(),
        });
        let _ = shared.self_ref.set(Arc::downgrade(&shared));
        Self {
            client,
            shared,
            progress_tx,
            video_tx,
        }
    }

    /// Live-update the global configuration: swaps the shared global bucket,
    /// resizes the concurrency gate and changes the default proxy. Applies to
    /// running tasks (rate limit) and all future tasks. Returns after storing.
    pub fn set_config(&self, config: EngineConfig) {
        *self.shared.config.write().unwrap() = config.clone();
        self.shared.global.set(config.global_speed_limit_bps);
        self.shared.slot.set_max(config.max_concurrent_tasks);
        self.shared.ensure_dispatcher();
        // A raised `max` may have unblocked queued tasks.
        self.shared.slot.notify();
    }

    pub fn config(&self) -> EngineConfig {
        self.shared.config.read().unwrap().clone()
    }

    /// Decide whether `task_id` may start downloading right now: a slot is
    /// available **and** nobody is ahead of it in the queue (FIFO fairness —
    /// a fresh task never jumps over queued ones). On success the task's
    /// status flips to Downloading and its worker pool starts; otherwise the
    /// task is parked in the queue as `Waiting`.
    fn admit_or_queue(&self, core: &Arc<TaskCore>, handle: &Arc<TaskHandle>, id: &TaskId) {
        let queue_empty = self.shared.queue.lock().unwrap().is_empty();
        if queue_empty && self.shared.slot.try_acquire() {
            *core.status.lock().unwrap() = TaskStatus::Downloading;
            start_run(handle);
        } else {
            self.shared
                .queue
                .lock()
                .unwrap()
                .push_back(id.clone());
        }
    }

    /// Create and start (or queue) a download task:
    /// probe → chunk plan → pre-allocate file → persist sidecar → admit.
    ///
    /// The task uses its own HTTP client when `options.proxy` (or the engine's
    /// `default_proxy`) is configured. Returns as soon as the task is
    /// registered — either downloading or `Waiting` behind the concurrency
    /// gate; track progress via [`Self::subscribe`] or [`Self::query_progress`].
    pub async fn create_task(
        &self,
        url: impl Into<String>,
        save_dir: &Path,
        options: TaskOptions,
    ) -> Result<TaskId, EngineError> {
        self.shared.ensure_dispatcher();
        let url = url.into();
        validate_headers(&options.headers)?;
        let cfg_snapshot = self.shared.config.read().unwrap().clone();
        let proxy = options.proxy.clone().or(cfg_snapshot.default_proxy.clone());
        let task_client = build_client(proxy.as_deref())?;

        let probed = probe::probe(&task_client, &url, &options.headers).await?;
        let effective_conn = options.effective_max_connections();
        let config = ChunkerConfig::new(effective_conn, options.min_chunk_size);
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
        let task_bucket = options
            .speed_limit_bps
            .filter(|b| *b > 0)
            .map(|b| Arc::new(TokenBucket::new(b)));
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
            options: options.clone(),
            retry_base_backoff_ms: options.retry_base_backoff_ms,
            client: task_client,
            task_bucket,
            global: self.shared.global.clone(),
            slot: Some(self.shared.slot.clone()),
            chunks: Mutex::new(plan.chunks),
            retry_counts: Mutex::new(HashMap::new()),
            // Provisional: `admit_or_queue` settles Downloading vs Waiting.
            status: Mutex::new(TaskStatus::Waiting),
            token: Mutex::new(CancellationToken::new()),
            persist_notify: tokio::sync::Notify::new(),
            save_lock: Mutex::new(()),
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
        self.shared.tasks.lock().unwrap().insert(id.clone(), handle.clone());

        self.admit_or_queue(&core, &handle, &id);
        scheduler::broadcast_now(&core);
        Ok(id)
    }

    /// Pause a running task: stop dispatching, cancel in-flight workers, park
    /// their ledger state (`Running → Pending`, offsets preserved) and persist.
    /// A paused task releases its concurrency slot, which lets a queued
    /// (`Waiting`) task start immediately.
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
        // Free the global slot: paused tasks do not occupy concurrency budget.
        if let Some(gate) = &core.slot {
            gate.release();
        }
        scheduler::broadcast_now(core);
        Ok(())
    }

    /// Resume a paused (or failed) task: re-verify the remote resource
    /// (ETag / Last-Modified / length) against the ledger, re-arm chunks and
    /// dispatch a fresh worker pool. If the global concurrency gate is
    /// saturated, the task re-enters the queue as `Waiting` and starts when a
    /// slot frees up.
    pub async fn resume(&self, task_id: &str) -> Result<(), EngineError> {
        self.shared.ensure_dispatcher();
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
        let fresh = probe::probe(&self.client, &core.final_url, &core.options.headers).await?;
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
        *core.status.lock().unwrap() = TaskStatus::Waiting;

        let queue_empty = self.shared.queue.lock().unwrap().is_empty();
        if queue_empty && self.shared.slot.try_acquire() {
            *core.status.lock().unwrap() = TaskStatus::Downloading;
            let n = worker_count(core);
            let workers = scheduler::spawn_workers(core, n);
            handle.workers.lock().unwrap().extend(workers);
            scheduler::spawn_persist_loop(core.clone());
            scheduler::spawn_progress_loop(core.clone());
        } else {
            self.shared
                .queue
                .lock()
                .unwrap()
                .push_back(task_id.to_string());
        }
        scheduler::save_meta_now(core);
        scheduler::broadcast_now(core);
        Ok(())
    }

    /// Cancel a task and clean up: stop workers, delete the sidecar and —
    /// unless the task had already completed — the partial download file.
    /// Cancelling a `Waiting` task removes it from the queue without ever
    /// having occupied a slot.
    pub async fn cancel(&self, task_id: &str) -> Result<(), EngineError> {
        let handle = self.get(task_id)?;
        let core = &handle.core;
        let prev = {
            let mut st = core.status.lock().unwrap();
            let prev = st.clone();
            if *st != TaskStatus::Cancelled {
                *st = TaskStatus::Cancelled;
            }
            prev
        };
        scheduler::current_token(core).cancel();
        let workers: Vec<JoinHandle<()>> = handle.workers.lock().unwrap().drain(..).collect();
        for w in workers {
            let _ = w.await;
        }
        core.pool_size.store(0, Ordering::SeqCst);
        scheduler::save_meta_now(core);
        match prev {
            // Downloading held a slot → give it back (wake the dispatcher).
            TaskStatus::Downloading | TaskStatus::Probing => {
                if let Some(gate) = &core.slot {
                    gate.release();
                }
            }
            // Waiting never held a slot; just drop it from the queue.
            TaskStatus::Waiting => {
                self.shared
                    .queue
                    .lock()
                    .unwrap()
                    .retain(|x| x != task_id);
            }
            _ => {}
        }
        let _ = tokio::fs::remove_file(&core.meta_path).await;
        if prev != TaskStatus::Completed {
            let _ = tokio::fs::remove_file(&core.save_path).await;
        }
        scheduler::broadcast_now(core);
        Ok(())
    }

    /// Recover a task from an existing `.pfmeta` sidecar: load, verify the
    /// remote resource is unchanged, restore the ledger **and the options
    /// snapshot** (connections / per-task speed limit / proxy) and start — or
    /// queue — the download. Returns a **new** task id for the recovered instance.
    pub async fn resume_from_meta(&self, meta_path: &Path) -> Result<TaskId, EngineError> {
        self.shared.ensure_dispatcher();
        let meta = TaskMeta::load(meta_path)?;
        validate_headers(&meta.options.headers)?;
        let cfg_snapshot = self.shared.config.read().unwrap().clone();
        let proxy = meta
            .options
            .proxy
            .clone()
            .or(cfg_snapshot.default_proxy.clone());
        let task_client = build_client(proxy.as_deref())?;

        let fresh = probe::probe(&task_client, &meta.url, &meta.options.headers).await?;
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

        let options = meta.options.clone();
        let config = ChunkerConfig::new(options.effective_max_connections(), options.min_chunk_size);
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
        let all_done = chunks.iter().all(|c| c.is_done());
        let id = gen_task_id();
        let task_bucket = options
            .speed_limit_bps
            .filter(|b| *b > 0)
            .map(|b| Arc::new(TokenBucket::new(b)));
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
            options: options.clone(),
            retry_base_backoff_ms: options.retry_base_backoff_ms,
            client: task_client,
            task_bucket,
            global: self.shared.global.clone(),
            slot: Some(self.shared.slot.clone()),
            chunks: Mutex::new(chunks),
            retry_counts: Mutex::new(HashMap::new()),
            status: Mutex::new(TaskStatus::Waiting),
            token: Mutex::new(CancellationToken::new()),
            persist_notify: tokio::sync::Notify::new(),
            save_lock: Mutex::new(()),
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
        self.shared.tasks.lock().unwrap().insert(id.clone(), handle.clone());

        // Ledger already fully done (sidecar saved after the last byte):
        // there is nothing to download — settle the terminal state directly
        // instead of spawning workers that would idle forever. (No slot was
        // acquired, so none is released here.)
        if all_done {
            *core.status.lock().unwrap() = TaskStatus::Completed;
            scheduler::save_meta_now(&core);
            scheduler::broadcast_now(&core);
            return Ok(id);
        }

        self.admit_or_queue(&core, &handle, &id);
        scheduler::broadcast_now(&core);
        Ok(id)
    }

    /// Subscribe to progress frames (all tasks; frames carry `task_id`).
    pub fn subscribe(&self) -> broadcast::Receiver<TaskProgress> {
        self.progress_tx.subscribe()
    }

    /// Subscribe to media-pipeline video events ([`VideoProgress`], one
    /// channel for every video task of this handle; frames carry
    /// `video_task_id`). The plain [`Self::subscribe`] channel is unchanged.
    pub fn subscribe_video(&self) -> broadcast::Receiver<VideoProgress> {
        self.video_tx.subscribe()
    }

    /// Point-in-time snapshot of one video task's state machine position.
    pub fn query_video_status(
        &self,
        video_task_id: &str,
    ) -> Result<VideoTaskStatus, EngineError> {
        let shared = self
            .shared
            .videos
            .lock()
            .unwrap()
            .get(video_task_id)
            .cloned()
            .ok_or_else(|| EngineError::TaskNotFound(video_task_id.to_string()))?;
        Ok(shared.status_snapshot())
    }

    /// Cancel a video task at any stage: cancels both track tasks, kills a
    /// running yt-dlp/ffmpeg child and removes the temp dir + partial output.
    /// The background orchestrator performs the cleanup asynchronously (this
    /// call only arms the cancellation). No-op on already-terminal tasks.
    pub fn cancel_video(&self, video_task_id: &str) -> Result<(), EngineError> {
        let shared = self
            .shared
            .videos
            .lock()
            .unwrap()
            .get(video_task_id)
            .cloned()
            .ok_or_else(|| EngineError::TaskNotFound(video_task_id.to_string()))?;
        if !shared.status_snapshot().is_terminal() {
            shared.token.cancel();
        }
        Ok(())
    }

    /// Absolute path of a task's download file (as created by `create_task`).
    /// The media pipeline uses it to locate finished track files for the
    /// ffmpeg merge; also handy for callers that need the on-disk artifact.
    pub fn task_file_path(&self, task_id: &str) -> Result<PathBuf, EngineError> {
        let handle = self.get(task_id)?;
        Ok(handle.core.save_path.clone())
    }

    /// Point-in-time snapshot of one task's progress.
    pub fn query_progress(&self, task_id: &str) -> Result<TaskProgress, EngineError> {
        let handle = self.get(task_id)?;
        Ok(scheduler::snapshot(&handle.core))
    }

    fn get(&self, task_id: &str) -> Result<Arc<TaskHandle>, EngineError> {
        self.shared
            .tasks
            .lock()
            .unwrap()
            .get(task_id)
            .cloned()
            .ok_or_else(|| EngineError::TaskNotFound(task_id.to_string()))
    }
}

/// Start (or restart) the worker loops + periodic persist/progress loops for a
/// task whose state is already `Downloading`. Used by direct admission
/// (create/resume) and by the dispatcher when a queued task gets a slot.
fn start_run(handle: &Arc<TaskHandle>) {
    let core = &handle.core;
    let n = worker_count(core);
    let workers = scheduler::spawn_workers(core, n);
    handle.workers.lock().unwrap().extend(workers);
    scheduler::spawn_persist_loop(core.clone());
    scheduler::spawn_progress_loop(core.clone());
}

/// One worker per chunk, capped by the effective `max_connections`;
/// single-stream plans get exactly one worker.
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
        assert_eq!(handle.config(), EngineConfig::default());
    }

    #[test]
    fn task_ids_are_unique() {
        let a = gen_task_id();
        let b = gen_task_id();
        assert_ne!(a, b);
    }

    #[test]
    fn slot_gate_counts_and_caps() {
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        let gate = SlotGate::new(2, tx);
        assert!(gate.try_acquire());
        assert!(gate.try_acquire());
        assert!(!gate.try_acquire(), "must refuse above max");
        gate.release();
        assert!(gate.try_acquire());
        gate.set_max(3);
        assert!(gate.try_acquire());
    }

    #[test]
    fn default_config_values() {
        let c = EngineConfig::default();
        assert_eq!(c.max_concurrent_tasks, 3);
        assert_eq!(c.global_speed_limit_bps, None);
        assert_eq!(c.default_proxy, None);
    }

    #[test]
    fn task_options_default_resolves_connections() {
        let o = TaskOptions::default();
        assert_eq!(o.effective_max_connections(), 8);
        assert_eq!(o.speed_limit_bps, None);
        assert_eq!(o.proxy, None);
    }

    #[test]
    fn task_options_wire_format_is_camel_case() {
        let json = serde_json::json!({
            "maxConnections": 4,
            "speedLimitBps": 2048,
            "proxy": "http://p:1"
        });
        let o: TaskOptions = serde_json::from_value(json).unwrap();
        assert_eq!(o.max_connections, Some(4));
        assert_eq!(o.speed_limit_bps, Some(2048));
        assert_eq!(o.proxy.as_deref(), Some("http://p:1"));
        // Empty object → defaults; unknown fields tolerated via default.
        let empty: TaskOptions = serde_json::from_value(serde_json::json!({})).unwrap();
        assert_eq!(empty, TaskOptions::default());
    }

    #[test]
    fn task_status_waiting_serializes_snake_case() {
        assert_eq!(
            serde_json::to_value(TaskStatus::Waiting).unwrap(),
            serde_json::json!("waiting")
        );
    }
}
