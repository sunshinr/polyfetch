// Windows system (WinINET) proxy detection — READ-ONLY.
//
// Reads `HKCU\Software\Microsoft\Windows\CurrentVersion\Internet Settings`:
//   - ProxyEnable (REG_DWORD, non-zero = system proxy on)
//   - ProxyServer (REG_SZ) in one of three shapes:
//       1. `host:port`                          (whole-string form)
//       2. `http=h:p;https=h:p;ftp=h:p;socks=h:p` (per-protocol form; https
//          preferred, then http, then socks, then any other non-empty segment)
//       3. `<local>` bypass marker segments are ignored wherever they appear;
//          a ProxyServer that contains NO host at all (only `<local>`/empties)
//          yields `proxy: None` while `enabled` stays true.
//
// Output is normalized to `http://host:port` (no port given: https segment
// defaults to 443, everything else to 80 — defensive, both forms normally
// carry an explicit port).
//
// SAFETY: this module never WRITES any WinINET value (read-only smoke and the
// `KEY_QUERY_VALUE`-only open enforce it). The read is injectable
// (`read_settings_from(hive, path)`); unit tests run against a dedicated
// throw-away key under HKCU\Software\Classes — NEVER against the real
// Internet Settings key. The real-key path is covered by an #[ignore] smoke
// test run manually by the operator.
//
// PLATFORM GATING: the registry read is Windows-only (winreg is a
// `[target.'cfg(windows)'.dependencies]` entry, see Cargo.toml) and lives in
// `mod imp` behind `#[cfg(windows)]`. The pure layers — `SystemProxyStatus`,
// `WininetSettings`, `system_proxy_from_settings`, `parse_proxy_server` —
// compile everywhere. On non-Windows `get_system_proxy` keeps its signature
// and reports the disabled shape (no WinINET ⇒ no system proxy detected), so
// the lib.rs call site is platform-independent.

use serde::Serialize;

/// IPC answer of `get_system_proxy` (camelCase on the wire).
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SystemProxyStatus {
    /// WinINET ProxyEnable != 0.
    pub enabled: bool,
    /// Normalized proxy URL (`http://host:port`), `None` when no usable
    /// ProxyServer value exists (disabled, `<local>`-only, garbage).
    pub proxy: Option<String>,
}

/// Raw values as read from the registry (the injectable seam for tests).
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct WininetSettings {
    pub proxy_enable: Option<u32>,
    pub proxy_server: Option<String>,
}

/// Pure decision layer over the raw registry values (unit-testable without
/// touching any key): disabled → `{enabled:false, proxy:None}`; enabled but
/// no usable ProxyServer → `{enabled:true, proxy:None}`.
pub fn system_proxy_from_settings(s: &WininetSettings) -> SystemProxyStatus {
    let enabled = s.proxy_enable.map_or(false, |v| v != 0);
    if !enabled {
        return SystemProxyStatus {
            enabled: false,
            proxy: None,
        };
    }
    let proxy = s.proxy_server.as_deref().and_then(parse_proxy_server);
    SystemProxyStatus { enabled, proxy }
}

/// Split `host:port` / `[v6]:port` into (host-with-brackets, port). No port
/// when the suffix after the last `:` is not a clean port number.
fn split_host_port(auth: &str) -> (&str, Option<u16>) {
    if let Some(stripped) = auth.strip_prefix('[') {
        if let Some(end) = stripped.find(']') {
            let port = stripped[end + 1..]
                .strip_prefix(':')
                .and_then(|p| p.parse::<u16>().ok());
            return (&auth[..end + 2], port); // includes both brackets
        }
    }
    match auth.rsplit_once(':') {
        Some((h, p))
            if !h.is_empty()
                && !h.contains(':')
                && !p.is_empty()
                && p.len() <= 5
                && p.chars().all(|c| c.is_ascii_digit()) =>
        {
            (h, p.parse::<u16>().ok())
        }
        _ => (auth, None),
    }
}

