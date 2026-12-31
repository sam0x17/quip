//! Redacting secrets from imported, exported, listed and generated text.
//!
//! One rule for the client (titles in `quip session external list`) and the
//! daemon (imports, exports and the summaries Quip writes), so it lives in
//! this leaf crate rather than in `quip-agent`, which re-exports it as
//! `quip_agent::secrets`.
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
//! Text cut from a longer text, such as a stored output's preview, may end
//! partway through a secret that no rule then matches. [`KnownSecrets::
//! redact_cut`] also replaces such a tail: the start of a known value (at
//! least [`MIN_CUT_CHARS`] characters) or the start of a token shape.
//!
//! Secrets that match none of these pass through unchanged.
//!
//! A resolver hands the values it holds, whatever their names, to
//! [`KnownSecrets::with_credentials`] in a [`Credentials`] set, which no
//! caller can read a value back from. [`is_credential_header`] decides which
//! custom header values count as credentials.

pub mod active;

use aho_corasick::{AhoCorasick, MatchKind};
use regex::Regex;
use std::{borrow::Cow, fmt, sync::OnceLock};
use zeroize::Zeroizing;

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

/// Header-name segments (split on `-` and `_`, case-insensitive) that mark
/// a custom header as carrying a credential.
pub const CREDENTIAL_HEADER_SEGMENTS: [&str; 17] = [
    "AUTH",
    "AUTHORIZATION",
    "AUTHENTICATION",
    "KEY",
    "APIKEY",
    "TOKEN",
    "SECRET",
    "SIGNATURE",
    "SIG",
    "COOKIE",
    "SESSION",
    "PASSWORD",
    "PASSWD",
    "CREDENTIAL",
    "CREDENTIALS",
    "JWT",
    "BEARER",
];

/// Shorter values are too likely to occur by chance to replace.
pub const MIN_SECRET_CHARS: usize = 8;

/// A cut text's tail is replaced when it is at least this many characters
/// of the start of a known value.
pub const MIN_CUT_CHARS: usize = 4;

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

/// Whether a custom header carries a credential: its name has a segment
/// (split on `-` and `_`, case-insensitive) in
/// [`CREDENTIAL_HEADER_SEGMENTS`], such as `x-api-key` or `helicone-auth`,
/// or its value is a scheme word such as `Bearer` or `Basic` before a token,
/// or holds a token shape. A routing or tag header such as
/// `x-portkey-provider: anthropic` does not, so its value is left in tool
/// output, which can hold a file the model edits next.
pub fn is_credential_header(name: &str, value: &str) -> bool {
    let value = value.trim();
    name.split(['-', '_']).any(|segment| {
        CREDENTIAL_HEADER_SEGMENTS
            .iter()
            .any(|known| known.eq_ignore_ascii_case(segment))
    }) || value
        .split_once(char::is_whitespace)
        .is_some_and(|(scheme, _)| {
            ["bearer", "basic", "token"]
                .iter()
                .any(|known| known.eq_ignore_ascii_case(scheme))
        })
        || token_shapes(value).any(|shape| shape.is_match(value))
}

/// Whether a value is long enough to match and not a path.
fn usable(value: &str) -> bool {
    value.chars().count() >= MIN_SECRET_CHARS && !value.starts_with('/') && !value.starts_with('~')
}

/// Credential values a resolver holds, each named by the variable that set
/// it, for [`KnownSecrets::with_credentials`]. Values go in and never come
/// back out: there is no accessor, `Debug` shows only the names, and each
/// value is zeroed when the set is dropped. Values the length and path rules
/// skip are not kept.
#[derive(Clone, Default)]
pub struct Credentials {
    entries: Vec<(String, Zeroizing<String>)>,
}

impl Credentials {
    pub fn new() -> Self {
        Self::default()
    }

    /// Adds `value`, set by `name`.
    pub fn add(&mut self, name: &str, value: &str) {
        if usable(value) && !self.entries.iter().any(|(_, known)| **known == value) {
            self.entries
                .push((name.to_owned(), Zeroizing::new(value.to_owned())));
        }
    }

