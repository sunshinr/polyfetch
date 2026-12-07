//! Media pipeline: yt-dlp video parsing, dual-track download orchestration
//! and ffmpeg track merging (docs/ARCHITECTURE.md §2.3).
//!
//! Pipeline shape:
//!
//! ```text
//! download_video(url)
//!   └─ parse_video          → yt-dlp -J --no-warnings <url>   (state: Parsing)
//!   └─ format selection     → best video + best audio (or caller-chosen ids)
//!   └─ create_task ×2       → two engine tasks into save_dir\.pfvideo\<vtid>\
//!                             (state: DownloadingTracks{video, audio})
//!   └─ ffmpeg -c copy       → save_dir\<title>.<mp4|mkv>      (state: Merging)
//!   └─ Completed{path}      → temp dir removed (unless keep_temp)
//! ```
//!
//! Failure / cancellation: any track `Failed` (or user `cancel_video`) fails
//! (cancels) the whole video task — the other track is cancelled, the temp
//! dir removed and a terminal `VideoTaskStatus` is broadcast.
//!
//! Events: `EngineHandle::subscribe_video()` yields [`VideoProgress`] frames
//! on a dedicated broadcast channel (the plain task channel is unchanged so
//! existing IPC consumers keep working).
//!
//! Wire formats: `VideoInfo` / `VideoFormat` mirror the yt-dlp JSON keys
//! verbatim (snake_case) so parsed output round-trips; `VideoProgress` /
//! `VideoTask` are camelCase like `TaskOptions`.

use crate::probe::sanitize_windows_filename;
use crate::types::{EngineConfig, EngineError, TaskId, TaskOptions, TaskStatus};
use crate::EngineHandle;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;
use tokio::process::Command;
use tokio_util::sync::CancellationToken;

/// `yt-dlp -J` full-page JSON dump budget.
pub const PARSE_TIMEOUT: Duration = Duration::from_secs(120);
/// `--version` probe budget for tool discovery.
pub const VERSION_TIMEOUT: Duration = Duration::from_secs(10);
/// ffmpeg track-merge budget.
pub const MERGE_TIMEOUT: Duration = Duration::from_secs(600);
/// Orchestrator polling cadence for track status transitions.
const ORCH_POLL: Duration = Duration::from_millis(200);

/* ==================== tool discovery ==================== */

/// A resolved external media tool.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MediaTool {
    pub path: PathBuf,
    /// First line of `--version` output (empty when the probe failed or was
    /// skipped for an explicitly configured path).
    pub version: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ToolKind {
    YtDlp,
    Ffmpeg,
}

impl ToolKind {
    fn name(self) -> &'static str {
        match self {
            ToolKind::YtDlp => "yt-dlp",
            ToolKind::Ffmpeg => "ffmpeg",
        }
    }

    fn exe_names(self) -> &'static [&'static str] {
        const YT_DLP_WIN: &[&str] = &["yt-dlp.exe"];
        const YT_DLP_UNIX: &[&str] = &["yt-dlp"];
        const FFMPEG_WIN: &[&str] = &["ffmpeg.exe"];
        const FFMPEG_UNIX: &[&str] = &["ffmpeg"];
        match self {
            ToolKind::YtDlp => {
                if cfg!(windows) {
                    YT_DLP_WIN
                } else {
                    YT_DLP_UNIX
                }
            }
            ToolKind::Ffmpeg => {
                if cfg!(windows) {
                    FFMPEG_WIN
                } else {
                    FFMPEG_UNIX
                }
            }
        }
    }

    /// `--version` for yt-dlp; ffmpeg only knows `-version` (`--version` is
    /// rejected with "Unrecognized option" and exit code 1).
    fn version_flag(self) -> &'static str {
        match self {
            ToolKind::YtDlp => "--version",
            ToolKind::Ffmpeg => "-version",
        }
    }
}

/// Process-wide cache of resolved tools (key: kind + path) so repeated
/// discovery does not re-run `--version`. Only successful resolutions are
/// cached; failures re-probe on the next call.
static TOOL_CACHE: OnceLock<Mutex<HashMap<String, MediaTool>>> = OnceLock::new();

fn tool_cache() -> &'static Mutex<HashMap<String, MediaTool>> {
    TOOL_CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

/// Forget all cached tool discoveries (mainly for tests / config changes).
pub fn clear_tool_cache() {
    tool_cache().lock().unwrap().clear();
}

/// Locate yt-dlp: `PATH` search → standard WinGet install locations.
pub async fn find_yt_dlp() -> Result<MediaTool, EngineError> {
    resolve_tool(ToolKind::YtDlp, None).await
}

/// Locate yt-dlp honoring [`EngineConfig::media_yt_dlp_path`] first
/// (configured-but-missing path is a hard [`EngineError::ToolMissing`]).
pub async fn find_yt_dlp_with(config: &EngineConfig) -> Result<MediaTool, EngineError> {
    resolve_tool(ToolKind::YtDlp, config.media_yt_dlp_path.as_ref()).await
}

/// Locate ffmpeg: `PATH` search → standard WinGet install locations.
pub async fn find_ffmpeg() -> Result<MediaTool, EngineError> {
    resolve_tool(ToolKind::Ffmpeg, None).await
}

/// Locate ffmpeg honoring [`EngineConfig::media_ffmpeg_path`] first.
pub async fn find_ffmpeg_with(config: &EngineConfig) -> Result<MediaTool, EngineError> {
    resolve_tool(ToolKind::Ffmpeg, config.media_ffmpeg_path.as_ref()).await
}