/// Normalize one host[:port] candidate (optionally scheme-prefixed) into
/// `http://host:port`; `default_port` applies when the candidate carries no
/// usable port (https segments pass 443, everything else 80).
fn normalize_host_port(value: &str, default_port: u16) -> Option<String> {
    let v = value.trim();
    if v.is_empty() {
        return None;
    }
    // Defensive: strip a scheme prefix if one sneaks into the value.
    let auth = if let Some(rest) = v
        .strip_prefix("http://")
        .or_else(|| v.strip_prefix("https://"))
        .or_else(|| v.strip_prefix("socks5://"))
        .or_else(|| v.strip_prefix("socks5h://"))
    {
        rest.split(['/', '?', '#']).next().unwrap_or(rest)
    } else {
        v.split(['/', '?', '#']).next().unwrap_or(v)
    };
    let auth = auth.trim();
    if auth.is_empty() {
        return None;
    }
    let (host, port) = split_host_port(auth);
    if host.is_empty() {
        return None;
    }
    Some(format!("http://{host}:{}", port.unwrap_or(default_port)))
}

fn is_local_marker(seg: &str) -> bool {
    seg.trim().eq_ignore_ascii_case("<local>")
}

/// Parse the ProxyServer raw string into a normalized `http://host:port`.
///
/// - per-protocol form (`contains '='`): `key=value` segments split by `;`,
///   preferred key order https → http → socks → any other; each segment's
///   `<local>` markers and empty values are skipped; no usable segment → None;
/// - whole-string form: possibly `host:port;<local>` — `<local>` segments are
///   ignored, the first remaining candidate wins; nothing usable → None.
pub fn parse_proxy_server(raw: &str) -> Option<String> {
    let raw = raw.trim();
    if raw.is_empty() {
        return None;
    }
    if raw.contains('=') {
        // Per-protocol form: pick the best segment by key priority.
        let mut best: Option<(u8, u16, &str)> = None; // (prio, default_port, value)
        for seg in raw.split(';') {
            let seg = seg.trim();
            if seg.is_empty() || is_local_marker(seg) {
                continue;
            }
            let Some((key, value)) = seg.split_once('=') else {
                continue;
            };
            let value = value.trim();
            if value.is_empty() || is_local_marker(value) {
                continue;
            }
            let (prio, default_port) = match key.trim().to_ascii_lowercase().as_str() {
                "https" => (0u8, 443u16),
                "http" => (1, 80),
                "socks" => (2, 80),
                _ => (3, 80),
            };
            if best.map_or(true, |(p, _, _)| prio < p) {
                best = Some((prio, default_port, value));
            }
        }
        let (_, default_port, value) = best?;
        normalize_host_port(value, default_port)
    } else {
        // Whole-string form (with optional `<local>` bypass segments).
        let candidate = raw
            .split(';')
            .map(str::trim)
            .find(|s| !s.is_empty() && !is_local_marker(s))?;
        normalize_host_port(candidate, 80)
    }
}

// ---------------------------------------------------------------------------
// Windows implementation (WinINET over winreg) — compiled only on Windows.
// ---------------------------------------------------------------------------

#[cfg(windows)]
mod imp {
    use super::{system_proxy_from_settings, SystemProxyStatus, WininetSettings};

    /// `HKCU\Software\Microsoft\Windows\CurrentVersion\Internet Settings`
    const WININET_KEY_PATH: &str =
        r"Software\Microsoft\Windows\CurrentVersion\Internet Settings";

    /// Read ProxyEnable / ProxyServer from `hive\<path>`. Production passes the
    /// HKCU hive + the real Internet Settings path; tests pass their own
    /// throw-away key.
    pub fn read_settings_from(hive: &winreg::RegKey, path: &str) -> Result<WininetSettings, String> {
        let key = hive
            .open_subkey_with_flags(path, winreg::enums::KEY_QUERY_VALUE)
            .map_err(|e| format!("打开注册表 {path} 失败: {e}"))?;
        let proxy_enable = match key.get_value::<u32, _>("ProxyEnable") {
            Ok(v) => Some(v),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
            Err(e) => return Err(format!("读取 ProxyEnable 失败: {e}")),
        };
        let proxy_server = match key.get_value::<String, _>("ProxyServer") {
            Ok(v) => Some(v),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
            Err(e) => return Err(format!("读取 ProxyServer 失败: {e}")),
        };
        Ok(WininetSettings {
            proxy_enable,
            proxy_server,
        })
    }

    /// Production read: the real (user) WinINET key, opened read-only.
    pub fn read_wininet_settings() -> Result<WininetSettings, String> {
        let hkcu = winreg::RegKey::predef(winreg::enums::HKEY_CURRENT_USER);
        read_settings_from(&hkcu, WININET_KEY_PATH)
    }