    /// Adds one custom header's value, named `name` (the variable that set
    /// it), when [`is_credential_header`] says it carries a credential.
    pub fn add_header(&mut self, name: &str, header: &str, value: &str) {
        if is_credential_header(header, value) {
            self.add(name, value.trim());
        }
    }

    /// Adds every value `other` holds.
    pub fn extend(&mut self, other: &Credentials) {
        for (name, value) in &other.entries {
            self.add(name, value);
        }
    }

    /// The variables, in the order their values were added.
    pub fn names(&self) -> impl Iterator<Item = &str> {
        self.entries.iter().map(|(name, _)| name.as_str())
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }
}

impl fmt::Debug for Credentials {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_set().entries(self.names()).finish()
    }
}

/// The credential values of one environment, and the shapes every secret
/// rule recognizes. Its `Debug` output names variables, never values. The
/// values it keeps are zeroed when it is dropped; the matcher built from
/// them keeps its own copy for as long as it lives.
#[derive(Clone, Default)]
pub struct KnownSecrets {
    /// Variable names, indexed like the matcher's patterns.
    names: Vec<String>,
    /// The values, indexed like `names`.
    values: Vec<Zeroizing<String>>,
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
        Self::with_credentials(vars, &Credentials::default())
    }

    /// As [`Self::from_vars`], plus `credentials` whatever their names:
    /// values a resolver holds, such as a token from a settings file's env
    /// block.
    pub fn with_credentials<N, V>(
        vars: impl IntoIterator<Item = (N, V)>,
        credentials: &Credentials,
    ) -> Self
    where
        N: AsRef<str>,
        V: AsRef<str>,
    {
        let pairs = vars
            .into_iter()
            .filter(|(name, value)| is_secret_name(name.as_ref()) && usable(value.as_ref()))
            .map(|(name, value)| {
                (
                    name.as_ref().to_owned(),
                    Zeroizing::new(value.as_ref().to_owned()),
                )
            })
            .chain(credentials.entries.iter().cloned())
            .collect();
        Self::build(pairs)
    }

    /// These values plus the ones in `credentials` this set lacks, or `None`
    /// when it already has them all.
    pub fn with_more(&self, credentials: &Credentials) -> Option<Self> {
        let missing: Vec<_> = credentials
            .entries
            .iter()
            .filter(|(_, value)| !self.values.contains(value))
            .cloned()
            .collect();
        if missing.is_empty() {
            return None;
        }
        let pairs = self
            .names
            .iter()
            .cloned()
            .zip(self.values.iter().cloned())
            .chain(missing)
            .collect();
        Some(Self::build(pairs))
    }

    fn build(mut pairs: Vec<(String, Zeroizing<String>)>) -> Self {
        // Deterministic: the same environment always yields the same output.
        pairs.sort_by(|a, b| (a.0.as_str(), a.1.as_str()).cmp(&(b.0.as_str(), b.1.as_str())));
        pairs.dedup_by(|a, b| a.1 == b.1);
        if pairs.is_empty() {
            return Self::default();
        }
        let matcher = AhoCorasick::builder()
            .match_kind(MatchKind::LeftmostLongest)
            .build(pairs.iter().map(|(_, value)| value.as_str()))
            .ok();
        let (names, values) = pairs.into_iter().unzip();
        Self {
            names,
            values,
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
        match redact_patterns(&known, token_shapes(&known)) {
            Cow::Borrowed(_) => known,
            Cow::Owned(owned) => Cow::Owned(owned),
        }
    }

    /// Redacts recorded text that was cut from a longer one at its end, such
    /// as a stored output's preview: as [`Self::redact`], and a tail that may
    /// be a secret cut short is replaced too. That is the longest tail that
    /// is at least [`MIN_CUT_CHARS`] characters of the start of a known value
    /// (`<redacted:NAME>`), or the start of a token shape (`<redacted>`).
    pub fn redact_cut<'a>(&self, text: &'a str) -> Cow<'a, str> {
        let redacted = self.redact(text);
        let known = self.values.iter().enumerate().filter_map(|(index, value)| {
            // Proper prefixes only: a whole value was replaced above.
            value
                .char_indices()
                .map(|(end, _)| end)
                .skip(MIN_CUT_CHARS)
                .filter(|end| redacted.ends_with(&value[..*end]))
                .last()
                .map(|end| (redacted.len() - end, Some(index)))
        });
        let shapes = cut_shapes()
            .iter()
            .filter_map(|shape| shape.find(&redacted).map(|found| (found.start(), None)));
        let Some((start, index)) = known.chain(shapes).min_by_key(|(start, _)| *start) else {
            return redacted;
        };
        let mut out = redacted[..start].to_owned();
        match index {
            Some(index) => {
                out.push_str("<redacted:");
                out.push_str(&self.names[index]);
                out.push('>');
            }
            None => out.push_str(REDACTED),
        }
        Cow::Owned(out)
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

    /// Whether complete, unmodified lines of generated text may be shown
    /// before the next chunk arrives. Once this fails, keep the remaining
    /// text together for a single final redaction. Never resume mid-stream.
    ///
    /// Known credentials may contain newlines. Private key blocks match
    /// through the end of an incomplete block. Other token shapes cannot
    /// span lines, but a generic pattern can still be awaiting a value.
    pub fn can_stream_lines(&self, lines: &str) -> bool {
        if !lines.ends_with('\n')
            || self.values.iter().any(|value| value.contains('\n'))
            || self.redact_generated(lines) != lines
        {
            return false;
        }
        let tail = lines.trim_end();
        let field = tail.strip_suffix([':', '=']).unwrap_or(tail).trim_end();
        !["bearer", "key", "token", "secret", "password"]
            .iter()
            .any(|word| {
                field
                    .get(field.len().saturating_sub(word.len())..)
                    .is_some_and(|suffix| suffix.eq_ignore_ascii_case(word))
            })
    }

    /// Redacts the known values only, as `<redacted:NAME>`, and nothing
    /// that merely looks like a token: for tool output, which can hold a
    /// file the model edits next.
    pub fn redact_values<'a>(&self, text: &'a str) -> Cow<'a, str> {
        self.redact_known(text)
    }

    /// Filter one line before delivering it independently of adjacent
    /// lines. A line break can divide a known value into fragments shorter
    /// than the usual excerpt threshold. Hide a possible boundary in full.
    pub fn redact_line<'a>(&self, text: &'a str) -> Cow<'a, str> {
        if text.is_empty() {
            return Cow::Borrowed(text);
        }
        for value in &self.values {
            if let Some((first, rest)) = value.split_once('\n') {
                let mut parts = rest.rsplit('\n');
                let last = parts.next().unwrap_or_default();
                if (!first.is_empty() && text.ends_with(first))
                    || (!last.is_empty() && text.starts_with(last))
                    || parts.any(|part| part == text)
                {
                    return Cow::Borrowed(REDACTED);
                }
            }
        }
        self.redact_excerpt(text, true, true)
    }

    /// Redact a bounded excerpt of tool output. When either edge was cut,
    /// also hide fragments of known credentials there. Match on the raw
    /// text, before escaping it for a structured tool result.
    pub fn redact_excerpt<'a>(
        &self,
        text: &'a str,
        cut_start: bool,
        cut_end: bool,
    ) -> Cow<'a, str> {
        // Find the clipped spans on the original input. Substituting
        // a shorter credential first can hide the clipped match and
        // expose the remainder of a longer credential.
        if self.values.is_empty()
            || !(cut_start || cut_end)
            || text.chars().take(MIN_CUT_CHARS).count() < MIN_CUT_CHARS
        {
            return self.redact_values(text);
        }
        // A cut inside a multibyte character can leave replacement
        // characters in a lossy preview. Match against the intact bytes.
        let start = if cut_start {
            text.len() - text.trim_start_matches(char::REPLACEMENT_CHARACTER).len()
        } else {
            0
        };
        let intact = &text[start..];
        let intact = if cut_end {
            intact.trim_end_matches(char::REPLACEMENT_CHARACTER)
        } else {
            intact
        };
        let mut left = 0;
        let mut right = text.len();
        for value in &self.values {
            if cut_start
                && cut_end
                && !intact.is_empty()
                && intact != value.as_str()
                && value.contains(intact)
            {
                return Cow::Borrowed(REDACTED);
            }
            if cut_start {
                // A proper suffix of a credential at the beginning.
                for (offset, _) in value.char_indices().rev().skip(MIN_CUT_CHARS - 1) {
                    let fragment = &value[offset..];
                    if offset == 0 || fragment.len() > text.len() {
                        break;
                    }
                    if start + fragment.len() > left && intact.starts_with(fragment) {
                        left = start + fragment.len();
                    }
                }
            }
            if cut_end {
                // A proper prefix of a credential at the end.
                for (end, _) in value.char_indices().skip(MIN_CUT_CHARS) {
                    if end > intact.len() {
                        break;
                    }
                    if start + intact.len() - end < right && intact.ends_with(&value[..end]) {
                        right = start + intact.len() - end;
                    }
                }
            }
        }
        if left >= right {
            return Cow::Borrowed(REDACTED);
        }
        if left == 0 && right == text.len() {
            return self.redact_values(text);
        }
        // A clipped span can end inside a complete match. Include the
        // entire match before filtering the untouched middle.
        if let Some(matcher) = &self.matcher {
            for found in matcher.find_iter(text) {
                if found.start() < left {
                    left = left.max(found.end());
                }
                if found.end() > right {
                    right = right.min(found.start());
                }
            }
        }
        if left >= right {
            return Cow::Borrowed(REDACTED);
        }
        let mut out = String::new();
        if left != 0 {
            out.push_str(REDACTED);
        }
        out.push_str(&self.redact_values(&text[left..right]));
        if right < text.len() {
            out.push_str(REDACTED);
        }
        Cow::Owned(out)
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