async fn resolve_tool(kind: ToolKind, configured: Option<&PathBuf>) -> Result<MediaTool, EngineError> {
    // 1. Explicit configuration — must exist, never falls through silently.
    if let Some(p) = configured {
        if !p.exists() {
            return Err(EngineError::ToolMissing(format!(
                "{} not found at the configured path {}",
                kind.name(),
                p.display()
            )));
        }
        return versioned(kind, p.clone()).await;
    }
    // 2. PATH.
    if let Some(p) = find_in_path(kind.exe_names()) {
        return versioned(kind, p).await;
    }
    // 3. WinGet standard locations.
    let candidates = match kind {
        ToolKind::YtDlp => winget_yt_dlp_candidates(),
        ToolKind::Ffmpeg => winget_ffmpeg_candidates(),
    };
    if let Some(p) = candidates.into_iter().find(|p| p.exists()) {
        return versioned(kind, p).await;
    }
    Err(EngineError::ToolMissing(format!(
        "no {} found on PATH or in WinGet locations — install it or set EngineConfig::media_{}_path",
        kind.name(),
        match kind {
            ToolKind::YtDlp => "yt_dlp",
            ToolKind::Ffmpeg => "ffmpeg",
        }
    )))
}

/// Cache-aware wrapper that fills in the `--version` string (10 s budget).
async fn versioned(kind: ToolKind, path: PathBuf) -> Result<MediaTool, EngineError> {
    let key = format!("{}\u{0}{}", kind.name(), path.display());
    if let Some(hit) = tool_cache().lock().unwrap().get(&key) {
        return Ok(hit.clone());
    }
    let version = probe_version(&path, kind.version_flag()).await;
    let tool = MediaTool { path, version };
    tool_cache().lock().unwrap().insert(key, tool.clone());
    Ok(tool)
}

/// Run `<tool> <version_flag>` (first stdout line) with a 10 s timeout.
async fn probe_version(path: &Path, flag: &str) -> String {
    let run = async {
        let out = Command::new(path)
            .arg(flag)
            .kill_on_drop(true)
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::null())
            .output()
            .await
            .ok()?;
        if !out.status.success() {
            return None;
        }
        let text = String::from_utf8_lossy(&out.stdout);
        Some(text.lines().next().unwrap_or("").trim().to_string())
    };
    tokio::time::timeout(VERSION_TIMEOUT, run)
        .await
        .ok()
        .flatten()
        .unwrap_or_default()
}

/// Public probe wrapper for the updater (`src-tauri/src/updater.rs`): run
/// `--version` on an explicit path after replacing the binary, to assert the
/// new version is live. Empty string when the probe fails.
pub async fn probe_yt_dlp_version(path: &Path) -> String {
    probe_version(path, "--version").await
}

fn find_in_path(exe_names: &[&str]) -> Option<PathBuf> {
    let path = std::env::var_os("PATH")?;
    for dir in std::env::split_paths(&path) {
        for name in exe_names {
            let candidate = dir.join(name);
            if candidate.is_file() {
                return Some(candidate);
            }
        }
    }
    None
}

/// WinGet portable packages live under
/// `%LOCALAPPDATA%\Microsoft\WinGet\Packages\<pkg-id>_<source>_<hash>\...`.
/// Package dirs are scanned by prefix; version dirs (ffmpeg-*) are scanned
/// newest-first by descending name sort. Empty on non-Windows.
fn winget_candidates(pkg_prefix: &str, version_dir_prefix: &str, rel: &[&str]) -> Vec<PathBuf> {
    if !cfg!(windows) {
        return Vec::new();
    }
    let Some(base) = std::env::var_os("LOCALAPPDATA") else {
        return Vec::new();
    };
    let base = PathBuf::from(base)
        .join("Microsoft")
        .join("WinGet")
        .join("Packages");
    let Ok(entries) = std::fs::read_dir(&base) else {
        return Vec::new();
    };
    let mut pkg_dirs: Vec<PathBuf> = entries
        .filter_map(|e| e.ok().map(|e| e.path()))
        .filter(|p| {
            p.file_name()
                .map(|n| n.to_string_lossy().starts_with(pkg_prefix))
                .unwrap_or(false)
        })
        .collect();
    pkg_dirs.sort();
    let mut out = Vec::new();
    for pkg in pkg_dirs {
        let mut version_dirs: Vec<PathBuf> = if version_dir_prefix.is_empty() {
            vec![pkg.clone()]
        } else {
            let mut dirs: Vec<PathBuf> = std::fs::read_dir(&pkg)
                .map(|rd| {
                    rd.filter_map(|e| e.ok().map(|e| e.path()))
                        .filter(|p| {
                            p.file_name()
                                .map(|n| n.to_string_lossy().starts_with(version_dir_prefix))
                                .unwrap_or(false)
                        })
                        .collect()
                })
                .unwrap_or_default();
            // Descending name sort → newest version first.
            dirs.sort();
            dirs.reverse();
            dirs
        };
        for dir in &mut version_dirs {
            for rel in rel {
                let candidate = dir.join(Path::new(rel));
                if candidate.exists() {
                    out.push(candidate);
                }
            }
        }
    }
    out
}

/// WinGet locations of yt-dlp (`yt-dlp.yt-dlp_*\yt-dlp.exe`).
pub fn winget_yt_dlp_candidates() -> Vec<PathBuf> {
    winget_candidates("yt-dlp.yt-dlp_", "", &["yt-dlp.exe"])
}

/// WinGet locations of ffmpeg (`Gyan.FFmpeg_*\ffmpeg-*\bin\ffmpeg.exe`).
pub fn winget_ffmpeg_candidates() -> Vec<PathBuf> {
    winget_candidates("Gyan.FFmpeg_", "ffmpeg-", &["bin/ffmpeg.exe"])
}

/// ffprobe sits next to ffmpeg in the standard builds; used by tests (and
/// available for callers that want stream-level verification).
pub fn ffprobe_path(ffmpeg_path: &Path) -> Option<PathBuf> {
    let name = if cfg!(windows) { "ffprobe.exe" } else { "ffprobe" };
    let p = ffmpeg_path.parent()?.join(name);
    p.is_file().then_some(p)
}

/* ==================== yt-dlp parse contract ==================== */

