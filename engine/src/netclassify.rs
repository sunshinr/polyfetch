//! reqwest 传输错误的中文分类 + 受限域（HuggingFace 系）拦截提示。
//!
//! 背景：真实用户直连 huggingface.co 下载报 `error sending request`——reqwest
//! 的英文 Display 对终端用户没有可操作性。这里把传输错误映射成中文分类文案，
//! 并把 source 链最底层的 io 错误文本（OS 错误码 / DNS 报错）拼进详情；
//! 最终 URL 命中受限域时追加代理配置提示，引导用户在设置里填入系统代理。
//!
//! 消息约定（`EngineError::Network(String)` / `Outcome::Retryable(String)` 的
//! 用户可见层，见 docs/ARCHITECTURE.md §9）：
//! - 命中已知类别 → `连接失败（目标不可达）` / `请求超时` / `响应解析失败`
//!   + `：` + source 链最底层错误文本；
//! - 未命中 → 调用方沿用原有格式（保留现有分类）；
//! - 受限域命中 → message 末尾追加 [`RESTRICTED_HINT`]。

use std::error::Error as StdError;

/// 受限域命中时追加的提示（设置面板可一键检测系统代理）。
pub(crate) const RESTRICTED_HINT: &str = "该域名可能被当前网络环境拦截：已配置代理时请确认代理可用；未配置请在设置中填入代理地址（如 http://127.0.0.1:7897）";

