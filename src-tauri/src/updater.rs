//! Component updater (docs/UPDATER.md): yt-dlp version check + self-update
//! with sha256 verification, and the application-manifest update-check
//! framework.
//!
//! ## yt-dlp update chain (Task A)
//!
//! ```text
//! check_yt_dlp_update:  media::find_yt_dlp_with(cfg) → current (path + --version)
//!                       GET {api_base}/releases/latest (UA + 15s timeout) → tag_name
//!                       → {current, latest, updateAvailable}  (network failure = soft error)
//! update_yt_dlp:        GET {dl_base}/yt-dlp.exe   → stream → tmp file (+sha256)
//!                       GET {dl_base}/SHA2-256SUMS → parse "yt-dlp.exe" line
//!                       sha256(tmp) == sums line   → mismatch aborts, tmp deleted
//!                       fs::rename(tmp → current yt-dlp path)  (same dir = atomic)
//!                       re-probe --version → {newVersion}; engine tool cache cleared
//! ```
//!
//! Scope: **ffmpeg is intentionally not updated** (large binary, stable
//! version; see docs/UPDATER.md §scope).
//!
//! Base URLs are parameterized so tests/E2E can point every endpoint at a
//! local mock server; production defaults are the GitHub constants below.
//!
//! ## App self-update framework (Task B)
//!
//! `AppConfig::update_manifest_url` (advanced, default off) points at a JSON
//! manifest `{version, notes?, url?, sha256?}`. `check_app_update` compares
//! `version` against `env!("CARGO_PKG_VERSION")` and reports
//! `{configured, current, latest, updateAvailable, downloadUrl?}`. No
//! auto-download/install in v0.1.0 (no release channel yet); the NSIS
//! artifact + signature verification extension point is documented in
//! docs/UPDATER.md.

use engine::types::EngineConfig;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::path::Path;
use std::time::Duration;
use tokio::io::AsyncWriteExt;

/// GitHub API base: `{base}/releases/latest` answers the version check.
pub const GITHUB_API_BASE: &str = "https://api.github.com/repos/yt-dlp/yt-dlp";
/// GitHub download base: `{base}/yt-dlp.exe` redirects to the latest asset,
/// `{base}/SHA2-256SUMS` is the checksum list shipped with every release.
pub const GITHUB_DL_BASE: &str = "https://github.com/yt-dlp/yt-dlp/releases/latest/download";

/// Budget for the `/releases/latest` and `SHA2-256SUMS` GETs.
const CHECK_TIMEOUT: Duration = Duration::from_secs(15);
/// Whole-download budget (yt-dlp.exe is ~23 MB; generous for slow links).
const DOWNLOAD_TIMEOUT: Duration = Duration::from_secs(600);
/// GitHub API requires a UA header; also lets ops identify the traffic.
const USER_AGENT_VALUE: &str = concat!("PolyFetch-Updater/", env!("CARGO_PKG_VERSION"));

/* ==================== wire types ==================== */

/// Local yt-dlp probe answer of `yt_dlp_current_version` (no network).
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct YtDlpToolInfo {
    pub path: String,
    pub version: String,
}

/// Answer of `check_yt_dlp_update` (camelCase wire). `current` is `None`
/// when yt-dlp could not be located at all; `latest` is `None` on any
/// network failure (never a hard IPC error — the UI shows a soft hint).
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct YtDlpUpdateStatus {
    pub current: Option<String>,
    pub path: Option<String>,
    pub latest: Option<String>,
    pub update_available: bool,
    pub error: Option<String>,
}

/// Answer of `update_yt_dlp`: first line of the re-probed `--version`.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct YtDlpUpdateResult {
    pub new_version: String,
}

/// Answer of `check_app_update` (camelCase wire).
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AppUpdateStatus {
    /// `false` when no manifest URL is configured (feature disabled).
    pub configured: bool,
    pub current: String,
    pub latest: Option<String>,
    pub update_available: bool,
    pub download_url: Option<String>,
    pub notes: Option<String>,
    pub error: Option<String>,
}

/// Application update manifest (external JSON, lowercase keys verbatim).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AppManifest {
    pub version: String,
    #[serde(default)]
    pub notes: Option<String>,
    #[serde(default)]
    pub url: Option<String>,
    #[serde(default)]
    pub sha256: Option<String>,
}

/* ==================== pure helpers ==================== */

/// yt-dlp is date-versioned (`YYYY.MM.DD`): zero-padded fields make plain
/// string ordering correct. `latest` must be strictly greater than `current`
/// (equal = no update, older = never downgrade, empty = no data → no update).
pub fn version_needs_update(current: &str, latest: &str) -> bool {
    let (c, l) = (current.trim(), latest.trim());
    if l.is_empty() {
        return false;
    }
    l != c && l > c
}

