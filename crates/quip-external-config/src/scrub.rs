//! Scrubbing for error text and command stderr (EP §10.3, §10.4).
//!
//! [`scrub`] replaces known secret values (at least 8 characters) and
//! anything shaped like a credential with `<redacted>`:
//!
//! - `Bearer <token>`, in any case;
//! - `sk-ant-` followed by 8 or more key characters, and `sk-` followed by
//!   16 or more;
//! - JSON Web Tokens (`eyJ…​.…​.…`);
//! - the value of a `key`, `token`, `api-key` or `sig` query parameter.
//!
//! [`env_secrets`] picks the snapshot values the known-secret rule covers:
//! variables whose name has a segment (split on `_`) of `KEY`, `APIKEY`,
//! `TOKEN`, `SECRET`, `PASSWORD`, `PASSWD`, `CREDENTIAL`, `CREDENTIALS` or
//! `PAT`, or that are on an explicit list, skipping values shorter than 8
//! characters and paths. `quip_agent::secrets::KnownSecrets` applies the same
//! rule to tool output.
//!
//! A [`Scrubber`] is the per-resolution form (EP §10.4): the snapshot's
//! known secrets, the userinfo and query values of its endpoint and proxy
//! URLs and the values of its custom headers, plus whatever a resolution
//! adds, such as every credential `env` entry of the Claude settings layers
//! (`ClaudeConfig::scrubber`).

use crate::EnvView;
use std::fmt;

/// What a scrubbed value becomes.
pub const REDACTED: &str = "<redacted>";

/// Known secrets shorter than this are not matched: they would hit ordinary
/// words.
pub const MIN_SECRET_LEN: usize = 8;

/// Variables that always hold credentials.
pub const EXPLICIT_SECRET_NAMES: &[&str] = &[
    "ANTHROPIC_API_KEY",
    "ANTHROPIC_AUTH_TOKEN",
    "CLAUDE_CODE_OAUTH_TOKEN",
    "OPENAI_API_KEY",
    "CODEX_API_KEY",
    "AWS_SECRET_ACCESS_KEY",
    "GH_TOKEN",
    "GITHUB_TOKEN",
];

const SECRET_SEGMENTS: &[&str] = &[
    "KEY",
    "APIKEY",
    "TOKEN",
    "SECRET",
    "PASSWORD",
    "PASSWD",
    "CREDENTIAL",
    "CREDENTIALS",
    "PAT",
];

/// Whether a variable's name marks it as a credential.
pub fn is_secret_name(name: &str) -> bool {
    EXPLICIT_SECRET_NAMES
        .iter()
        .any(|explicit| explicit.eq_ignore_ascii_case(name))
        || name.split('_').any(|segment| {
            SECRET_SEGMENTS
                .iter()
                .any(|secret| secret.eq_ignore_ascii_case(segment))
        })
}

/// Whether a value is long enough to match and not a path.
pub fn is_secret_value(value: &str) -> bool {
    value.chars().count() >= MIN_SECRET_LEN && !value.starts_with(['/', '~'])
}

/// The snapshot values the known-secret rule covers.
pub fn env_secrets(env: &EnvView) -> Vec<&str> {
    env.iter()
        .filter_map(|(name, value)| Some((name.to_str()?, value.to_str()?)))
        .filter(|(name, value)| is_secret_name(name) && is_secret_value(value))
        .map(|(_, value)| value)
        .collect()
}

