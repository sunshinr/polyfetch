//! Integration tests for the engine extensions (see docs/ARCHITECTURE.md §2.2):
//!
//! - global task queue (`TaskStatus::Waiting` + concurrency gate)
//! - per-task rate limiting (token bucket, 8 MiB @ 2 MiB/s ⇒ ≥ 4 s)
//! - two-level limiting (global 4 MiB/s × task 2 MiB/s ⇒ ≈ 2 MiB/s)
//! - HTTP proxy download (in-test minimal forward proxy) + direct-mode bypass
//! - socks5 client construction (compile/feature proof, no live socks server)
//! - `.pfmeta` options snapshot round-trip incl. `resume_from_meta` rebuild
//!
//! All servers are local axum instances (zero external network).

use engine::{EngineConfig, EngineHandle, TaskMeta, TaskOptions, TaskProgress, TaskStatus};
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::sync::atomic::{AtomicU32, AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use axum::body::Body;
use axum::extract::State;
use axum::http::{HeaderMap, Method, StatusCode, Uri};
use axum::response::Response;
use axum::routing::any;
use axum::Router;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

const MIB: u64 = 1024 * 1024;

/* ---------------- fixture server (variable-size data per path) ---------------- */

struct FileCfg {
    data: Arc<Vec<u8>>,
    etag: &'static str,
    delay: Duration,
    filename: &'static str,
    get_hits: AtomicU32,
}

type SState = Arc<HashMap<&'static str, Arc<FileCfg>>>;

/// xorshift noise buffer of arbitrary length.
fn noise(len: usize) -> Arc<Vec<u8>> {
    let mut v = Vec::with_capacity(len);
    let mut x: u64 = 0x9E37_79B9_7F4A_7C15;
    for _ in 0..len {
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        v.push((x >> 32) as u8);
    }
    Arc::new(v)
}

/// `bytes=a-b` (end optional); None when malformed/unsatisfiable.
fn parse_range(header: &str, size: u64) -> Option<(u64, u64)> {
    let spec = header.strip_prefix("bytes=")?;
    let mut it = spec.splitn(2, '-');
    let first = it.next()?.trim();
    if first.is_empty() {
        return None;
    }
    let start: u64 = first.parse().ok()?;
    let end = match it.next() {
        Some(rest) if !rest.trim().is_empty() => rest.trim().parse::<u64>().ok()?,
        _ => size - 1,
    }
    .min(size - 1);
    if start > end {
        return None;
    }
    Some((start, end))
}

fn sliced_body(data: &Arc<Vec<u8>>, start: u64, end: u64, delay: Duration) -> Body {
    if delay.is_zero() {
        Body::from(data[start as usize..=(end as usize)].to_vec())
    } else {
        let data = data.clone();
        Body::from_stream(futures_util::stream::unfold(
            (data, start as usize, end as usize),
            move |(d, off, end)| async move {
                if off > end {
                    return None;
                }
                tokio::time::sleep(delay).await;
                let stop = (off + 16 * 1024).min(end + 1);
                Some((
                    Ok::<_, std::io::Error>(bytes::Bytes::copy_from_slice(&d[off..stop])),
                    (d, stop, end),
                ))
            },
        ))
    }
}

async fn serve(State(st): State<SState>, method: Method, uri: Uri, headers: HeaderMap) -> Response {
    let cfg = st.get(uri.path()).expect("unknown test path");
    let size = cfg.data.len() as u64;
    let range_header = headers
        .get(axum::http::header::RANGE)
        .and_then(|v| v.to_str().ok())
        .map(str::to_string);
    let range = range_header.as_deref().and_then(|h| parse_range(h, size));

    let base = |b: axum::http::response::Builder| {
        b.header(axum::http::header::ETAG, cfg.etag)
            .header(axum::http::header::ACCEPT_RANGES, "bytes")
            .header(axum::http::header::CONTENT_TYPE, "application/octet-stream")
            .header(
                axum::http::header::CONTENT_DISPOSITION,
                format!("attachment; filename=\"{}\"", cfg.filename),
            )
    };

    if method == Method::HEAD {
        return base(Response::builder().status(StatusCode::OK))
            .header(axum::http::header::CONTENT_LENGTH, size)
            .body(Body::empty())
            .unwrap();
    }
    cfg.get_hits.fetch_add(1, Ordering::SeqCst);
    match range {
        Some((start, end)) => base(Response::builder().status(StatusCode::PARTIAL_CONTENT))
            .header(
                axum::http::header::CONTENT_RANGE,
                format!("bytes {start}-{end}/{size}"),
            )
            .header(axum::http::header::CONTENT_LENGTH, end - start + 1)
            .body(sliced_body(&cfg.data, start, end, cfg.delay))
            .unwrap(),
        None => base(Response::builder().status(StatusCode::OK))
            .header(axum::http::header::CONTENT_LENGTH, size)
            .body(sliced_body(&cfg.data, 0, size - 1, cfg.delay))
            .unwrap(),
    }
}

/// entries: (path, data, delay_ms, filename)
async fn spawn_server(entries: &[(&'static str, Arc<Vec<u8>>, u64, &'static str)]) -> String {
    let mut map = HashMap::new();
    for (path, data, delay_ms, filename) in entries {
        map.insert(
            *path,
            Arc::new(FileCfg {
                data: data.clone(),
                etag: "\"pf-rate-etag-v1\"",
                delay: Duration::from_millis(*delay_ms),
                filename,
                get_hits: AtomicU32::new(0),
            }),
        );
    }
    let app = Router::new()
        .route("/r8a", any(serve))
        .route("/r8b", any(serve))
        .route("/r8", any(serve))
        .route("/q1", any(serve))
        .route("/q2", any(serve))
        .route("/q3", any(serve))
        .route("/q4", any(serve))
        .route("/px", any(serve))
        .route("/dx", any(serve))
        .route("/pm", any(serve))
        .route("/any", any(serve))
        .with_state(Arc::new(map) as SState);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    format!("http://{addr}")
}

/* ---------------- minimal in-test HTTP forward proxy ---------------- */

fn find_head_end(buf: &[u8]) -> Option<usize> {
    buf.windows(4)
        .position(|w| w == b"\r\n\r\n")
        .map(|p| p + 4)
}

/// Handle one client connection: parse absolute-URI request heads, rewrite to
/// origin-form, forward, and relay exactly `Content-Length` response-body
/// bytes back (HEAD ⇒ 0). Loops for keep-alive; counts every request.
async fn proxy_serve(stream: &mut TcpStream, counter: &AtomicUsize) -> std::io::Result<()> {
    let mut tmp = [0u8; 16 * 1024];
    loop {
        // ---- read request head ----
        let mut buf: Vec<u8> = Vec::new();
        let head_end = loop {
            if let Some(p) = find_head_end(&buf) {
                break p;
            }
            let n = stream.read(&mut tmp).await?;
            if n == 0 {
                return Ok(()); // client closed
            }
            buf.extend_from_slice(&tmp[..n]);
        };
        let head = String::from_utf8_lossy(&buf[..head_end]).to_string();
        let mut lines = head.split("\r\n");
        let req_line = lines.next().unwrap_or_default();
        let mut parts = req_line.split_whitespace();
        let method = parts.next().unwrap_or("GET").to_string();
        let target = parts.next().unwrap_or("").to_string();
        let rest = target.strip_prefix("http://").unwrap_or(&target);
        let (authority, path) = match rest.find('/') {
            Some(i) => (rest[..i].to_string(), rest[i..].to_string()),
            None => (rest.to_string(), "/".to_string()),
        };
        counter.fetch_add(1, Ordering::SeqCst);

        // ---- rewrite head to origin-form and forward ----
        let mut fwd = format!("{method} {path} HTTP/1.1\r\n");
        for line in head.split("\r\n").skip(1) {
            let lower = line.to_ascii_lowercase();
            if lower.starts_with("proxy-connection:") || lower.starts_with("keep-alive:") {
                continue;
            }
            fwd.push_str(line);
            fwd.push_str("\r\n");
        }
        fwd.push_str("\r\n");
        let mut upstream = TcpStream::connect(&authority).await?;
        upstream.write_all(fwd.as_bytes()).await?;

        // ---- relay response head + exact body length ----
        let mut rbuf: Vec<u8> = Vec::new();
        let rh_end = loop {
            if let Some(p) = find_head_end(&rbuf) {
                break p;
            }
            let n = upstream.read(&mut tmp).await?;
            if n == 0 {
                return Ok(());
            }
            rbuf.extend_from_slice(&tmp[..n]);
        };
        let rhead = String::from_utf8_lossy(&rbuf[..rh_end]).to_string();
        let content_length = rhead
            .to_ascii_lowercase()
            .split("\r\n")
            .find_map(|l| {
                l.strip_prefix("content-length:")
                    .and_then(|v| v.trim().parse::<u64>().ok())
            })
            .unwrap_or(0);
        stream.write_all(&rbuf[..rh_end]).await?;
        let mut body_left = if method.eq_ignore_ascii_case("HEAD") {
            0
        } else {
            content_length
        };
        // Drain any response-body bytes that were already buffered with the head.
        if body_left > 0 {
            let buffered = (rbuf.len() - rh_end) as u64;
            if buffered > 0 {
                let take = buffered.min(body_left) as usize;
                stream.write_all(&rbuf[rh_end..rh_end + take]).await?;
                body_left -= take as u64;
            }
        }
        while body_left > 0 {
            let n = upstream.read(&mut tmp).await?;
            if n == 0 {
                break;
            }
            let take = (n as u64).min(body_left) as usize;
            stream.write_all(&tmp[..take]).await?;
            body_left -= take as u64;
        }
        // keep-alive: loop and parse the next request head
    }
}

async fn run_proxy(listener: TcpListener, counter: Arc<AtomicUsize>) {
    loop {
        let Ok((mut s, _)) = listener.accept().await else { return };
        let c = counter.clone();
        tokio::spawn(async move {
            let _ = proxy_serve(&mut s, &c).await;
        });
    }
}

/// Start the mini proxy; returns (proxy_url, request_counter).
async fn spawn_mini_proxy() -> (String, Arc<AtomicUsize>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let counter = Arc::new(AtomicUsize::new(0));
    tokio::spawn(run_proxy(listener, counter.clone()));
    (format!("http://{addr}"), counter)
}

/* ---------------- shared helpers ---------------- */

fn topts(
    connections: usize,
    min_chunk: u64,
    speed_limit_bps: Option<u64>,
    proxy: Option<String>,
) -> TaskOptions {
    TaskOptions {
        max_connections: Some(connections),
        min_chunk_size: min_chunk,
        retry_base_backoff_ms: 500,
        speed_limit_bps,
        proxy,
        headers: Default::default(),
    }
}

fn config_with(
    global: Option<u64>,
    max_tasks: usize,
    default_proxy: Option<String>,
) -> EngineConfig {
    EngineConfig {
        global_speed_limit_bps: global,
        max_concurrent_tasks: max_tasks,
        default_proxy,
        media_yt_dlp_path: None,
        media_ffmpeg_path: None,
    }
}

async fn wait_for(
    engine: &EngineHandle,
    id: &str,
    mut pred: impl FnMut(&TaskProgress) -> bool,
    timeout: Duration,
    what: &str,
) -> TaskProgress {
    let deadline = Instant::now() + timeout;
    let mut last;
    loop {
        last = engine.query_progress(id).expect("task exists");
        if pred(&last) {
            return last;
        }
        assert!(
            Instant::now() < deadline,
            "timeout waiting for {what}; last progress: {last:?}"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

fn assert_file_sha256(path: &std::path::Path, data: &[u8]) {
    let got = std::fs::read(path).expect("downloaded file must exist");
    assert_eq!(
        Sha256::digest(data).as_slice(),
        Sha256::digest(&got).as_slice(),
        "sha256 mismatch for {}",
        path.display()
    );
}

/* ---------------- 1. per-task rate limit ---------------- */

/// Spec: 8 MiB with a 2 MiB/s task limit ⇒ total ≥ 4 s and < 8 s; sha256 equal.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn task_rate_limit_8mib_at_2mibps() {
    let data = noise(8 * MIB as usize);
    let base = spawn_server(&[("/r8", data.clone(), 0, "rate8m.bin")]).await;
    let dir = tempfile::tempdir().unwrap();
    let engine = EngineHandle::new().unwrap();

    let t0 = Instant::now();
    let id = engine
        .create_task(
            format!("{base}/r8"),
            dir.path(),
            topts(4, MIB, Some(2 * MIB), None),
        )
        .await
        .unwrap();
    let progress = wait_for(
        &engine,
        &id,
        |p| p.status == TaskStatus::Completed,
        Duration::from_secs(60),
        "rate-limited completion",
    )
    .await;
    let elapsed = t0.elapsed();
    assert_eq!(progress.downloaded, 8 * MIB);
    assert!(
        elapsed >= Duration::from_secs(4),
        "8 MiB @ 2 MiB/s must take ≥ 4 s, got {elapsed:?}"
    );
    assert!(
        elapsed < Duration::from_secs(8),
        "8 MiB @ 2 MiB/s must take < 8 s (scheduling slack), got {elapsed:?}"
    );
    assert_file_sha256(&dir.path().join("rate8m.bin"), &data);
}

/* ---------------- 2. two-level limiting ---------------- */

/// Spec: global 4 MiB/s + task 2 MiB/s ⇒ effective ≈2 MiB/s (≈4 s for 8 MiB);
/// a control download with no task limit runs at the global 4 MiB/s (≈2 s).
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn two_level_limiting_global_and_task_buckets() {
    let data = noise(8 * MIB as usize);
    let base = spawn_server(&[
        ("/r8a", data.clone(), 0, "two-8a.bin"),
        ("/r8b", data.clone(), 0, "two-8b.bin"),
    ])
    .await;
    let dir = tempfile::tempdir().unwrap();
    let engine = EngineHandle::new_with_config(config_with(Some(4 * MIB), 3, None)).unwrap();

    // Task A: task bucket 2 MiB/s → effective 2 MiB/s (≈4 s).
    let t0 = Instant::now();
    let a = engine
        .create_task(
            format!("{base}/r8a"),
            dir.path(),
            topts(4, MIB, Some(2 * MIB), None),
        )
        .await
        .unwrap();
    wait_for(
        &engine,
        &a,
        |p| p.status == TaskStatus::Completed,
        Duration::from_secs(60),
        "two-level completion",
    )
    .await;
    let elapsed_a = t0.elapsed();
    assert!(
        elapsed_a >= Duration::from_secs(4),
        "global 4 + task 2 must throttle to ≈2 MiB/s (≥4 s), got {elapsed_a:?}"
    );
    assert!(elapsed_a < Duration::from_secs(8), "got {elapsed_a:?}");
    assert_file_sha256(&dir.path().join("two-8a.bin"), &data);

    // Task B on a fresh engine: global bucket alone (empty start) ⇒ ≈2 s.
    // (Reusing engine A would inherit a full 1 MiB burst left over by the
    // slower task bucket, masking the global cap.)
    let engine_b = EngineHandle::new_with_config(config_with(Some(4 * MIB), 3, None)).unwrap();
    let t1 = Instant::now();
    let b = engine_b
        .create_task(format!("{base}/r8b"), dir.path(), topts(4, MIB, None, None))
        .await
        .unwrap();
    wait_for(
        &engine_b,
        &b,
        |p| p.status == TaskStatus::Completed,
        Duration::from_secs(60),
        "global-only completion",
    )
    .await;
    let elapsed_b = t1.elapsed();
    assert!(
        elapsed_b >= Duration::from_secs(2),
        "global-only 4 MiB/s must take ≥2 s, got {elapsed_b:?}"
    );
    assert!(
        elapsed_b < Duration::from_millis(3500),
        "global-only 4 MiB/s must stay ≈2 s (task bucket absent), got {elapsed_b:?}"
    );
    assert_file_sha256(&dir.path().join("two-8b.bin"), &data);
}

/* ---------------- 3. HTTP proxy ---------------- */

/// Spec: download through an in-test minimal HTTP forward proxy succeeds;
/// a subsequent direct-mode download leaves the proxy request counter untouched.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn http_proxy_download_and_direct_mode_bypasses_proxy() {
    let data = noise(2 * MIB as usize);
    let base = spawn_server(&[
        ("/px", data.clone(), 0, "proxied.bin"),
        ("/dx", data.clone(), 0, "direct.bin"),
    ])
    .await;
    let (proxy_url, counter) = spawn_mini_proxy().await;
    let dir = tempfile::tempdir().unwrap();
    let engine = EngineHandle::new().unwrap();

    let before = counter.load(Ordering::SeqCst);
    let via_proxy = engine
        .create_task(
            format!("{base}/px"),
            dir.path(),
            topts(2, MIB, None, Some(proxy_url.clone())),
        )
        .await
        .unwrap();
    wait_for(
        &engine,
        &via_proxy,
        |p| p.status == TaskStatus::Completed,
        Duration::from_secs(60),
        "proxied completion",
    )
    .await;
    assert_file_sha256(&dir.path().join("proxied.bin"), &data);
    let after_proxy = counter.load(Ordering::SeqCst);
    assert!(
        after_proxy > before,
        "proxied download must pass the proxy (HEAD + GET requests)"
    );

    // Direct mode: no proxy configured → the proxy must see zero new requests.
    let direct = engine
        .create_task(format!("{base}/dx"), dir.path(), topts(2, MIB, None, None))
        .await
        .unwrap();
    wait_for(
        &engine,
        &direct,
        |p| p.status == TaskStatus::Completed,
        Duration::from_secs(60),
        "direct completion",
    )
    .await;
    assert_file_sha256(&dir.path().join("direct.bin"), &data);
    assert_eq!(
        counter.load(Ordering::SeqCst),
        after_proxy,
        "direct-mode download must add 0 proxy requests"
    );
}

/* ---------------- 4. socks5 feature (client construction proof) ---------------- */

/// No live socks server in CI: a socks5:// URL must compile, build a client
/// and fail at connect time (refused port) — proving the `socks` feature and
/// the per-task client construction path without a full socks integration.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn socks5_client_builds_and_attempt_fails_cleanly() {
    let data = noise(MIB as usize);
    let base = spawn_server(&[("/any", data.clone(), 0, "any.bin")]).await;
    let dir = tempfile::tempdir().unwrap();

    // Engine-level default proxy (socks5 to a closed port) applied to a task
    // without explicit proxy.
    let engine = EngineHandle::new_with_config(config_with(
        None,
        3,
        Some("socks5://127.0.0.1:1".into()),
    ))
    .unwrap();
    let r = engine
        .create_task(format!("{base}/any"), dir.path(), TaskOptions::default())
        .await;
    assert!(r.is_err(), "socks5 default proxy to a dead port must fail the probe");

    // Task-level explicit socks5 proxy.
    let engine2 = EngineHandle::new().unwrap();
    let r2 = engine2
        .create_task(
            format!("{base}/any"),
            dir.path(),
            topts(2, MIB, None, Some("socks5://127.0.0.1:1".into())),
        )
        .await;
    assert!(r2.is_err(), "socks5 task proxy to a dead port must fail the probe");

    // Invalid proxy URL must be rejected at client construction.
    let r3 = engine2
        .create_task(
            format!("{base}/any"),
            dir.path(),
            topts(2, MIB, None, Some("not-a-proxy-url".into())),
        )
        .await;
    assert!(r3.is_err(), "invalid proxy URL must error");
}

/* ---------------- 5. .pfmeta options snapshot round-trip ---------------- */

/// Download with a full options snapshot (incl. proxy + speed limit) through
/// the in-test proxy, pause mid-transfer, verify the sidecar carries the
/// snapshot, then rebuild via `resume_from_meta` and complete; a second
/// recovery of the already-complete sidecar settles to Completed directly.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn pfmeta_options_snapshot_roundtrip_and_resume() {
    let data = noise(4 * MIB as usize);
    // Throttled endpoint so the first run can be paused mid-transfer.
    let base = spawn_server(&[("/pm", data.clone(), 8, "pm.bin")]).await;
    let (proxy_url, counter) = spawn_mini_proxy().await;
    let dir = tempfile::tempdir().unwrap();
    let engine = EngineHandle::new().unwrap();

    let options = topts(2, MIB, Some(8 * MIB), Some(proxy_url.clone()));
    let id = engine
        .create_task(format!("{base}/pm"), dir.path(), options.clone())
        .await
        .unwrap();
    wait_for(
        &engine,
        &id,
        |p| p.downloaded > MIB,
        Duration::from_secs(30),
        "mid-transfer",
    )
    .await;
    engine.pause(&id).await.unwrap();
    assert_eq!(engine.query_progress(&id).unwrap().status, TaskStatus::Paused);

    let meta_path = dir.path().join("pm.bin.pfmeta");
    let meta = match TaskMeta::load(&meta_path) {
        Ok(m) => m,
        Err(e) => {
            let raw = std::fs::read_to_string(&meta_path).unwrap_or_else(|_| "<unreadable>".into());
            panic!(
                "sidecar load failed: {e}\n--- raw sidecar ({} bytes) ---\n{raw}",
                raw.len()
            );
        }
    };
    assert_eq!(meta.options, options, "sidecar must snapshot TaskOptions");

    // Fresh engine rebuilds the run purely from the sidecar (options restored:
    // same proxy + per-task speed limit) and completes the remaining bytes.
    let engine2 = EngineHandle::new().unwrap();
    let id2 = engine2.resume_from_meta(&meta_path).await.unwrap();
    wait_for(
        &engine2,
        &id2,
        |p| p.status == TaskStatus::Completed,
        Duration::from_secs(60),
        "resume_from_meta completion",
    )
    .await;
    assert_file_sha256(&dir.path().join("pm.bin"), &data);

    // Recovering an already-complete sidecar must settle to Completed at once
    // (no worker pool, no slot occupation).
    let id3 = engine2.resume_from_meta(&meta_path).await.unwrap();
    let done = wait_for(
        &engine2,
        &id3,
        |p| p.status == TaskStatus::Completed,
        Duration::from_secs(5),
        "complete-sidecar recovery",
    )
    .await;
    assert_eq!(done.status, TaskStatus::Completed);
    assert!(
        counter.load(Ordering::SeqCst) >= 2,
        "both runs must traverse the proxy (probe HEAD + worker GETs)"
    );
}