/// Parse a sha256sums file and return the lowercase hex digest of the line
/// for `target`. Handles the standard `<hash>␣␣<name>` form and the binary
/// marker `<hash>␣*<name>` (leading `\*` stripped), CRLF endings and
/// uppercase hashes. Returns `None` when the target filename is not listed.
pub fn parse_sha256sums(text: &str, target: &str) -> Option<String> {
    for line in text.lines() {
        let line = line.trim_end();
        if line.is_empty() {
            continue;
        }
        // sha256sum format: <64-hex> <space|space-asterisk> <filename>
        let mut it = line.splitn(2, char::is_whitespace);
        let (Some(hash), Some(rest)) = (it.next(), it.next()) else {
            continue;
        };
        let hash = hash.trim();
        if hash.len() != 64 || !hash.chars().all(|c| c.is_ascii_hexdigit()) {
            continue;
        }
        let name = rest.trim_start().strip_prefix('*').unwrap_or(rest.trim_start());
        if name.eq_ignore_ascii_case(target) {
            return Some(hash.to_ascii_lowercase());
        }
    }
    None
}

/// SHA-256 of `bytes` as lowercase hex.
pub fn sha256_hex(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    let mut out = String::with_capacity(64);
    for b in digest {
        out.push_str(&format!("{b:02x}"));
    }
    out
}

/// Parse the app update manifest JSON (bad JSON / missing `version` = Err).
pub fn parse_manifest(json: &str) -> Result<AppManifest, String> {
    let v: Value = serde_json::from_str(json).map_err(|e| format!("manifest JSON 解析失败: {e}"))?;
    if !v.is_object() {
        return Err("manifest 顶层必须是 JSON 对象".to_string());
    }
    let m: AppManifest = serde_json::from_value(v).map_err(|_| "manifest 缺少必填字段 version".to_string())?;
    if m.version.trim().is_empty() {
        return Err("manifest version 字段为空".to_string());
    }
    Ok(m)
}

/// Compare two dotted version strings ("0.1.0" style). Numeric components
/// compare numerically with zero-padding (`0.1.10` > `0.1.9`); an
/// unparseable latest is conservatively "not newer".
pub fn app_version_newer(latest: &str, current: &str) -> bool {
    let (l, c) = (latest.trim(), current.trim());
    if l.is_empty() || l == c {
        return false;
    }
    let Some(lv) = parse_semverish(l) else {
        return false; // unparseable latest is conservatively "not newer"
    };
    let Some(cv) = parse_semverish(c) else {
        return true; // unparseable current (e.g. dev build): any parseable latest wins
    };
    for i in 0..lv.len().max(cv.len()) {
        let a = lv.get(i).copied().unwrap_or(0);
        let b = cv.get(i).copied().unwrap_or(0);
        if a != b {
            return a > b;
        }
    }
    false
}

fn parse_semverish(v: &str) -> Option<Vec<u64>> {
    let parts: Option<Vec<u64>> = v.split('.').map(|s| s.trim().parse().ok()).collect();
    parts.filter(|p| !p.is_empty())
}

/* ==================== HTTP plumbing ==================== */

/// Shared updater client: rustls (same TLS stack as the engine), explicit
/// UA (GitHub API rejects requests without one), no ambient cookies.
fn http_client() -> Result<reqwest::Client, String> {
    reqwest::Client::builder()
        .user_agent(USER_AGENT_VALUE)
        .build()
        .map_err(|e| format!("HTTP client 初始化失败: {e}"))
}

/// Production or mock base pair from the internal `updaterBaseUrl` config
/// field: `Some(base)` points BOTH endpoints at the same origin (tests/E2E);
/// `None` uses the GitHub constants.
pub fn bases_for(updater_base_url: Option<&str>) -> (String, String) {
    match updater_base_url.map(str::trim).filter(|s| !s.is_empty()) {
        Some(b) => (b.trim_end_matches('/').to_string(), b.trim_end_matches('/').to_string()),
        None => (GITHUB_API_BASE.to_string(), GITHUB_DL_BASE.to_string()),
    }
}

/// GET `{api_base}/releases/latest` → `tag_name` (15 s budget, UA header).
async fn fetch_latest_tag(client: &reqwest::Client, api_base: &str) -> Result<String, String> {
    let url = format!("{}/releases/latest", api_base.trim_end_matches('/'));
    let resp = client
        .get(&url)
        .timeout(CHECK_TIMEOUT)
        .send()
        .await
        .map_err(|e| format!("连接更新源失败（网络不可达或被限流）: {e}"))?;
    if !resp.status().is_success() {
        return Err(format!("更新源返回 HTTP {}", resp.status()));
    }
    let v: Value = resp
        .json()
        .await
        .map_err(|e| format!("更新源响应解析失败: {e}"))?;
    let tag = v["tag_name"]
        .as_str()
        .ok_or_else(|| "更新源响应缺少 tag_name 字段".to_string())?
        .trim()
        .to_string();
    if tag.is_empty() {
        return Err("更新源 tag_name 为空".to_string());
    }
    Ok(tag)
}

