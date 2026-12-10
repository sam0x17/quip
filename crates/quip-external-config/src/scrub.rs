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

use crate::EnvView;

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
}