/// 取错误 source 链**最底层**的错误文本（reqwest → hyper → io::Error 链上
/// 持有 OS 错误码 / DNS 报错等对排障最有价值的信息）。
pub(crate) fn deepest_source_text(err: &(dyn StdError + 'static)) -> Option<String> {
    let mut cur = err.source();
    let mut last: Option<String> = None;
    while let Some(s) = cur {
        last = Some(s.to_string());
        cur = s.source();
    }
    last
}

/// reqwest 传输错误 → 中文分类文案。未命中已知类别返回 `None`
/// （调用方保留现有分类格式，如 `transport: {e}`）。
pub(crate) fn classify_transport_error(e: &reqwest::Error) -> Option<String> {
    let kind = if e.is_connect() {
        "连接失败（目标不可达）"
    } else if e.is_timeout() {
        "请求超时"
    } else if e.is_decode() {
        "响应解析失败"
    } else {
        return None;
    };
    let detail = deepest_source_text(e).unwrap_or_else(|| e.to_string());
    Some(format!("{kind}：{detail}"))
}

/// 从 URL 字符串提取 host（不含端口与 userinfo；IPv6 字面量保留方括号）。
/// 手写解析以避免为提示文案引入 `url` 依赖（reqwest 已在依赖树内，
/// 但 crate 顶层没有直接依赖——改动最小化）。
pub(crate) fn host_of(url: &str) -> Option<String> {
    let rest = url.split_once("://")?.1;
    let authority = rest.split(['/', '?', '#']).next()?;
    let authority = authority
        .rsplit_once('@')
        .map(|(_, h)| h)
        .unwrap_or(authority);
    let host = if let Some(stripped) = authority.strip_prefix('[') {
        // IPv6 literal `[::1]:8080` → `::1`（保留 `]` 内的全部内容）
        match stripped.split_once(']') {
            Some((h, _)) => h.to_string(),
            None => return None,
        }
    } else {
        match authority.rsplit_once(':') {
            Some((h, p))
                if !h.is_empty()
                    && !h.contains(':')
                    && !p.is_empty()
                    && p.chars().all(|c| c.is_ascii_digit()) =>
            {
                h.to_string()
            }
            _ => authority.to_string(),
        }
    };
    if host.is_empty() {
        None
    } else {
        Some(host)
    }
}

/// 受限域判断：huggingface.co 及其子域（含 cdn-lfs.huggingface.co）、
/// hf.co 及其子域。大小写不敏感、容忍尾点。
pub(crate) fn is_restricted_domain(host: &str) -> bool {
    let h = host.trim().trim_end_matches('.').to_ascii_lowercase();
    if h.is_empty() {
        return false;
    }
    h == "huggingface.co"
        || h == "hf.co"
        || h.ends_with(".huggingface.co")
        || h.ends_with(".hf.co")
}

/// 若 `url` 的 host 命中受限域，则给 `msg` 追加代理配置提示；否则原样返回。
pub(crate) fn attach_restricted_hint(url: &str, msg: String) -> String {
    match host_of(url) {
        Some(h) if is_restricted_domain(&h) => format!("{msg}\n{RESTRICTED_HINT}"),
        _ => msg,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn dead_port_classifies_connect_failure() {
        let client = reqwest::Client::new();
        let err = client
            .get("http://127.0.0.1:1/x.bin")
            .send()
            .await
            .expect_err("connect to a dead port must fail");
        let msg = classify_transport_error(&err).expect("connect error must classify");
        assert!(msg.contains("连接失败"), "got: {msg}");
        // source 链最底层 io 文本拼进了详情（Windows: os error 10061 拒绝连接）
        assert!(deepest_source_text(&err).is_some());
    }

    #[tokio::test]
    async fn unresolvable_host_classifies_connect_failure() {
        let client = reqwest::Client::new();
        let err = client
            .get("http://nonexistent.invalid/x")
            .send()
            .await
            .expect_err("DNS failure must error");
        let msg = classify_transport_error(&err).expect("dns error must classify");
        assert!(msg.contains("连接失败"), "got: {msg}");
    }

    #[test]
    fn restricted_domain_matching() {
        assert!(is_restricted_domain("huggingface.co"));
        assert!(is_restricted_domain("cdn-lfs.hf.co"));
        assert!(is_restricted_domain("cdn-lfs.huggingface.co"));
        assert!(is_restricted_domain("hf.co"));
        assert!(is_restricted_domain("HUGGINGFACE.CO"));
        assert!(is_restricted_domain("huggingface.co."));
        assert!(!is_restricted_domain("example.com"));
        // 前缀相似但不是子域
        assert!(!is_restricted_domain("not-huggingface.co"));
        assert!(!is_restricted_domain("huggingface.co.evil.com"));
        assert!(!is_restricted_domain(""));
    }

    #[test]
    fn host_of_extracts_host_from_url() {
        assert_eq!(host_of("https://huggingface.co/model/file.bin").as_deref(), Some("huggingface.co"));
        assert_eq!(host_of("https://cdn-lfs.hf.co/x/y.bin").as_deref(), Some("cdn-lfs.hf.co"));
        assert_eq!(host_of("http://example.com:8080/f?q=1#z").as_deref(), Some("example.com"));
        assert_eq!(host_of("https://User:pw@Host.example:8443/p").as_deref(), Some("Host.example"));
        assert_eq!(host_of("http://[::1]:8080/file").as_deref(), Some("::1"));
        assert_eq!(host_of("http://127.0.0.1:1/x.bin").as_deref(), Some("127.0.0.1"));
        assert_eq!(host_of("not-a-url"), None);
    }

    #[test]
    fn hint_attaches_only_for_restricted_urls() {
        let msg = attach_restricted_hint("https://huggingface.co/m/f.bin", "传输: x".into());
        assert!(msg.starts_with("传输: x"));
        assert!(msg.contains("该域名可能被当前网络环境拦截"));
        assert!(msg.contains("http://127.0.0.1:7897"));
        let plain = attach_restricted_hint("http://example.com/f.bin", "传输: x".into());
        assert_eq!(plain, "传输: x", "non-restricted host must not gain the hint");
    }

    /// Multi-level source chain fixture: Top → Middle → Leaf (static refs,
    /// because std wraps causes in `Box<dyn Error>` whose `source()` does not
    /// forward the chain).
    #[derive(Debug)]
    struct LeafError;
    impl std::fmt::Display for LeafError {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            write!(f, "bottom-io-text")
        }
    }
    impl StdError for LeafError {}

    #[derive(Debug)]
    struct MiddleError;
    impl std::fmt::Display for MiddleError {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            write!(f, "middle")
        }
    }
    impl StdError for MiddleError {
        fn source(&self) -> Option<&(dyn StdError + 'static)> {
            Some(&LeafError)
        }
    }

    #[derive(Debug)]
    struct TopError;
    impl std::fmt::Display for TopError {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            write!(f, "top")
        }
    }
    impl StdError for TopError {
        fn source(&self) -> Option<&(dyn StdError + 'static)> {
            Some(&MiddleError)
        }
    }

    #[test]
    fn deepest_source_text_walks_to_the_bottom() {
        let got = deepest_source_text(&TopError).expect("chain has sources");
        assert_eq!(got, "bottom-io-text");
        let leaf = deepest_source_text(&LeafError);
        assert!(leaf.is_none(), "leaf error has no source");
    }
}