/// Replaces each known secret (longest first) and each credential-shaped
/// token in `text`.
pub fn scrub(text: &str, secrets: &[&str]) -> String {
    let mut known: Vec<&str> = secrets
        .iter()
        .copied()
        .filter(|secret| is_secret_value(secret))
        .collect();
    known.sort_unstable_by_key(|secret| std::cmp::Reverse(secret.len()));
    let mut text = text.to_owned();
    for secret in known {
        if text.contains(secret) {
            text = text.replace(secret, REDACTED);
        }
    }
    let text = replace_after(&text, "bearer", true, false, |rest| {
        let spaces = rest.len() - rest.trim_start().len();
        let token = token_end(&rest[spaces..], |c| !c.is_whitespace());
        (spaces > 0 && token > 0).then_some((spaces, spaces + token))
    });
    let text = replace_after(&text, "sk-", false, true, |rest| {
        let run = token_end(rest, |c| {
            c.is_ascii_alphanumeric() || matches!(c, '_' | '-')
        });
        let ant = rest.starts_with("ant-") && run >= "ant-".len() + 8;
        (ant || run >= 16).then_some((0, run))
    });
    let text = replace_jwts(&text);
    let mut text = text;
    for name in ["key", "token", "api-key", "sig"] {
        for separator in ['?', '&'] {
            text = replace_after(&text, &format!("{separator}{name}="), true, false, |rest| {
                let value = token_end(rest, |c| c != '&' && !c.is_whitespace());
                (value > 0).then_some((0, value))
            });
        }
    }
    text
}

/// Scrubs with the patterns and the snapshot's known secrets.
pub fn scrub_with_env(text: &str, env: &EnvView) -> String {
    scrub(text, &env_secrets(env))
}

/// Variables whose value is a URL that can carry a password in its userinfo
/// or a key in its query.
pub const URL_SECRET_NAMES: &[&str] = &[
    "ANTHROPIC_BASE_URL",
    "HTTPS_PROXY",
    "https_proxy",
    "HTTP_PROXY",
    "http_proxy",
    "ALL_PROXY",
    "all_proxy",
];

/// Variables whose value is a list of `Name: value` header lines, each
/// value a possible credential.
pub const HEADER_SECRET_NAMES: &[&str] = &["ANTHROPIC_CUSTOM_HEADERS"];

/// The known secrets of one resolution, borrowed from the snapshot and the
/// resolution, and the credential-shape patterns. Its `Debug` shows only how
/// many values it holds.
#[derive(Clone, Default)]
pub struct Scrubber<'a> {
    known: Vec<&'a str>,
}

impl<'a> Scrubber<'a> {
    /// The snapshot's values: [`env_secrets`] plus the parts
    /// [`Self::add_env`] finds in URL and header variables.
    pub fn from_env(env: &'a EnvView) -> Self {
        let mut scrubber = Self::default();
        for (name, value) in env.iter() {
            if let (Some(name), Some(value)) = (name.to_str(), value.to_str()) {
                scrubber.add_env(name, value);
            }
        }
        scrubber
    }

    /// Adds one variable's value: the whole value when the name marks a
    /// credential ([`is_secret_name`]), the userinfo, password and query
    /// values of a [`URL_SECRET_NAMES`] URL, and each header value of a
    /// [`HEADER_SECRET_NAMES`] list. Values shorter than
    /// [`MIN_SECRET_LEN`] and paths are kept but never matched.
    pub fn add_env(&mut self, name: &str, value: &'a str) {
        if is_secret_name(name) {
            self.add(value);
        }
        if URL_SECRET_NAMES.contains(&name) {
            for part in url_secret_parts(value) {
                self.add(part);
            }
        }
        if HEADER_SECRET_NAMES.contains(&name) {
            for line in value.lines() {
                if let Some((_, header)) = line.split_once(':') {
                    self.add(header.trim());
                }
            }
        }
    }

    /// Adds the userinfo, password and query values of a URL.
    pub fn add_url(&mut self, value: &'a str) {
        for part in url_secret_parts(value) {
            self.add(part);
        }
    }

    /// Adds a value to match exactly.
    pub fn add(&mut self, value: &'a str) {
        if is_secret_value(value) && !self.known.contains(&value) {
            self.known.push(value);
        }
    }

