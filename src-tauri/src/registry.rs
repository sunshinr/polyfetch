// Windows system integration via HKCU registry + pfdownload:// URI parsing.
//
// Three concerns live here:
//   1. Autostart: `HKCU\...\CurrentVersion\Run` value "PolyFetch" =
//      `"<exe>" --hidden` so a boot-launched instance starts tray-resident.
//   2. Protocol class: `HKCU\Software\Classes\pfdownload` (URL:PolyFetch
//      Protocol + URL Protocol + shell\open\command = `"<exe>" "%1"`).
//   3. URI parsing: an arriving `pfdownload://<url-encoded-target>` command
//      line argument is decoded into the inner http(s) download URL.
//
// All registry writes stay under HKCU (no admin needed). Public functions use
// the production names ("PolyFetch" / "pfdownload"); test-only variants take
// explicit names so unit tests never touch production keys, and clean up
// after themselves.
//
// PLATFORM GATING: the registry features are Windows-only — the `winreg`
// crate is a `[target.'cfg(windows)'.dependencies]` entry (see Cargo.toml),
// the winreg-backed implementation lives in `mod imp` behind
// `#[cfg(windows)]`, and non-Windows builds get same-signature stubs
// (`mod stub` below): registration-style functions return
// Err("此功能仅支持 Windows"), lookup-style functions return Ok(None)
// ("not registered"). Pure string logic (URI parsing, command-line
// formatting) compiles everywhere unchanged, so the lib.rs call sites and
// this module's public signatures are platform-independent.

use std::path::Path;

/// URI scheme handled by the protocol class (lowercase).
pub const PROTOCOL_SCHEME: &str = "pfdownload://";

// ---------------------------------------------------------------------------
// Cross-platform pure helpers (no registry access — compiled everywhere)
// ---------------------------------------------------------------------------

/// The Run value this app writes: `"<exe>" --hidden` (quoted: exe paths with
/// spaces must stay one argument; `--hidden` starts tray-resident).
pub fn autostart_command_line(exe: &Path) -> String {
    format!("\"{}\" --hidden", exe.display())
}

/// Command template stored under `shell\open\command`: `"<exe>" "%1"` — `%1`
/// receives the full pfdownload:// URI the OS was asked to open.
pub fn protocol_command_line(exe: &Path) -> String {
    format!("\"{}\" \"%1\"", exe.display())
}

// ---------------------------------------------------------------------------
// Windows implementation (winreg over HKCU) — compiled only on Windows.
// ---------------------------------------------------------------------------

#[cfg(windows)]
mod imp {
    use super::{autostart_command_line, protocol_command_line};
    use std::path::Path;

    /// `HKCU\Software\Microsoft\Windows\CurrentVersion\Run`
    const RUN_KEY_PATH: &str = r"Software\Microsoft\Windows\CurrentVersion\Run";
    /// Run value name for the autostart entry.
    const AUTOSTART_VALUE_NAME: &str = "PolyFetch";
    /// `HKCU\Software\Classes\pfdownload` — full path from HKCU (read side).
    ///
    /// Kept as documentation: the read helper takes the bare class name and
    /// builds the full path itself — passing this HKCU-relative path to the
    /// write side would nest a literal `Software\Classes\…` subkey inside
    /// Classes (see [`PROTOCOL_CLASS_NAME`]).
    #[allow(dead_code)]
    const PROTOCOL_KEY_PATH: &str = r"Software\Classes\pfdownload";
    /// The bare class name under `HKCU\Software\Classes` (write side: keys are
    /// created/deleted RELATIVE to the opened Classes key — passing the full
    /// HKCU-relative path here would nest a literal `Software\Classes\…` subkey
    /// inside Classes, a bug this constant's existence documents).
    const PROTOCOL_CLASS_NAME: &str = "pfdownload";

    // Generic helpers (value name parameterized for test isolation).
    //
    // winreg 0.56 surfaces errors as std::io::Error; missing keys/values come
    // back with ErrorKind::NotFound, a non-string type under get_value::<String>
    // with raw OS error 1901 (ERROR_BAD_FILE_TYPE).