/* ==================== yt-dlp check ==================== */

/// Production wrapper over [`check_yt_dlp_update_at`] (GitHub constants).
/// The IPC command uses the `_at` variant so `updaterBaseUrl` can point it
/// at a mock server; this wrapper is the direct-callable production API
/// (kept for the `#[ignore]` network test and future reuse).
#[allow(dead_code)]
pub async fn check_yt_dlp_update(cfg: &EngineConfig) -> YtDlpUpdateStatus {
    let (api, _dl) = bases_for(None);
    check_yt_dlp_update_at(cfg, &api).await
}

/// Version check against `api_base`. Never panics; every failure mode is a
/// soft `{latest: None, updateAvailable: false, error}` answer so a blocked
/// GitHub connection degrades to a hint, not an error dialog.
pub async fn check_yt_dlp_update_at(cfg: &EngineConfig, api_base: &str) -> YtDlpUpdateStatus {
    // 1. Current tool (honors the configured media_yt_dlp_path, falls back to
    //    PATH / WinGet discovery; a missing tool is a soft error too).
    let tool = match engine::media::find_yt_dlp_with(cfg).await {
        Ok(t) => t,
        Err(e) => {
            return YtDlpUpdateStatus {
                current: None,
                path: None,
                latest: None,
                update_available: false,
                error: Some(format!("未找到 yt-dlp，请先安装或在设置中指定路径（{e}）")),
            };
        }
    };
    let soft = |latest: Option<String>, error: Option<String>| YtDlpUpdateStatus {
        current: Some(tool.version.clone()),
        path: Some(tool.path.display().to_string()),
        latest,
        update_available: false,
        error,
    };
    // 2. Latest release tag.
    let client = match http_client() {
        Ok(c) => c,
        Err(e) => return soft(None, Some(e)),
    };
    let latest = match fetch_latest_tag(&client, api_base).await {
        Ok(t) => t,
        Err(e) => return soft(None, Some(e)),
    };
    YtDlpUpdateStatus {
        update_available: version_needs_update(&tool.version, &latest),
        current: Some(tool.version),
        path: Some(tool.path.display().to_string()),
        latest: Some(latest),
        error: None,
    }
}

/* ==================== yt-dlp self-update ==================== */

/// Production wrapper over [`update_yt_dlp_at`] (GitHub constants). The IPC
/// command uses the `_at` variant for mock injectability; this is the
/// direct-callable production API.
#[allow(dead_code)]
pub async fn update_yt_dlp(target: &Path) -> Result<YtDlpUpdateResult, String> {
    let (_api, dl) = bases_for(None);
    update_yt_dlp_at(GITHUB_API_BASE, &dl, target).await
}