/// Parsed `yt-dlp -J` output. Field names mirror the yt-dlp JSON keys
/// (snake_case); missing/unexpected fields resolve to defaults, so extractor
/// changes never break deserialization.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct VideoInfo {
    pub extractor: String,
    pub title: String,
    pub webpage_url: String,
    pub duration: Option<f64>,
    pub formats: Vec<VideoFormat>,
}

/// One downloadable format. Every optional yt-dlp field is `Option` +
/// `serde(default)` (the extractor JSON is not a stable contract); a `null`
/// `http_headers` deserializes as an empty map.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct VideoFormat {
    pub format_id: String,
    pub url: String,
    pub ext: String,
    pub vcodec: Option<String>,
    pub acodec: Option<String>,
    pub height: Option<u32>,
    pub width: Option<u32>,
    pub filesize: Option<u64>,
    pub filesize_approx: Option<u64>,
    pub tbr: Option<f64>,
    pub protocol: String,
    /// yt-dlp's recommended request headers for this direct URL; a `null`
    /// value deserializes as an empty map.
    #[serde(deserialize_with = "null_as_default_map")]
    pub http_headers: BTreeMap<String, String>,
}

fn null_as_default_map<'de, D>(d: D) -> Result<BTreeMap<String, String>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let v: Option<BTreeMap<String, String>> = Option::deserialize(d)?;
    Ok(v.unwrap_or_default())
}

impl VideoFormat {
    /// True when this format carries a real video stream.
    pub fn has_video(&self) -> bool {
        self.vcodec.as_deref().map(|v| v != "none").unwrap_or(false)
    }

    /// True when this format carries a real audio stream.
    pub fn has_audio(&self) -> bool {
        self.acodec.as_deref().map(|v| v != "none").unwrap_or(false)
    }

    /// Direct HTTP(S) media URL — manifests/fragmented streams without a
    /// plain URL cannot be fed to the engine's HTTP downloader.
    pub fn is_http(&self) -> bool {
        self.url.starts_with("http")
    }

    fn size_hint(&self) -> u64 {
        self.filesize.or(self.filesize_approx).unwrap_or(0)
    }
}

impl VideoInfo {
    /// Formats carrying a video stream **and** a direct http URL.
    pub fn video_formats(&self) -> Vec<&VideoFormat> {
        self.formats
            .iter()
            .filter(|f| f.has_video() && f.is_http())
            .collect()
    }

    /// Formats carrying an audio stream **and** a direct http URL.
    pub fn audio_formats(&self) -> Vec<&VideoFormat> {
        self.formats
            .iter()
            .filter(|f| f.has_audio() && f.is_http())
            .collect()
    }

    /// Highest-resolution video format (height ↓, tbr ↓, size ↓).
    pub fn best_video(&self) -> Option<&VideoFormat> {
        self.video_formats().into_iter().max_by_key(|f| {
            (f.height.unwrap_or(0), tbr_key(f.tbr), f.size_hint())
        })
    }

    /// Highest-bitrate audio format (tbr ↓, size ↓).
    pub fn best_audio(&self) -> Option<&VideoFormat> {
        self.audio_formats()
            .into_iter()
            .max_by_key(|f| (tbr_key(f.tbr), f.size_hint()))
    }
}

fn tbr_key(tbr: Option<f64>) -> u64 {
    tbr.unwrap_or(0.0).max(0.0) as u64
}

/// Run `yt-dlp -J --no-warnings <url> [extra_args...]` and parse the JSON
/// output. Timeout 120 s; the child is killed when the future is dropped
/// (cancellation-friendly).
///
/// Failure classification:
/// - missing binary → [`EngineError::ToolMissing`]
/// - 120 s timeout → [`EngineError::Unrecoverable`] (timeout)
/// - non-zero exit → [`EngineError::Unrecoverable`] carrying the stderr key
///   line (business errors such as *Unsupported URL*)
/// - exit 0 without usable JSON → [`EngineError::Unrecoverable`] with the
///   stderr tail attached
pub async fn parse_video(
    yt_dlp_path: &Path,
    url: &str,
    extra_args: &[String],
) -> Result<VideoInfo, EngineError> {
    if !yt_dlp_path.exists() {
        return Err(EngineError::ToolMissing(format!(
            "yt-dlp not found at {}",
            yt_dlp_path.display()
        )));
    }
    let mut cmd = Command::new(yt_dlp_path);
    cmd.kill_on_drop(true)
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped());
    cmd.arg("-J").arg("--no-warnings").arg(url);
    for arg in extra_args {
        cmd.arg(arg);
    }
    let run = async move {
        let child = cmd
            .spawn()
            .map_err(|e| EngineError::Unrecoverable(format!("failed to spawn yt-dlp: {e}")))?;
        child
            .wait_with_output()
            .await
            .map_err(|e| EngineError::Network(format!("yt-dlp run failed: {e}")))
    };
    let out = tokio::time::timeout(PARSE_TIMEOUT, run)
        .await
        .map_err(|_| {
            EngineError::Unrecoverable(format!(
                "yt-dlp timed out after {}s parsing {url}",
                PARSE_TIMEOUT.as_secs()
            ))
        })??;
    let stderr = String::from_utf8_lossy(&out.stderr).into_owned();
    if !out.status.success() {
        return Err(EngineError::Unrecoverable(format!(
            "yt-dlp failed ({}): {}",
            out.status,
            stderr_key_line(&stderr)
        )));
    }
    let stdout = String::from_utf8_lossy(&out.stdout).into_owned();
    parse_video_json(&stdout).map_err(|e| {
        EngineError::Unrecoverable(format!(
            "{e}; yt-dlp stderr tail: {}",
            stderr_key_line(&stderr)
        ))
    })
}