    const ERROR_BAD_FILE_TYPE: i32 = 1901;

    pub fn run_key() -> Result<winreg::RegKey, String> {
        let hkcu = winreg::RegKey::predef(winreg::enums::HKEY_CURRENT_USER);
        hkcu.open_subkey_with_flags(RUN_KEY_PATH, winreg::enums::KEY_QUERY_VALUE | winreg::enums::KEY_SET_VALUE)
            .map_err(|e| format!("打开注册表 {RUN_KEY_PATH} 失败: {e}"))
    }

    pub fn set_run_value(name: &str, value: &str) -> Result<(), String> {
        run_key()?
            .set_value(name, &value)
            .map_err(|e| format!("写入注册表值 {name} 失败: {e}"))
    }

    pub fn get_run_value(name: &str) -> Result<Option<String>, String> {
        match run_key()?.get_value::<String, _>(name) {
            Ok(v) => Ok(Some(v)),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(e) if e.raw_os_error() == Some(ERROR_BAD_FILE_TYPE) => {
                // The value exists but is not REG_SZ: surface it as an "exists"
                // marker so the caller can overwrite with the canonical type.
                Ok(Some(String::new()))
            }
            Err(e) => Err(format!("读取注册表值 {name} 失败: {e}")),
        }
    }

    pub fn delete_run_value(name: &str) -> Result<(), String> {
        match run_key()?.delete_value(name) {
            Ok(()) => Ok(()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(e) => Err(format!("删除注册表值 {name} 失败: {e}")),
        }
    }

    // -- Autostart (HKCU\...\CurrentVersion\Run) production wrappers --

    /// Write the autostart Run entry for `exe` (idempotent overwrite).
    pub fn set_autostart(exe: &Path) -> Result<(), String> {
        set_run_value(AUTOSTART_VALUE_NAME, &autostart_command_line(exe))
    }

    /// Remove the autostart Run entry (Ok when it was already absent).
    pub fn unset_autostart() -> Result<(), String> {
        delete_run_value(AUTOSTART_VALUE_NAME)
    }

    /// Current autostart Run value (`None` = not registered). The caller compares
    /// it against [`autostart_command_line`] to detect stale/foreign values.
    pub fn get_autostart() -> Result<Option<String>, String> {
        get_run_value(AUTOSTART_VALUE_NAME)
    }

    // Generic helpers (key name parameterized for test isolation). `class_name`
    // is RELATIVE to HKCU\Software\Classes on the write/delete side; the read
    // side opens the full path from HKCU directly.

    pub fn set_protocol_class(class_name: &str, exe: &Path) -> Result<(), String> {
        let hkcu = winreg::RegKey::predef(winreg::enums::HKEY_CURRENT_USER);
        let classes = hkcu
            .open_subkey_with_flags(
                r"Software\Classes",
                winreg::enums::KEY_CREATE_SUB_KEY | winreg::enums::KEY_SET_VALUE,
            )
            .map_err(|e| format!("打开 HKCU\\Software\\Classes 失败: {e}"))?;
        let (pf, _) = classes
            .create_subkey(class_name)
            .map_err(|e| format!("创建协议键 Classes\\{class_name} 失败: {e}"))?;
        pf.set_value("", &"URL:PolyFetch Protocol")
            .map_err(|e| format!("写协议默认值失败: {e}"))?;
        // Empty REG_SZ marks the key as a URL protocol (shell dispatch requirement).
        pf.set_value("URL Protocol", &"")
            .map_err(|e| format!("写 URL Protocol 标记失败: {e}"))?;
        let (cmd, _) = pf
            .create_subkey(r"shell\open\command")
            .map_err(|e| format!("创建 shell\\open\\command 失败: {e}"))?;
        cmd.set_value("", &protocol_command_line(exe))
            .map_err(|e| format!("写协议 command 值失败: {e}"))?;
        Ok(())
    }

    pub fn get_protocol_command(class_name: &str) -> Result<Option<String>, String> {
        let hkcu = winreg::RegKey::predef(winreg::enums::HKEY_CURRENT_USER);
        let full_path = format!(r"Software\Classes\{class_name}");
        let pf = match hkcu.open_subkey_with_flags(&full_path, winreg::enums::KEY_READ) {
            Ok(k) => k,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(format!("打开协议键 Classes\\{class_name} 失败: {e}")),
        };
        let cmd_key = match pf.open_subkey_with_flags(r"shell\open\command", winreg::enums::KEY_QUERY_VALUE) {
            Ok(k) => k,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(format!("打开协议 command 键失败: {e}")),
        };
        match cmd_key.get_value::<String, _>("") {
            Ok(v) => Ok(Some(v)),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(format!("读协议 command 值失败: {e}")),
        }
    }

    pub fn delete_protocol_class(class_name: &str) -> Result<(), String> {
        let hkcu = winreg::RegKey::predef(winreg::enums::HKEY_CURRENT_USER);
        let classes = hkcu
            .open_subkey_with_flags(r"Software\Classes", winreg::enums::KEY_WRITE)
            .map_err(|e| format!("打开 HKCU\\Software\\Classes 失败: {e}"))?;
        match classes.delete_subkey_all(class_name) {
            Ok(()) => Ok(()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(e) => Err(format!("删除协议键 Classes\\{class_name} 失败: {e}")),
        }
    }

    // -- pfdownload:// protocol class (HKCU\Software\Classes\pfdownload)
    //    production wrappers --

    /// Register (or overwrite) the pfdownload:// protocol class for `exe`.
    /// Key layout (all under HKCU, per-user registration):
    ///   Classes\pfdownload            default = "URL:PolyFetch Protocol"
    ///                                 "URL Protocol" = ""          (REG_SZ, empty)
    ///   Classes\pfdownload\shell\open\command
    ///                                 default = `"<exe>" "%1"`
    pub fn set_pfdownload_protocol(exe: &Path) -> Result<(), String> {
        set_protocol_class(PROTOCOL_CLASS_NAME, exe)
    }

    /// Remove the pfdownload:// protocol class tree (Ok when already absent).
    pub fn unset_pfdownload_protocol() -> Result<(), String> {
        delete_protocol_class(PROTOCOL_CLASS_NAME)
    }

    /// The registered `shell\open\command` value, or `None` when the class is
    /// absent / incomplete (missing command value = not actually functional).
    pub fn get_pfdownload_protocol() -> Result<Option<String>, String> {
        // NOTE: the read helper takes the bare class name and builds the full
        // path itself — passing PROTOCOL_KEY_PATH here would nest the path.
        get_protocol_command(PROTOCOL_CLASS_NAME)
    }
}

#[cfg(windows)]
pub use imp::*;

// ---------------------------------------------------------------------------
// Non-Windows stubs — same signatures, explicit "Windows only" semantics so
// macOS/Linux builds (CI + future ports) compile with unchanged call sites.
// ---------------------------------------------------------------------------

#[cfg(not(windows))]
mod stub {
    use std::path::Path;

    const UNSUPPORTED: &str = "此功能仅支持 Windows";

    /// Write the autostart Run entry — unsupported off Windows.
    pub fn set_autostart(_exe: &Path) -> Result<(), String> {
        Err(UNSUPPORTED.into())
    }

    /// Remove the autostart Run entry — unsupported off Windows.
    pub fn unset_autostart() -> Result<(), String> {
        Err(UNSUPPORTED.into())
    }

    /// Current autostart Run value — nothing is ever registered off Windows.
    pub fn get_autostart() -> Result<Option<String>, String> {
        Ok(None)
    }

    /// Register (or overwrite) the pfdownload:// protocol class — unsupported
    /// off Windows.
    pub fn set_pfdownload_protocol(_exe: &Path) -> Result<(), String> {
        Err(UNSUPPORTED.into())
    }

    /// Remove the pfdownload:// protocol class — unsupported off Windows.
    pub fn unset_pfdownload_protocol() -> Result<(), String> {
        Err(UNSUPPORTED.into())
    }

    /// The registered `shell\open\command` value — the class never exists off
    /// Windows, so always `None`.
    pub fn get_pfdownload_protocol() -> Result<Option<String>, String> {
        Ok(None)
    }
}

#[cfg(not(windows))]
pub use stub::*;

// ---------------------------------------------------------------------------
// pfdownload:// URI parsing
// ---------------------------------------------------------------------------

/// Parse a command-line argument into the inner download URL.
///
/// Format: `pfdownload://<url-encoded-target>` where target is a complete
/// http(s) URL, percent-encoded once by the caller (browser extension / web
/// page). Decoding rules:
///   - scheme prefix match is case-insensitive (`PFDOWNLOAD://` also works —
///     Windows protocol names are case-insensitive);
///   - the remainder is percent-decoded strictly (a `%` not followed by two
///     hex digits is rejected, not passed through);
///   - the decoded target must start with `http://` or `https://` (no other
///     scheme is ever launched) and contain no control characters.
///
/// Returns `None` for anything malformed — the caller then simply ignores the
/// invocation instead of starting a bogus download.
pub fn parse_pfdownload_arg(arg: &str) -> Option<String> {
    let trimmed = arg.trim();
    // Byte-level prefix compare: a naive `&s[..13]` slice could panic inside
    // a multibyte char (e.g. "pfdownloaé://…"); ASCII prefix matching never
    // does, and a full ASCII match guarantees byte 13 is a char boundary.
    let bytes = trimmed.as_bytes();
    let prefix = PROTOCOL_SCHEME.as_bytes();
    let mut rest = if bytes.len() >= prefix.len() && bytes[..prefix.len()].eq_ignore_ascii_case(prefix)
    {
        &trimmed[prefix.len()..]
    } else {
        return None;
    };
    if rest.is_empty() {
        return None;
    }
    // Windows protocol dispatch (ShellExecute) appends ONE literal '/' to the
    // URI when handing it to the handler (observed in real dispatch: the arg
    // arrived as "pfdownload://<encoded-target>/"). A trailing literal slash
    // is shell normalization, not part of the encoded target — strip it so
    // URL-tail filename resolution works. A trailing %2F, by contrast, was
    // encoded by the producer and must survive the decode untouched.
    if rest.ends_with('/') {
        rest = &rest[..rest.len() - 1];
        if rest.is_empty() {
            return None;
        }
    }
    let target = percent_decode_strict(rest)?;
    if !(target.starts_with("http://") || target.starts_with("https://")) {
        return None;
    }
    // Control characters (including stray CR/LF from a hand-crafted command
    // line) must never reach the engine as part of a URL.
    if target.chars().any(|c| c.is_control()) {
        return None;
    }
    Some(target)
}

/// Strict percent-decoding: `%XX` (two hex digits) is decoded, any other
/// `%` aborts with `None`; everything else (including `+`) is copied as-is
/// (this is URI-encoding, not form-encoding).
pub fn percent_decode_strict(s: &str) -> Option<String> {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'%' => {
                let hi = hex_val(*bytes.get(i + 1)?)?;
                let lo = hex_val(*bytes.get(i + 2)?)?;
                out.push(hi * 16 + lo);
                i += 3;
            }
            b => {
                out.push(b);
                i += 1;
            }
        }
    }
    String::from_utf8(out).ok()
}

