//! Integration tests for the download engine, backed by a local axum HTTP
//! server (no external network).
//!
//! Endpoints:
//! - `/data16m` — normal server: HEAD + GET + Range(206) + ETag + Content-Disposition
//! - `/slow`    — same but throttled (per-16 KiB sleep) for pause/resume tests
//! - `/norange` — ignores `Range` entirely (answers full 200s, HEAD has no
//!                Accept-Ranges) → engine must downgrade to single stream
//! - `/flaky`   — normal, but the first 2 Range GETs are cut mid-response
//!                (forced connection abort) → engine must retry and recover
//!
//! Fixture: one 16 MiB buffer of xorshift noise shared by all endpoints;
//! every successful download is verified byte-for-byte via SHA-256.

use engine::{EngineHandle, TaskOptions, TaskProgress, TaskStatus};
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::io::ErrorKind;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use axum::body::Body;
use axum::extract::State;
use axum::http::{HeaderMap, Method, StatusCode, Uri};
use axum::response::Response;
use axum::routing::any;
use axum::Router;

const DATA_LEN: usize = 16 * 1024 * 1024;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Mode {
    Normal,
    NoRange,
    Flaky,
}

struct FileCfg {
    data: Arc<Vec<u8>>,
    etag: &'static str,
    mode: Mode,
    delay: Duration,
    range_get_hits: AtomicU32,
    filename: Option<&'static str>,
}

type AppState = Arc<HashMap<&'static str, Arc<FileCfg>>>;

fn make_data() -> Arc<Vec<u8>> {
    let mut v = Vec::with_capacity(DATA_LEN);
    let mut x: u64 = 0x243F_6A88_85A3_08D3;
    for _ in 0..DATA_LEN {
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        v.push((x >> 32) as u8);
    }
    Arc::new(v)
}