/// Parse yt-dlp `-J` stdout. Accepts one whole JSON document (single video or
/// playlist — playlists descend into the first entry that carries formats)
/// and, as a fallback, JSON-lines output where the first line containing a
/// non-empty `formats` array wins.
pub fn parse_video_json(raw: &str) -> Result<VideoInfo, EngineError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(EngineError::Unrecoverable(
            "yt-dlp produced no output (empty stdout)".into(),
        ));
    }
    let mut parsed_any = false;
    if let Ok(v) = serde_json::from_str::<serde_json::Value>(trimmed) {
        parsed_any = true;
        if let Some(info) = video_info_from_value(&v) {
            return Ok(info);
        }
    }
    for line in trimmed.lines() {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        if let Ok(v) = serde_json::from_str::<serde_json::Value>(line) {
            parsed_any = true;
            if let Some(info) = video_info_from_value(&v) {
                return Ok(info);
            }
        }
    }
    Err(if parsed_any {
        EngineError::Unrecoverable(
            "yt-dlp JSON contained no video entry with formats".into(),
        )
    } else {
        EngineError::Unrecoverable("yt-dlp output is not valid JSON".into())
    })
}

/// Single video object → [`VideoInfo`]; playlist object (`entries` array) →
/// first entry carrying a non-empty `formats` array. A bare metadata object
/// without a `formats` key is **not** accepted (otherwise every stray JSON
/// line would deserialize into an empty `VideoInfo` via `serde(default)`).
fn video_info_from_value(v: &serde_json::Value) -> Option<VideoInfo> {
    let candidate = match v.get("entries").and_then(|e| e.as_array()) {
        Some(entries) => entries.iter().find(|e| has_non_empty_formats(e))?,
        None => v,
    };
    if !has_formats(candidate) {
        return None;
    }
    serde_json::from_value::<VideoInfo>(candidate.clone()).ok()
}

fn has_formats(v: &serde_json::Value) -> bool {
    v.get("formats").and_then(|f| f.as_array()).is_some()
}

fn has_non_empty_formats(v: &serde_json::Value) -> bool {
    v.get("formats")
        .and_then(|f| f.as_array())
        .map(|a| !a.is_empty())
        .unwrap_or(false)
}

/// Most relevant stderr line: the last `ERROR…` line, else the last
/// non-empty line, else a placeholder.
pub(crate) fn stderr_key_line(stderr: &str) -> String {
    let lines: Vec<&str> = stderr
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .collect();
    lines
        .iter()
        .rev()
        .find(|l| l.to_ascii_lowercase().starts_with("error"))
        .or_else(|| lines.last())
        .map(|s| (*s).to_string())
        .unwrap_or_else(|| "(no stderr output)".into())
}

/* ==================== ffmpeg merge ==================== */

/// Merge one video track + one audio track with stream copy (no re-encode):
/// `ffmpeg -y -i <video> -i <audio> -c copy [-movflags +faststart] <out>`.
/// `+faststart` is applied to `.mp4` outputs only (it is a mov/mp4 muxer
/// option). Timeout 600 s; the child is killed when the future is dropped.
pub async fn merge_tracks(
    ffmpeg_path: &Path,
    video: &Path,
    audio: &Path,
    output: &Path,
) -> Result<(), EngineError> {
    if !ffmpeg_path.exists() {
        return Err(EngineError::ToolMissing(format!(
            "ffmpeg not found at {}",
            ffmpeg_path.display()
        )));
    }
    let is_mp4 = output
        .extension()
        .map(|e| e.eq_ignore_ascii_case("mp4"))
        .unwrap_or(false);
    let mut cmd = Command::new(ffmpeg_path);
    cmd.kill_on_drop(true)
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .arg("-y")
        .arg("-i")
        .arg(video)
        .arg("-i")
        .arg(audio)
        .arg("-c")
        .arg("copy");
    if is_mp4 {
        cmd.arg("-movflags").arg("+faststart");
    }
    cmd.arg(output);
    let run = async move {
        let child = cmd.spawn().map_err(|e| {
            EngineError::Unrecoverable(format!("failed to spawn ffmpeg: {e}"))
        })?;
        child
            .wait_with_output()
            .await
            .map_err(|e| EngineError::Network(format!("ffmpeg run failed: {e}")))
    };
    let out = tokio::time::timeout(MERGE_TIMEOUT, run)
        .await
        .map_err(|_| {
            EngineError::Unrecoverable(format!(
                "ffmpeg merge timed out after {}s",
                MERGE_TIMEOUT.as_secs()
            ))
        })??;
    if !out.status.success() {
        return Err(EngineError::Unrecoverable(format!(
            "ffmpeg merge failed ({}): {}",
            out.status,
            stderr_key_line(&String::from_utf8_lossy(&out.stderr))
        )));
    }
    if !output.exists() {
        return Err(EngineError::Unrecoverable(
            "ffmpeg reported success but the output file is missing".into(),
        ));
    }
    Ok(())
}

/* ==================== video orchestration ==================== */

/// State machine of one video download.
///
/// ```text
/// Parsing → DownloadingTracks{video, audio} → Merging → Completed{path}
///    │              │                                └→ Failed(msg)   (merge error)
///    │              └→ Failed(msg) / Cancelled       (track failure / user cancel)
///    └→ Cancelled (user cancel during parse)
/// ```
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum VideoTaskStatus {
    /// `yt-dlp -J` is running (cancellable; kills the child on cancel).
    Parsing,
    /// Both engine track tasks exist; `video` / `audio` mirror their
    /// `TaskStatus` snapshots (Waiting/Downloading/Paused/…).
    DownloadingTracks { video: TaskStatus, audio: TaskStatus },
    /// ffmpeg stream-copy merge is running (cancellable; kills ffmpeg).
    Merging,
    /// Final file written at `path`; track temp dir removed (unless keep_temp).
    Completed { path: String },
    /// Track failure or merge failure; temp dir cleaned up.
    Failed(String),
    /// User-initiated cancel at any stage; tracks cancelled, children killed,
    /// temp dir and partial output removed.
    Cancelled,
}