fn hex_val(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

/// The canonical encoding of a target URL into a pfdownload:// URI — the
/// producer-side counterpart of [`parse_pfdownload_arg`], kept public so the
/// parse side is always tested against the exact format a producer (browser
/// extension / docs / future GUI "copy protocol link" action) emits.
#[cfg_attr(not(test), allow(dead_code))]
pub fn encode_pfdownload_uri(target: &str) -> String {
    let mut out = String::with_capacity(target.len() * 3 + PROTOCOL_SCHEME.len());
    out.push_str(PROTOCOL_SCHEME);
    for b in target.as_bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' => {
                out.push(*b as char)
            }
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

// ---------------------------------------------------------------------------
// Tests — parsing is pure and cross-platform; the registry roundtrips are
// Windows-only (winreg) and live in `win_tests` below, using dedicated
// test-only names and cleaning up after themselves.
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_roundtrip_encode_decode() {
        let targets = [
            "http://127.0.0.1:18765/e2e-proto-1m.bin",
            "https://example.com/video/watch?id=42&quality=1080p",
            "http://[::1]:9999/file", // IPv6 literal host
            "https://例子.测试/文件.mp4", // non-ASCII path (UTF-8 percent-encoded)
        ];
        for t in targets {
            let uri = encode_pfdownload_uri(t);
            assert!(uri.starts_with(PROTOCOL_SCHEME), "uri keeps scheme prefix");
            let parsed = parse_pfdownload_arg(&uri).expect("roundtrip must parse");
            assert_eq!(parsed, t, "decode(encode(target)) == target");
            // the exact command-line form the OS hands the exe
            let argv = [uri.clone()];
            assert_eq!(parse_pfdownload_arg(&argv[0]), Some(t.to_string()));
        }
    }

    #[test]
    fn parse_rejects_malformed_input() {
        // wrong / missing scheme
        assert_eq!(parse_pfdownload_arg("http://example.com/f"), None);
        assert_eq!(parse_pfdownload_arg("pfdownload:/no-double-slash"), None);
        assert_eq!(parse_pfdownload_arg(""), None);
        // empty target
        assert_eq!(parse_pfdownload_arg("pfdownload://"), None);
        // decoded target is not http(s)
        assert_eq!(parse_pfdownload_arg("pfdownload://ftp%3A%2F%2Fh%2Ff"), None);
        assert_eq!(parse_pfdownload_arg("pfdownload://javascript%3Aalert(1)"), None);
        assert_eq!(parse_pfdownload_arg("pfdownload://C%3A%5Cwin%5Cevil.exe"), None);
        // invalid percent escape (strict decoder rejects, no silent passthrough)
        assert_eq!(parse_pfdownload_arg("pfdownload://http%3A%ZZ%2Ff"), None);
        assert_eq!(parse_pfdownload_arg("pfdownload://http%3"), None);
        assert_eq!(parse_pfdownload_arg("pfdownload://http%"), None);
        // control characters in the decoded URL
        assert_eq!(parse_pfdownload_arg("pfdownload://http%3A%2F%2Fh%0Aevil"), None);
        // strict decoder roundtrip
        assert_eq!(percent_decode_strict("a%41b"), Some("aAb".into()));
        assert_eq!(percent_decode_strict("a+ b"), Some("a+ b".into()), "'+' is literal, not space");
        assert_eq!(percent_decode_strict("bad%2"), None);
        assert_eq!(percent_decode_strict("bad%E3%81"), None, "truncated UTF-8 rejected");
        // case-insensitive scheme
        assert_eq!(
            parse_pfdownload_arg("PFDOWNLOAD://http%3A%2F%2Fh%2Ff"),
            Some("http://h/f".into())
        );
    }

    #[test]
    fn parse_accepts_nested_encoded_url() {
        // The outer target itself carries an encoded inner URL in its query
        // string — a single decode must expose the outer URL verbatim, with
        // the inner URL still encoded (double-decoding would corrupt it).
        let outer = "http://127.0.0.1:18765/redirect?to=http%3A%2F%2Freal%2Ffile.bin";
        let uri = encode_pfdownload_uri(outer);
        let parsed = parse_pfdownload_arg(&uri).unwrap();
        assert_eq!(parsed, outer, "nested inner URL stays encoded after one decode");
        assert!(parsed.contains("to=http%3A%2F%2Freal"), "inner encoding intact");
    }

    #[test]
    fn parse_strips_shell_appended_trailing_slash() {
        // Real ShellExecute dispatch appends a literal '/' to the URI: the
        // engine must still resolve the clean target (URL tail = file name).
        let uri = format!("{}http%3A%2F%2F127.0.0.1%3A18765%2Fe2e-proto-1m.bin/", PROTOCOL_SCHEME);
        assert_eq!(
            parse_pfdownload_arg(&uri),
            Some("http://127.0.0.1:18765/e2e-proto-1m.bin".into()),
            "shell-appended trailing slash stripped"
        );
        // producer-encoded trailing slash (%2F) is intended — kept as-is
        let uri2 = format!("{}http%3A%2F%2Fh%2Fdir%2F", PROTOCOL_SCHEME);
        assert_eq!(parse_pfdownload_arg(&uri2), Some("http://h/dir/".into()));
        // literal trailing slashes (a non-encoding producer): only ONE shell
        // artifact is stripped, the producer's own slash survives
        assert_eq!(
            parse_pfdownload_arg("pfdownload://http://h/f//"),
            Some("http://h/f/".into())
        );
        // slash-only remainder still rejected
        assert_eq!(parse_pfdownload_arg("pfdownload:///"), None);
    }

    #[test]
    fn parse_rejects_double_encoded_target() {
        // The wire contract is exactly ONE encoding level (target = plain
        // http(s) URL, percent-encoded once). A doubly-encoded URI decodes
        // to a percent-escaped string that no longer starts with http:// or
        // https:// — rejected rather than launched as a bogus download.
        let target = "http://h/f.bin";
        let once_encoded = encode_pfdownload_uri(target)
            .trim_start_matches(PROTOCOL_SCHEME)
            .to_string(); // "http%3A%2F%2Fh%2Ff.bin"
        assert_eq!(once_encoded, "http%3A%2F%2Fh%2Ff.bin");
        let uri = encode_pfdownload_uri(&once_encoded);
        assert_eq!(parse_pfdownload_arg(&uri), None, "double-encoded target rejected");
    }

    #[test]
    fn uri_encoding_matches_browser_encodeuricomponent() {
        // encodeURIComponent leaves A-Z a-z 0-9 - _ . ! ~ * ' ( ) unescaped;
        // our producer-side encoder uses the stricter RFC 3986 unreserved set
        // (every other byte -> %XX, so `()` also get escaped). Both encodings
        // decode identically — the parse side accepts either producer.
        let uri = encode_pfdownload_uri("http://h/a b(c).bin?x=1");
        assert_eq!(uri, "pfdownload://http%3A%2F%2Fh%2Fa%20b%28c%29.bin%3Fx%3D1");
        assert_eq!(parse_pfdownload_arg(&uri).unwrap(), "http://h/a b(c).bin?x=1");
    }
}