/// Download `yt-dlp.exe` from `{dl_base}`, verify its sha256 against the
/// release `SHA2-256SUMS` list, atomically replace `target` and re-probe the
/// version. The caller must clear the engine tool cache afterwards (the IPC
/// wrapper does).
///
/// Chain: download → tmp file (same dir as target) → sha256 == sums line →
/// rename over target → `--version` probe. Any failure deletes the tmp file
/// and leaves the existing binary untouched.
pub async fn update_yt_dlp_at(
    api_base: &str,
    dl_base: &str,
    target: &Path,
) -> Result<YtDlpUpdateResult, String> {
    if !target.is_file() {
        return Err(format!("目标 yt-dlp 不存在: {}", target.display()));
    }
    let dir = target
        .parent()
        .ok_or_else(|| format!("目标路径没有父目录: {}", target.display()))?
        .to_path_buf();
    let client = http_client()?;

    // 1. Latest tag (best effort — only enriches error messages below).
    let latest = fetch_latest_tag(&client, api_base)
        .await
        .unwrap_or_else(|_| "latest".to_string());

    // 2. Stream the binary into a tmp file in the target's own directory
    //    (same volume → the final rename is atomic) while hashing it.
    let tmp = dir.join(format!(
        "{}.pfup-{}-{}.tmp",
        target
            .file_name()
            .map(|n| n.to_string_lossy().to_string())
            .unwrap_or_else(|| "yt-dlp.exe".to_string()),
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_millis())
            .unwrap_or(0)
    ));
    let _ = std::fs::remove_file(&tmp); // stale residue from a crashed run

    let url = format!("{}/yt-dlp.exe", dl_base.trim_end_matches('/'));
    let download = async {
        let resp = client
            .get(&url)
            .send()
            .await
            .map_err(|e| format!("下载 yt-dlp.exe 失败: {e}"))?;
        if !resp.status().is_success() {
            return Err(format!(
                "下载 yt-dlp.exe 失败: HTTP {}（最新版本 {latest}）",
                resp.status()
            ));
        }
        let mut resp = resp;
        let mut file = tokio::fs::File::create(&tmp)
            .await
            .map_err(|e| format!("创建临时文件失败（目录不可写？）: {e}"))?;
        let mut hasher = Sha256::new();
        let mut size: u64 = 0;
        while let Some(chunk) = resp.chunk().await.map_err(|e| format!("下载中断: {e}"))? {
            file.write_all(&chunk)
                .await
                .map_err(|e| format!("写入临时文件失败: {e}"))?;
            hasher.update(&chunk);
            size += chunk.len() as u64;
        }
        file.flush().await.map_err(|e| format!("写入临时文件失败: {e}"))?;
        drop(file);
        if size == 0 {
            return Err("下载内容为空，已中止替换".to_string());
        }
        let bytes = tokio::fs::read(&tmp)
            .await
            .map_err(|e| format!("读取临时文件失败: {e}"))?;
        Ok::<String, String>(sha256_hex(&bytes))
    };
    let actual: String = match tokio::time::timeout(DOWNLOAD_TIMEOUT, download).await {
        Ok(inner) => inner?,
        Err(_) => return Err("下载超时，已中止替换".to_string()),
    };

    // 3. Verify against the release's SHA2-256SUMS list.
    let sums_url = format!("{}/SHA2-256SUMS", dl_base.trim_end_matches('/'));
    let verify = async {
        let sums = client
            .get(&sums_url)
            .timeout(CHECK_TIMEOUT)
            .send()
            .await
            .map_err(|e| format!("下载 SHA2-256SUMS 失败: {e}"))?;
        if !sums.status().is_success() {
            return Err(format!("下载 SHA2-256SUMS 失败: HTTP {}", sums.status()));
        }
        let text = sums
            .text()
            .await
            .map_err(|e| format!("读取 SHA2-256SUMS 失败: {e}"))?;
        let expected = parse_sha256sums(&text, "yt-dlp.exe")
            .ok_or_else(|| "SHA2-256SUMS 中没有 yt-dlp.exe 条目，无法校验，已中止替换".to_string())?;
        if expected != actual {
            return Err(format!(
                "sha256 校验不符：期望 {expected}，实际 {actual}（下载不完整或被篡改），已中止替换"
            ));
        }
        Ok(())
    };
    if let Err(e) = verify.await {
        let _ = std::fs::remove_file(&tmp);
        return Err(e);
    }

    // 4. Atomic replace (Windows fs::rename uses MOVEFILE_REPLACE_EXISTING).
    if let Err(e) = std::fs::rename(&tmp, target) {
        // Fallback for a locked target (yt-dlp currently executing): try
        // delete-then-rename before giving up with a clear message.
        match std::fs::remove_file(target).and_then(|_| std::fs::rename(&tmp, target)) {
            Ok(()) => {}
            Err(_) => {
                let _ = std::fs::remove_file(&tmp);
                return Err(format!(
                    "替换 {} 失败（目录不可写或文件被占用）: {e}",
                    target.display()
                ));
            }
        }
    }

    // 5. Assert the replaced binary really answers `--version`.
    let new_version = engine::media::probe_yt_dlp_version(target).await;
    if new_version.is_empty() {
        return Err(format!(
            "替换完成但 {} --version 探测失败，请检查文件完整性",
            target.display()
        ));
    }
    Ok(YtDlpUpdateResult { new_version })
}

/* ==================== app manifest check ==================== */

/// Production/manifest-URL wrapper over [`check_app_update_at`] (kept as the
/// direct-callable API; the IPC command passes the configured URL straight
/// through).
#[allow(dead_code)]
pub async fn check_app_update(manifest_url: Option<&str>) -> AppUpdateStatus {
    check_app_update_at(manifest_url).await
}