impl VideoTaskStatus {
    /// Terminal states are never overwritten (`cancel_video` on a finished
    /// video task is a no-op).
    pub fn is_terminal(&self) -> bool {
        matches!(
            self,
            VideoTaskStatus::Completed { .. }
                | VideoTaskStatus::Failed(_)
                | VideoTaskStatus::Cancelled
        )
    }
}

/// Broadcast frame for video tasks (dedicated channel —
/// `EngineHandle::subscribe_video()`; camelCase on the wire).
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct VideoProgress {
    pub video_task_id: String,
    pub title: String,
    pub status: VideoTaskStatus,
    /// Set once the two track tasks exist (`None` while Parsing).
    pub video_track_id: Option<TaskId>,
    pub audio_track_id: Option<TaskId>,
}

/// Full-featured request for [`download_video_with`]; [`download_video`] is
/// the convenience wrapper with defaults (discovered tools, best pair).
#[derive(Debug, Clone, Default)]
pub struct VideoRequest {
    pub url: String,
    pub save_dir: PathBuf,
    /// Base options for both track tasks (connections / speed limit / proxy);
    /// per-track `headers` are composed from the format's `http_headers`
    /// plus an auto-`Referer` (see `track_headers`).
    pub options: TaskOptions,
    /// Explicit yt-dlp path; `None` → config → `PATH` → WinGet.
    pub yt_dlp_path: Option<PathBuf>,
    /// Explicit ffmpeg path; `None` → config → `PATH` → WinGet.
    pub ffmpeg_path: Option<PathBuf>,
    /// Extra yt-dlp CLI arguments appended to `-J --no-warnings <url>`.
    pub extra_args: Vec<String>,
    /// Caller-selected video format id; `None` → `best_video()`.
    pub video_format_id: Option<String>,
    /// Caller-selected audio format id; `None` → `best_audio()`.
    pub audio_format_id: Option<String>,
    /// Keep the two track files in the temp dir after a successful merge.
    pub keep_temp: bool,
}

/// Snapshot handle returned by `download_video*`; live state flows through
/// `subscribe_video` / `query_video_status`.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct VideoTask {
    pub id: String,
    pub title: String,
    pub webpage_url: String,
    /// Engine task id of the video track.
    pub video_track_id: TaskId,
    /// Engine task id of the audio track.
    pub audio_track_id: TaskId,
    /// `save_dir\.pfvideo\<id>\` holding the two track files.
    pub temp_dir: PathBuf,
    /// Final merged file path (`save_dir\<title>.<mp4|mkv>`).
    pub output_path: PathBuf,
    pub keep_temp: bool,
    /// Status snapshot at return time (live status via the event channel).
    pub status: VideoTaskStatus,
}

/// Mutable metadata of a video task (filled in after parsing).
#[derive(Debug, Clone, Default)]
pub(crate) struct VideoMeta {
    pub title: String,
    pub output_path: PathBuf,
}

/// Shared state of one video task, registered in the engine (cancellation
/// and status queries go through the registry).
pub(crate) struct VideoShared {
    pub id: String,
    pub temp_dir: PathBuf,
    pub keep_temp: bool,
    pub ffmpeg_path: PathBuf,
    pub meta: Mutex<VideoMeta>,
    pub video_track: Mutex<Option<TaskId>>,
    pub audio_track: Mutex<Option<TaskId>>,
    pub status: Mutex<VideoTaskStatus>,
    pub token: CancellationToken,
}

impl VideoShared {
    /// Transition to `next` unless a terminal state was already reached.
    /// Returns `true` when the transition happened (and should broadcast).
    fn set_status(&self, next: VideoTaskStatus) -> bool {
        let mut st = self.status.lock().unwrap();
        if st.is_terminal() {
            return false;
        }
        *st = next;
        true
    }

    pub(crate) fn status_snapshot(&self) -> VideoTaskStatus {
        self.status.lock().unwrap().clone()
    }

    fn meta_snapshot(&self) -> VideoMeta {
        self.meta.lock().unwrap().clone()
    }
}

static VIDEO_SEQ: AtomicU64 = AtomicU64::new(0);

fn gen_video_id() -> String {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos() as u64)
        .unwrap_or(0);
    format!("vt{:016x}-{:04x}", nanos, VIDEO_SEQ.fetch_add(1, Ordering::SeqCst))
}

/// Broadcast the current video state (fire-and-forget; no receivers = no-op).
pub(crate) fn broadcast_video(handle: &EngineHandle, shared: &VideoShared) {
    let meta = shared.meta_snapshot();
    let _ = handle.video_tx.send(VideoProgress {
        video_task_id: shared.id.clone(),
        title: meta.title,
        status: shared.status_snapshot(),
        video_track_id: shared.video_track.lock().unwrap().clone(),
        audio_track_id: shared.audio_track.lock().unwrap().clone(),
    });
}

/// Compose per-track request headers:
/// user `options.headers` < format `http_headers` (yt-dlp's recommendation
/// wins) < auto-`Referer` = webpage URL (only when still absent).
fn track_headers(
    format: &VideoFormat,
    webpage_url: &str,
    user: &BTreeMap<String, String>,
) -> BTreeMap<String, String> {
    let mut h = user.clone();
    for (k, v) in &format.http_headers {
        h.insert(k.clone(), v.clone());
    }
    h.entry("Referer".to_string())
        .or_insert_with(|| webpage_url.to_string());
    h
}

/// Convenience wrapper: best video+audio pair, discovered tools, default
/// options. See [`download_video_with`] for the full form.
pub async fn download_video(
    handle: &EngineHandle,
    url: impl Into<String>,
    save_dir: &Path,
    options: TaskOptions,
) -> Result<VideoTask, EngineError> {
    download_video_with(
        handle,
        VideoRequest {
            url: url.into(),
            save_dir: save_dir.to_path_buf(),
            options,
            ..Default::default()
        },
    )
    .await
}