/// Registry roundtrips (winreg; Windows only). Tests must never read/write
/// production keys; every registry test uses its own dedicated name. Cleanup
/// is split PER NAME on purpose: the two registry tests run in parallel
/// threads, and a shared both-names sweep from one test would delete the
/// other test's key mid-flight.
#[cfg(all(test, windows))]
mod win_tests {
    use super::*;

    use std::path::PathBuf;

    /// Autostart test value only (idempotent; also kills residue from an
    /// aborted previous run of this test).
    const TEST_AUTOSTART_NAME: &str = "PolyFetchTest_Auto";
    /// Bare class name (relative to HKCU\Software\Classes) for the write side.
    const TEST_PROTOCOL_NAME: &str = "pfdownload-test";
    /// Full HKCU path of the same key, for the read-side assertions.
    const TEST_PROTOCOL_PATH: &str = r"Software\Classes\pfdownload-test";

    /// Autostart test value only (idempotent; also kills residue from an
    /// aborted previous run of this test).
    fn clean_autostart_test_value() {
        let _ = delete_run_value(TEST_AUTOSTART_NAME);
    }

    /// Protocol test key only (same policy).
    fn clean_protocol_test_key() {
        let _ = delete_protocol_class(TEST_PROTOCOL_NAME);
    }

    fn fake_exe() -> PathBuf {
        // An existing path is not required by the registry helpers; any
        // absolute-looking path with a space exercises the quoting.
        PathBuf::from(r"C:\Program Files\PolyFetch\polyfetch.exe")
    }

