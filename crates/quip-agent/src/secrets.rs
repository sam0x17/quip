//! Redacting secrets from imported, exported and generated text.
//!
//! Three rule sets, from most to least specific:
//!
//! 1. **Known values.** The values of environment variables whose names look
//!    like credentials are replaced wherever they occur, by exact substring
//!    match, with `<redacted:NAME>`. A name qualifies when one of its
//!    `_`-separated segments (case-insensitive) is in [`SECRET_NAME_SEGMENTS`]
//!    or it is in [`SECRET_NAMES`]. Values shorter than
//!    [`MIN_SECRET_CHARS`] characters, and values that start with `/` or `~`
//!    (paths), are skipped.
//! 2. **Token shapes** with negligible false positives (API keys, GitHub and
//!    Slack tokens, AWS access key ids, JWTs, private key blocks) are replaced
//!    with `<redacted>` in all text.
//! 3. **Generic patterns** (`Bearer …`, `api_key = …`) are replaced with
//!    `<redacted>` in text Quip generates, such as summaries and indexes, but
//!    not in recorded history, where they would hide too much.
//!
//! Secrets that match none of these pass through unchanged.

use aho_corasick::{AhoCorasick, MatchKind};
use regex::Regex;
use std::{borrow::Cow, sync::OnceLock};

/// Name segments that mark an environment variable as a credential.
pub const SECRET_NAME_SEGMENTS: [&str; 9] = [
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

/// Credential variables named explicitly.
pub const SECRET_NAMES: [&str; 8] = [
    "ANTHROPIC_API_KEY",
    "ANTHROPIC_AUTH_TOKEN",
    "CLAUDE_CODE_OAUTH_TOKEN",
    "OPENAI_API_KEY",
    "CODEX_API_KEY",
    "AWS_SECRET_ACCESS_KEY",
    "GH_TOKEN",
    "GITHUB_TOKEN",
];

/// Shorter values are too likely to occur by chance to replace.
pub const MIN_SECRET_CHARS: usize = 8;

const REDACTED: &str = "<redacted>";

/// Whether an environment variable's name marks it as a credential.
pub fn is_secret_name(name: &str) -> bool {
    SECRET_NAMES
        .iter()
        .any(|known| known.eq_ignore_ascii_case(name))
        || name.split('_').any(|segment| {
            SECRET_NAME_SEGMENTS
                .iter()
                .any(|known| known.eq_ignore_ascii_case(segment))
        })
}

/// The credential values of one environment, and the shapes every secret
/// rule recognizes. Its `Debug` output names variables, never values.
#[derive(Clone, Default)]
pub struct KnownSecrets {
    /// Variable names, indexed like the matcher's patterns.
    names: Vec<String>,
    matcher: Option<AhoCorasick>,
}

impl std::fmt::Debug for KnownSecrets {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("KnownSecrets")
            .field("names", &self.names)
            .finish_non_exhaustive()
    }
}

impl KnownSecrets {
    /// Collects the credential values from `(name, value)` pairs.
    pub fn from_vars<N, V>(vars: impl IntoIterator<Item = (N, V)>) -> Self
    where
        N: AsRef<str>,
        V: AsRef<str>,
    {
        let mut pairs: Vec<(String, String)> = vars
            .into_iter()
            .filter(|(name, value)| {
                let value = value.as_ref();
                is_secret_name(name.as_ref())
                    && value.chars().count() >= MIN_SECRET_CHARS
                    && !value.starts_with('/')
                    && !value.starts_with('~')
            })
            .map(|(name, value)| (name.as_ref().to_owned(), value.as_ref().to_owned()))
            .collect();
        // Deterministic: the same environment always yields the same output.
        pairs.sort();
        pairs.dedup_by(|a, b| a.1 == b.1);
        if pairs.is_empty() {
            return Self::default();
        }
        let matcher = AhoCorasick::builder()
            .match_kind(MatchKind::LeftmostLongest)
            .build(pairs.iter().map(|(_, value)| value.as_str()))
            .ok();
        Self {
            names: pairs.into_iter().map(|(name, _)| name).collect(),
            matcher,
        }
    }

    /// Whether no known values were collected (token shapes still apply).
    pub fn is_empty(&self) -> bool {
        self.names.is_empty()
    }

    /// The names whose values are redacted.
    pub fn names(&self) -> &[String] {
        &self.names
    }

    /// Redacts known values and token shapes, for recorded history.
    pub fn redact<'a>(&self, text: &'a str) -> Cow<'a, str> {
        let known = self.redact_known(text);
        match redact_patterns(&known, token_shapes()) {
            Cow::Borrowed(_) => known,
            Cow::Owned(owned) => Cow::Owned(owned),
        }
    }

    /// Redacts known values, token shapes and generic patterns, for text
    /// Quip generates.
    pub fn redact_generated<'a>(&self, text: &'a str) -> Cow<'a, str> {
        let redacted = self.redact(text);
        match redact_patterns(&redacted, generic_patterns()) {
            Cow::Borrowed(_) => redacted,
            Cow::Owned(owned) => Cow::Owned(owned),
        }
    }

    fn redact_known<'a>(&self, text: &'a str) -> Cow<'a, str> {
        let Some(matcher) = &self.matcher else {
            return Cow::Borrowed(text);
        };
        let mut matches = matcher.find_iter(text).peekable();
        if matches.peek().is_none() {
            return Cow::Borrowed(text);
        }
        let mut out = String::with_capacity(text.len());
        let mut last = 0;
        for found in matches {
            out.push_str(&text[last..found.start()]);
            out.push_str("<redacted:");
            out.push_str(&self.names[found.pattern().as_usize()]);
            out.push('>');
            last = found.end();
        }
        out.push_str(&text[last..]);
        Cow::Owned(out)
    }
}