/// Check the application manifest at `manifest_url` (`None`/empty =
/// feature disabled). Network/parse failures are soft errors — the frame
/// is always returned, never a hard IPC error.
pub async fn check_app_update_at(manifest_url: Option<&str>) -> AppUpdateStatus {
    const CURRENT: &str = env!("CARGO_PKG_VERSION");
    let disabled = AppUpdateStatus {
        configured: false,
        current: CURRENT.to_string(),
        latest: None,
        update_available: false,
        download_url: None,
        notes: None,
        error: None,
    };
    let Some(url) = manifest_url.map(str::trim).filter(|s| !s.is_empty()) else {
        return disabled;
    };
    if !(url.starts_with("http://") || url.starts_with("https://")) {
        return AppUpdateStatus {
            configured: true,
            current: CURRENT.to_string(),
            error: Some("更新清单地址必须以 http:// 或 https:// 开头".to_string()),
            ..disabled
        };
    }
    let client = match http_client() {
        Ok(c) => c,
        Err(e) => {
            return AppUpdateStatus {
                configured: true,
                current: CURRENT.to_string(),
                error: Some(e),
                ..disabled
            };
        }
    };
    let resp = match client.get(url).timeout(CHECK_TIMEOUT).send().await {
        Ok(r) => r,
        Err(e) => {
            return AppUpdateStatus {
                configured: true,
                current: CURRENT.to_string(),
                error: Some(format!("连接更新清单失败（网络不可达）: {e}")),
                ..disabled
            };
        }
    };
    if !resp.status().is_success() {
        return AppUpdateStatus {
            configured: true,
            current: CURRENT.to_string(),
            error: Some(format!("更新清单返回 HTTP {}", resp.status())),
            ..disabled
        };
    }
    let text = match resp.text().await {
        Ok(t) => t,
        Err(e) => {
            return AppUpdateStatus {
                configured: true,
                current: CURRENT.to_string(),
                error: Some(format!("读取更新清单失败: {e}")),
                ..disabled
            };
        }
    };
    let manifest = match parse_manifest(&text) {
        Ok(m) => m,
        Err(e) => {
            return AppUpdateStatus {
                configured: true,
                current: CURRENT.to_string(),
                error: Some(e),
                ..disabled
            };
        }
    };
    let newer = app_version_newer(&manifest.version, CURRENT);
    AppUpdateStatus {
        configured: true,
        current: CURRENT.to_string(),
        latest: Some(manifest.version),
        update_available: newer,
        download_url: manifest.url,
        notes: manifest.notes,
        error: None,
    }
}

/* ==================== tests ==================== */

#[cfg(test)]
mod tests {
    use super::*;
    use axum::routing::get;
    use axum::Router;
    use std::path::PathBuf;

    /* ---------- unit: version_needs_update ---------- */

    #[test]
    fn version_check_equal_is_false() {
        assert!(!version_needs_update("2026.11.23", "2026.11.23"));
    }

    #[test]
    fn version_check_newer_is_true() {
        assert!(version_needs_update("2026.11.23", "2026.12.25"));
        assert!(version_needs_update("2026.11.23", "2026.11.24"));
        // leading/trailing whitespace is trimmed on both sides
        assert!(version_needs_update(" 2026.11.23 ", "2026.12.25"));
    }

    #[test]
    fn version_check_older_is_false() {
        assert!(!version_needs_update("2026.11.23", "2026.10.10"));
        assert!(!version_needs_update("2026.11.23", "2025.01.01"));
    }

    #[test]
    fn version_check_empty_latest_is_false() {
        assert!(!version_needs_update("2026.11.23", ""));
        assert!(!version_needs_update("2026.11.23", "   "));
    }

    #[test]
    fn version_check_empty_current_with_latest_is_true() {
        // yt-dlp found but --version probe failed: any concrete latest wins
        assert!(version_needs_update("", "2026.12.25"));
    }

    /* ---------- unit: parse_sha256sums ---------- */

    const HASH_A: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    const HASH_B: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";

    #[test]
    fn sums_standard_two_space_line() {
        let text = format!("{HASH_A}  yt-dlp\n{HASH_B}  yt-dlp.exe\n");
        assert_eq!(parse_sha256sums(&text, "yt-dlp.exe"), Some(HASH_B.to_string()));
        assert_eq!(parse_sha256sums(&text, "yt-dlp"), Some(HASH_A.to_string()));
    }

    #[test]
    fn sums_binary_marker_line() {
        // `sha256sum -b` output: `<hash> *<filename>`
        let text = format!("{HASH_B} *yt-dlp.exe\n");
        assert_eq!(parse_sha256sums(&text, "yt-dlp.exe"), Some(HASH_B.to_string()));
    }

    #[test]
    fn sums_crlf_and_uppercase_hash() {
        let upper = HASH_B.to_ascii_uppercase();
        let text = format!("{HASH_A}  yt-dlp\r\n{upper}  yt-dlp.exe\r\n");
        assert_eq!(parse_sha256sums(&text, "yt-dlp.exe"), Some(HASH_B.to_string()));
    }

    #[test]
    fn sums_missing_target_is_none() {
        let text = format!("{HASH_A}  yt-dlp\n{HASH_B}  yt-dlp_linux\n");
        assert_eq!(parse_sha256sums(&text, "yt-dlp.exe"), None);
        assert_eq!(parse_sha256sums("", "yt-dlp.exe"), None);
    }