    /// Detect the current user's WinINET system proxy (read-only).
    pub fn get_system_proxy() -> Result<SystemProxyStatus, String> {
        let settings = read_wininet_settings()?;
        Ok(system_proxy_from_settings(&settings))
    }
}

#[cfg(windows)]
pub use imp::*;

// ---------------------------------------------------------------------------
// Non-Windows stub — same signature, "no system proxy detected" semantics.
// ---------------------------------------------------------------------------

/// Non-Windows: WinINET does not exist, so no system proxy is ever detected.
/// Reports the disabled shape through the same pure decision layer (default
/// settings = ProxyEnable absent ⇒ `{enabled:false, proxy:None}`), keeping the
/// lib.rs call site platform-independent.
#[cfg(not(windows))]
pub fn get_system_proxy() -> Result<SystemProxyStatus, String> {
    Ok(system_proxy_from_settings(&WininetSettings::default()))
}

// ---------------------------------------------------------------------------
// Tests — parsing and the decision layer are pure and cross-platform; the
// registry roundtrip is Windows-only (winreg) and lives in `win_tests` below.
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_whole_string_form() {
        assert_eq!(parse_proxy_server("127.0.0.1:7897").as_deref(), Some("http://127.0.0.1:7897"));
        assert_eq!(parse_proxy_server(" proxy.local:8080 ").as_deref(), Some("http://proxy.local:8080"));
        // no port → whole form defaults to 80 (defensive)
        assert_eq!(parse_proxy_server("proxy.local").as_deref(), Some("http://proxy.local:80"));
        // IPv6 literal
        assert_eq!(parse_proxy_server("[::1]:8080").as_deref(), Some("http://[::1]:8080"));
        // `<local>` bypass segments are ignored wherever they appear
        assert_eq!(
            parse_proxy_server("127.0.0.1:7897;<local>").as_deref(),
            Some("http://127.0.0.1:7897")
        );
        // scheme-prefixed value (defensive) keeps its explicit port
        assert_eq!(
            parse_proxy_server("http://proxy.local:8081").as_deref(),
            Some("http://proxy.local:8081")
        );
    }

    #[test]
    fn parse_per_protocol_form_prefers_https_then_http() {
        let raw = "http=10.0.0.1:8080;https=10.0.0.2:8443;ftp=10.0.0.3:21";
        assert_eq!(parse_proxy_server(raw).as_deref(), Some("http://10.0.0.2:8443"));
        // no https segment → http wins
        assert_eq!(
            parse_proxy_server("http=10.0.0.1:8080;ftp=10.0.0.3:21").as_deref(),
            Some("http://10.0.0.1:8080")
        );
        // only ftp/socks → first by priority order (socks beats ftp)
        assert_eq!(
            parse_proxy_server("ftp=10.0.0.3:21;socks=10.0.0.4:1080").as_deref(),
            Some("http://10.0.0.4:1080")
        );
        // https segment without a port defaults to 443
        assert_eq!(
            parse_proxy_server("https=secure.proxy").as_deref(),
            Some("http://secure.proxy:443")
        );
        // `<local>` segments inside the per-protocol form are ignored
        assert_eq!(
            parse_proxy_server("http=10.0.0.1:8080;<local>").as_deref(),
            Some("http://10.0.0.1:8080")
        );
        // empty segment values are skipped
        assert_eq!(
            parse_proxy_server("http=;https=10.0.0.2:8443").as_deref(),
            Some("http://10.0.0.2:8443")
        );
    }

    #[test]
    fn parse_unusable_inputs_yield_none() {
        assert_eq!(parse_proxy_server(""), None);
        assert_eq!(parse_proxy_server("   "), None);
        // `<local>` alone: no host at all → None
        assert_eq!(parse_proxy_server("<local>"), None);
        assert_eq!(parse_proxy_server("<local>;<local>"), None);
        // per-protocol form with only `<local>` / empty values
        assert_eq!(parse_proxy_server("http=<local>;https="), None);
    }

    #[test]
    fn decision_layer_respects_proxy_enable() {
        // disabled: ProxyServer is irrelevant → enabled=false, proxy=None
        let disabled = system_proxy_from_settings(&WininetSettings {
            proxy_enable: Some(0),
            proxy_server: Some("127.0.0.1:7897".into()),
        });
        assert_eq!(disabled.enabled, false);
        assert_eq!(disabled.proxy, None);
        // enabled + whole-string ProxyServer
        let on = system_proxy_from_settings(&WininetSettings {
            proxy_enable: Some(1),
            proxy_server: Some("127.0.0.1:7897".into()),
        });
        assert_eq!(on.enabled, true);
        assert_eq!(on.proxy.as_deref(), Some("http://127.0.0.1:7897"));
        // enabled but `<local>`-only ProxyServer → enabled=true, proxy=None
        let local_only = system_proxy_from_settings(&WininetSettings {
            proxy_enable: Some(1),
            proxy_server: Some("<local>".into()),
        });
        assert_eq!(local_only.enabled, true);
        assert_eq!(local_only.proxy, None);
        // enabled but no ProxyServer value at all
        let no_server = system_proxy_from_settings(&WininetSettings {
            proxy_enable: Some(1),
            proxy_server: None,
        });
        assert_eq!(no_server.enabled, true);
        assert_eq!(no_server.proxy, None);
        // ProxyEnable absent (value missing) = disabled
        let absent = system_proxy_from_settings(&WininetSettings::default());
        assert_eq!(absent.enabled, false);
        assert_eq!(absent.proxy, None);
    }
}