    /// Adds every value `other` holds.
    pub fn extend(&mut self, other: &Scrubber<'a>) {
        for value in &other.known {
            self.add(value);
        }
    }

    /// The values matched exactly, for a credential command that scrubs its
    /// standard error with them later.
    #[cfg(feature = "credentials")]
    pub(crate) fn values(&self) -> &[&'a str] {
        &self.known
    }

    /// How many values are matched.
    pub fn len(&self) -> usize {
        self.known.len()
    }

    pub fn is_empty(&self) -> bool {
        self.known.is_empty()
    }

    /// [`scrub`] with these values.
    pub fn scrub(&self, text: &str) -> String {
        scrub(text, &self.known)
    }

    /// [`Self::scrub`] for the start of a longer stream, cut at an arbitrary
    /// byte. A secret that straddles the cut is not whole in `text`, so the
    /// exact-match rule can't see it: the last, unfinished word is dropped,
    /// and then the start of any known secret that still ends the text (one
    /// with whitespace in it) becomes [`REDACTED`].
    pub fn scrub_cut(&self, text: &str) -> String {
        let end = text
            .char_indices()
            .rev()
            .find(|(_, c)| c.is_whitespace())
            .map_or(0, |(index, c)| index + c.len_utf8());
        let mut text = text[..end].to_owned();
        let started = self
            .known
            .iter()
            .filter_map(|secret| {
                (1..secret.len().min(text.len() + 1))
                    .rev()
                    .filter(|length| secret.is_char_boundary(*length))
                    .find(|length| text.ends_with(&secret[..*length]))
            })
            .max();
        if let Some(length) = started {
            text.truncate(text.len() - length);
            text.push_str(REDACTED);
        }
        self.scrub(&text)
    }
}

impl fmt::Debug for Scrubber<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Scrubber")
            .field("known", &self.known.len())
            .finish()
    }
}

/// The userinfo, its password and each query value of a URL, as slices of
/// it. The authority ends at the first `/`, `?`, `#` or `\`, as WHATWG
/// URLs end it for http and https.
/// The credential values in one URL, for tool-output redaction, which must
/// not hit ordinary words: the password of its userinfo, or the whole
/// userinfo when it has no password (a token as the user name), and the
/// values of query parameters whose names mark a credential, such as `key`
/// or `api-key` (`quip_secrets::is_credential_header`'s rule).
#[cfg(feature = "credentials")]
pub(crate) fn url_credentials(value: &str) -> Vec<&str> {
    let mut parts = Vec::new();
    let Some((_, rest)) = value.split_once("://") else {
        return parts;
    };
    let end = rest.find(['/', '?', '#', '\\']).unwrap_or(rest.len());
    if let Some((userinfo, _)) = rest[..end].rsplit_once('@') {
        parts.push(
            userinfo
                .split_once(':')
                .map_or(userinfo, |(_, password)| password),
        );
    }
    if let Some((_, query)) = rest.split_once('?') {
        let query = query.split('#').next().unwrap_or_default();
        parts.extend(query.split('&').filter_map(|pair| {
            pair.split_once('=')
                .filter(|(name, value)| quip_secrets::is_credential_header(name, value))
                .map(|(_, value)| value)
        }));
    }
    parts
}

fn url_secret_parts(value: &str) -> Vec<&str> {
    let mut parts = Vec::new();
    let Some((_, rest)) = value.split_once("://") else {
        return parts;
    };
    let end = rest.find(['/', '?', '#', '\\']).unwrap_or(rest.len());
    if let Some((userinfo, _)) = rest[..end].rsplit_once('@') {
        parts.push(userinfo);
        if let Some((_, password)) = userinfo.split_once(':') {
            parts.push(password);
        }
    }
    if let Some((_, query)) = rest.split_once('?') {
        let query = query.split('#').next().unwrap_or_default();
        parts.extend(
            query
                .split('&')
                .filter_map(|pair| pair.split_once('=').map(|(_, value)| value)),
        );
    }
    parts
}