/* ---------------- 6. global task queue ---------------- */

/// Spec: 4 tasks / concurrency 3 ⇒ 1 Waiting; finishing one frees a slot and
/// the Waiting task transitions to Downloading automatically.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn queue_gate_four_tasks_concurrency_three() {
    let data = noise(4 * MIB as usize);
    let base = spawn_server(&[
        ("/q1", data.clone(), 8, "q1.bin"),
        ("/q2", data.clone(), 8, "q2.bin"),
        ("/q3", data.clone(), 8, "q3.bin"),
        ("/q4", data.clone(), 8, "q4.bin"),
    ])
    .await;
    let dir = tempfile::tempdir().unwrap();
    let engine = EngineHandle::new_with_config(config_with(None, 3, None)).unwrap();

    let mut ids = Vec::new();
    for i in 1..=4 {
        let id = engine
            .create_task(format!("{base}/q{i}"), dir.path(), topts(1, MIB, None, None))
            .await
            .unwrap();
        ids.push(id);
    }

    // First three run, fourth is queued (Waiting).
    for id in &ids[0..3] {
        assert_eq!(
            engine.query_progress(id).unwrap().status,
            TaskStatus::Downloading,
            "task {id} should be downloading"
        );
    }
    let waiting = wait_for(
        &engine,
        &ids[3],
        |p| p.status == TaskStatus::Waiting,
        Duration::from_secs(5),
        "fourth task Waiting",
    )
    .await;
    assert_eq!(waiting.status, TaskStatus::Waiting);

    // Freeing a slot (cancel) promotes the Waiting task to Downloading.
    engine.cancel(&ids[0]).await.unwrap();
    wait_for(
        &engine,
        &ids[3],
        |p| p.status == TaskStatus::Downloading,
        Duration::from_secs(10),
        "Waiting → Downloading after slot freed",
    )
    .await;

    for id in &ids[1..] {
        wait_for(
            &engine,
            id,
            |p| p.status == TaskStatus::Completed,
            Duration::from_secs(60),
            "queued task completion",
        )
        .await;
    }
    assert_file_sha256(&dir.path().join("q2.bin"), &data);
    assert_file_sha256(&dir.path().join("q3.bin"), &data);
    assert_file_sha256(&dir.path().join("q4.bin"), &data);
    assert!(
        !dir.path().join("q1.bin").exists(),
        "cancelled task's partial file must be removed"
    );
}