fn redact_patterns(text: &str, patterns: impl IntoIterator<Item = &'static Regex>) -> Cow<'_, str> {
    let mut current = Cow::Borrowed(text);
    for pattern in patterns {
        if let Cow::Owned(replaced) = pattern.replace_all(&current, REDACTED) {
            current = Cow::Owned(replaced);
        }
    }
    current
}

fn token_shapes(text: &str) -> impl Iterator<Item = &'static Regex> {
    static SHAPES: OnceLock<Vec<Regex>> = OnceLock::new();
    static JWT: OnceLock<Regex> = OnceLock::new();
    let shapes = SHAPES.get_or_init(|| {
        [
            r"-----BEGIN [A-Z ]*PRIVATE KEY-----[\s\S]*?(?:-----END [A-Z ]*PRIVATE KEY-----|\z)",
            r"sk-ant-[A-Za-z0-9_-]{20,}",
            r"sk-(?:proj-)?[A-Za-z0-9_-]{32,}",
            r"gh[pousr]_[A-Za-z0-9]{30,}",
            r"github_pat_[A-Za-z0-9_]{40,}",
            r"AKIA[0-9A-Z]{16}",
            r"xox[abpr]-[A-Za-z0-9-]{10,}",
        ]
        .iter()
        .map(|pattern| Regex::new(pattern).expect("valid token shape"))
        .collect()
    });
    // The repeated Unicode word classes need large search buffers on each
    // worker. Only build or search this last pattern when its literal prefix
    // occurs. Earlier replacements insert "<redacted>", which cannot add it.
    let jwt = text.contains("eyJ").then(|| {
        JWT.get_or_init(|| {
            Regex::new(r"eyJ[\w-]{10,}\.[\w-]{10,}\.[\w-]{10,}").expect("valid token shape")
        })
    });
    shapes.iter().chain(jwt)
}

