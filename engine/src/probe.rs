//! HTTP probing: capability detection before a download starts.
//!
//! Strategy:
//! 1. `HEAD` the URL (redirects are followed by reqwest, so `resp.url()` is the
//!    final URL). A 2xx answer yields Content-Length / Accept-Ranges / ETag /
//!    Last-Modified / Content-Type / Content-Disposition.
//! 2. If HEAD fails (network error, 405, ...) fall back to a `GET` with
//!    `Range: bytes=0-0`. A `206` proves range support and carries the true
//!    total size in `Content-Range`; a `200` means the server ignored the
//!    Range header (full body!) — the response is dropped without reading the
//!    body, and range support is reported as `false`.
//! 3. If HEAD succeeds but does not advertise `Accept-Ranges: bytes`, a Range
//!    GET verification is performed as well (some servers support ranges
//!    without advertising them).
//!
//! File name priority: `Content-Disposition` filename (RFC 5987 `filename*`
//! first, quoted/plain `filename` second) → URL path tail (query stripped) →
//! `"download"`. The result is sanitized for Windows (illegal characters and
//! reserved device names).

use crate::netclassify;
use crate::types::{EngineError, ProbeResult};
use reqwest::header::{
    ACCEPT_RANGES, CONTENT_DISPOSITION, CONTENT_LENGTH, CONTENT_RANGE, CONTENT_TYPE, ETAG,
    LAST_MODIFIED,
};
use reqwest::{Client, StatusCode};
use std::collections::BTreeMap;

/// Probe a URL and produce everything the chunker needs.
///
/// `extra_headers` (from `TaskOptions::headers`) are applied to both the HEAD
/// and the Range-GET request — video-site direct links typically require
/// `Referer`/`User-Agent` before answering anything at all. Values are
/// expected to be pre-validated by the caller (task creation).
pub async fn probe(
    client: &Client,
    url: &str,
    extra_headers: &BTreeMap<String, String>,
) -> Result<ProbeResult, EngineError> {
    match try_head(client, url, extra_headers).await {
        Ok(mut result) => {
            if !result.supports_range {
                // HEAD did not advertise byte ranges: verify with a Range GET,
                // some servers support ranges without advertising them.
                if let Ok(verified) = try_range_get(client, url, extra_headers).await {
                    result.supports_range = verified.supports_range;
                    if verified.content_length.is_some() {
                        result.content_length = verified.content_length;
                    }
                }
            }
            Ok(result)
        }
        Err(_) => try_range_get(client, url, extra_headers).await,
    }
}

/// Apply request-level custom headers (panics are impossible: callers
/// validate names/values when the task is created).
fn apply_extra_headers(
    mut builder: reqwest::RequestBuilder,
    extra: &BTreeMap<String, String>,
) -> reqwest::RequestBuilder {
    for (k, v) in extra {
        builder = builder.header(k.as_str(), v.as_str());
    }
    builder
}

/// Transport error → user-facing [`EngineError::Network`] message:
/// Chinese classification (`netclassify::classify_transport_error`), existing
/// format preserved for unknown kinds, and the restricted-domain proxy hint
/// appended when the URL host is one of the frequently-blocked domains.
fn transport_error(op: &str, url: &str, e: reqwest::Error) -> EngineError {
    let msg = netclassify::classify_transport_error(&e).unwrap_or_else(|| e.to_string());
    EngineError::Network(netclassify::attach_restricted_hint(
        url,
        format!("{op} {url}: {msg}"),
    ))
}

async fn try_head(
    client: &Client,
    url: &str,
    extra_headers: &BTreeMap<String, String>,
) -> Result<ProbeResult, EngineError> {
    let resp = apply_extra_headers(client.head(url), extra_headers)
        .send()
        .await
        .map_err(|e| transport_error("HEAD", url, e))?;
    if !resp.status().is_success() {
        return Err(EngineError::Network(format!(
            "HEAD {url}: unexpected status {}",
            resp.status()
        )));
    }
    let final_url = resp.url().to_string();
    let headers = resp.headers().clone();
    let content_length = parse_header_u64(&headers, CONTENT_LENGTH);
    let supports_range = headers
        .get(ACCEPT_RANGES)
        .and_then(|v| v.to_str().ok())
        .map(|v| v.to_ascii_lowercase().contains("bytes"))
        .unwrap_or(false);
    Ok(parts_from_headers(&final_url, &headers, supports_range, content_length))
}

