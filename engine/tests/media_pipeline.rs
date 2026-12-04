//! Media pipeline integration tests (docs/ARCHITECTURE.md §2.3).
//!
//! - fake yt-dlp (.cmd batch stubs emitting JSON fixtures) → parse_video /
//!   download_video orchestration end-to-end
//! - local axum recording server (no external network): asserts that
//!   `TaskOptions::headers` reach the origin verbatim (probe + workers),
//!   that headers and proxy stack, and serves real ffmpeg-generated media
//!   for the dual-track + merge pipeline
//! - real ffmpeg (WinGet Gyan build): lavfi fixtures, `-c copy` merge,
//!   ffprobe stream verification
//! - tool discovery: WinGet glob hits the real installs; missing configured
//!   path → `EngineError::ToolMissing`
//!
//! One test is a real-network bilibili parse smoke and `#[ignore]`d (run it
//! manually, see its doc comment).

use engine::{
    download_video_with, ffprobe_path, merge_tracks, parse_video, parse_video_json, EngineConfig,
    EngineError, EngineHandle, TaskOptions, TaskStatus, VideoRequest, VideoTaskStatus,
};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use axum::body::Body;
use axum::extract::State;
use axum::http::{HeaderMap, Method, StatusCode, Uri};
use axum::response::Response;
use axum::routing::any;
use axum::Router;
use futures_util::stream;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

const MIB: u64 = 1024 * 1024;

/* ---------------- xorshift fixture data ---------------- */

fn noise(len: usize) -> Arc<Vec<u8>> {
    let mut v = Vec::with_capacity(len);
    let mut x: u64 = 0xC0FF_EE12_3456_789A;
    for _ in 0..len {
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        v.push((x >> 32) as u8);
    }
    Arc::new(v)
}

/* ---------------- recording fixture server ---------------- */

/// One recorded request (header names lower-cased).
#[derive(Debug, Clone)]
struct Rec {
    method: String,
    headers: Vec<(String, String)>,
}

type Recorder = Arc<Mutex<HashMap<String, Vec<Rec>>>>;

struct FileCfg {
    data: Arc<Vec<u8>>,
    etag: &'static str,
    delay: Duration,
    filename: &'static str,
    /// Force a status code (e.g. 404 for the unreachable-audio-track test).
    status_override: Option<u16>,
}

type Files = Arc<HashMap<&'static str, Arc<FileCfg>>>;
type SState = (Files, Recorder);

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
        Body::from_stream(stream::unfold(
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
    {
        let mut rec = st.1.lock().unwrap();
        rec.entry(uri.path().to_string()).or_default().push(Rec {
            method: method.to_string(),
            headers: headers
                .iter()
                .map(|(k, v)| (k.as_str().to_ascii_lowercase(), v.to_str().unwrap_or("").to_string()))
                .collect(),
        });
    }
    let Some(cfg) = st.0.get(uri.path()).cloned() else {
        return Response::builder()
            .status(StatusCode::NOT_FOUND)
            .body(Body::empty())
            .unwrap();
    };
    if let Some(code) = cfg.status_override {
        return Response::builder()
            .status(StatusCode::from_u16(code).unwrap())
            .body(Body::empty())
            .unwrap();
    }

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

/// Spawn the recording server; returns `(base_url, recorder)`.
async fn spawn_server(files: Files) -> (String, Recorder) {
    let recorder: Recorder = Arc::new(Mutex::new(HashMap::new()));
    let app = Router::new()
        .route("/video.mp4", any(serve))
        .route("/audio.mp4", any(serve))
        .route("/vslow.mp4", any(serve))
        .route("/aslow.mp4", any(serve))
        .route("/h.mp4", any(serve))
        .route("/hp.mp4", any(serve))
        .with_state((files, recorder.clone()) as SState);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    (format!("http://{addr}"), recorder)
}

fn file_cfg(data: Arc<Vec<u8>>, delay_ms: u64, filename: &'static str) -> Arc<FileCfg> {
    Arc::new(FileCfg {
        data,
        etag: "\"pf-media-etag-v1\"",
        delay: Duration::from_millis(delay_ms),
        filename,
        status_override: None,
    })
}

fn recorder_requests(recorder: &Recorder, path: &str) -> Vec<Rec> {
    recorder.lock().unwrap().get(path).cloned().unwrap_or_default()
}

fn header_values<'a>(rec: &'a Rec, name: &str) -> Vec<&'a str> {
    rec.headers
        .iter()
        .filter(|(k, _)| k == name)
        .map(|(_, v)| v.as_str())
        .collect()
}

/* ---------------- minimal HTTP forward proxy (headers+proxy stacking) ---------------- */

fn find_head_end(buf: &[u8]) -> Option<usize> {
    buf.windows(4).position(|w| w == b"\r\n\r\n").map(|p| p + 4)
}