    #[test]
    fn autostart_roundtrip_write_query_delete() {
        clean_autostart_test_value();
        let expected = autostart_command_line(&fake_exe());
        assert_eq!(expected, r#""C:\Program Files\PolyFetch\polyfetch.exe" --hidden"#);

        // before: absent
        let got = get_run_value(TEST_AUTOSTART_NAME).unwrap();
        assert!(got.is_none(), "test value must start absent");

        // write -> query matches
        set_run_value(TEST_AUTOSTART_NAME, &expected).unwrap();
        let got = get_run_value(TEST_AUTOSTART_NAME).unwrap().unwrap();
        assert_eq!(got, expected, "queried Run value must roundtrip verbatim");
        assert!(got.starts_with('"') && got.ends_with("--hidden"), "quoted exe + --hidden flag");

        // overwrite idempotent
        set_run_value(TEST_AUTOSTART_NAME, &expected).unwrap();
        assert_eq!(get_run_value(TEST_AUTOSTART_NAME).unwrap().unwrap(), expected);

        // delete -> absent again
        delete_run_value(TEST_AUTOSTART_NAME).unwrap();
        assert!(get_run_value(TEST_AUTOSTART_NAME).unwrap().is_none());
        // second delete is Ok (absent = fine)
        delete_run_value(TEST_AUTOSTART_NAME).unwrap();
        clean_autostart_test_value();
    }

    #[test]
    fn protocol_roundtrip_write_query_delete() {
        clean_protocol_test_key();
        let exe = fake_exe();
        let expected = protocol_command_line(&exe);
        assert_eq!(expected, r#""C:\Program Files\PolyFetch\polyfetch.exe" "%1""#);

        // before: class absent
        assert!(get_protocol_command(TEST_PROTOCOL_NAME).unwrap().is_none());

        set_protocol_class(TEST_PROTOCOL_NAME, &exe).unwrap();

        // command value roundtrips (read from the REAL HKCU-relative path)
        let got = get_protocol_command(TEST_PROTOCOL_NAME).unwrap().unwrap();
        assert_eq!(got, expected, "shell\\open\\command must roundtrip verbatim");
        assert!(got.contains("%1"), "command must carry the %1 argument placeholder");

        // default + URL Protocol marker present (class registration complete)
        let hkcu = winreg::RegKey::predef(winreg::enums::HKEY_CURRENT_USER);
        let pf = hkcu
            .open_subkey_with_flags(TEST_PROTOCOL_PATH, winreg::enums::KEY_READ)
            .expect("test protocol key exists");
        let default_value: String = pf.get_value("").expect("default value set");
        assert_eq!(default_value, "URL:PolyFetch Protocol");
        let url_protocol: String = pf.get_value("URL Protocol").expect("URL Protocol marker set");
        assert_eq!(url_protocol, "", "URL Protocol is an empty REG_SZ");

        // delete whole tree -> absent
        delete_protocol_class(TEST_PROTOCOL_NAME).unwrap();
        assert!(get_protocol_command(TEST_PROTOCOL_NAME).unwrap().is_none());
        assert!(
            hkcu.open_subkey_with_flags(TEST_PROTOCOL_PATH, winreg::enums::KEY_READ).is_err(),
            "protocol class tree must be fully gone"
        );
        // and no nested Software\Classes\... artifact inside Classes either
        // (the write must be relative to Classes, not HKCU)
        let nested = hkcu
            .open_subkey_with_flags(r"Software\Classes\Software\Classes\pfdownload-test", winreg::enums::KEY_READ);
        assert!(nested.is_err(), "no nested Software\\Classes artifact allowed");
        clean_protocol_test_key();
    }
}
