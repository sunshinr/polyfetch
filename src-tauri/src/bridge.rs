//! Localhost bridge service: lets browser extensions hand download requests
//! to the PolyFetch engine over plain HTTP (see docs/BROWSER_EXTENSION.md).
//!
//! Security model (why not Native Messaging):
//! - binds `127.0.0.1` only, so remote hosts can never reach the bridge;
//! - the handshake file `%APPDATA%/com.polyfetch.app/bridge.json` carries
//!   `{port, token}`; every write request must present
//!   `Authorization: Bearer <token>` (the token is a 32-byte OS-random hex
//!   string generated once per bridge start);
//! - `GET /ping` is auth-free and answers `{ok, version, port, token}`:
//!   loopback-only binding means only local programs may call it, and web
//!   pages cannot read cross-origin responses (the bridge never emits
//!   `Access-Control-Allow-Origin` for non-extension origins), so the token
//!   stays hidden from page JS;
//! - CORS preflights are answered only for origins starting with
//!   `chrome-extension://` / `moz-extension://`; a web page's JS that adds
//!   the `Authorization` header always triggers a preflight, which is
//!   rejected — an extra belt over "simple requests can't read responses";
//! - the `Host` header must be loopback (`127.0.0.1` / `localhost` /
//!   `[::1]`), which kills DNS-rebinding attempts (a rebound request still
//!   carries the attacker's host name and gets a flat 403);
//! - request bodies are capped at 64 KiB (`DefaultBodyLimit`, 413 on overflow).
//!
//! Port handling: the configured `AppConfig::bridge_port` is the first
//! attempt; on `ADDRINUSE` the port increments up to 10 tries, and the port
//! that actually won is written back into the handshake file so extensions
//! discover the real value via `bridge.json` / `GET /ping`.

use axum::extract::{DefaultBodyLimit, Request, State};
use axum::http::{header, HeaderMap, HeaderValue, Method, StatusCode};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use engine::types::EngineError;
use engine::EngineHandle;
use rand::rngs::SysRng;
use rand::TryRng;
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use tauri::Emitter;
use tokio::net::TcpListener;

/// Default bridge port (overridable via `AppConfig::bridge_port`).
pub const DEFAULT_BRIDGE_PORT: u16 = 17610;
/// How many consecutive ports we try before giving up.
const MAX_PORT_ATTEMPTS: u32 = 10;
/// Request body cap (64 KiB) — download URLs are small, that's plenty.
pub const MAX_BODY_BYTES: usize = 64 * 1024;

/// `{port, token}` handshake written next to `config.json`; extensions read
/// this file to discover the bridge. Atomic write (tmp + rename).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BridgeHandshake {
    pub port: u16,
    pub token: String,
}

/// Bridge runtime handle: actual (possibly incremented) port + shutdown.
pub struct BridgeHandle {
    pub port: u16,
    pub token: String,
    shutdown_tx: tokio::sync::watch::Sender<bool>,
    pub task: tauri::async_runtime::JoinHandle<()>,
}

impl BridgeHandle {
    /// Signal the serve loop to exit (graceful shutdown; the socket closes).
    pub fn shutdown(&self) {
        let _ = self.shutdown_tx.send(true);
    }
}

/// 32 random bytes from the OS entropy source, hex-encoded (64 chars).
pub fn generate_token() -> String {
    let mut bytes = [0u8; 32];
    SysRng
        .try_fill_bytes(&mut bytes)
        .expect("OS entropy source failed");
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// Read the handshake file; `None` when missing/corrupt.
/// Diagnostic/documentary API for tests and tooling (the app itself only
/// writes the file; extensions read it from disk).
#[allow(dead_code)]
pub fn read_handshake(path: &Path) -> Option<BridgeHandshake> {
    let raw = std::fs::read_to_string(path).ok()?;
    serde_json::from_str(&raw).ok()
}

/// Atomic handshake write: `bridge.json.tmp` + rename.
pub fn write_handshake(path: &Path, port: u16, token: &str) -> std::io::Result<()> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let json = serde_json::to_string_pretty(&BridgeHandshake {
        port,
        token: token.to_string(),
    })?;
    let tmp = path.with_extension("json.tmp");
    std::fs::write(&tmp, json)?;
    std::fs::rename(&tmp, path)?;
    Ok(())
}