async fn try_range_get(
    client: &Client,
    url: &str,
    extra_headers: &BTreeMap<String, String>,
) -> Result<ProbeResult, EngineError> {
    let resp = apply_extra_headers(client.get(url), extra_headers)
        .header(reqwest::header::RANGE, "bytes=0-0")
        .send()
        .await
        .map_err(|e| transport_error("GET+Range", url, e))?;
    if !resp.status().is_success() {
        return Err(EngineError::Network(format!(
            "GET+Range {url}: unexpected status {}",
            resp.status()
        )));
    }
    let status = resp.status();
    let final_url = resp.url().to_string();
    let headers = resp.headers().clone();
    // Drop the response without reading the body: a server that ignored the
    // Range header would otherwise stream the whole resource to us.
    drop(resp);

    let (supports_range, content_length) = if status == StatusCode::PARTIAL_CONTENT {
        // Content-Range: bytes 0-0/<total> ("*" total means unknown).
        (true, headers
            .get(CONTENT_RANGE)
            .and_then(|v| v.to_str().ok())
            .and_then(parse_content_range_total))
    } else {
        // 200 with full body: the server ignored the Range header.
        (false, parse_header_u64(&headers, CONTENT_LENGTH))
    };
    Ok(parts_from_headers(&final_url, &headers, supports_range, content_length))
}

fn parse_header_u64(
    headers: &reqwest::header::HeaderMap,
    name: reqwest::header::HeaderName,
) -> Option<u64> {
    headers
        .get(name)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.trim().parse().ok())
}

/// `bytes 0-0/12345` → `12345`; `bytes 0-0/*` → `None`.
fn parse_content_range_total(value: &str) -> Option<u64> {
    let total = value.rsplit('/').next()?.trim();
    if total == "*" {
        None
    } else {
        total.parse().ok()
    }
}