/// The byte length of the leading run of characters that pass `keep`.
fn token_end(text: &str, keep: impl Fn(char) -> bool) -> usize {
    text.find(|c: char| !keep(c)).unwrap_or(text.len())
}

/// For each occurrence of `marker` (ASCII), asks `span` for a byte range in
/// the text after it and replaces that range, and the marker too when
/// `include_marker` is set, with [`REDACTED`]. A marker that starts with a
/// letter must not follow a letter or digit.
fn replace_after(
    text: &str,
    marker: &str,
    ignore_case: bool,
    include_marker: bool,
    span: impl Fn(&str) -> Option<(usize, usize)>,
) -> String {
    let haystack = if ignore_case {
        text.to_ascii_lowercase()
    } else {
        text.to_owned()
    };
    let word = marker.starts_with(|c: char| c.is_ascii_alphanumeric());
    let mut out = String::with_capacity(text.len());
    let mut copied = 0;
    let mut search = 0;
    while let Some(found) = haystack[search..].find(marker) {
        let start = search + found;
        let after = start + marker.len();
        search = after;
        let bounded = !word
            || !text[..start]
                .chars()
                .next_back()
                .is_some_and(|c| c.is_ascii_alphanumeric());
        if !bounded {
            continue;
        }
        if let Some((from, to)) = span(&text[after..]) {
            let cut = if include_marker { start } else { after + from };
            out.push_str(&text[copied..cut]);
            out.push_str(REDACTED);
            copied = after + to;
            search = copied;
        }
    }
    out.push_str(&text[copied..]);
    out
}