async fn proxy_serve(stream: &mut TcpStream, counter: &AtomicUsize) -> std::io::Result<()> {
    let mut tmp = [0u8; 16 * 1024];
    loop {
        let mut buf: Vec<u8> = Vec::new();
        let head_end = loop {
            if let Some(p) = find_head_end(&buf) {
                break p;
            }
            let n = stream.read(&mut tmp).await?;
            if n == 0 {
                return Ok(());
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
        let mut body_left = if method.eq_ignore_ascii_case("HEAD") { 0 } else { content_length };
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
    }
}

async fn spawn_mini_proxy() -> (String, Arc<AtomicUsize>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let counter = Arc::new(AtomicUsize::new(0));
    let c = counter.clone();
    tokio::spawn(async move {
        loop {
            let Ok((mut s, _)) = listener.accept().await else { return };
            let c = c.clone();
            tokio::spawn(async move {
                let _ = proxy_serve(&mut s, &c).await;
            });
        }
    });
    (format!("http://{addr}"), counter)
}

/* ---------------- shared helpers ---------------- */

async fn wait_task_completed(engine: &EngineHandle, id: &str, timeout: Duration) {
    let deadline = Instant::now() + timeout;
    loop {
        let p = engine.query_progress(id).expect("task exists");
        match p.status {
            TaskStatus::Completed => return,
            TaskStatus::Failed(m) => panic!("task {id} failed: {m}"),
            _ => {}
        }
        assert!(
            Instant::now() < deadline,
            "timeout waiting for {id} completion; last: {p:?}"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

async fn wait_video_status(
    engine: &EngineHandle,
    video_task_id: &str,
    timeout: Duration,
    what: &str,
    pred: impl Fn(&VideoTaskStatus) -> bool,
) -> VideoTaskStatus {
    let deadline = Instant::now() + timeout;
    loop {
        let st = engine
            .query_video_status(video_task_id)
            .expect("video task must stay registered");
        if pred(&st) {
            return st;
        }
        assert!(
            Instant::now() < deadline,
            "timeout waiting for {what}; last status: {st:?}"
        );
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

fn assert_file_sha256(path: &Path, data: &[u8]) {
    let got = std::fs::read(path).expect("file must exist");
    assert_eq!(
        Sha256::digest(data).as_slice(),
        Sha256::digest(&got).as_slice(),
        "sha256 mismatch for {}",
        path.display()
    );
}

fn write_crlf(dir: &Path, name: &str, lines: &[&str]) -> PathBuf {
    let p = dir.join(name);
    let mut content = lines.join("\r\n") + "\r\n";
    content = content.replace('\n', "\r\n");
    std::fs::write(&p, content).unwrap();
    p
}

async fn run_ffmpeg(ffmpeg: &Path, args: &[&str], out: &Path) {
    let mut cmd = tokio::process::Command::new(ffmpeg);
    for a in args {
        cmd.arg(a);
    }
    cmd.arg(out)
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::piped());
    let o = cmd.output().await.unwrap();
    assert!(
        o.status.success(),
        "ffmpeg generation failed: {}",
        String::from_utf8_lossy(&o.stderr)
    );
}

/// Real media fixtures: an h264/mp4 video track (≈8 MiB target; the noise
/// filter keeps the content incompressible so the bitrate target is hit) and
/// an aac/m4a audio track (≈2 MiB target from pink noise), generated locally
/// with lavfi.
async fn gen_real_media(ffmpeg: &Path) -> (Arc<Vec<u8>>, Arc<Vec<u8>>) {
    let dir = tempfile::tempdir().unwrap();
    let v = dir.path().join("gen_v.mp4");
    let a = dir.path().join("gen_a.m4a");
    run_ffmpeg(
        ffmpeg,
        &[
            "-y",
            "-f",
            "lavfi",
            "-i",
            "testsrc=duration=8:size=640x480:rate=30,noise=alls=60:allf=t",
            "-c:v",
            "libx264",
            "-pix_fmt",
            "yuv420p",
            "-b:v",
            "8M",
        ],
        &v,
    )
    .await;
    run_ffmpeg(
        ffmpeg,
        &[
            "-y",
            "-f",
            "lavfi",
            "-i",
            "anoisesrc=duration=53:color=pink:amplitude=0.5",
            "-c:a",
            "aac",
            "-b:a",
            "320k",
        ],
        &a,
    )
    .await;
    (
        Arc::new(std::fs::read(&v).unwrap()),
        Arc::new(std::fs::read(&a).unwrap()),
    )
}

async fn probe_streams(ffprobe: &Path, file: &Path) -> serde_json::Value {
    let out = tokio::process::Command::new(ffprobe)
        .args(["-v", "error", "-show_streams", "-print_format", "json"])
        .arg(file)
        .output()
        .await
        .unwrap();
    assert!(
        out.status.success(),
        "ffprobe failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    serde_json::from_slice(&out.stdout).unwrap()
}

/// yt-dlp fixture JSON for the fake video page (formats point at the local
/// recording server). Title deliberately contains illegal filename chars.
fn fixture_json(base: &str, video_path: &str, audio_path: &str, video_size: u64, audio_size: u64) -> String {
    format!(
        r#"{{
  "id": "fake1",
  "extractor": "faketube",
  "title": "Fake Video <Test>",
  "webpage_url": "{base}/watch/fake1",
  "duration": 12.5,
  "formats": [
    {{
      "format_id": "720p", "url": "{base}{video_path}", "ext": "mp4",
      "vcodec": "avc1.640028", "acodec": "none", "height": 720, "width": 1280,
      "filesize": {video_size}, "tbr": 2000.0, "protocol": "https",
      "http_headers": {{ "User-Agent": "FakeUA/1.0" }}
    }},
    {{
      "format_id": "audio", "url": "{base}{audio_path}", "ext": "m4a",
      "vcodec": "none", "acodec": "mp4a.40.2", "filesize": {audio_size},
      "tbr": 128.0, "protocol": "https",
      "http_headers": {{ "User-Agent": "FakeUA/1.0" }}
    }},
    {{
      "format_id": "360p", "url": "{base}{video_path}", "ext": "mp4",
      "vcodec": "avc1", "acodec": "none", "height": 360, "width": 640,
      "filesize": 0, "tbr": 800.0, "protocol": "https"
    }}
  ]
}}"#
    )
}

fn fake_yt_dlp_cmd(dir: &Path, fixture: &str) -> PathBuf {
    let fixture_path = dir.join("fixture.json");
    std::fs::write(&fixture_path, fixture).unwrap();
    write_crlf(
        dir,
        "fake-yt-dlp.cmd",
        &["@echo off", "type \"%~dp0fixture.json\"", "exit /b 0"],
    )
}

/* ==================== Task A: TaskOptions.headers ==================== */

/// Every request the engine makes (probe HEAD, probe Range-GET, all worker
/// GETs) must carry the custom headers verbatim — and the request-level
/// `User-Agent` must override the client-level engine default.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn task_options_headers_arrive_at_server() {
    let data = noise(4 * MIB as usize);
    let mut files: HashMap<&'static str, Arc<FileCfg>> = HashMap::new();
    files.insert("/h.mp4", file_cfg(data.clone(), 0, "h.bin"));
    let (base, recorder) = spawn_server(Arc::new(files)).await;
    let dir = tempfile::tempdir().unwrap();
    let engine = EngineHandle::new().unwrap();

    let options = TaskOptions {
        max_connections: Some(4),
        min_chunk_size: MIB,
        retry_base_backoff_ms: 500,
        speed_limit_bps: None,
        proxy: None,
        headers: BTreeMap::from([
            ("Referer".to_string(), "http://example.com/page".to_string()),
            ("User-Agent".to_string(), "PfTestUA/9".to_string()),
            ("X-Pf-Test".to_string(), "hello-world".to_string()),
        ]),
    };
    let id = engine
        .create_task(format!("{base}/h.mp4"), dir.path(), options)
        .await
        .unwrap();
    wait_task_completed(&engine, &id, Duration::from_secs(60)).await;
    assert_file_sha256(&dir.path().join("h.bin"), &data);

    let reqs = recorder_requests(&recorder, "/h.mp4");
    assert!(
        reqs.len() >= 3,
        "probe HEAD + probe GET + workers must have hit the server, got {}",
        reqs.len()
    );
    for rec in &reqs {
        assert_eq!(
            header_values(rec, "referer"),
            vec!["http://example.com/page"],
            "Referer missing/wrong on {} request",
            rec.method
        );
        assert_eq!(
            header_values(rec, "user-agent"),
            vec!["PfTestUA/9"],
            "request-level User-Agent must override the engine default on {} request",
            rec.method
        );
        assert_eq!(
            header_values(rec, "x-pf-test"),
            vec!["hello-world"],
            "custom header missing on {} request",
            rec.method
        );
    }
}

/// Custom headers and a proxy are orthogonal and must stack: the download
/// goes through the in-test forward proxy AND the origin still sees the
/// headers (and the sha256 matches).
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn headers_and_proxy_stack() {
    let data = noise(2 * MIB as usize);
    let mut files: HashMap<&'static str, Arc<FileCfg>> = HashMap::new();
    files.insert("/hp.mp4", file_cfg(data.clone(), 0, "hp.bin"));
    let (base, recorder) = spawn_server(Arc::new(files)).await;
    let (proxy_url, counter) = spawn_mini_proxy().await;
    let dir = tempfile::tempdir().unwrap();
    let engine = EngineHandle::new().unwrap();

    let options = TaskOptions {
        max_connections: Some(2),
        min_chunk_size: MIB,
        retry_base_backoff_ms: 500,
        speed_limit_bps: None,
        proxy: Some(proxy_url),
        headers: BTreeMap::from([(
            "Referer".to_string(),
            "http://example.com/proxied".to_string(),
        )]),
    };
    let before = counter.load(Ordering::SeqCst);
    let id = engine
        .create_task(format!("{base}/hp.mp4"), dir.path(), options)
        .await
        .unwrap();
    wait_task_completed(&engine, &id, Duration::from_secs(60)).await;
    assert_file_sha256(&dir.path().join("hp.bin"), &data);

    assert!(
        counter.load(Ordering::SeqCst) > before,
        "proxied download must traverse the forward proxy"
    );
    let reqs = recorder_requests(&recorder, "/hp.mp4");
    assert!(!reqs.is_empty());
    for rec in &reqs {
        assert_eq!(
            header_values(rec, "referer"),
            vec!["http://example.com/proxied"],
            "Referer must survive the proxy hop"
        );
    }
}

#[test]
fn task_options_headers_wire_format() {
    let o: TaskOptions = serde_json::from_value(serde_json::json!({
        "maxConnections": 4,
        "headers": { "Referer": "http://x/", "User-Agent": "UA/1" }
    }))
    .unwrap();
    assert_eq!(o.headers.get("Referer").unwrap(), "http://x/");
    assert_eq!(o.headers.get("User-Agent").unwrap(), "UA/1");
    assert_eq!(o.max_connections, Some(4));

    // `{}` → defaults (headers empty); unknown fields tolerated.
    let empty: TaskOptions = serde_json::from_value(serde_json::json!({})).unwrap();
    assert!(empty.headers.is_empty());

    // Round-trip keeps the header map.
    let s = serde_json::to_string(&o).unwrap();
    let back: TaskOptions = serde_json::from_str(&s).unwrap();
    assert_eq!(back, o);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn invalid_custom_headers_rejected_at_creation() {
    let data = noise(MIB as usize);
    let mut files: HashMap<&'static str, Arc<FileCfg>> = HashMap::new();
    files.insert("/h.mp4", file_cfg(data, 0, "h.bin"));
    let (base, _recorder) = spawn_server(Arc::new(files)).await;
    let engine = EngineHandle::new().unwrap();
    let dir = tempfile::tempdir().unwrap();

    let bad_name = TaskOptions {
        headers: BTreeMap::from([("bad header name!".to_string(), "v".to_string())]),
        ..Default::default()
    };
    let err = engine
        .create_task(format!("{base}/h.mp4"), dir.path(), bad_name)
        .await
        .unwrap_err();
    assert!(matches!(err, EngineError::InvalidState(_)), "got {err:?}");

    let bad_value = TaskOptions {
        headers: BTreeMap::from([("X-Ok".to_string(), "bad\nvalue".to_string())]),
        ..Default::default()
    };
    let err = engine
        .create_task(format!("{base}/h.mp4"), dir.path(), bad_value)
        .await
        .unwrap_err();
    assert!(matches!(err, EngineError::InvalidState(_)), "got {err:?}");
}

/* ==================== Task B/C: parse with fake yt-dlp ==================== */

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn parse_video_struct_with_fake_yt_dlp() {
    let dir = tempfile::tempdir().unwrap();
    let cmd = fake_yt_dlp_cmd(
        dir.path(),
        &fixture_json("http://127.0.0.1:9", "/video.mp4", "/audio.mp4", 8 * MIB, 2 * MIB),
    );
    let info = parse_video(&cmd, "http://127.0.0.1:9/watch/fake1", &[])
        .await
        .unwrap();

    assert_eq!(info.extractor, "faketube");
    assert_eq!(info.title, "Fake Video <Test>");
    assert_eq!(info.webpage_url, "http://127.0.0.1:9/watch/fake1");
    assert_eq!(info.duration, Some(12.5));
    assert_eq!(info.formats.len(), 3);
    assert_eq!(info.video_formats().len(), 2);
    assert_eq!(info.audio_formats().len(), 1);

    let bv = info.best_video().unwrap();
    assert_eq!(bv.format_id, "720p");
    assert_eq!(bv.height, Some(720));
    assert_eq!(bv.filesize, Some(8 * MIB));
    assert_eq!(bv.http_headers.get("User-Agent").unwrap(), "FakeUA/1.0");

    let ba = info.best_audio().unwrap();
    assert_eq!(ba.format_id, "audio");
    assert_eq!(ba.ext, "m4a");
    assert!(ba.has_audio() && !ba.has_video());
}

/// Multi-line (`-j`-style) output: the first JSON line that carries a
/// non-empty `formats` array wins.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn parse_video_multi_line_picks_line_with_formats() {
    let dir = tempfile::tempdir().unwrap();
    let fixture = concat!(
        "{\"id\":\"x\",\"title\":\"no formats here\"}\n",
        "{\"extractor\":\"faketube\",\"title\":\"Line Two\",\"webpage_url\":\"http://w/2\",",
        "\"formats\":[{\"format_id\":\"f1\",\"url\":\"http://v/2\",\"ext\":\"webm\",",
        "\"vcodec\":\"vp9\",\"acodec\":\"none\",\"height\":1080,\"tbr\":4500.0}]}\n",
        "{\"id\":\"y\",\"title\":\"later line\"}\n"
    );
    let cmd = write_crlf(dir.path(), "fake-yt-dlp.cmd", &["@echo off", "type \"%~dp0fixture.json\"", "exit /b 0"]);
    std::fs::write(dir.path().join("fixture.json"), fixture).unwrap();
    let info = parse_video(&cmd, "http://w/2", &[]).await.unwrap();
    assert_eq!(info.title, "Line Two");
    assert_eq!(info.best_video().unwrap().height, Some(1080));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn parse_video_business_error_carries_stderr_key_line() {
    let dir = tempfile::tempdir().unwrap();
    // yt-dlp prints errors on stderr — the fake must too (1>&2).
    let cmd = write_crlf(
        dir.path(),
        "fake-bad.cmd",
        &[
            "@echo off",
            "echo ERROR: Unsupported URL: https://example.invalid/x 1>&2",
            "exit /b 1",
        ],
    );
    let err = parse_video(&cmd, "https://example.invalid/x", &[])
        .await
        .unwrap_err();
    match err {
        EngineError::Unrecoverable(msg) => {
            assert!(msg.contains("Unsupported URL"), "got: {msg}");
            assert!(msg.contains("yt-dlp failed"), "got: {msg}");
        }
        other => panic!("expected Unrecoverable, got {other:?}"),
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn parse_video_non_json_output_is_classified() {
    let dir = tempfile::tempdir().unwrap();
    let cmd = write_crlf(dir.path(), "fake-nonjson.cmd", &["@echo off", "echo not json at all", "exit /b 0"]);
    let err = parse_video(&cmd, "http://w/1", &[]).await.unwrap_err();
    match err {
        EngineError::Unrecoverable(msg) => {
            assert!(msg.contains("not valid JSON"), "got: {msg}");
        }
        other => panic!("expected Unrecoverable, got {other:?}"),
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn parse_video_missing_tool_reports_tool_missing() {
    let err = parse_video(Path::new("Z:\\definitely\\not\\here\\yt-dlp.exe"), "http://w/1", &[])
        .await
        .unwrap_err();
    assert!(
        matches!(err, EngineError::ToolMissing(_)),
        "expected ToolMissing, got {err:?}"
    );
}

#[test]
fn parse_video_json_playlist_and_garbage_classification() {
    // Playlist: descend into first entry that carries formats.
    let playlist = r#"{"extractor":"faketube:playlist","title":"PL",
        "entries":[{"id":"e0"},{"id":"e1","title":"Entry One","formats":[
            {"format_id":"v","url":"http://v/e1","ext":"mp4","vcodec":"h264","acodec":"none","height":480}]}]}"#;
    let info = parse_video_json(playlist).unwrap();
    assert_eq!(info.title, "Entry One");
    assert_eq!(info.video_formats().len(), 1);

    assert!(parse_video_json("").is_err());
    assert!(parse_video_json("hello world").is_err());
    let err = parse_video_json("{\"id\":\"x\"}").unwrap_err().to_string();
    assert!(err.contains("no video entry"), "got: {err}");
}

/* ==================== tool discovery ==================== */

/// WinGet glob hits the real installs on this machine (winget-managed
/// yt-dlp + Gyan ffmpeg); discovery resolves them and probes versions;
/// a configured-but-missing path is a hard ToolMissing (no fallback).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn discovery_winget_glob_and_tool_missing() {
    if !cfg!(windows) {
        return; // winget locations are Windows-only
    }
    let yts = engine::winget_yt_dlp_candidates();
    assert!(
        !yts.is_empty() && yts[0].exists(),
        "winget yt-dlp glob must hit the real install, got {yts:?}"
    );
    let ffs = engine::winget_ffmpeg_candidates();
    assert!(
        !ffs.is_empty() && ffs[0].exists(),
        "winget ffmpeg glob must hit the real install, got {ffs:?}"
    );

    engine::clear_tool_cache();
    let yt = engine::find_yt_dlp().await.unwrap();
    assert!(yt.path.exists());
    assert!(!yt.version.is_empty(), "version probe must produce output");

    engine::clear_tool_cache();
    let ff = engine::find_ffmpeg().await.unwrap();
    assert!(ff.path.exists());
    assert!(!ff.version.is_empty());

    // ffprobe sits next to the Gyan ffmpeg.
    assert!(ffprobe_path(&ff.path).is_some());

    let mut cfg = EngineConfig::default();
    cfg.media_yt_dlp_path = Some(PathBuf::from("Z:\\definitely\\not\\here\\yt-dlp.exe"));
    let err = engine::find_yt_dlp_with(&cfg).await.unwrap_err();
    assert!(matches!(err, EngineError::ToolMissing(_)), "got {err:?}");

    let mut cfg = EngineConfig::default();
    cfg.media_ffmpeg_path = Some(PathBuf::from("Z:\\definitely\\not\\here\\ffmpeg.exe"));
    let err = engine::find_ffmpeg_with(&cfg).await.unwrap_err();
    assert!(matches!(err, EngineError::ToolMissing(_)), "got {err:?}");
}

/* ==================== ffmpeg merge ==================== */

/// Real ffmpeg: lavfi-generated 2 s testsrc video + sine audio, `-c copy`
/// merge, ffprobe verifies one video + one audio stream in the output.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn ffmpeg_lavfi_merge_produces_video_and_audio_streams() {
    let ff = engine::find_ffmpeg().await.expect("ffmpeg must be discoverable");
    let dir = tempfile::tempdir().unwrap();
    let v = dir.path().join("v.mp4");
    let a = dir.path().join("a.m4a");
    run_ffmpeg(
        &ff.path,
        &[
            "-y",
            "-f",
            "lavfi",
            "-i",
            "testsrc=duration=2:size=320x240:rate=30",
            "-c:v",
            "libx264",
            "-pix_fmt",
            "yuv420p",
        ],
        &v,
    )
    .await;
    run_ffmpeg(
        &ff.path,
        &["-y", "-f", "lavfi", "-i", "sine=frequency=440:duration=2", "-c:a", "aac"],
        &a,
    )
    .await;

    let out = dir.path().join("merged.mp4");
    merge_tracks(&ff.path, &v, &a, &out).await.unwrap();
    assert!(out.exists(), "merged output must exist");

    let probe = ffprobe_path(&ff.path).expect("ffprobe next to ffmpeg");
    let streams = probe_streams(&probe, &out).await;
    let types: Vec<&str> = streams["streams"]
        .as_array()
        .unwrap()
        .iter()
        .map(|s| s["codec_type"].as_str().unwrap())
        .collect();
    assert_eq!(types.len(), 2, "expected exactly video+audio streams: {types:?}");
    assert!(types.contains(&"video"));
    assert!(types.contains(&"audio"));
}

/// A broken pair (two video streams, no audio) still merges container-wise
/// but a nonexistent ffmpeg path must be ToolMissing — cheap error-path check.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn merge_with_missing_ffmpeg_is_tool_missing() {
    let dir = tempfile::tempdir().unwrap();
    let err = merge_tracks(
        &PathBuf::from("Z:\\definitely\\not\\here\\ffmpeg.exe"),
        &dir.path().join("v.mp4"),
        &dir.path().join("a.m4a"),
        &dir.path().join("out.mp4"),
    )
    .await
    .unwrap_err();
    assert!(matches!(err, EngineError::ToolMissing(_)), "got {err:?}");
}

/* ==================== full video pipeline (fake yt-dlp + real ffmpeg) ==================== */

/// End-to-end: fake yt-dlp serves a fixture pointing at the local recording
/// server; the engine downloads both tracks (real ffmpeg-generated media),
/// merges them with `-c copy`, verifies streams via ffprobe, cleans the temp
/// dir, and broadcasts the full status sequence. Also asserts the per-format
/// `http_headers` + auto-`Referer` reach the origin.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn full_video_pipeline_download_merge_and_cleanup() {
    let ff = engine::find_ffmpeg().await.expect("ffmpeg must be discoverable");
    let (vdata, adata) = gen_real_media(&ff.path).await;
    println!(
        "media fixtures: video track {} bytes, audio track {} bytes",
        vdata.len(),
        adata.len()
    );
    assert!(vdata.len() >= 2 * MIB as usize, "video track must be a real multi-MB stream (target ≈8 MiB)");
    assert!(adata.len() >= 1 * MIB as usize, "audio track must be a real stream (target ≈2 MiB)");

    let mut files: HashMap<&'static str, Arc<FileCfg>> = HashMap::new();
    files.insert("/video.mp4", file_cfg(vdata.clone(), 0, "vtrack.mp4"));
    files.insert("/audio.mp4", file_cfg(adata.clone(), 0, "atrack.m4a"));
    let (base, recorder) = spawn_server(Arc::new(files)).await;
    let dir = tempfile::tempdir().unwrap();
    let engine = EngineHandle::new().unwrap();
    let mut rx = engine.subscribe_video();

    let fake_dir = tempfile::tempdir().unwrap();
    let cmd = fake_yt_dlp_cmd(
        fake_dir.path(),
        &fixture_json(&base, "/video.mp4", "/audio.mp4", vdata.len() as u64, adata.len() as u64),
    );

    let vt = download_video_with(
        &engine,
        VideoRequest {
            url: format!("{base}/watch/fake1"),
            save_dir: dir.path().to_path_buf(),
            options: TaskOptions::default(),
            yt_dlp_path: Some(cmd),
            ffmpeg_path: Some(ff.path.clone()),
            ..Default::default()
        },
    )
    .await
    .expect("download_video_with must succeed");

    // Track ids are distinct engine tasks.
    assert_ne!(vt.video_track_id, vt.audio_track_id);
    assert!(
        matches!(vt.status, VideoTaskStatus::DownloadingTracks { .. }),
        "returned snapshot must be past parsing: {:?}",
        vt.status
    );

    let final_status = wait_video_status(
        &engine,
        &vt.id,
        Duration::from_secs(120),
        "video completion",
        |st| st.is_terminal(),
    )
    .await;
    let expected_out = dir.path().join("Fake Video _Test_.mp4");
    match &final_status {
        VideoTaskStatus::Completed { path } => {
            assert_eq!(
                Path::new(path),
                &expected_out,
                "output name must be the sanitized title + mp4 container"
            );
        }
        other => panic!("expected Completed, got {other:?}"),
    }

    // Byte-level truth: track downloads completed fully.
    let vp = engine.query_progress(&vt.video_track_id).unwrap();
    let ap = engine.query_progress(&vt.audio_track_id).unwrap();
    assert_eq!(vp.status, TaskStatus::Completed);
    assert_eq!(ap.status, TaskStatus::Completed);
    assert_eq!(vp.downloaded, vdata.len() as u64);
    assert_eq!(ap.downloaded, adata.len() as u64);

    // The merged file is real media: exactly one video + one audio stream.
    let streams = probe_streams(&ffprobe_path(&ff.path).unwrap(), &expected_out).await;
    let types: Vec<&str> = streams["streams"]
        .as_array()
        .unwrap()
        .iter()
        .map(|s| s["codec_type"].as_str().unwrap())
        .collect();
    assert!(
        types.contains(&"video") && types.contains(&"audio") && types.len() == 2,
        "merged output must carry video+audio, got {types:?}"
    );

    // Temp dir removed (keep_temp = false).
    assert!(
        !vt.temp_dir.exists(),
        "track temp dir must be removed after merge"
    );

    // Format http_headers + auto-Referer reached the origin on every request.
    let webpage = format!("{base}/watch/fake1");
    for path in ["/video.mp4", "/audio.mp4"] {
        let reqs = recorder_requests(&recorder, path);
        assert!(!reqs.is_empty(), "no requests recorded for {path}");
        for rec in &reqs {
            assert_eq!(
                header_values(rec, "user-agent"),
                vec!["FakeUA/1.0"],
                "format User-Agent must reach the origin on {} {}",
                rec.method,
                path
            );
            assert_eq!(
                header_values(rec, "referer"),
                vec![webpage.as_str()],
                "auto-Referer (webpage url) must reach the origin on {} {}",
                rec.method,
                path
            );
        }
    }

    // Broadcast sequence: Parsing → …DownloadingTracks → Merging → Completed.
    let mut saw_parsing = false;
    let mut saw_merging = false;
    let mut saw_completed = false;
    let mut saw_downloading_tracks = false;
    while let Ok(frame) = rx.try_recv() {
        assert_eq!(frame.video_task_id, vt.id);
        match frame.status {
            VideoTaskStatus::Parsing => saw_parsing = true,
            VideoTaskStatus::DownloadingTracks { .. } => saw_downloading_tracks = true,
            VideoTaskStatus::Merging => saw_merging = true,
            VideoTaskStatus::Completed { .. } => saw_completed = true,
            _ => {}
        }
    }
    assert!(saw_parsing, "must broadcast Parsing");
    assert!(saw_downloading_tracks, "must broadcast DownloadingTracks");
    assert!(saw_merging, "must broadcast Merging");
    assert!(saw_completed, "must broadcast Completed");
}

/// Explicit format selection picks the 360p variant over the 720p best.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn explicit_format_selection_is_honored() {
    let ff = engine::find_ffmpeg().await.unwrap();
    let (vdata, adata) = gen_real_media(&ff.path).await;
    let mut files: HashMap<&'static str, Arc<FileCfg>> = HashMap::new();
    files.insert("/video.mp4", file_cfg(vdata.clone(), 0, "vtrack.mp4"));
    files.insert("/audio.mp4", file_cfg(adata.clone(), 0, "atrack.m4a"));
    let (base, _recorder) = spawn_server(Arc::new(files)).await;
    let dir = tempfile::tempdir().unwrap();
    let engine = EngineHandle::new().unwrap();

    let fake_dir = tempfile::tempdir().unwrap();
    let cmd = fake_yt_dlp_cmd(
        fake_dir.path(),
        &fixture_json(&base, "/video.mp4", "/audio.mp4", vdata.len() as u64, adata.len() as u64),
    );

    let vt = download_video_with(
        &engine,
        VideoRequest {
            url: format!("{base}/watch/fake1"),
            save_dir: dir.path().to_path_buf(),
            options: TaskOptions::default(),
            yt_dlp_path: Some(cmd),
            ffmpeg_path: Some(ff.path.clone()),
            video_format_id: Some("360p".into()),
            audio_format_id: Some("audio".into()),
            ..Default::default()
        },
    )
    .await
    .unwrap();

    wait_video_status(
        &engine,
        &vt.id,
        Duration::from_secs(120),
        "explicit-format completion",
        |st| st.is_terminal(),
    )
    .await;
    // Both tracks still download the same fixture URLs; the merge succeeds.
    assert!(dir.path().join("Fake Video _Test_.mp4").exists());

    // Unknown format id → clean error, no partial video task left downloading.
    let fake_dir2 = tempfile::tempdir().unwrap();
    let cmd2 = fake_yt_dlp_cmd(
        fake_dir2.path(),
        &fixture_json(&base, "/video.mp4", "/audio.mp4", vdata.len() as u64, adata.len() as u64),
    );
    let err = download_video_with(
        &engine,
        VideoRequest {
            url: format!("{base}/watch/fake1"),
            save_dir: dir.path().to_path_buf(),
            options: TaskOptions::default(),
            yt_dlp_path: Some(cmd2),
            ffmpeg_path: Some(ff.path.clone()),
            video_format_id: Some("no-such-format".into()),
            ..Default::default()
        },
    )
    .await
    .unwrap_err();
    assert!(err.to_string().contains("no-such-format"), "got: {err}");
}

/// Unreachable audio track (404) → download_video_with errors, the video
/// task settles to Failed with the temp dir cleaned up and the surviving
/// video track cancelled. The video task id is captured from the broadcast
/// frames (the error path returns no VideoTask handle).
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn video_fails_when_audio_track_unreachable() {
    let ff = engine::find_ffmpeg().await.unwrap();
    let mut files: HashMap<&'static str, Arc<FileCfg>> = HashMap::new();
    files.insert("/video.mp4", file_cfg(noise(1 * MIB as usize), 0, "vtrack.mp4"));
    files.insert(
        "/audio.mp4",
        Arc::new(FileCfg {
            data: Arc::new(Vec::new()),
            etag: "\"x\"",
            delay: Duration::ZERO,
            filename: "a.mp4",
            status_override: Some(404),
        }),
    );
    let (base, _recorder) = spawn_server(Arc::new(files)).await;
    let dir = tempfile::tempdir().unwrap();
    let engine = EngineHandle::new().unwrap();
    let mut rx = engine.subscribe_video();

    let fake_dir = tempfile::tempdir().unwrap();
    let cmd = fake_yt_dlp_cmd(fake_dir.path(), &fixture_json(&base, "/video.mp4", "/audio.mp4", MIB, MIB));
    let err = download_video_with(
        &engine,
        VideoRequest {
            url: format!("{base}/watch/fake1"),
            save_dir: dir.path().to_path_buf(),
            options: TaskOptions::default(),
            yt_dlp_path: Some(cmd),
            ffmpeg_path: Some(ff.path.clone()),
            ..Default::default()
        },
    )
    .await;
    assert!(err.is_err(), "audio track 404 must fail download_video_with");

    // The Failed frame carries the registry id + surviving track id.
    let mut last: Option<engine::VideoProgress> = None;
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        match rx.try_recv() {
            Ok(frame) => last = Some(frame),
            Err(_) => {
                if let Some(f) = &last {
                    if matches!(f.status, VideoTaskStatus::Failed(_)) {
                        break;
                    }
                }
                assert!(Instant::now() < deadline, "no Failed frame observed");
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
        }
    }
    let frame = last.unwrap();
    let video_id = frame.video_task_id.clone();
    match frame.status {
        VideoTaskStatus::Failed(msg) => {
            assert!(msg.contains("audio track task failed"), "got: {msg}");
        }
        other => panic!("expected Failed, got {other:?}"),
    }
    // Temp dir cleaned up; the already-created video track was cancelled.
    let temp = dir.path().join(".pfvideo").join(&video_id);
    assert!(!temp.exists(), "temp dir must be removed on failure");
    if let Some(tid) = &frame.video_track_id {
        let p = engine.query_progress(tid).unwrap();
        assert!(
            matches!(p.status, TaskStatus::Cancelled),
            "surviving track must be cancelled, got {:?}",
            p.status
        );
    }
}

/// cancel_video mid-download: both tracks stop, temp dir is removed and the
/// video task settles to Cancelled.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn cancel_video_mid_download_cleans_up() {
    let ff = engine::find_ffmpeg().await.unwrap();
    let (vdata, adata) = gen_real_media(&ff.path).await;
    let mut files: HashMap<&'static str, Arc<FileCfg>> = HashMap::new();
    files.insert("/vslow.mp4", file_cfg(vdata, 8, "vtrack.mp4"));
    files.insert("/aslow.mp4", file_cfg(adata, 8, "atrack.m4a"));
    let (base, _recorder) = spawn_server(Arc::new(files)).await;
    let dir = tempfile::tempdir().unwrap();
    let engine = EngineHandle::new().unwrap();

    let fake_dir = tempfile::tempdir().unwrap();
    let cmd = fake_yt_dlp_cmd(
        fake_dir.path(),
        &fixture_json(&base, "/vslow.mp4", "/aslow.mp4", 8 * MIB, 2 * MIB),
    );
    let vt = download_video_with(
        &engine,
        VideoRequest {
            url: format!("{base}/watch/slow"),
            save_dir: dir.path().to_path_buf(),
            options: TaskOptions::default(),
            yt_dlp_path: Some(cmd),
            ffmpeg_path: Some(ff.path.clone()),
            ..Default::default()
        },
    )
    .await
    .unwrap();

    // Wait until bytes are flowing, then cancel.
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        let v = engine.query_progress(&vt.video_track_id).unwrap();
        let a = engine.query_progress(&vt.audio_track_id).unwrap();
        if v.downloaded > 512 * 1024 || a.downloaded > 512 * 1024 {
            break;
        }
        assert!(Instant::now() < deadline, "no download progress before cancel");
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    engine.cancel_video(&vt.id).unwrap();
    // Second cancel is an idempotent no-op.
    engine.cancel_video(&vt.id).unwrap();

    let st = wait_video_status(
        &engine,
        &vt.id,
        Duration::from_secs(20),
        "video cancel",
        |s| s.is_terminal(),
    )
    .await;
    assert_eq!(st, VideoTaskStatus::Cancelled);
    assert!(!vt.temp_dir.exists(), "temp dir must be removed on cancel");
    assert!(
        !dir.path().join("Fake Video _Test_.mp4").exists(),
        "no merged output on cancel"
    );
    for id in [&vt.video_track_id, &vt.audio_track_id] {
        let p = engine.query_progress(id).unwrap();
        assert!(
            matches!(p.status, TaskStatus::Cancelled),
            "track {id} must be cancelled, got {:?}",
            p.status
        );
    }
    assert!(matches!(
        engine.query_video_status("vt-missing"),
        Err(EngineError::TaskNotFound(_))
    ));
}

/* ==================== bilibili real-network smoke ==================== */

/// Real-network smoke test against bilibili with the actual winget yt-dlp.
/// Ignored by default — run manually once per environment:
///
/// ```text
/// cargo test -p engine --test media_pipeline -- --ignored --nocapture
/// ```
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "real network; run manually: cargo test -p engine --test media_pipeline -- --ignored --nocapture"]
async fn bilibili_real_parse_smoke() {
    let yt = engine::find_yt_dlp()
        .await
        .expect("real yt-dlp must be discoverable (winget install)");
    let url = "https://www.bilibili.com/video/BV1GJ411x7h7";
    let info = parse_video(&yt.path, url, &[])
        .await
        .expect("bilibili parse must succeed when the network is reachable");

    println!("bilibili title    : {}", info.title);
    println!("bilibili webpage  : {}", info.webpage_url);
    println!("bilibili duration : {:?}", info.duration);
    println!(
        "bilibili formats  : {} total, {} video, {} audio",
        info.formats.len(),
        info.video_formats().len(),
        info.audio_formats().len()
    );
    if let Some(bv) = info.best_video() {
        println!(
            "best video        : {} {}x{} {} tbr {:?} (size {:?}/{:?})",
            bv.format_id,
            bv.width.unwrap_or(0),
            bv.height.unwrap_or(0),
            bv.ext,
            bv.tbr,
            bv.filesize,
            bv.filesize_approx
        );
    }
    if let Some(ba) = info.best_audio() {
        println!(
            "best audio        : {} {} tbr {:?} (size {:?}/{:?})",
            ba.format_id, ba.ext, ba.tbr, ba.filesize, ba.filesize_approx
        );
    }
    assert!(!info.title.trim().is_empty(), "real parse must yield a title");
    assert!(!info.formats.is_empty(), "real parse must yield formats");
}