/// Where bridge downloads land: `POLYFETCH_BRIDGE_SAVE_DIR` env override
/// (E2E/tests), else the user's Downloads folder, else a config-dir fallback.
pub fn resolve_save_dir(app: &tauri::AppHandle) -> PathBuf {
    if let Ok(dir) = std::env::var("POLYFETCH_BRIDGE_SAVE_DIR") {
        let t = dir.trim();
        if !t.is_empty() {
            return PathBuf::from(t);
        }
    }
    use tauri::Manager;
    if let Ok(d) = app.path().download_dir() {
        return d;
    }
    if let Ok(d) = app.path().app_config_dir() {
        return d.join("bridge-downloads");
    }
    std::env::temp_dir().join("polyfetch-bridge")
}

/// Bind `127.0.0.1:<port_start>`; on failure increment the port up to
/// `MAX_PORT_ATTEMPTS` times. `port_start == 0` asks the OS for an ephemeral
/// port (tests). Returns the tokio listener and the port that actually won.
async fn bind_with_retry(port_start: u16) -> Option<(TcpListener, u16)> {
    let mut port = port_start;
    for _ in 0..MAX_PORT_ATTEMPTS {
        match TcpListener::bind(("127.0.0.1", port)).await {
            Ok(l) => {
                let bound = l.local_addr().ok()?.port();
                return Some((l, bound));
            }
            Err(_) if port > 0 && port < u16::MAX => port += 1,
            Err(_) => return None, // port 0 failure or overflow: give up
        }
    }
    None
}

/// Spawn the bridge: bind, persist the handshake, serve. Fails when no port
/// could be bound within the retry budget or the handshake file is unwritable.
/// `notify` (the app handle in production, `None` in tests) receives a
/// `bridge-task` event per created task so the GUI can render the row.
pub async fn spawn_bridge(
    engine: Arc<EngineHandle>,
    save_dir: PathBuf,
    port_start: u16,
    handshake_path: PathBuf,
    notify: Option<tauri::AppHandle>,
) -> Result<BridgeHandle, String> {
    let token = generate_token();
    let (listener, port) = bind_with_retry(port_start).await.ok_or_else(|| {
        format!("桥服务无法绑定端口 {port_start}（已尝试 {MAX_PORT_ATTEMPTS} 个连续端口）")
    })?;
    write_handshake(&handshake_path, port, &token)
        .map_err(|e| format!("桥服务握手文件写入失败 {}: {e}", handshake_path.display()))?;

    let state = BridgeState {
        engine,
        save_dir,
        token: token.clone(),
        port,
        notify,
    };
    let app = build_router(state);
    let (shutdown_tx, shutdown_rx) = tokio::sync::watch::channel(false);
    let task = tauri::async_runtime::spawn(async move {
        let mut rx = shutdown_rx;
        let _ = axum::serve(listener, app)
            .with_graceful_shutdown(async move {
                let _ = rx.changed().await;
            })
            .await;
    });
    Ok(BridgeHandle {
        port,
        token,
        shutdown_tx,
        task,
    })
}

#[derive(Clone)]
struct BridgeState {
    engine: Arc<EngineHandle>,
    save_dir: PathBuf,
    token: String,
    port: u16,
    /// App handle for GUI notification of bridge-created tasks (`None` in tests).
    notify: Option<tauri::AppHandle>,
}

fn app_version_string() -> String {
    format!(
        "PolyFetch {} (engine {})",
        env!("CARGO_PKG_VERSION"),
        engine::version()
    )
}

fn build_router(state: BridgeState) -> Router {
    Router::new()
        .route("/ping", get(ping))
        .route("/download", post(download))
        .layer(middleware::from_fn(cors_and_host_guard))
        .layer(DefaultBodyLimit::max(MAX_BODY_BYTES))
        .with_state(state)
}

fn is_extension_origin(origin: Option<&str>) -> Option<&str> {
    origin.and_then(|o| {
        if o.starts_with("chrome-extension://") || o.starts_with("moz-extension://") {
            Some(o)
        } else {
            None
        }
    })
}