/// Full video pipeline (parse → dual track download → merge). Returns after
/// parsing and both track tasks are created (parse errors surface here);
/// the remaining pipeline runs in a background orchestrator that broadcasts
/// [`VideoProgress`] on `subscribe_video()`.
pub async fn download_video_with(
    handle: &EngineHandle,
    req: VideoRequest,
) -> Result<VideoTask, EngineError> {
    if req.url.trim().is_empty() {
        return Err(EngineError::InvalidState("video url is empty".into()));
    }
    if req.save_dir.as_os_str().is_empty() {
        return Err(EngineError::InvalidState("save_dir is empty".into()));
    }

    // ---- resolve tools (fail fast, before any side effect) ----
    let yt = match &req.yt_dlp_path {
        Some(p) => MediaTool { path: p.clone(), version: String::new() },
        None => {
            let cfg = handle.config();
            if cfg.media_yt_dlp_path.is_some() {
                find_yt_dlp_with(&cfg).await?
            } else {
                find_yt_dlp().await?
            }
        }
    };
    let ffmpeg_path = match &req.ffmpeg_path {
        Some(p) => p.clone(),
        None => {
            let cfg = handle.config();
            if cfg.media_ffmpeg_path.is_some() {
                find_ffmpeg_with(&cfg).await?.path
            } else {
                find_ffmpeg().await?.path
            }
        }
    };

    // ---- register the video task (Parsing, cancellable from now on) ----
    let id = gen_video_id();
    let temp_dir = req.save_dir.join(".pfvideo").join(&id);
    let shared = Arc::new(VideoShared {
        id: id.clone(),
        temp_dir: temp_dir.clone(),
        keep_temp: req.keep_temp,
        ffmpeg_path,
        meta: Mutex::new(VideoMeta::default()),
        video_track: Mutex::new(None),
        audio_track: Mutex::new(None),
        status: Mutex::new(VideoTaskStatus::Parsing),
        token: CancellationToken::new(),
    });
    handle
        .shared
        .videos
        .lock()
        .unwrap()
        .insert(id.clone(), shared.clone());
    broadcast_video(handle, &shared);

    // ---- parse (dropping the future kills the yt-dlp child on cancel) ----
    let parsed = tokio::select! {
        r = parse_video(&yt.path, &req.url, &req.extra_args) => r,
        _ = shared.token.cancelled() =>
            Err(EngineError::InvalidState("video task cancelled while parsing".into())),
    };
    let info = match parsed {
        Ok(info) => info,
        Err(e) => {
            settle_failure(handle, &shared, e.to_string()).await;
            return Err(e);
        }
    };

    // ---- select formats ----
    let vfmt = match &req.video_format_id {
        Some(fid) => info
            .formats
            .iter()
            .find(|f| &f.format_id == fid && f.is_http())
            .cloned()
            .ok_or_else(|| {
                EngineError::InvalidState(format!(
                    "video format {fid:?} not found (or has no direct http url)"
                ))
            })?,
        None => info
            .best_video()
            .cloned()
            .ok_or_else(|| {
                EngineError::InvalidState(
                    "no downloadable video format found (page may be DRM-protected or live)"
                        .into(),
                )
            })?,
    };
    let afmt = match &req.audio_format_id {
        Some(fid) => info
            .formats
            .iter()
            .find(|f| &f.format_id == fid && f.is_http())
            .cloned()
            .ok_or_else(|| {
                EngineError::InvalidState(format!(
                    "audio format {fid:?} not found (or has no direct http url)"
                ))
            })?,
        None => info
            .best_audio()
            .cloned()
            .ok_or_else(|| {
                EngineError::InvalidState(
                    "no downloadable audio format found".into(),
                )
            })?,
    };

    // ---- names / output path ----
    let webpage_url = if info.webpage_url.trim().is_empty() {
        req.url.clone()
    } else {
        info.webpage_url.clone()
    };
    let sanitized = sanitize_windows_filename(info.title.trim());
    let container = if vfmt.ext.eq_ignore_ascii_case("mp4") { "mp4" } else { "mkv" };
    let output_path = req.save_dir.join(format!("{sanitized}.{container}"));
    *shared.meta.lock().unwrap() = VideoMeta {
        title: info.title.trim().to_string(),
        output_path: output_path.clone(),
    };

    // ---- create the two track tasks (headers composed per track) ----
    let mut vopts = req.options.clone();
    vopts.headers = track_headers(&vfmt, &webpage_url, &req.options.headers);
    let mut aopts = req.options.clone();
    aopts.headers = track_headers(&afmt, &webpage_url, &req.options.headers);

    tokio::fs::create_dir_all(&temp_dir).await?;
    let video_track_id = match handle.create_task(vfmt.url.clone(), &temp_dir, vopts).await {
        Ok(id) => id,
        Err(e) => {
            settle_failure(handle, &shared, format!("video track task failed: {e}")).await;
            return Err(e);
        }
    };
    *shared.video_track.lock().unwrap() = Some(video_track_id.clone());

    let audio_track_id = match handle.create_task(afmt.url.clone(), &temp_dir, aopts).await {
        Ok(id) => id,
        Err(e) => {
            settle_failure(handle, &shared, format!("audio track task failed: {e}")).await;
            return Err(e);
        }
    };
    *shared.audio_track.lock().unwrap() = Some(audio_track_id.clone());

    let vs = handle
        .query_progress(&video_track_id)
        .map(|p| p.status)
        .unwrap_or(TaskStatus::Downloading);
    let as_ = handle
        .query_progress(&audio_track_id)
        .map(|p| p.status)
        .unwrap_or(TaskStatus::Downloading);
    shared.set_status(VideoTaskStatus::DownloadingTracks {
        video: vs,
        audio: as_,
    });
    broadcast_video(handle, &shared);

    // ---- background orchestrator drives tracks → merge → terminal ----
    tokio::spawn(orchestrate(handle.clone(), shared.clone()));

    Ok(VideoTask {
        id,
        title: info.title.trim().to_string(),
        webpage_url,
        video_track_id,
        audio_track_id,
        temp_dir,
        output_path,
        keep_temp: req.keep_temp,
        status: shared.status_snapshot(),
    })
}