fn redact_patterns<'a>(text: &'a str, patterns: &[Regex]) -> Cow<'a, str> {
    let mut current = Cow::Borrowed(text);
    for pattern in patterns {
        if let Cow::Owned(replaced) = pattern.replace_all(&current, REDACTED) {
            current = Cow::Owned(replaced);
        }
    }
    current
}

fn token_shapes() -> &'static [Regex] {
    static SHAPES: OnceLock<Vec<Regex>> = OnceLock::new();
    SHAPES.get_or_init(|| {
        [
            r"-----BEGIN [A-Z ]*PRIVATE KEY-----[\s\S]*?(?:-----END [A-Z ]*PRIVATE KEY-----|\z)",
            r"sk-ant-[A-Za-z0-9_-]{20,}",
            r"sk-(?:proj-)?[A-Za-z0-9_-]{32,}",
            r"gh[pousr]_[A-Za-z0-9]{30,}",
            r"github_pat_[A-Za-z0-9_]{40,}",
            r"AKIA[0-9A-Z]{16}",
            r"xox[abpr]-[A-Za-z0-9-]{10,}",
            r"eyJ[\w-]{10,}\.[\w-]{10,}\.[\w-]{10,}",
        ]
        .iter()
        .map(|pattern| Regex::new(pattern).expect("valid token shape"))
        .collect()
    })
}

fn generic_patterns() -> &'static [Regex] {
    static PATTERNS: OnceLock<Vec<Regex>> = OnceLock::new();
    PATTERNS.get_or_init(|| {
        [
            r"Bearer\s+[A-Za-z0-9._~+/=-]{20,}",
            r"(?i)(?:api[_-]?key|token|secret|password)\s*[:=]\s*\S{8,}",
        ]
        .iter()
        .map(|pattern| Regex::new(pattern).expect("valid generic pattern"))
        .collect()
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_match_by_segment_or_explicit_list() {
        for name in [
            "MY_API_KEY",
            "DEPLOY_TOKEN",
            "db_password",
            "Service_Secret",
            "GITLAB_PAT",
            "AWS_CREDENTIALS",
            "ANTHROPIC_AUTH_TOKEN",
            "CLAUDE_CODE_OAUTH_TOKEN",
            "AWS_SECRET_ACCESS_KEY",
            "GH_TOKEN",
            "APIKEY",
        ] {
            assert!(is_secret_name(name), "{name}");
        }
        for name in ["PATH", "HOME", "KEYBOARD", "TOKENIZER", "PATTERN", "MONKEY"] {
            assert!(!is_secret_name(name), "{name}");
        }
    }

    #[test]
    fn short_values_and_paths_are_skipped() {
        let secrets = KnownSecrets::from_vars([
            ("SHORT_TOKEN", "abc1234"),
            ("KEY_FILE", "/etc/keys/server.pem"),
            ("HOME_KEY", "~/secret/key"),
            ("PATH", "not-a-secret-value"),
            ("DEPLOY_TOKEN", "QUIP_SENTINEL_9f3a77"),
        ]);
        assert_eq!(secrets.names(), ["DEPLOY_TOKEN"]);
        assert_eq!(
            secrets.redact("abc1234 /etc/keys/server.pem not-a-secret-value"),
            "abc1234 /etc/keys/server.pem not-a-secret-value"
        );
        assert_eq!(
            secrets.redact("env: DEPLOY_TOKEN=QUIP_SENTINEL_9f3a77;"),
            "env: DEPLOY_TOKEN=<redacted:DEPLOY_TOKEN>;"
        );
        assert!(!format!("{secrets:?}").contains("SENTINEL"));
    }

    #[test]
    fn overlapping_values_prefer_the_longest() {
        let secrets =
            KnownSecrets::from_vars([("A_TOKEN", "abcdefgh"), ("B_TOKEN", "abcdefghijkl")]);
        assert_eq!(
            secrets.redact("x abcdefghijkl y abcdefgh"),
            "x <redacted:B_TOKEN> y <redacted:A_TOKEN>"
        );
    }

    #[test]
    fn token_shapes_are_redacted_everywhere() {
        let secrets = KnownSecrets::default();
        let samples = [
            format!("sk-ant-{}", "a".repeat(24)),
            format!("sk-proj-{}", "b".repeat(40)),
            format!("sk-{}", "c".repeat(32)),
            format!("ghp_{}", "D".repeat(36)),
            format!("github_pat_{}", "e".repeat(48)),
            "AKIAABCDEFGHIJKLMNOP".to_owned(),
            "xoxb-1234567890-abc".to_owned(),
            format!(
                "eyJ{}.eyJ{}.{}",
                "h".repeat(12),
                "i".repeat(12),
                "j".repeat(12)
            ),
            "-----BEGIN OPENSSH PRIVATE KEY-----\nAAAA\n-----END OPENSSH PRIVATE KEY-----"
                .to_owned(),
        ];
        for sample in &samples {
            let text = format!("before {sample} after");
            assert_eq!(secrets.redact(&text), "before <redacted> after", "{sample}");
        }
        // Near misses stay.
        for text in ["sk-short", "ghp_short", "AKIA1234", "eyJabc.def.ghi"] {
            assert_eq!(secrets.redact(text), text);
        }
    }

    #[test]
    fn generic_patterns_apply_to_generated_text_only() {
        let secrets = KnownSecrets::default();
        let text = "Authorization: Bearer abcdefghijklmnopqrstuvwx and api_key = hunter2hunter2";
        assert_eq!(secrets.redact(text), text);
        assert_eq!(
            secrets.redact_generated(text),
            "Authorization: <redacted> and <redacted>"
        );
    }
}