/// `bytes=a-b` (end optional); returns None when malformed or unsatisfiable.
fn parse_range(header: &str, size: u64) -> Option<(u64, u64)> {
    let spec = header.strip_prefix("bytes=")?;
    let mut it = spec.splitn(2, '-');
    let first = it.next()?.trim();
    if first.is_empty() {
        return None; // suffix ranges are not needed by this engine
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

fn full_or_slice_body(data: &Arc<Vec<u8>>, start: u64, end: u64, delay: Duration) -> Body {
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

fn disconnect_body() -> Body {
    Body::from_stream(futures_util::stream::once(async {
        Err::<bytes::Bytes, std::io::Error>(std::io::Error::new(
            ErrorKind::ConnectionAborted,
            "forced disconnect",
        ))
    }))
}

async fn serve(State(st): State<AppState>, method: Method, uri: Uri, headers: HeaderMap) -> Response {
    let cfg = st.get(uri.path()).expect("unknown test path");
    let size = cfg.data.len() as u64;
    let range_header = headers
        .get(axum::http::header::RANGE)
        .and_then(|v| v.to_str().ok())
        .map(str::to_string);
    let mut range = range_header.as_deref().and_then(|h| parse_range(h, size));
    // NoRange mode: the server ignores the Range header entirely.
    if cfg.mode == Mode::NoRange {
        range = None;
    }

    let base_headers = |b: axum::http::response::Builder| {
        let b = b
            .header(axum::http::header::ETAG, cfg.etag)
            .header(
                axum::http::header::LAST_MODIFIED,
                "Wed, 21 Oct 2026 07:28:00 GMT",
            )
            .header(axum::http::header::CONTENT_TYPE, "application/octet-stream");
        let b = if cfg.mode == Mode::NoRange {
            b
        } else {
            b.header(axum::http::header::ACCEPT_RANGES, "bytes")
        };
        match cfg.filename {
            Some(name) => b.header(
                axum::http::header::CONTENT_DISPOSITION,
                format!("attachment; filename=\"{name}\""),
            ),
            None => b,
        }
    };

    if method == Method::HEAD {
        return base_headers(Response::builder().status(StatusCode::OK))
            .header(axum::http::header::CONTENT_LENGTH, size)
            .body(Body::empty())
            .unwrap();
    }

    if cfg.mode == Mode::Flaky {
        if let Some((start, end)) = range {
            let hits = cfg.range_get_hits.fetch_add(1, Ordering::SeqCst) + 1;
            if hits <= 2 {
                // Simulate a dropped connection right after the response head.
                return base_headers(Response::builder().status(StatusCode::PARTIAL_CONTENT))
                    .header(
                        axum::http::header::CONTENT_RANGE,
                        format!("bytes {start}-{end}/{size}"),
                    )
                    .header(axum::http::header::CONTENT_LENGTH, end - start + 1)
                    .body(disconnect_body())
                    .unwrap();
            }
        }
    }

    match range {
        Some((start, end)) => {
            let len = end - start + 1;
            base_headers(Response::builder().status(StatusCode::PARTIAL_CONTENT))
                .header(
                    axum::http::header::CONTENT_RANGE,
                    format!("bytes {start}-{end}/{size}"),
                )
                .header(axum::http::header::CONTENT_LENGTH, len)
                .body(full_or_slice_body(&cfg.data, start, end, cfg.delay))
                .unwrap()
        }
        None => {
            // NoRange mode (and plain GETs): full body, server ignores Range.
            base_headers(Response::builder().status(StatusCode::OK))
                .header(axum::http::header::CONTENT_LENGTH, size)
                .body(full_or_slice_body(&cfg.data, 0, size - 1, cfg.delay))
                .unwrap()
        }
    }
}

async fn spawn_server(entries: &[(&'static str, Mode, u64, Option<&'static str>)]) -> String {
    let data = make_data();
    let mut map = HashMap::new();
    for (path, mode, delay_ms, filename) in entries {
        map.insert(
            *path,
            Arc::new(FileCfg {
                data: data.clone(),
                etag: "\"poly-test-etag-v1\"",
                mode: *mode,
                delay: Duration::from_millis(*delay_ms),
                range_get_hits: AtomicU32::new(0),
                filename: *filename,
            }),
        );
    }
    let app = Router::new()
        .route("/data16m", any(serve))
        .route("/slow", any(serve))
        .route("/norange", any(serve))
        .route("/flaky", any(serve))
        .with_state(Arc::new(map) as AppState);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    format!("http://{addr}")
}

fn opts(connections: usize, backoff_ms: u64) -> TaskOptions {
    TaskOptions {
        max_connections: Some(connections),
        min_chunk_size: 1024 * 1024,
        retry_base_backoff_ms: backoff_ms,
        speed_limit_bps: None,
        proxy: None,
        headers: Default::default(),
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

/// Case 1: 4-connection download of 8 MiB-equivalent fixture; final file
/// sha256 equals the source; a Completed frame arrives via broadcast.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn four_connection_download_sha256_matches() {
    let data = make_data();
    let base = spawn_server(&[("/data16m", Mode::Normal, 0, Some("poly16m.bin"))]).await;
    let dir = tempfile::tempdir().unwrap();
    let engine = EngineHandle::new().unwrap();
    let mut rx = engine.subscribe();

    let id = engine
        .create_task(format!("{base}/data16m"), dir.path(), opts(4, 500))
        .await
        .unwrap();

    let progress = wait_for(
        &engine,
        &id,
        |p| p.status == TaskStatus::Completed,
        Duration::from_secs(60),
        "completion",
    )
    .await;
    assert_eq!(progress.total, Some(DATA_LEN as u64));
    assert_eq!(progress.downloaded, DATA_LEN as u64);

    assert_file_sha256(&dir.path().join("poly16m.bin"), &data);

    let mut completed_frame = false;
    while let Ok(frame) = rx.try_recv() {
        if frame.task_id == id && frame.status == TaskStatus::Completed {
            completed_frame = true;
        }
    }
    assert!(completed_frame, "a Completed TaskProgress frame must be broadcast");
}

/// Case 2: pause mid-download (state frozen, bytes stop), resume, complete,
/// sha256 matches.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn pause_resume_completes_with_matching_sha256() {
    let data = make_data();
    let base = spawn_server(&[("/slow", Mode::Normal, 5, Some("slow.bin"))]).await;
    let dir = tempfile::tempdir().unwrap();
    let engine = EngineHandle::new().unwrap();

    let id = engine
        .create_task(format!("{base}/slow"), dir.path(), opts(4, 500))
        .await
        .unwrap();

    wait_for(
        &engine,
        &id,
        |p| p.status == TaskStatus::Downloading && p.downloaded > 2 * 1024 * 1024,
        Duration::from_secs(30),
        "mid-download",
    )
    .await;

    engine.pause(&id).await.unwrap();
    let paused = engine.query_progress(&id).unwrap();
    assert_eq!(paused.status, TaskStatus::Paused);
    let frozen = paused.downloaded;
    assert!(frozen < DATA_LEN as u64, "must pause before completion");

    tokio::time::sleep(Duration::from_millis(400)).await;
    let still = engine.query_progress(&id).unwrap();
    assert_eq!(still.downloaded, frozen, "bytes must not advance while paused");
    assert_eq!(still.status, TaskStatus::Paused);

    engine.resume(&id).await.unwrap();
    let resumed = engine
        .query_progress(&id)
        .unwrap();
    assert_eq!(resumed.status, TaskStatus::Downloading);

    let final_progress = wait_for(
        &engine,
        &id,
        |p| p.status == TaskStatus::Completed,
        Duration::from_secs(60),
        "completion after resume",
    )
    .await;
    assert_eq!(final_progress.downloaded, DATA_LEN as u64);
    assert_file_sha256(&dir.path().join("slow.bin"), &data);
}

/// Case 3: server ignores Range (full 200s, no Accept-Ranges on HEAD) →
/// the engine must degrade to a single-stream plan and still succeed.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn range_ignoring_server_downgrades_to_single_stream() {
    let data = make_data();
    let base = spawn_server(&[("/norange", Mode::NoRange, 2, Some("norange.bin"))]).await;
    let dir = tempfile::tempdir().unwrap();
    let engine = EngineHandle::new().unwrap();

    let id = engine
        .create_task(format!("{base}/norange"), dir.path(), opts(4, 500))
        .await
        .unwrap();

    let progress = wait_for(
        &engine,
        &id,
        |p| p.status == TaskStatus::Completed,
        Duration::from_secs(60),
        "completion",
    )
    .await;

    assert_eq!(progress.chunks.len(), 1, "must plan exactly one stream");
    assert!(progress.chunks[0].is_open_ended(), "single-stream plan is open-ended");
    assert_eq!(progress.downloaded, DATA_LEN as u64);
    assert_file_sha256(&dir.path().join("norange.bin"), &data);
}

/// Case 4: server cuts the first 2 Range GETs mid-response → exponential
/// back-off retries recover and the download completes with matching sha256.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn flaky_server_retries_dropped_connections() {
    let data = make_data();
    let base = spawn_server(&[("/flaky", Mode::Flaky, 2, Some("flaky.bin"))]).await;
    let dir = tempfile::tempdir().unwrap();
    let engine = EngineHandle::new().unwrap();

    let id = engine
        .create_task(format!("{base}/flaky"), dir.path(), opts(4, 50))
        .await
        .unwrap();

    let progress = wait_for(
        &engine,
        &id,
        |p| p.status == TaskStatus::Completed,
        Duration::from_secs(60),
        "completion after retries",
    )
    .await;
    assert_eq!(progress.downloaded, DATA_LEN as u64);
    assert_file_sha256(&dir.path().join("flaky.bin"), &data);
}

#[cfg(test)]
mod server_tests {
    use super::*;

    #[test]
    fn parse_range_variants() {
        assert_eq!(parse_range("bytes=0-99", 1000), Some((0, 99)));
        assert_eq!(parse_range("bytes=500-", 1000), Some((500, 999)));
        // End beyond size is clamped to the last byte (RFC 7233).
        assert_eq!(parse_range("bytes=999-5000", 1000), Some((999, 999)));
        // Start beyond size is unsatisfiable.
        assert_eq!(parse_range("bytes=1000-", 1000), None);
        assert_eq!(parse_range("bytes=-500", 1000), None); // suffix form unsupported
        assert_eq!(parse_range("junk", 1000), None);
    }
}