/// Snapshot the live `TaskStatus` of both tracks (a vanished task counts as
/// failed — the engine registry never drops tasks, so this is defensive).
fn track_statuses(handle: &EngineHandle, shared: &VideoShared) -> (TaskStatus, TaskStatus) {
    let status_of = |id: &Option<TaskId>| {
        id.as_deref()
            .and_then(|i| handle.query_progress(i).ok())
            .map(|p| p.status)
            .unwrap_or(TaskStatus::Failed("track task missing".into()))
    };
    let vt = shared.video_track.lock().unwrap().clone();
    let at = shared.audio_track.lock().unwrap().clone();
    (status_of(&vt), status_of(&at))
}

/// Cancel both tracks, remove the temp dir and settle into `Failed`.
async fn settle_failure(handle: &EngineHandle, shared: &Arc<VideoShared>, msg: String) {
    let vt = shared.video_track.lock().unwrap().clone();
    let at = shared.audio_track.lock().unwrap().clone();
    for id in [vt, at].into_iter().flatten() {
        let _ = handle.cancel(&id).await;
    }
    let _ = tokio::fs::remove_dir_all(&shared.temp_dir).await;
    if shared.set_status(VideoTaskStatus::Failed(msg)) {
        broadcast_video(handle, shared);
    }
}

/// Cancel both tracks, remove partial output + temp dir, settle `Cancelled`.
async fn settle_cancel(handle: &EngineHandle, shared: &Arc<VideoShared>) {
    let vt = shared.video_track.lock().unwrap().clone();
    let at = shared.audio_track.lock().unwrap().clone();
    for id in [vt, at].into_iter().flatten() {
        let _ = handle.cancel(&id).await;
    }
    let output = shared.meta_snapshot().output_path;
    let _ = tokio::fs::remove_file(&output).await;
    let _ = tokio::fs::remove_dir_all(&shared.temp_dir).await;
    if shared.set_status(VideoTaskStatus::Cancelled) {
        broadcast_video(handle, shared);
    }
}

/// Background orchestrator: watch both tracks, broadcast transitions, then
/// run the ffmpeg merge. Exits after the first terminal state.
async fn orchestrate(handle: EngineHandle, shared: Arc<VideoShared>) {
    let mut last_sig = String::new();
    loop {
        if shared.token.is_cancelled() {
            return settle_cancel(&handle, &shared).await;
        }
        let (vs, as_) = track_statuses(&handle, &shared);
        let sig = format!("{vs:?}|{as_:?}");
        if sig != last_sig {
            shared.set_status(VideoTaskStatus::DownloadingTracks {
                video: vs.clone(),
                audio: as_.clone(),
            });
            broadcast_video(&handle, &shared);
            last_sig = sig;
        }
        let failure_of = |s: &TaskStatus| -> Option<String> {
            match s {
                TaskStatus::Failed(m) => Some(format!("track failed: {m}")),
                TaskStatus::Cancelled => Some("track cancelled".into()),
                _ => None,
            }
        };
        if let Some(msg) = failure_of(&vs).or_else(|| failure_of(&as_)) {
            return settle_failure(&handle, &shared, msg).await;
        }
        if vs == TaskStatus::Completed && as_ == TaskStatus::Completed {
            break;
        }
        tokio::time::sleep(ORCH_POLL).await;
    }

    // ---- merge ----
    shared.set_status(VideoTaskStatus::Merging);
    broadcast_video(&handle, &shared);
    let meta = shared.meta_snapshot();
    // Pull the track ids out of the registry first: no std MutexGuard may be
    // alive across an await point (the futures must stay Send).
    let (video_id, audio_id) = {
        let vt = shared.video_track.lock().unwrap().clone();
        let at = shared.audio_track.lock().unwrap().clone();
        (vt, at)
    };
    let vpath = match video_id {
        Some(id) => match handle.task_file_path(&id) {
            Ok(p) => p,
            Err(e) => return settle_failure(&handle, &shared, format!("merge: {e}")).await,
        },
        None => return settle_failure(&handle, &shared, "merge: video track missing".into()).await,
    };
    let apath = match audio_id {
        Some(id) => match handle.task_file_path(&id) {
            Ok(p) => p,
            Err(e) => return settle_failure(&handle, &shared, format!("merge: {e}")).await,
        },
        None => return settle_failure(&handle, &shared, "merge: audio track missing".into()).await,
    };

    tokio::select! {
        r = merge_tracks(&shared.ffmpeg_path, &vpath, &apath, &meta.output_path) => match r {
            Ok(()) => {
                if !shared.keep_temp {
                    let _ = tokio::fs::remove_dir_all(&shared.temp_dir).await;
                }
                if shared.set_status(VideoTaskStatus::Completed {
                    path: meta.output_path.to_string_lossy().into_owned(),
                }) {
                    broadcast_video(&handle, &shared);
                }
            }
            Err(e) => {
                let _ = tokio::fs::remove_file(&meta.output_path).await;
                settle_failure(&handle, &shared, format!("merge: {e}")).await;
            }
        },
        _ = shared.token.cancelled() => {
            // Dropping merge_tracks kills the ffmpeg child (kill_on_drop).
            let _ = tokio::fs::remove_file(&meta.output_path).await;
            settle_cancel(&handle, &shared).await;
        }
    }
}