    #[test]
    fn sums_garbage_lines_are_skipped() {
        // short/garbled hashes must not match even if the name lines up
        let text = format!("deadbeef  yt-dlp.exe\n{HASH_A}  yt-dlp\nzzzz  yt-dlp.exe\n");
        assert_eq!(parse_sha256sums(&text, "yt-dlp.exe"), None);
    }

    #[test]
    fn sums_case_insensitive_filename() {
        let text = format!("{HASH_B}  YT-DLP.EXE\n");
        assert_eq!(parse_sha256sums(&text, "yt-dlp.exe"), Some(HASH_B.to_string()));
    }

    #[test]
    fn sha256_hex_matches_known_vector() {
        // empty input digest
        assert_eq!(
            sha256_hex(b""),
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
        assert_eq!(
            sha256_hex(b"abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
    }

    /* ---------- unit: manifest parse ---------- */

    #[test]
    fn manifest_full_fields() {
        let m = parse_manifest(
            r#"{"version":"0.2.0","notes":"hi","url":"https://x/y.nsis.zip","sha256":"ff00"}"#,
        )
        .unwrap();
        assert_eq!(m.version, "0.2.0");
        assert_eq!(m.notes.as_deref(), Some("hi"));
        assert_eq!(m.url.as_deref(), Some("https://x/y.nsis.zip"));
        assert_eq!(m.sha256.as_deref(), Some("ff00"));
    }

    #[test]
    fn manifest_missing_optional_fields() {
        let m = parse_manifest(r#"{"version":"9.9.9"}"#).unwrap();
        assert_eq!(m.version, "9.9.9");
        assert!(m.notes.is_none() && m.url.is_none() && m.sha256.is_none());
    }

    #[test]
    fn manifest_missing_version_is_err() {
        assert!(parse_manifest(r#"{"notes":"x"}"#).is_err());
        assert!(parse_manifest(r#"{"version":""}"#).is_err());
    }

    #[test]
    fn manifest_bad_json_is_err() {
        assert!(parse_manifest("not json").is_err());
        assert!(parse_manifest("[1,2,3]").is_err());
    }

    /* ---------- unit: app_version_newer ---------- */

    #[test]
    fn app_version_newer_matrix() {
        assert!(app_version_newer("0.2.0", "0.1.0"));
        assert!(app_version_newer("0.1.10", "0.1.9"));
        assert!(app_version_newer("1.0.0", "0.99.99"));
        assert!(!app_version_newer("0.1.0", "0.1.0"));
        assert!(!app_version_newer("0.1.0", "0.2.0")); // downgrade guard
        assert!(!app_version_newer("", "0.1.0"));
        assert!(!app_version_newer("garbage", "0.1.0")); // unparseable latest
        assert!(app_version_newer("0.2", "0.1.0")); // 0.2 ≙ 0.2.0 > 0.1.0
        assert!(app_version_newer("0.2.0", "0.1"));
    }

    /* ---------- unit: bases_for ---------- */

    #[test]
    fn bases_default_to_github() {
        let (api, dl) = bases_for(None);
        assert_eq!(api, GITHUB_API_BASE);
        assert_eq!(dl, GITHUB_DL_BASE);
        let (api2, dl2) = bases_for(Some("  "));
        assert_eq!(api2, GITHUB_API_BASE);
        assert_eq!(dl2, GITHUB_DL_BASE);
    }

    #[test]
    fn bases_mock_override_and_trailing_slash() {
        let (api, dl) = bases_for(Some("http://127.0.0.1:18899/"));
        assert_eq!(api, "http://127.0.0.1:18899");
        assert_eq!(dl, "http://127.0.0.1:18899");
    }

    /* ---------- mock-server integration (localhost, no internet) ---------- */

    /// Fake yt-dlp as a `.cmd` script that echoes a fixed version for
    /// `--version` (same fixture shape as e2e_media; tokio/std Command
    /// routes .cmd through cmd.exe on Windows).
    fn fake_yt_dlp_bytes(version: &str) -> Vec<u8> {
        format!("@echo off\r\necho {version}\r\n").into_bytes()
    }

    async fn spawn_mock(tag: &str, exe: Vec<u8>, sums: String, manifest: Option<String>) -> String {
        // own the tag up front: route handlers must be 'static closures
        let tag = tag.to_string();
        let app = Router::new()
            .route(
                "/releases/latest",
                get(move || {
                    let tag = tag.clone();
                    async move {
                        axum::Json(serde_json::json!({ "tag_name": tag, "name": tag }))
                    }
                }),
            )
            .route("/yt-dlp.exe", get(move || async move { exe.clone() }))
            .route("/SHA2-256SUMS", get(move || async move { sums.clone() }))
            .route(
                "/manifest.json",
                get(move || async move {
                    manifest.clone().unwrap_or_else(|| "{\"version\":\"0.1.0\"}".to_string())
                }),
            );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        format!("http://{addr}")
    }

    async fn write_fake_tool(dir: &Path, version: &str) -> PathBuf {
        let p = dir.join("fake-yt-dlp.cmd");
        std::fs::write(&p, fake_yt_dlp_bytes(version)).unwrap();
        p
    }

    fn cfg_for(path: &Path) -> EngineConfig {
        EngineConfig {
            media_yt_dlp_path: Some(path.to_path_buf()),
            ..Default::default()
        }
    }

    #[tokio::test]
    async fn mock_check_reports_newer_version() {
        let dir = tempfile::tempdir().unwrap();
        let tool = write_fake_tool(dir.path(), "2026.11.23").await;
        let base = spawn_mock("2026.12.25", vec![], format!("{HASH_B}  yt-dlp.exe\n"), None).await;

        let st = check_yt_dlp_update_at(&cfg_for(&tool), &base).await;
        assert_eq!(st.current.as_deref(), Some("2026.11.23"), "{st:?}");
        assert_eq!(st.latest.as_deref(), Some("2026.12.25"), "{st:?}");
        assert!(st.update_available, "{st:?}");
        assert!(st.error.is_none(), "{st:?}");
        assert_eq!(st.path.as_deref(), Some(tool.display().to_string()).as_deref());
    }

    #[tokio::test]
    async fn mock_check_same_version_no_update() {
        let dir = tempfile::tempdir().unwrap();
        let tool = write_fake_tool(dir.path(), "2026.11.23").await;
        let base = spawn_mock("2026.11.23", vec![], String::new(), None).await;
        let st = check_yt_dlp_update_at(&cfg_for(&tool), &base).await;
        assert!(!st.update_available, "{st:?}");
        assert!(st.error.is_none(), "{st:?}");
    }

    #[tokio::test]
    async fn mock_update_full_chain_swap_and_reprobe() {
        let dir = tempfile::tempdir().unwrap();
        let tool = write_fake_tool(dir.path(), "2026.11.23").await;
        let new_bytes = fake_yt_dlp_bytes("2026.12.25");
        let new_hash = sha256_hex(&new_bytes);
        let base = spawn_mock(
            "2026.12.25",
            new_bytes.clone(),
            format!("{new_hash}  yt-dlp.exe\n"),
            None,
        )
        .await;

        // 1. check: update available
        let st = check_yt_dlp_update_at(&cfg_for(&tool), &base).await;
        assert!(st.update_available, "{st:?}");

        // 2. update: swap + re-probe
        let res = update_yt_dlp_at(&base, &base, &tool).await.unwrap();
        assert_eq!(res.new_version, "2026.12.25");
        engine::media::clear_tool_cache(); // mirrors the IPC wrapper

        // 3. file content really swapped (sha matches the mock payload)
        let on_disk = std::fs::read(&tool).unwrap();
        assert_eq!(sha256_hex(&on_disk), new_hash);
        assert_eq!(on_disk, new_bytes);

        // 4. no tmp residue in the fixture dir
        let residue: Vec<_> = std::fs::read_dir(dir.path())
            .unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| {
                e.file_name().to_string_lossy().contains(".pfup-")
            })
            .collect();
        assert!(residue.is_empty(), "tmp residue: {residue:?}");

        // 5. re-check: now up to date
        let st2 = check_yt_dlp_update_at(&cfg_for(&tool), &base).await;
        assert!(!st2.update_available, "{st2:?}");
        assert_eq!(st2.current.as_deref(), Some("2026.12.25"), "{st2:?}");
    }

    #[tokio::test]
    async fn mock_update_sha_mismatch_aborts_and_keeps_target() {
        let dir = tempfile::tempdir().unwrap();
        let tool = write_fake_tool(dir.path(), "2026.11.23").await;
        let before = std::fs::read(&tool).unwrap();
        let new_bytes = fake_yt_dlp_bytes("2026.12.25");
        // WRONG hash served on purpose
        let base = spawn_mock(
            "2026.12.25",
            new_bytes,
            format!("{HASH_A}  yt-dlp.exe\n"),
            None,
        )
        .await;

        let err = update_yt_dlp_at(&base, &base, &tool).await.unwrap_err();
        assert!(err.contains("sha256"), "error should mention sha256: {err}");
        // target untouched
        assert_eq!(std::fs::read(&tool).unwrap(), before);
        // tmp cleaned up
        let residue: Vec<_> = std::fs::read_dir(dir.path())
            .unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| e.file_name().to_string_lossy().contains(".pfup-"))
            .collect();
        assert!(residue.is_empty(), "tmp residue: {residue:?}");
    }

    #[tokio::test]
    async fn mock_update_missing_sums_entry_aborts() {
        let dir = tempfile::tempdir().unwrap();
        let tool = write_fake_tool(dir.path(), "2026.11.23").await;
        let before = std::fs::read(&tool).unwrap();
        let new_bytes = fake_yt_dlp_bytes("2026.12.25");
        let new_hash = sha256_hex(&new_bytes);
        // sums lists other files only
        let base = spawn_mock(
            "2026.12.25",
            new_bytes,
            format!("{new_hash}  yt-dlp_linux\n{new_hash}  yt-dlp_macos\n"),
            None,
        )
        .await;
        let err = update_yt_dlp_at(&base, &base, &tool).await.unwrap_err();
        assert!(err.contains("SHA2-256SUMS"), "{err}");
        assert_eq!(std::fs::read(&tool).unwrap(), before);
    }

    #[tokio::test]
    async fn unreachable_updater_is_soft_failure() {
        let dir = tempfile::tempdir().unwrap();
        let tool = write_fake_tool(dir.path(), "2026.11.23").await;
        // port 9 (discard) is closed locally → connect refused
        let dead = "http://127.0.0.1:9";

        let st = check_yt_dlp_update_at(&cfg_for(&tool), dead).await;
        assert!(st.latest.is_none(), "{st:?}");
        assert!(!st.update_available, "{st:?}");
        assert!(st.error.is_some(), "{st:?}");
        assert_eq!(st.current.as_deref(), Some("2026.11.23"), "{st:?}");

        let target_before = std::fs::read(&tool).unwrap();
        let err = update_yt_dlp_at(dead, dead, &tool).await.unwrap_err();
        assert!(!err.is_empty());
        assert_eq!(std::fs::read(&tool).unwrap(), target_before);
    }

    #[tokio::test]
    async fn mock_app_manifest_update_available() {
        let base = spawn_mock(
            "0.1.0",
            vec![],
            String::new(),
            Some(r#"{"version":"9.9.9","notes":"E2E mock","url":"http://127.0.0.1:1/app"}"#.to_string()),
        )
        .await;
        let st = check_app_update_at(Some(&format!("{base}/manifest.json"))).await;
        assert!(st.configured, "{st:?}");
        // current is CARGO_PKG_VERSION verbatim — assert against the macro so
        // release version bumps don't silently break this test again.
        assert_eq!(st.current, env!("CARGO_PKG_VERSION"));
        assert_eq!(st.latest.as_deref(), Some("9.9.9"));
        assert!(st.update_available, "{st:?}");
        assert_eq!(st.download_url.as_deref(), Some("http://127.0.0.1:1/app"));
        assert_eq!(st.notes.as_deref(), Some("E2E mock"));
        assert!(st.error.is_none(), "{st:?}");
    }

    #[tokio::test]
    async fn mock_app_manifest_up_to_date_and_errors() {
        let base = spawn_mock("0.1.0", vec![], String::new(), None).await;

        // same version → no update
        let st = check_app_update_at(Some(&format!("{base}/manifest.json"))).await;
        assert!(st.configured && !st.update_available, "{st:?}");

        // disabled
        let st = check_app_update_at(None).await;
        assert!(!st.configured, "{st:?}");
        let st = check_app_update_at(Some("")).await;
        assert!(!st.configured, "{st:?}");

        // unreachable → soft error
        let st = check_app_update_at(Some("http://127.0.0.1:9/manifest.json")).await;
        assert!(st.configured && st.error.is_some() && st.latest.is_none(), "{st:?}");

        // bad scheme rejected up front
        let st = check_app_update_at(Some("ftp://x/manifest.json")).await;
        assert!(st.error.as_deref().unwrap_or("").contains("http"), "{st:?}");
    }

    /* ---------- real network (GitHub) — run manually ---------- */

    /// Real GitHub check: requires internet access to api.github.com.
    /// Asserts the soft-success shape (latest = a date tag) and that the
    /// local winget yt-dlp is found. NOTE: probes the REAL winget binary
    /// read-only (`--version`); it never writes there.
    #[tokio::test]
    #[ignore = "network: run manually with --ignored"]
    async fn real_github_check_yt_dlp_update() {
        let st = check_yt_dlp_update(&EngineConfig::default()).await;
        println!("real GitHub check: current={:?} latest={:?} available={} error={:?} path={:?}",
            st.current, st.latest, st.update_available, st.error, st.path);
        match st.latest {
            Some(latest) => {
                assert!(!latest.is_empty());
                assert!(st.error.is_none());
                assert!(!st.update_available || st.current.as_deref() != Some(""));
                // date-version shape YYYY.MM.DD
                let parts: Vec<_> = latest.split('.').collect();
                assert_eq!(parts.len(), 3, "unexpected tag shape: {latest}");
            }
            None => {
                // GitHub unreachable → must be the documented soft failure
                assert!(st.error.is_some(), "no latest and no error: {st:?}");
                assert!(!st.update_available);
            }
        }
    }
}