fn is_loopback_host(host: Option<&str>) -> bool {
    host.is_some_and(|h| {
        h.starts_with("127.0.0.1:")
            || h.starts_with("localhost:")
            || h.starts_with("[::1]:")
    })
}

/// Pre-handler guard, runs for every request:
/// - OPTIONS = CORS preflight → extension origins get 204 + allow headers,
///   everything else gets a bare 403 (never an ACAO header);
/// - non-OPTIONS → Host must be loopback (DNS-rebinding kill), and responses
///   to extension origins carry `Access-Control-Allow-Origin: <origin>` so
///   the extension can read them; page-JS responses stay opaque.
async fn cors_and_host_guard(req: Request, next: Next) -> Response {
    // Own the origin string: the request moves into `next.run` below.
    let origin = req
        .headers()
        .get(header::ORIGIN)
        .and_then(|v| v.to_str().ok())
        .map(|s| s.to_string());
    let ext_origin = is_extension_origin(origin.as_deref()).map(|s| s.to_string());

    if req.method() == Method::OPTIONS {
        if let Some(o) = ext_origin.as_deref() {
            return (
                StatusCode::NO_CONTENT,
                [
                    (header::ACCESS_CONTROL_ALLOW_ORIGIN, o),
                    (header::ACCESS_CONTROL_ALLOW_METHODS, "GET, POST, OPTIONS"),
                    (
                        header::ACCESS_CONTROL_ALLOW_HEADERS,
                        "Authorization, Content-Type",
                    ),
                    (header::ACCESS_CONTROL_MAX_AGE, "600"),
                ],
            )
                .into_response();
        }
        return (StatusCode::FORBIDDEN, "preflight origin rejected").into_response();
    }

    if !is_loopback_host(req.headers().get(header::HOST).and_then(|h| h.to_str().ok())) {
        return (StatusCode::FORBIDDEN, "host rejected").into_response();
    }

    let resp = next.run(req).await;
    if let Some(o) = ext_origin.as_deref() {
        let mut resp = resp;
        if let Ok(v) = HeaderValue::from_str(o) {
            resp.headers_mut()
                .insert(header::ACCESS_CONTROL_ALLOW_ORIGIN, v);
        }
        resp
    } else {
        resp
    }
}

/// `GET /ping` — auth-free discovery: `{ok, version, port, token}`.
/// Loopback binding + no ACAO for web origins keeps the token away from
/// page JS (see module docs).
async fn ping(State(st): State<BridgeState>) -> Json<serde_json::Value> {
    Json(json!({
        "ok": true,
        "version": app_version_string(),
        "port": st.port,
        "token": st.token,
    }))
}

#[derive(Debug, Deserialize)]
struct DownloadRequest {
    url: String,
    /// Reserved: the engine currently infers filenames from
    /// Content-Disposition / URL; accepted for protocol compatibility.
    #[serde(default)]
    #[allow(dead_code)]
    filename: Option<String>,
    #[serde(default)]
    referer: Option<String>,
    /// Extra request headers merged into `TaskOptions.headers`
    /// (probe + every worker request carries them).
    #[serde(default)]
    headers: Option<BTreeMap<String, String>>,
}

fn check_auth(headers: &HeaderMap, token: &str) -> bool {
    headers
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| v == format!("Bearer {token}"))
}