/// The starts of the token shapes, at the end of a text.
fn cut_shapes() -> &'static [Regex] {
    static SHAPES: OnceLock<Vec<Regex>> = OnceLock::new();
    SHAPES.get_or_init(|| {
        [
            r"\bsk-ant-[A-Za-z0-9_-]*\z",
            r"\bsk-(?:proj-)?[A-Za-z0-9_-]{4,}\z",
            r"\bgh[pousr]_[A-Za-z0-9]{4,}\z",
            r"\bgithub_pat_[A-Za-z0-9_]*\z",
            r"\bAKIA[0-9A-Z]{4,}\z",
            r"\bxox[abpr]-[A-Za-z0-9-]*\z",
            r"\beyJ[\w-]{4,}(?:\.[\w-]*){0,2}\z",
        ]
        .iter()
        .map(|pattern| Regex::new(pattern).expect("valid cut token shape"))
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
    fn streaming_stops_before_an_incomplete_credential() {
        let known = KnownSecrets::from_vars([("TEST_API_KEY", "a-long-value")]);
        assert!(known.can_stream_lines("First\nNext.\n"));
        for text in [
            "First\nunfinished",
            "Authorization: Bearer  \n",
            "AccessToken \n=  \n\n",
            "PASSWORD\n",
            "api-key:\n",
            "-----BEGIN PRIVATE KEY-----\n",
            "a-long-value\n",
        ] {
            assert!(!known.can_stream_lines(text));
        }
        let multi = KnownSecrets::from_vars([("TEST_API_KEY", "some\nlines")]);
        assert!(!multi.can_stream_lines("some\n"));
    }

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
    fn ordinary_text_skips_the_large_token_matcher_even_after_its_first_use() {
        let plain = "build and test completed";
        let with_prefix = token_shapes("before eyJ after").count();
        assert_eq!(token_shapes(plain).count() + 1, with_prefix);
        assert_eq!(token_shapes("eyj").count(), token_shapes(plain).count());
        assert!(matches!(
            KnownSecrets::default().redact(plain),
            Cow::Borrowed(_)
        ));
    }

    #[test]
    fn prefixed_tokens_keep_unicode_lengths_and_match_inside_headers_and_text() {
        let secrets = KnownSecrets::default();
        let segment = "é_1-文".repeat(2);
        let token = format!("eyJ{segment}.{segment}.{segment}");
        let embedded = format!("before{token}, after {token}");
        assert!(is_credential_header("route", &embedded));
        assert_eq!(
            secrets.redact(&embedded),
            "before<redacted>, after <redacted>"
        );
        let short = format!("eyJ{segment}.{segment}.{}", "é".repeat(9));
        assert_eq!(secrets.redact(&short), short);
        assert!(!is_credential_header("route", &short));

        let mixed = format!("sk-ant-{} {token}", "a".repeat(24));
        assert_eq!(secrets.redact_generated(&mixed), "<redacted> <redacted>");
        assert_eq!(secrets.redact_cut("start eyJabcd"), "start <redacted>");
    }

    #[test]
    fn splitting_a_known_value_on_newlines_does_not_reveal_short_components() {
        let secrets = KnownSecrets::from_vars([("FIXTURE_TOKEN", "abc\nx\nq\n12")]);
        for part in ["prefix abc", "x", "q", "12 suffix"] {
            assert_eq!(secrets.redact_line(part), REDACTED);
        }
        assert_eq!(secrets.redact_line("prefix 12 suffix"), "prefix 12 suffix");
        assert_eq!(secrets.redact_line(""), "");
    }

    #[test]
    fn cut_edges_are_matched_before_nested_or_crossing_values() {
        let secrets = KnownSecrets::from_vars([
            ("SHORT_TOKEN", "abcdefgh"),
            ("LONG_TOKEN", "front-abcdefgh-private-material"),
            ("CROSS_TOKEN", "material-extra"),
        ]);
        for (text, start, end, expected) in [
            ("abcdefgh-private-material ok", true, false, "<redacted> ok"),
            ("ok front-abcdefgh-private", false, true, "ok <redacted>"),
            ("��abcdefgh-private�", true, true, REDACTED),
            (
                "abcdefgh-private-material-extra ok",
                true,
                false,
                "<redacted> ok",
            ),
            (
                "abcdefgh-private-material abcdefgh front-abcdefgh",
                true,
                true,
                "<redacted> <redacted:SHORT_TOKEN> <redacted>",
            ),
        ] {
            assert_eq!(secrets.redact_excerpt(text, start, end), expected);
        }
    }

    #[test]
    fn output_excerpts_hide_known_values_and_both_cut_edges() {
        let secrets = KnownSecrets::from_vars([("API_TOKEN", "café-long-秘密1234")]);
        let text = "秘密1234 ok café-long-秘密1234 café";
        assert_eq!(
            secrets.redact_excerpt(text, true, true),
            "<redacted> ok <redacted:API_TOKEN> <redacted>"
        );
        assert_eq!(
            secrets.redact_excerpt(text, false, false),
            "秘密1234 ok <redacted:API_TOKEN> café"
        );
        assert_eq!(secrets.redact_excerpt("long-秘密", true, true), REDACTED);
        assert_eq!(secrets.redact_excerpt("123", true, true), "123");
        assert_eq!(secrets.redact_excerpt("café", false, true), REDACTED);
        assert_eq!(secrets.redact_excerpt("1234", true, false), REDACTED);
        let cut = String::from_utf8_lossy(b"ok caf\xc3\xa9-long-\xe7");
        assert_eq!(secrets.redact_excerpt(&cut, false, true), "ok <redacted>");
        let edges = "��1234 ok café�";
        assert_eq!(
            secrets.redact_excerpt(edges, true, true),
            "<redacted> ok <redacted>"
        );
        assert_eq!(
            secrets.redact_excerpt(edges, true, false),
            "<redacted> ok café�"
        );
        assert_eq!(secrets.redact_excerpt(edges, false, false), edges);
        assert_eq!(secrets.redact_excerpt(&cut, false, false), cut);
    }

    #[test]
    fn a_cut_text_loses_a_tail_that_may_be_a_secret_cut_short() {
        let value = "Zq81-pW3x-Lm56-Rt0y-Hv2k-Nb7c-Df4g-Ja";
        let secrets = KnownSecrets::from_vars([("DATABASE_PASSWORD", value)]);
        let cut = format!("env\nDATABASE_PASSWORD={}", &value[..28]);
        assert_eq!(secrets.redact(&cut), cut, "no whole value to match");
        assert_eq!(
            secrets.redact_cut(&cut),
            "env\nDATABASE_PASSWORD=<redacted:DATABASE_PASSWORD>"
        );
        // Four characters are enough; three are not.
        assert_eq!(
            secrets.redact_cut("x=Zq81"),
            "x=<redacted:DATABASE_PASSWORD>"
        );
        assert_eq!(secrets.redact_cut("x=Zq8"), "x=Zq8");
        // Whole values are redacted as usual, before the tail is looked at.
        assert_eq!(
            secrets.redact_cut(&format!("{value} then Zq81-p")),
            "<redacted:DATABASE_PASSWORD> then <redacted:DATABASE_PASSWORD>"
        );
        // Token shapes cut below their minimum length.
        let none = KnownSecrets::default();
        for (cut, kept) in [
            ("key sk-ant-api03-abc", "key "),
            ("key sk-proj-abcd", "key "),
            ("token ghp_abcdEFGH", "token "),
            ("id AKIAABCD", "id "),
            ("jwt eyJhbGciOiJI", "jwt "),
            ("jwt eyJhbGciOiJIUzI1NiJ9.eyJzdWIi", "jwt "),
        ] {
            assert_eq!(none.redact_cut(cut), format!("{kept}<redacted>"), "{cut}");
        }
        // Words that only contain a shape's start are left alone, and
        // nothing changes away from the end.
        for text in [
            "the task-list",
            "risk-free",
            "sk-ant-x then more",
            "ends in Zq",
        ] {
            assert_eq!(none.redact_cut(text), text);
            assert_eq!(secrets.redact_cut(text), text);
        }
    }

    #[test]
    fn credentials_are_matched_by_value_whatever_their_names_and_never_shown() {
        let mut credentials = Credentials::new();
        credentials.add("ANTHROPIC_AUTH_TOKEN", "settings-token-0001");
        credentials.add("SHORT", "abc");
        credentials.add("CA", "/etc/ssl/cert.pem");
        credentials.add("AGAIN", "settings-token-0001");
        credentials.add_header(
            "ANTHROPIC_CUSTOM_HEADERS",
            "x-gateway-key",
            " gateway-0002 ",
        );
        credentials.add_header(
            "ANTHROPIC_CUSTOM_HEADERS",
            "x-portkey-provider",
            "anthropic",
        );
        credentials.add_header("ANTHROPIC_CUSTOM_HEADERS", "x-trace", "Bearer trace-0003");
        assert_eq!(
            credentials.names().collect::<Vec<_>>(),
            [
                "ANTHROPIC_AUTH_TOKEN",
                "ANTHROPIC_CUSTOM_HEADERS",
                "ANTHROPIC_CUSTOM_HEADERS"
            ]
        );
        let debug = format!("{credentials:?}");
        assert!(
            !debug.contains("0001") && !debug.contains("0002"),
            "{debug}"
        );
        let secrets = KnownSecrets::with_credentials([("PATH", "/usr/bin:/bin")], &credentials);
        assert_eq!(
            secrets.redact_values("a settings-token-0001 b gateway-0002 c anthropic d"),
            "a <redacted:ANTHROPIC_AUTH_TOKEN> b <redacted:ANTHROPIC_CUSTOM_HEADERS> c \
             anthropic d"
        );
        assert_eq!(
            secrets.redact_values("Bearer trace-0003"),
            "<redacted:ANTHROPIC_CUSTOM_HEADERS>"
        );
    }

    #[test]
    fn credential_headers_are_known_by_name_segment_or_value_shape() {
        for (name, value) in [
            ("x-api-key", "plain-value"),
            ("X-Portkey-Api-Key", "plain-value"),
            ("helicone-auth", "plain-value"),
            ("cf-aig-authorization", "plain-value"),
            ("Ocp-Apim-Subscription-Key", "plain-value"),
            ("x_session_token", "plain-value"),
            ("cookie", "a=b"),
            ("x-trace", "Bearer abc"),
            ("x-trace", "basic dXNlcjpwYXNz"),
            ("x-trace", &format!("sk-ant-{}", "a".repeat(24))),
        ] {
            assert!(is_credential_header(name, value), "{name}: {value}");
        }
        for (name, value) in [
            ("x-portkey-provider", "anthropic"),
            ("x-portkey-config", "pc-abc123"),
            ("monkey-business", "plain-value"),
            ("x-request-tag", "team-a"),
            ("x-trace", "bearer"),
        ] {
            assert!(!is_credential_header(name, value), "{name}: {value}");
        }
    }

    #[test]
    fn more_credentials_extend_a_set_only_with_values_it_lacks() {
        let secrets = KnownSecrets::from_vars([("DEPLOY_TOKEN", "deploy-0001")]);
        let mut credentials = Credentials::new();
        credentials.add("ANTHROPIC_AUTH_TOKEN", "deploy-0001");
        assert!(secrets.with_more(&credentials).is_none());
        credentials.add("ANTHROPIC_API_KEY", "api-key-0002");
        let more = secrets.with_more(&credentials).unwrap();
        assert_eq!(more.names(), ["ANTHROPIC_API_KEY", "DEPLOY_TOKEN"]);
        assert_eq!(
            more.redact_values("deploy-0001 api-key-0002"),
            "<redacted:DEPLOY_TOKEN> <redacted:ANTHROPIC_API_KEY>"
        );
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