/// Paused tasks release their slot (Waiting tasks start), and a resumed task
/// under a saturated gate re-enters the queue as Waiting.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn pause_releases_slot_and_resume_requeues_when_saturated() {
    let data = noise(4 * MIB as usize);
    let base = spawn_server(&[
        ("/q1", data.clone(), 8, "p1.bin"),
        ("/q2", data.clone(), 8, "p2.bin"),
        ("/q3", data.clone(), 8, "p3.bin"),
        ("/q4", data.clone(), 8, "p4.bin"),
    ])
    .await;
    let dir = tempfile::tempdir().unwrap();
    let engine = EngineHandle::new_with_config(config_with(None, 3, None)).unwrap();

    let mut ids = Vec::new();
    for i in 1..=4 {
        let id = engine
            .create_task(format!("{base}/q{i}"), dir.path(), topts(1, MIB, None, None))
            .await
            .unwrap();
        ids.push(id);
    }
    wait_for(
        &engine,
        &ids[3],
        |p| p.status == TaskStatus::Waiting,
        Duration::from_secs(5),
        "fourth task Waiting",
    )
    .await;

    // Pause the first task mid-transfer → its slot frees → task 4 starts.
    wait_for(
        &engine,
        &ids[0],
        |p| p.downloaded > MIB,
        Duration::from_secs(10),
        "first task mid-transfer",
    )
    .await;
    engine.pause(&ids[0]).await.unwrap();
    assert_eq!(engine.query_progress(&ids[0]).unwrap().status, TaskStatus::Paused);
    wait_for(
        &engine,
        &ids[3],
        |p| p.status == TaskStatus::Downloading,
        Duration::from_secs(10),
        "Waiting task starts after pause freed a slot",
    )
    .await;

    // Resume while the gate is saturated (q2/q3/q4 downloading) → re-queued.
    engine.resume(&ids[0]).await.unwrap();
    wait_for(
        &engine,
        &ids[0],
        |p| p.status == TaskStatus::Waiting,
        Duration::from_secs(5),
        "resumed task re-queued as Waiting",
    )
    .await;

    // Cancel one running task → the re-queued task starts and completes.
    engine.cancel(&ids[1]).await.unwrap();
    wait_for(
        &engine,
        &ids[0],
        |p| p.status == TaskStatus::Downloading,
        Duration::from_secs(10),
        "re-queued task starts after cancel",
    )
    .await;
    for id in [&ids[0], &ids[2], &ids[3]] {
        wait_for(
            &engine,
            id,
            |p| p.status == TaskStatus::Completed,
            Duration::from_secs(60),
            "completion after requeue dance",
        )
        .await;
    }
    assert_file_sha256(&dir.path().join("p1.bin"), &data);
    assert_file_sha256(&dir.path().join("p3.bin"), &data);
    assert_file_sha256(&dir.path().join("p4.bin"), &data);
    assert!(!dir.path().join("p2.bin").exists());
}

/* ---------------- server unit tests ---------------- */

#[cfg(test)]
mod server_tests {
    use super::*;

    #[test]
    fn parse_range_variants() {
        assert_eq!(parse_range("bytes=0-99", 1000), Some((0, 99)));
        assert_eq!(parse_range("bytes=500-", 1000), Some((500, 999)));
        assert_eq!(parse_range("bytes=999-5000", 1000), Some((999, 999)));
        assert_eq!(parse_range("bytes=1000-", 1000), None);
        assert_eq!(parse_range("junk", 1000), None);
    }
}