/// `POST /download` — Bearer-authenticated; creates an engine task with the
/// bridge save dir. `referer` + `headers` land in `TaskOptions.headers`.
/// Errors: 401 bad token, 400 invalid request state, 413 oversized payload,
/// 500 engine failure (probe/network).
async fn download(
    State(st): State<BridgeState>,
    headers: HeaderMap,
    req: Result<Json<DownloadRequest>, axum::extract::rejection::JsonRejection>,
) -> Response {
    if !check_auth(&headers, &st.token) {
        return (
            StatusCode::UNAUTHORIZED,
            Json(json!({ "error": "unauthorized: missing or invalid bearer token" })),
        )
            .into_response();
    }
    let Json(req) = match req {
        Ok(r) => r,
        Err(e) => {
            let status = if e.status() == StatusCode::PAYLOAD_TOO_LARGE {
                StatusCode::PAYLOAD_TOO_LARGE
            } else {
                StatusCode::BAD_REQUEST
            };
            return (status, Json(json!({ "error": e.body_text() }))).into_response();
        }
    };
    let url = req.url.trim().to_string();
    if url.is_empty() {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": "url must not be empty" })),
        )
            .into_response();
    }

    let mut options = engine::TaskOptions::default();
    if let Some(r) = req
        .referer
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        options
            .headers
            .insert("Referer".to_string(), r.to_string());
    }
    if let Some(extra) = req.headers {
        for (k, v) in extra {
            options.headers.insert(k, v);
        }
    }

    let _ = std::fs::create_dir_all(&st.save_dir);
    match st.engine.create_task(url.clone(), &st.save_dir, options).await {
        Ok(task_id) => {
            if let Some(app) = &st.notify {
                let _ = app.emit(
                    "bridge-task",
                    json!({ "taskId": task_id, "url": url, "port": st.port }),
                );
            }
            (StatusCode::OK, Json(json!({ "taskId": task_id }))).into_response()
        },
        Err(e) => {
            let status = if matches!(e, EngineError::InvalidState(_)) {
                StatusCode::BAD_REQUEST
            } else {
                StatusCode::INTERNAL_SERVER_ERROR
            };
            (status, Json(json!({ "error": e.to_string() }))).into_response()
        }
    }
}