/* ==================== unit tests ==================== */

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_single_json_document() {
        let raw = r#"{"extractor":"fake","title":"T","webpage_url":"http://w/1","duration":3.5,
            "formats":[{"format_id":"bv","url":"http://v/1","ext":"mp4","vcodec":"avc1","acodec":"none","height":720},
                       {"format_id":"ba","url":"http://a/1","ext":"m4a","vcodec":"none","acodec":"mp4a"}]}"#;
        let info = parse_video_json(raw).unwrap();
        assert_eq!(info.extractor, "fake");
        assert_eq!(info.duration, Some(3.5));
        assert_eq!(info.formats.len(), 2);
        assert_eq!(info.best_video().unwrap().format_id, "bv");
        assert_eq!(info.best_audio().unwrap().format_id, "ba");
    }

    #[test]
    fn parse_json_lines_picks_first_with_formats() {
        let raw = concat!(
            "{\"id\":\"x\",\"title\":\"no formats here\"}\n",
            "{\"extractor\":\"fake\",\"title\":\"real\",\"webpage_url\":\"http://w/2\",",
            "\"formats\":[{\"format_id\":\"f1\",\"url\":\"http://v/2\",\"ext\":\"webm\",",
            "\"vcodec\":\"vp9\",\"acodec\":\"none\",\"height\":1080}]}\n"
        );
        let info = parse_video_json(raw).unwrap();
        assert_eq!(info.title, "real");
        assert_eq!(info.best_video().unwrap().height, Some(1080));
    }

    #[test]
    fn parse_playlist_descends_into_first_entry_with_formats() {
        let raw = r#"{"extractor":"fake:playlist","title":"PL","webpage_url":"http://w/pl",
            "entries":[
                {"id":"e0","title":"empty entry"},
                {"id":"e1","title":"Entry One","webpage_url":"http://w/1","formats":[
                    {"format_id":"v","url":"http://v/e1","ext":"mp4","vcodec":"h264","acodec":"none","height":480}]}]}"#;
        let info = parse_video_json(raw).unwrap();
        assert_eq!(info.title, "Entry One");
        assert_eq!(info.video_formats().len(), 1);
    }

    #[test]
    fn parse_garbage_is_classified() {
        assert!(parse_video_json("").is_err());
        assert!(parse_video_json("hello world").is_err());
        // JSON present but no formats anywhere → distinct message.
        let err = parse_video_json("{\"id\":\"x\"}").unwrap_err().to_string();
        assert!(err.contains("no video entry"), "got: {err}");
    }

    #[test]
    fn best_format_selection_ordering() {
        let info = VideoInfo {
            formats: vec![
                VideoFormat { format_id: "lo".into(), url: "http://v/lo".into(), ext: "mp4".into(),
                    vcodec: Some("avc".into()), height: Some(360), tbr: Some(800.0), ..Default::default() },
                VideoFormat { format_id: "hi".into(), url: "http://v/hi".into(), ext: "mp4".into(),
                    vcodec: Some("avc".into()), height: Some(720), tbr: Some(100.0), ..Default::default() },
                VideoFormat { format_id: "audio".into(), url: "http://a/1".into(), ext: "m4a".into(),
                    acodec: Some("mp4a".into()), tbr: Some(128.0), ..Default::default() },
                // non-http manifest must be excluded from selection pools
                VideoFormat { format_id: "manifest".into(), url: "manifest://v".into(), ext: "m3u8".into(),
                    vcodec: Some("avc".into()), height: Some(2160), ..Default::default() },
            ],
            ..Default::default()
        };
        assert_eq!(info.best_video().unwrap().format_id, "hi");
        assert_eq!(info.best_audio().unwrap().format_id, "audio");
        assert_eq!(info.video_formats().len(), 2);
        assert_eq!(info.audio_formats().len(), 1);
    }

    #[test]
    fn track_headers_merge_and_auto_referer() {
        let fmt = VideoFormat {
            http_headers: BTreeMap::from([
                ("User-Agent".to_string(), "FmtUA/1".to_string()),
                ("Referer".to_string(), "https://from.format/".to_string()),
            ]),
            ..Default::default()
        };
        let user = BTreeMap::from([("Cookie".to_string(), "k=v".to_string())]);
        let h = track_headers(&fmt, "http://web/page", &user);
        assert_eq!(h.get("User-Agent").unwrap(), "FmtUA/1");
        // Format-supplied Referer wins over the auto one.
        assert_eq!(h.get("Referer").unwrap(), "https://from.format/");
        assert_eq!(h.get("Cookie").unwrap(), "k=v");

        // Without a format Referer the webpage URL fills in.
        let fmt2 = VideoFormat {
            http_headers: BTreeMap::from([("User-Agent".to_string(), "FmtUA/2".to_string())]),
            ..Default::default()
        };
        let h2 = track_headers(&fmt2, "http://web/page2", &BTreeMap::new());
        assert_eq!(h2.get("Referer").unwrap(), "http://web/page2");
    }

    #[test]
    fn stderr_key_line_prefers_error_lines() {
        let s = "warning: x\n[normal] y\nERROR: Unsupported URL: https://x\n";
        assert_eq!(stderr_key_line(s), "ERROR: Unsupported URL: https://x");
        assert_eq!(stderr_key_line("line1\nline2\n"), "line2");
        assert_eq!(stderr_key_line(""), "(no stderr output)");
    }

    #[test]
    fn video_task_status_wire_format() {
        assert_eq!(
            serde_json::to_value(VideoTaskStatus::Parsing).unwrap(),
            serde_json::json!("parsing")
        );
        let st = VideoTaskStatus::DownloadingTracks {
            video: TaskStatus::Downloading,
            audio: TaskStatus::Waiting,
        };
        let v = serde_json::to_value(&st).unwrap();
        assert_eq!(v["downloading_tracks"]["video"], "downloading");
        assert_eq!(v["downloading_tracks"]["audio"], "waiting");
        let done = VideoTaskStatus::Completed { path: "C:\\v\\a.mp4".into() };
        let v = serde_json::to_value(&done).unwrap();
        assert_eq!(v["completed"]["path"], "C:\\v\\a.mp4");
    }
}