fn parts_from_headers(
    final_url: &str,
    headers: &reqwest::header::HeaderMap,
    supports_range: bool,
    content_length: Option<u64>,
) -> ProbeResult {
    let etag = headers
        .get(ETAG)
        .and_then(|v| v.to_str().ok())
        .map(|s| s.to_string());
    let last_modified = headers
        .get(LAST_MODIFIED)
        .and_then(|v| v.to_str().ok())
        .map(|s| s.to_string());
    let content_type = headers
        .get(CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .map(|s| s.to_string());
    let disposition = headers
        .get(CONTENT_DISPOSITION)
        .and_then(|v| v.to_str().ok());
    let filename = filename_from(disposition, final_url);
    ProbeResult {
        final_url: final_url.to_string(),
        content_length,
        supports_range,
        etag,
        last_modified,
        filename,
        content_type,
    }
}

/// File name resolution: Content-Disposition → URL path tail → "download",
/// then Windows sanitization.
pub(crate) fn filename_from(disposition: Option<&str>, url: &str) -> String {
    let raw = disposition
        .and_then(parse_content_disposition_filename)
        .filter(|s| !s.trim().is_empty())
        .or_else(|| filename_from_url(url))
        .unwrap_or_else(|| "download".to_string());
    sanitize_windows_filename(&raw)
}

/// Parse `Content-Disposition`, preferring RFC 5987 `filename*` over plain
/// `filename` (quoted or unquoted).
fn parse_content_disposition_filename(cd: &str) -> Option<String> {
    let mut plain: Option<String> = None;
    for part in cd.split(';') {
        let part = part.trim();
        let lower = part.to_ascii_lowercase();
        if let Some(rest) = lower.strip_prefix("filename*=") {
            let raw = &part[part.len() - rest.len()..];
            if let Some(decoded) = decode_rfc5987(raw) {
                return Some(decoded);
            }
        } else if let Some(rest) = lower.strip_prefix("filename=") {
            let raw = part[part.len() - rest.len()..].trim();
            let raw = raw.strip_prefix('"').unwrap_or(raw);
            let raw = raw.strip_suffix('"').unwrap_or(raw);
            plain = Some(percent_decode(raw));
        }
    }
    plain
}

/// RFC 5987: `charset'lang'percent-encoded-value`.
fn decode_rfc5987(value: &str) -> Option<String> {
    let mut it = value.splitn(3, '\'');
    let _charset = it.next()?;
    let _lang = it.next()?;
    let encoded = it.next()?;
    Some(percent_decode(encoded))
}

/// Minimal percent-decoder operating on bytes; invalid sequences pass through.
pub(crate) fn percent_decode(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'%' && i + 2 < b.len() {
            if let (Some(hi), Some(lo)) = (hex_val(b[i + 1]), hex_val(b[i + 2])) {
                out.push(hi * 16 + lo);
                i += 3;
                continue;
            }
        }
        out.push(b[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn hex_val(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

fn filename_from_url(url: &str) -> Option<String> {
    // Strip scheme://authority, take the last path segment, drop query/fragment.
    let after_authority = url.split("://").nth(1)?;
    let tail = after_authority.rsplit('/').next()?;
    let segment = tail.split(['?', '#']).next()?;
    let decoded = percent_decode(segment);
    if decoded.trim().is_empty() {
        None
    } else {
        Some(decoded)
    }
}

/// Reserved DOS device names (with or without extension they are illegal).
const RESERVED_NAMES: [&str; 22] = [
    "CON", "PRN", "AUX", "NUL", "COM1", "COM2", "COM3", "COM4", "COM5", "COM6", "COM7", "COM8",
    "COM9", "LPT1", "LPT2", "LPT3", "LPT4", "LPT5", "LPT6", "LPT7", "LPT8", "LPT9",
];

/// Make a file name safe on Windows:
/// - keep only the basename (strip any `/` or `\` path components),
/// - replace `< > : " / \ | ? *` and control characters with `_`,
/// - trim trailing dots and spaces,
/// - prefix `_` when the stem is a reserved device name (case-insensitive),
/// - fall back to `download` when nothing remains.
pub(crate) fn sanitize_windows_filename(name: &str) -> String {
    let sanitized: String = name
        .rsplit(['/', '\\'])
        .next()
        .unwrap_or("")
        .chars()
        .map(|c| {
            if matches!(
                c,
                '<' | '>' | ':' | '"' | '/' | '\\' | '|' | '?' | '*'
            ) || c.is_control()
            {
                '_'
            } else {
                c
            }
        })
        .collect();
    let mut s = sanitized.trim().to_string();
    while s.ends_with('.') || s.ends_with(' ') {
        s.pop();
    }
    if s.is_empty() {
        return "download".to_string();
    }
    let stem = s.split('.').next().unwrap_or("");
    if RESERVED_NAMES.iter().any(|r| r.eq_ignore_ascii_case(stem)) {
        s.insert(0, '_');
    }
    s
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn content_range_total_parses() {
        assert_eq!(parse_content_range_total("bytes 0-0/12345"), Some(12345));
        assert_eq!(parse_content_range_total("bytes 0-0/*"), None);
        assert_eq!(parse_content_range_total("bytes 0-0/"), None);
    }

    #[test]
    fn filename_prefers_content_disposition() {
        assert_eq!(
            filename_from(Some("attachment; filename=\"report.pdf\""), "http://x/a/b.zip"),
            "report.pdf"
        );
    }

    #[test]
    fn filename_rfc5987_utf8() {
        assert_eq!(
            filename_from(
                Some("attachment; filename=\"fallback.bin\"; filename*=UTF-8''%E4%B8%AD%E6%96%87.zip"),
                "http://x/a"
            ),
            "中文.zip"
        );
    }

    #[test]
    fn filename_falls_back_to_url_tail() {
        assert_eq!(
            filename_from(None, "https://host.tld/dir/my%20file.zip?q=1#frag"),
            "my file.zip"
        );
    }

    #[test]
    fn filename_url_without_segment() {
        assert_eq!(filename_from(None, "https://host.tld/"), "download");
        assert_eq!(filename_from(None, "not-a-url"), "download");
    }

    #[test]
    fn sanitize_replaces_illegal_characters() {
        assert_eq!(
            sanitize_windows_filename("a<b>c:d\"e|f?g*h.txt"),
            "a_b_c_d_e_f_g_h.txt"
        );
    }

    #[test]
    fn sanitize_reserved_device_names() {
        assert_eq!(sanitize_windows_filename("CON"), "_CON");
        assert_eq!(sanitize_windows_filename("con.txt"), "_con.txt");
        assert_eq!(sanitize_windows_filename("COM1.log"), "_COM1.log");
        assert_eq!(sanitize_windows_filename("aux"), "_aux");
        // Non-reserved names pass through.
        assert_eq!(sanitize_windows_filename("console.txt"), "console.txt");
        assert_eq!(sanitize_windows_filename("com10"), "com10");
    }

    #[test]
    fn sanitize_trims_trailing_dots_and_spaces() {
        assert_eq!(sanitize_windows_filename("name. . "), "name");
        assert_eq!(sanitize_windows_filename("   "), "download");
    }

    #[test]
    fn sanitize_strips_directory_components() {
        assert_eq!(sanitize_windows_filename("dir\\sub\\evil:name.txt"), "evil_name.txt");
    }

    #[test]
    fn percent_decode_basic() {
        assert_eq!(percent_decode("a%20b%2Fc"), "a b/c");
        assert_eq!(percent_decode("100%"), "100%");
        assert_eq!(percent_decode("%zz"), "%zz");
    }
}
