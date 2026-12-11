//! The destination guards for Codex providers (EP §4.1.7), behind the
//! `credentials` feature. The resolver applies them to the provider it
//! resolves, and `quip-models`' HTTP layer applies them again before every
//! request.
//!
//! - The host guard refuses the ChatGPT backend as Codex 0.175's
//!   `is_allowed_chatgpt_host` defines it (`chatgpt.com`,
//!   `chatgpt-staging.com` and their subdomains, and `chat.openai.com`), and
//!   the host of the resolved `chatgpt_base_url`, after IDNA mapping to
//!   ASCII, lower-casing and removing a trailing dot. There is no path rule:
//!   a gateway on another host is direct, whatever its path.
//! - The token guard refuses a value that holds a ChatGPT access token: a
//!   JWT whose payload has the `https://api.openai.com/auth` claim.

use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};

/// The ChatGPT backend's hosts, as Codex 0.175's `is_allowed_chatgpt_host`
/// lists them (`http-client/src/chatgpt_hosts.rs`).
pub const CHATGPT_HOSTS: [&str; 3] = ["chatgpt.com", "chat.openai.com", "chatgpt-staging.com"];

/// The hosts whose subdomains are the ChatGPT backend too. `chat.openai.com`
/// has none, as in Codex.
pub const CHATGPT_DOMAINS: [&str; 2] = ["chatgpt.com", "chatgpt-staging.com"];

/// The claim that marks a ChatGPT access token.
pub const CHATGPT_AUTH_CLAIM: &str = "https://api.openai.com/auth";

/// A host as the guards compare it: IDNA-mapped to ASCII (UTS 46, as URL
/// parsers do), lower case, without surrounding whitespace or a trailing
/// dot. A host IDNA refuses is returned lower-cased, which matches no
/// ChatGPT host and fails to parse as a base URL.
pub fn normalize_host(host: &str) -> String {
    let host = host.trim();
    let ascii = if host.is_ascii() {
        host.to_ascii_lowercase()
    } else {
        idna::domain_to_ascii(host).unwrap_or_else(|_| host.to_lowercase())
    };
    ascii.trim_end_matches('.').to_owned()
}

/// Whether `host` is the ChatGPT backend: one of [`CHATGPT_HOSTS`], a
/// subdomain of one of [`CHATGPT_DOMAINS`], or one of `extra` (normalized
/// hosts, such as the resolved `chatgpt_base_url`'s).
pub fn is_chatgpt_host(host: &str, extra: &[String]) -> bool {
    let host = normalize_host(host);
    CHATGPT_HOSTS.contains(&host.as_str())
        || CHATGPT_DOMAINS.iter().any(|domain| {
            host.strip_suffix(domain)
                .is_some_and(|rest| rest.ends_with('.'))
        })
        || extra.iter().any(|known| normalize_host(known) == host)
}

/// The URL with its host IDNA-mapped to ASCII, so an internationalized or
/// full-width form of a host parses, and is guarded, as the host it names.
/// Anything without a non-ASCII host is returned unchanged.
pub fn ascii_url(value: &str) -> Option<String> {
    let trimmed = value.trim();
    let Some((scheme, rest)) = trimmed.split_once("://") else {
        return Some(trimmed.to_owned());
    };
    let end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    let (authority, tail) = rest.split_at(end);
    let (userinfo, hostport) = match authority.rsplit_once('@') {
        Some((userinfo, hostport)) => (Some(userinfo), hostport),
        None => (None, authority),
    };
    if hostport.is_ascii() {
        return Some(trimmed.to_owned());
    }
    // A port is ASCII digits after the last colon; IPv6 literals are ASCII.
    let (host, port) = match hostport.rsplit_once(':') {
        Some((host, port)) if port.bytes().all(|b| b.is_ascii_digit()) => (host, Some(port)),
        _ => (hostport, None),
    };
    let host = idna::domain_to_ascii(host).ok()?;
    let mut url = format!("{scheme}://");
    if let Some(userinfo) = userinfo {
        url.push_str(userinfo);
        url.push('@');
    }
    url.push_str(&host);
    if let Some(port) = port {
        url.push(':');
        url.push_str(port);
    }
    url.push_str(tail);
    Some(url)
}

/// Whether a header, query or credential value holds a ChatGPT access token
/// anywhere, such as after a `Bearer` word: a JWT, three base64url
/// segments, whose payload is a JSON object with [`CHATGPT_AUTH_CLAIM`].
/// Each payload is decoded in memory, zeroed and dropped.
pub fn holds_chatgpt_token(value: &str) -> bool {
    value
        .split(|c: char| c.is_whitespace() || matches!(c, ',' | ';' | '"' | '\''))
        .any(is_chatgpt_jwt)
}

fn is_chatgpt_jwt(token: &str) -> bool {
    /// Only the claim's presence is read; nothing else is kept.
    #[derive(serde::Deserialize)]
    struct Claims {
        #[serde(rename = "https://api.openai.com/auth")]
        auth: Option<serde::de::IgnoredAny>,
    }
    let mut segments = token.split('.');
    let (Some(header), Some(payload), Some(signature), None) = (
        segments.next(),
        segments.next(),
        segments.next(),
        segments.next(),
    ) else {
        return false;
    };
    let base64url = |segment: &str| {
        segment
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'='))
    };
    if header.is_empty()
        || payload.is_empty()
        || ![header, payload, signature].iter().all(|s| base64url(s))
    {
        return false;
    }
    let Ok(bytes) = URL_SAFE_NO_PAD.decode(payload.trim_end_matches('=')) else {
        return false;
    };
    let bytes = zeroize::Zeroizing::new(bytes);
    serde_json::from_slice::<Claims>(&bytes).is_ok_and(|claims| claims.auth.is_some())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hosts_normalize_before_the_comparison() {
        for host in [
            "chatgpt.com",
            "CHATGPT.COM",
            "chatgpt.com.",
            " chatgpt.com ",
            "ab.chatgpt.com",
            "chat.openai.com.",
            "ｃｈａｔｇｐｔ.com",
            "ＣＨＡＴ.openai.com",
            "chatgpt-staging.com",
            "api.chatgpt-staging.com.",
        ] {
            assert!(is_chatgpt_host(host, &[]), "{host}");
        }
        // Codex's own negative cases: no suffix tricks, and no subdomains
        // of chat.openai.com.
        for host in [
            "notchatgpt.com",
            "evilchatgpt.com",
            "chatgpt.com.evil.test",
            "api.openai.com",
            "foo.chat.openai.com",
            "notchatgpt-staging.com",
        ] {
            assert!(!is_chatgpt_host(host, &[]), "{host}");
        }
        assert!(is_chatgpt_host(
            "Backend.Example.",
            &["backend.example".into()]
        ));
        assert_eq!(
            ascii_url("https://ｃｈａｔｇｐｔ.com:443/backend-api/codex").as_deref(),
            Some("https://chatgpt.com:443/backend-api/codex")
        );
        assert_eq!(
            ascii_url("https://bücher.example/v1").as_deref(),
            Some("https://xn--bcher-kva.example/v1")
        );
        assert_eq!(
            ascii_url("http://127.0.0.1:2455/v1").as_deref(),
            Some("http://127.0.0.1:2455/v1")
        );
    }
}