fn replace_jwts(text: &str) -> String {
    let part = |c: char| c.is_ascii_alphanumeric() || matches!(c, '_' | '-');
    replace_after(text, "eyJ", false, true, |rest| {
        let mut end = token_end(rest, part);
        for _ in 0..2 {
            let next = rest[end..].strip_prefix('.')?;
            let length = token_end(next, part);
            if length == 0 {
                return None;
            }
            end += 1 + length;
        }
        Some((0, end))
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn credential_shapes_are_redacted() {
        let cases = [
            (
                "Authorization: Bearer abc.def-123 next",
                "Authorization: Bearer <redacted> next",
            ),
            ("bearer\ttoken-value", "bearer\t<redacted>"),
            // Any case, at the cost of prose that says "bearer".
            ("the bearer token", "the bearer <redacted>"),
            ("Bearer", "Bearer"),
            ("key sk-ant-api03-ABCDEFGH done", "key <redacted> done"),
            ("short sk-ant-abc", "short sk-ant-abc"),
            ("sk-0123456789abcdef!", "<redacted>!"),
            ("sk-0123456789abcde", "sk-0123456789abcde"),
            ("jwt eyJhbGciOi.eyJzdWIi.c2ln end", "jwt <redacted> end"),
            ("eyJonly.two", "eyJonly.two"),
            ("GET /v1?key=abc123&x=1", "GET /v1?key=<redacted>&x=1"),
            (
                "u?a=1&api-key=zz y&sig=q",
                "u?a=1&api-key=<redacted> y&sig=<redacted>",
            ),
            ("?monkey=1", "?monkey=1"),
            ("abearer x", "abearer x"),
        ];
        for (input, expected) in cases {
            assert_eq!(scrub(input, &[]), expected, "{input}");
        }
    }

    #[test]
    fn known_secrets_are_redacted_longest_first() {
        let text = "a QUIP-LONG-SECRET-1 b QUIP-LONG c short";
        assert_eq!(
            scrub(
                text,
                &["QUIP-LONG", "QUIP-LONG-SECRET-1", "short", "/a/path/x"]
            ),
            "a <redacted> b <redacted> c short"
        );
    }

    #[test]
    fn the_name_rule_matches_segments() {
        for name in [
            "ANTHROPIC_API_KEY",
            "my_token",
            "DB_PASSWORD",
            "GH_PAT",
            "X_CREDENTIALS",
            "GITHUB_TOKEN",
        ] {
            assert!(is_secret_name(name), "{name}");
        }
        for name in [
            "KEYBOARD",
            "PATH",
            "TOKENIZER",
            "HOME",
            "ANTHROPIC_BASE_URL",
        ] {
            assert!(!is_secret_name(name), "{name}");
        }
        let env = EnvView::from_vars([
            ("API_KEY", "QUIP-SCRUB-0123456789"),
            ("SHORT_TOKEN", "abc"),
            ("SOME_KEY", "/path/to/key"),
            ("PLAIN", "QUIP-NOT-A-SECRET-01"),
        ]);
        assert_eq!(env_secrets(&env), ["QUIP-SCRUB-0123456789"]);
        assert_eq!(
            scrub_with_env("x QUIP-SCRUB-0123456789 QUIP-NOT-A-SECRET-01", &env),
            "x <redacted> QUIP-NOT-A-SECRET-01"
        );
    }

    #[test]
    fn a_scrubber_covers_url_userinfo_queries_and_header_values() {
        let env = EnvView::from_vars([
            ("API_KEY", "QUIP-SCRUB-0123456789"),
            (
                "HTTPS_PROXY",
                "http://proxyuser:QUIP-PROXY-PASS-01@proxy.example:3128",
            ),
            (
                "ANTHROPIC_BASE_URL",
                "https://gw.example/v1?tenant=QUIP-QUERY-VALUE-01&x=1",
            ),
            (
                "ANTHROPIC_CUSTOM_HEADERS",
                "X-Gateway-Key: QUIP-HEADER-VALUE-01\nX-Team: core",
            ),
            ("NO_PROXY", "localhost,127.0.0.1"),
        ]);
        let scrubber = Scrubber::from_env(&env);
        assert_eq!(format!("{scrubber:?}"), "Scrubber { known: 5 }");
        let text = "QUIP-SCRUB-0123456789 QUIP-PROXY-PASS-01 proxyuser:QUIP-PROXY-PASS-01 \
                    QUIP-QUERY-VALUE-01 QUIP-HEADER-VALUE-01 core localhost,127.0.0.1 proxy.example";
        assert_eq!(
            scrubber.scrub(text),
            "<redacted> <redacted> <redacted> \
                    <redacted> <redacted> core localhost,127.0.0.1 proxy.example"
        );
        let mut extended = Scrubber::default();
        extended.add("QUIP-ADDED-VALUE-0001");
        extended.add("short");
        extended.extend(&scrubber);
        assert_eq!(extended.len(), 6);
        assert_eq!(
            url_secret_parts("https://gw.example\\@api.anthropic.com"),
            Vec::<&str>::new()
        );
    }

    #[test]
    fn a_cut_stream_keeps_no_part_of_a_straddling_secret() {
        let mut scrubber = Scrubber::default();
        scrubber.add("QUIP-CUT-SECRET-0123456789");
        scrubber.add("Basic QUIP-SPACED-SECRET-01");
        let cases = [
            // A whole secret, then the start of one the cut split.
            (
                "a QUIP-CUT-SECRET-0123456789 b QUIP-CUT-SEC",
                "a <redacted> b ",
            ),
            // Any unfinished word goes, a token shape too.
            ("ok Bearer abc", "ok Bearer "),
            ("a b c", "a b "),
            ("QUIP-CUT-SECRET-0123456789", ""),
            // A secret with a space in it, cut after its first word.
            ("auth Basic QUIP-SPA", "auth <redacted>"),
            ("auth Basic ", "auth <redacted>"),
            ("é ü", "é "),
        ];
        for (text, expected) in cases {
            assert_eq!(scrubber.scrub_cut(text), expected, "{text}");
        }
    }
}