/// Registry roundtrip through the injectable read (winreg; Windows only):
/// create a dedicated test key (under Classes, NOT Internet Settings), write
/// both value shapes, read them back through `read_settings_from`, then
/// delete the whole tree. Cleanup is unconditional (also kills residue from
/// an aborted previous run).
#[cfg(all(test, windows))]
mod win_tests {
    use super::*;

    /// Dedicated test key path RELATIVE to HKCU\Software\Classes (created and
    /// deleted by the roundtrip test only; production never touches it).
    const TEST_KEY_PATH: &str = r"pfproxy-test\Internet Settings";

    #[test]
    fn registry_read_roundtrip_on_test_key() {
        let hkcu = winreg::RegKey::predef(winreg::enums::HKEY_CURRENT_USER);
        let classes = hkcu
            .open_subkey_with_flags(
                r"Software\Classes",
                winreg::enums::KEY_CREATE_SUB_KEY | winreg::enums::KEY_SET_VALUE,
            )
            .expect("open HKCU\\Software\\Classes");
        // residue from an aborted previous run
        let _ = classes.delete_subkey_all("pfproxy-test");
        let (key, _) = classes.create_subkey(TEST_KEY_PATH).expect("create test key");

        // disabled shape
        key.set_value("ProxyEnable", &0u32).unwrap();
        key.set_value("ProxyServer", &"127.0.0.1:7897").unwrap();
        let classes_ro = hkcu
            .open_subkey_with_flags(r"Software\Classes", winreg::enums::KEY_READ)
            .expect("reopen Classes read-only");
        let got = read_settings_from(&classes_ro, TEST_KEY_PATH).expect("read test key");
        assert_eq!(got.proxy_enable, Some(0));
        assert_eq!(got.proxy_server.as_deref(), Some("127.0.0.1:7897"));
        assert_eq!(system_proxy_from_settings(&got).enabled, false);

        // enabled shape
        key.set_value("ProxyEnable", &1u32).unwrap();
        let got = read_settings_from(&classes_ro, TEST_KEY_PATH).expect("read test key");
        let status = system_proxy_from_settings(&got);
        assert_eq!(status.enabled, true);
        assert_eq!(status.proxy.as_deref(), Some("http://127.0.0.1:7897"));

        // missing key → clean error (not a panic)
        let _ = classes.delete_subkey_all("pfproxy-test");
        let err = read_settings_from(&classes_ro, TEST_KEY_PATH);
        assert!(err.is_err(), "missing key must surface as an error");
    }

    /// Manual smoke against the REAL WinINET key (read-only, #[ignore]):
    /// `cargo test -p polyfetch sysproxy -- --ignored --nocapture`
    /// Expected on the dev box: enabled=true, proxy=http://127.0.0.1:7897.
    #[test]
    #[ignore = "real-system smoke: run manually, read-only"]
    fn real_wininet_readonly_smoke() {
        let settings = read_wininet_settings().expect("real Internet Settings readable");
        println!("[smoke] ProxyEnable = {:?}", settings.proxy_enable);
        println!("[smoke] ProxyServer = {:?}", settings.proxy_server);
        let status = get_system_proxy().expect("get_system_proxy");
        println!("[smoke] get_system_proxy → enabled={} proxy={:?}", status.enabled, status.proxy);
    }
}
