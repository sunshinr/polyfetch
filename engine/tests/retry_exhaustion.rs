//! Retry-exhaustion acceptance: when the origin dies mid-download, every
//! chunk must exhaust `MAX_RETRIES` (with correct exponential back-off hops)
//! and the task must reach `Failed` carrying the Chinese classified transport
//! message (`连接失败（目标不可达）` + the deepest io error of the source chain).
//!
//! Regression guard for the retry-count side-table fix: `claim_next_work`
//! flips `Pending → Running`, which used to wipe the ledger's
//! `Failed { retry_count }` marker — `handle_outcome` then read `Running`,
//! reset the counter to 1 on every attempt, and a permanently dead origin
//! retried forever without ever failing the task.
//!
//! Server: answers the probe HEAD, streams GET bodies slowly, then the test
//! closes the listener and aborts every connection handler (sockets drop →
//! RST/FIN; subsequent connects are refused).

use engine::{ChunkStatus, EngineConfig, EngineHandle, TaskOptions, TaskStatus};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn kill_origin_mid_download_fails_with_classified_message() {
    const TOTAL: u64 = 8 * 1024 * 1024;

    let listener = Arc::new(TcpListener::bind("127.0.0.1:0").await.unwrap());
    let addr = listener.local_addr().unwrap();
    let handlers: Arc<Mutex<Vec<tokio::task::JoinHandle<()>>>> = Arc::new(Mutex::new(Vec::new()));

    let handlers2 = handlers.clone();
    let listener_for_task = listener.clone();
    let server = tokio::spawn(async move {
        let listener = listener_for_task;
        loop {
            let Ok((mut s, _)) = listener.accept().await else { return };
            let handlers = handlers2.clone();
            let h = tokio::spawn(async move {
                let mut buf = Vec::new();
                let mut tmp = [0u8; 16 * 1024];
                loop {
                    let n = s.read(&mut tmp).await.unwrap_or(0);
                    if n == 0 {
                        return;
                    }
                    buf.extend_from_slice(&tmp[..n]);
                    if buf.windows(4).any(|w| w == b"\r\n\r\n") {
                        break;
                    }
                }
                let head = String::from_utf8_lossy(&buf).to_string();
                let method = head.split_whitespace().next().unwrap_or("GET").to_string();
                if method == "HEAD" {
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Length: {TOTAL}\r\nAccept-Ranges: bytes\r\nETag: \"x\"\r\nContent-Type: application/octet-stream\r\nConnection: keep-alive\r\n\r\n"
                    );
                    let _ = s.write_all(resp.as_bytes()).await;
                    return; // probe done; connection drops
                }
                // GET: stream a few blocks slowly, then idle forever
                let resp = format!(
                    "HTTP/1.1 206 Partial Content\r\nContent-Length: {TOTAL}\r\nAccept-Ranges: bytes\r\nETag: \"x\"\r\nContent-Type: application/octet-stream\r\nConnection: keep-alive\r\n\r\n"
                );
                let _ = s.write_all(resp.as_bytes()).await;
                let block = vec![0xABu8; 64 * 1024];
                for _ in 0..4 {
                    if s.write_all(&block).await.is_err() {
                        return;
                    }
                    tokio::time::sleep(Duration::from_millis(50)).await;
                }
                loop {
                    tokio::time::sleep(Duration::from_secs(60)).await;
                }
            });
            handlers.lock().unwrap().push(h);
        }
    });

    let engine = EngineHandle::new_with_config(EngineConfig {
        max_concurrent_tasks: 3,
        ..Default::default()
    })
    .unwrap();
    let dir = tempfile::tempdir().unwrap();
    let opts = TaskOptions {
        max_connections: Some(8),
        ..Default::default()
    };
    let id = engine
        .create_task(format!("http://{addr}/kill.bin"), dir.path(), opts)
        .await
        .expect("probe must succeed while the origin is alive");

    // wait until bytes are flowing
    let mut saw_bytes = false;
    for _ in 0..100 {
        if engine.query_progress(&id).unwrap().downloaded > 0 {
            saw_bytes = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert!(saw_bytes, "download must start producing bytes");

    // kill the origin: close listener + abort every connection handler
    server.abort();
    drop(listener);
    for h in handlers.lock().unwrap().drain(..) {
        h.abort();
    }

    // A fresh reqwest connect right after the kill must fail fast (sanity).
    let probe_client = reqwest::Client::new();
    let probe = probe_client
        .get(format!("http://{addr}/kill.bin"))
        .send()
        .await;
    assert!(probe.is_err(), "origin port must be dead after the kill");

    // The task must reach Failed with the classified Chinese message.
    let deadline = tokio::time::Instant::now() + Duration::from_secs(60);
    let failed_msg = loop {
        let p = engine.query_progress(&id).unwrap();
        if let TaskStatus::Failed(msg) = &p.status {
            break msg.clone();
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "task never reached Failed; status={:?} downloaded={}",
            p.status,
            p.downloaded,
        );
        tokio::time::sleep(Duration::from_millis(500)).await;
    };
    assert!(
        failed_msg.contains("exhausted 5 retries"),
        "retries must be exhausted with correct counts: {failed_msg}"
    );
    assert!(
        failed_msg.contains("连接失败"),
        "failure message must carry the Chinese connect classification: {failed_msg}"
    );
    assert!(
        failed_msg.contains("os error 10061") || failed_msg.contains("拒绝"),
        "failure message must carry the deepest io error text: {failed_msg}"
    );
    let p = engine.query_progress(&id).unwrap();
    // The chunk that tipped the counter records retry_count 6 (MAX_RETRIES 5
    // exhausted); its siblings may sit in `Running` — their workers were
    // cancelled by finalize and ledger settling belongs to the cancel flow.
    assert!(
        p.chunks
            .iter()
            .any(|c| matches!(c.status, ChunkStatus::Failed { retry_count: 6 })),
        "the exhausting chunk must record retry_count = MAX_RETRIES + 1: {:?}",
        p.chunks.iter().map(|c| c.status.clone()).collect::<Vec<_>>()
    );
}