// ---------------------------------------------------------------------------------------
// Tests (all local, zero external network; mini source server + raw TCP for Host check)
// ---------------------------------------------------------------------------------------
#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::Body;
    use serde_json::Value;
    use std::sync::Mutex;
    use tempfile::TempDir;

    fn test_client() -> reqwest::Client {
        reqwest::Client::builder().no_proxy().build().unwrap()
    }

    /// Tiny source server: one 1 MiB file, Range-capable; records the
    /// Referer + X-E2E-Token of every request (bridge header forwarding check).
    async fn mini_source_server() -> (u16, Arc<Mutex<Vec<String>>>, Vec<u8>) {
        let body: Vec<u8> = (0..1024 * 1024u32).map(|i| (i % 251) as u8).collect();
        let seen: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
        let seen2 = seen.clone();
        let body2 = body.clone();
        let app = Router::new().route(
            "/file.bin",
            axum::routing::any(move |headers: HeaderMap, method: Method| {
                let seen = seen2.clone();
                let body = body2.clone();
                async move {
                    let referer = headers
                        .get(header::REFERER)
                        .and_then(|v| v.to_str().ok())
                        .unwrap_or("")
                        .to_string();
                    let xtok = headers
                        .get("X-E2E-Token")
                        .and_then(|v| v.to_str().ok())
                        .unwrap_or("")
                        .to_string();
                    seen.lock().unwrap().push(format!("referer={referer} xtok={xtok}"));
                    let range = headers
                        .get(header::RANGE)
                        .and_then(|v| v.to_str().ok())
                        .and_then(|v| {
                            let rest = v.strip_prefix("bytes=")?;
                            let mut it = rest.splitn(2, '-');
                            let start: u64 = it.next()?.parse().ok()?;
                            let end: Option<u64> = it.next().and_then(|s| s.parse().ok());
                            Some((start, end))
                        });
                    let (status, payload, crange) = match range {
                        Some((s, e)) => {
                            let e = e.unwrap_or(body.len() as u64 - 1).min(body.len() as u64 - 1);
                            (
                                StatusCode::PARTIAL_CONTENT,
                                body[s as usize..=e as usize].to_vec(),
                                format!("bytes {s}-{e}/{}", body.len()),
                            )
                        }
                        None => (
                            StatusCode::OK,
                            body.clone(),
                            format!("bytes 0-{}/{}", body.len() - 1, body.len()),
                        ),
                    };
                    let mut b = axum::http::response::Builder::new()
                        .status(status)
                        .header(header::ACCEPT_RANGES, "bytes")
                        .header(header::CONTENT_LENGTH, payload.len())
                        .header(header::ETAG, "\"mini-1\"");
                    if method == Method::HEAD {
                        b = b.header(header::CONTENT_RANGE, crange);
                        return b.body(Body::empty()).unwrap();
                    }
                    if status == StatusCode::PARTIAL_CONTENT {
                        b = b.header(header::CONTENT_RANGE, crange);
                    }
                    b.body(Body::from(payload)).unwrap()
                }
            }),
        );
        let l = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let port = l.local_addr().unwrap().port();
        tokio::spawn(async move {
            let _ = axum::serve(l, app).await;
        });
        (port, seen, body)
    }

    /// Spawn a bridge on an OS-assigned port inside a tempdir; the returned
    /// `TempDir` guard keeps paths alive until the test drops it.
    async fn spawn_on_ephemeral() -> (BridgeHandle, PathBuf, PathBuf, TempDir) {
        let dir = tempfile::tempdir().unwrap();
        let handshake = dir.path().join("bridge.json");
        let save_dir = dir.path().join("dl");
        let engine = Arc::new(EngineHandle::new().unwrap());
        let h = spawn_bridge(engine, save_dir.clone(), 0, handshake.clone(), None)
            .await
            .unwrap();
        (h, handshake, save_dir, dir)
    }

    #[tokio::test]
    async fn handshake_file_roundtrip() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("nested").join("bridge.json");
        assert!(read_handshake(&p).is_none());
        write_handshake(&p, 17610, "abcd").unwrap();
        let hs = read_handshake(&p).unwrap();
        assert_eq!(
            hs,
            BridgeHandshake {
                port: 17610,
                token: "abcd".into()
            }
        );
        // no leftover tmp file (atomic rename)
        assert!(!p.with_extension("json.tmp").exists());
        // missing -> None
        assert!(read_handshake(&dir.path().join("missing.json")).is_none());
        // corrupt -> None
        std::fs::write(&p, "not json").unwrap();
        assert!(read_handshake(&p).is_none());
    }

    #[tokio::test]
    async fn write_handshake_fails_when_target_is_directory() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("subdir");
        std::fs::create_dir_all(&target).unwrap();
        assert!(write_handshake(&target, 1, "t").is_err());
    }

    #[tokio::test]
    async fn token_is_64_hex_chars_and_unique() {
        let a = generate_token();
        let b = generate_token();
        assert_eq!(a.len(), 64);
        assert!(a.chars().all(|c| c.is_ascii_hexdigit()));
        assert_ne!(a, b);
    }

    #[tokio::test]
    async fn bind_with_retry_binds_ephemeral_and_skips_taken_port() {
        let (l, p) = bind_with_retry(0).await.unwrap();
        assert!(p > 0);
        drop(l);
        // occupy a port, then start the retry from it -> must land above it
        let blocker = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let taken = blocker.local_addr().unwrap().port();
        let (l2, p2) = bind_with_retry(taken).await.unwrap();
        assert!(p2 > taken, "expected to skip {taken}, bound {p2}");
        drop(l2);
        drop(blocker);
    }

    #[tokio::test]
    async fn ping_reports_port_and_token_matching_handshake() {
        let (h, handshake, _save, _dir) = spawn_on_ephemeral().await;
        let hs = read_handshake(&handshake).unwrap();
        assert_eq!(hs.port, h.port);
        assert_eq!(hs.token, h.token);

        let client = test_client();
        let res = client
            .get(&format!("http://127.0.0.1:{}/ping", h.port))
            .send()
            .await
            .unwrap();
        assert_eq!(res.status(), 200);
        let v: Value = res.json().await.unwrap();
        assert_eq!(v["ok"], true);
        assert_eq!(v["port"], h.port);
        assert_eq!(v["token"], h.token);
        assert!(v["version"].as_str().unwrap().contains("PolyFetch"));
        h.shutdown();
    }

    #[tokio::test]
    async fn download_requires_bearer_token() {
        let (h, _hs, _save, _dir) = spawn_on_ephemeral().await;
        let client = test_client();
        let url = format!("http://127.0.0.1:{}/download", h.port);

        let res = client
            .post(&url)
            .header("Content-Type", "application/json")
            .body(r#"{"url":"http://127.0.0.1:1/x"}"#)
            .send()
            .await
            .unwrap();
        assert_eq!(res.status(), 401);

        let res = client
            .post(&url)
            .header("Content-Type", "application/json")
            .header("Authorization", "Bearer wrong-token")
            .body(r#"{"url":"http://127.0.0.1:1/x"}"#)
            .send()
            .await
            .unwrap();
        assert_eq!(res.status(), 401);
        let v: Value = res.json().await.unwrap();
        assert!(v["error"].as_str().unwrap().contains("unauthorized"));
        h.shutdown();
    }

    #[tokio::test]
    async fn cors_preflight_extension_allowed_web_rejected() {
        let (h, _hs, _save, _dir) = spawn_on_ephemeral().await;
        let client = test_client();
        let url = format!("http://127.0.0.1:{}/ping", h.port);

        // web origin preflight -> 403, no ACAO
        let res = client
            .request(Method::OPTIONS, &url)
            .header(header::ORIGIN, "http://evil.com")
            .send()
            .await
            .unwrap();
        assert_eq!(res.status(), 403);
        assert!(
            res.headers()
                .get(header::ACCESS_CONTROL_ALLOW_ORIGIN)
                .is_none()
        );

        // no origin at all -> 403 as well
        let res = client.request(Method::OPTIONS, &url).send().await.unwrap();
        assert_eq!(res.status(), 403);

        for (origin, scheme) in [
            ("chrome-extension://abcdefghijklmnop", "chrome"),
            ("moz-extension://0123-uuid", "moz"),
        ] {
            let res = client
                .request(Method::OPTIONS, &url)
                .header(header::ORIGIN, origin)
                .send()
                .await
                .unwrap();
            assert_eq!(res.status(), 204, "{scheme}");
            assert_eq!(
                res.headers()
                    .get(header::ACCESS_CONTROL_ALLOW_ORIGIN)
                    .and_then(|v| v.to_str().ok()),
                Some(origin),
                "{scheme}"
            );
            let allow = res
                .headers()
                .get(header::ACCESS_CONTROL_ALLOW_HEADERS)
                .and_then(|v| v.to_str().ok())
                .unwrap();
            assert!(allow.contains("Authorization"), "{scheme}");
        }

        // web-origin actual request executes but must not carry ACAO
        let res = client
            .get(&url)
            .header(header::ORIGIN, "http://evil.com")
            .send()
            .await
            .unwrap();
        assert_eq!(res.status(), 200);
        assert!(
            res.headers()
                .get(header::ACCESS_CONTROL_ALLOW_ORIGIN)
                .is_none()
        );
        h.shutdown();
    }

    #[tokio::test]
    async fn non_loopback_host_is_rejected() {
        let (h, _hs, _save, _dir) = spawn_on_ephemeral().await;
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        // raw TCP so we can forge the Host header (reqwest would rewrite it)
        let mut stream = tokio::net::TcpStream::connect(("127.0.0.1", h.port))
            .await
            .unwrap();
        let req = format!(
            "GET /ping HTTP/1.1\r\nHost: evil.com:{}\r\nConnection: close\r\n\r\n",
            h.port
        );
        stream.write_all(req.as_bytes()).await.unwrap();
        let mut buf = Vec::new();
        stream.read_to_end(&mut buf).await.unwrap();
        let text = String::from_utf8_lossy(&buf);
        assert!(text.starts_with("HTTP/1.1 403"), "got: {text}");

        // loopback host passes
        let mut stream = tokio::net::TcpStream::connect(("127.0.0.1", h.port))
            .await
            .unwrap();
        let req = format!(
            "GET /ping HTTP/1.1\r\nHost: 127.0.0.1:{}\r\nConnection: close\r\n\r\n",
            h.port
        );
        stream.write_all(req.as_bytes()).await.unwrap();
        let mut buf = Vec::new();
        stream.read_to_end(&mut buf).await.unwrap();
        let text = String::from_utf8_lossy(&buf);
        assert!(text.starts_with("HTTP/1.1 200"), "got: {text}");
        h.shutdown();
    }

    #[tokio::test]
    async fn oversized_payload_rejected_413() {
        let (h, _hs, _save, _dir) = spawn_on_ephemeral().await;
        let client = test_client();
        let big = "x".repeat(MAX_BODY_BYTES + 1024);
        let body = format!(r#"{{"url":"http://a/{}"}}"#, big);
        let res = client
            .post(&format!("http://127.0.0.1:{}/download", h.port))
            .header("Content-Type", "application/json")
            .header("Authorization", format!("Bearer {}", h.token))
            .body(body)
            .send()
            .await
            .unwrap();
        assert_eq!(res.status(), 413);
        h.shutdown();
    }

    /// Full happy path: ping → authorized POST /download → engine completes
    /// the 1 MiB download → bytes identical → Referer/X-E2E-Token reached the
    /// source server on every request.
    #[tokio::test]
    async fn download_end_to_end_with_referer_and_headers() {
        let dir = tempfile::tempdir().unwrap();
        let handshake = dir.path().join("bridge.json");
        let save_dir = dir.path().join("dl");
        let engine = Arc::new(EngineHandle::new().unwrap());
        let h = spawn_bridge(engine.clone(), save_dir.clone(), 0, handshake, None)
            .await
            .unwrap();
        let (sport, seen, body) = mini_source_server().await;

        let client = test_client();
        let res = client
            .post(&format!("http://127.0.0.1:{}/download", h.port))
            .header("Content-Type", "application/json")
            .header("Authorization", format!("Bearer {}", h.token))
            .json(&serde_json::json!({
                "url": format!("http://127.0.0.1:{sport}/file.bin"),
                "referer": "http://ref.example/page",
                "headers": { "X-E2E-Token": "bridge-e2e" }
            }))
            .send()
            .await
            .unwrap();
        assert_eq!(res.status(), 200);
        let v: Value = res.json().await.unwrap();
        let task_id = v["taskId"].as_str().unwrap().to_string();

        // engine completes the 1 MiB download
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
        let mut done = false;
        while std::time::Instant::now() < deadline {
            let p = engine.query_progress(&task_id).unwrap();
            if matches!(p.status, engine::TaskStatus::Completed) {
                done = true;
                break;
            }
            if matches!(p.status, engine::TaskStatus::Failed(_)) {
                panic!("task failed: {p:?}");
            }
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        }
        assert!(done, "task did not complete in time");

        // file landed in the bridge save dir with identical bytes
        let out = save_dir.join("file.bin");
        let bytes = std::fs::read(&out).unwrap();
        assert_eq!(bytes.len(), body.len());
        assert!(bytes == body);

        // referer/headers actually reached the source server on every request
        let seen = seen.lock().unwrap();
        assert!(!seen.is_empty());
        for line in seen.iter() {
            assert!(line.contains("referer=http://ref.example/page"), "{line}");
            assert!(line.contains("xtok=bridge-e2e"), "{line}");
        }
        drop(seen);
        h.shutdown();
    }

    #[tokio::test]
    async fn download_maps_engine_errors_to_status_codes() {
        let dir = tempfile::tempdir().unwrap();
        let handshake = dir.path().join("bridge.json");
        let save_dir = dir.path().join("dl");
        let engine = Arc::new(EngineHandle::new().unwrap());
        let h = spawn_bridge(engine, save_dir, 0, handshake, None).await.unwrap();

        let client = test_client();
        // unreachable probe target -> engine network error -> 500
        let res = client
            .post(&format!("http://127.0.0.1:{}/download", h.port))
            .header("Content-Type", "application/json")
            .header("Authorization", format!("Bearer {}", h.token))
            .json(&serde_json::json!({ "url": "http://127.0.0.1:9/x.bin" }))
            .send()
            .await
            .unwrap();
        assert_eq!(res.status(), 500);
        let v: Value = res.json().await.unwrap();
        assert!(v["error"].as_str().is_some());

        // empty url -> 400
        let res = client
            .post(&format!("http://127.0.0.1:{}/download", h.port))
            .header("Content-Type", "application/json")
            .header("Authorization", format!("Bearer {}", h.token))
            .json(&serde_json::json!({ "url": "  " }))
            .send()
            .await
            .unwrap();
        assert_eq!(res.status(), 400);
        h.shutdown();
    }
}
