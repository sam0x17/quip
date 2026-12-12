//! The upstream 1.8 model resolution for `--model` and `--provider`, ported from
//! `model-resolver.js` over a daemon's [`ChatModel`] catalog.
//!
//! A reference resolves in this order: an exact id (case-insensitive), then a
//! `provider/id` hint for a known provider, longest first, then a substring of
//! an id or name, preferring aliases and then the greatest id. A trailing
//! `:<level>` names a thinking level. An external model also matches its
//! label exactly, alone or after its provider: `claude-opus-5-5` and
//! `Claude/claude-opus-5-5` name `claude/claude-opus-5-5` (EP §6.1). Every configured model counts as usable,
//! so the daemon's catalog never needs credentials to choose between
//! providers.
//!
//! Quip differs from upstream in three messages. A reference that matches no model
//! is an error even for a known provider, because the daemon routes only the
//! models it configured; upstream would build a custom model with that id. An
//! ambiguity names the candidates without the upstream sentence about which providers
//! are authenticated. An empty catalog points to `quip setup`.
//!
//! [`resolve_scope`] resolves the `--models` patterns over the same catalog,
//! with globs besides these references.

use quip_types::{ChatModel, ThinkingLevel, fuzzy::is_js_whitespace};
use std::cmp::Ordering;

/// How a trailing `:<suffix>` is read when the whole text is not a model.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Suffix {
    /// No suffix is split off.
    None,
    /// An invalid level is dropped with a warning, as `--models` does.
    Lenient,
    /// An invalid level stays part of the id, so the lookup fails, as
    /// `--model` does.
    Strict,
}

/// One lookup, as the upstream `resolveModelReference` request.
#[derive(Clone, Copy, Debug)]
pub struct Reference<'a> {
    pub text: &'a str,
    /// Searches only this provider's models. Compared case-insensitively.
    pub provider: Option<&'a str>,
    pub suffix: Suffix,
    pub fuzzy: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Status<'m> {
    Resolved(&'m ChatModel),
    /// The same text names models of more than one provider.
    Ambiguous(Vec<&'m ChatModel>),
    NotFound,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Resolution<'m> {
    pub status: Status<'m>,
    /// The level from a valid `:<level>` suffix.
    pub thinking: Option<ThinkingLevel>,
    /// Set when a lenient suffix was not a level.
    pub warning: Option<String>,
}

impl Resolution<'_> {
    fn not_found() -> Self {
        Self {
            status: Status::NotFound,
            thinking: None,
            warning: None,
        }
    }
}

/// A model chosen by `--model`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CliModel<'m> {
    pub model: &'m ChatModel,
    /// The level from a `--model <pattern>:<level>` suffix, which an explicit
    /// `--thinking` overrides.
    pub thinking: Option<ThinkingLevel>,
    pub warning: Option<String>,
}

/// Quip's replacement for the upstream empty-catalog guidance.
pub const NO_MODELS: &str = "No models available. Run quip setup to configure a model.";

/// Resolves `--provider` and `--model`, as the upstream `resolveCliModel`. Without a
/// model, or with an empty one, nothing is chosen. Errors are the upstream
/// diagnostics without the `Error: ` prefix.
pub fn resolve_cli_model<'m>(
    provider: Option<&str>,
    model: Option<&str>,
    models: &'m [ChatModel],
) -> Result<Option<CliModel<'m>>, String> {
    let Some(text) = model.filter(|text| !text.is_empty()) else {
        return Ok(None);
    };
    if models.is_empty() {
        return Err(NO_MODELS.into());
    }
    let provider = match provider.filter(|provider| !provider.is_empty()) {
        None => None,
        Some(requested) => {
            let requested_lower = requested.to_lowercase();
            let Some(found) = models
                .iter()
                .find(|model| model.provider.to_lowercase() == requested_lower)
            else {
                return Err(format!(
                    "Unknown provider \"{requested}\". Use --list-models to see available providers/models."
                ));
            };
            Some(found.provider.as_str())
        }
    };
    let resolution = resolve_model_reference(
        Reference {
            text,
            provider,
            suffix: Suffix::Strict,
            fuzzy: true,
        },
        models,
    );
    match resolution.status {
        Status::Resolved(model) => Ok(Some(CliModel {
            model,
            thinking: resolution.thinking,
            warning: resolution.warning,
        })),
        Status::Ambiguous(candidates) => {
            let mut names: Vec<String> = candidates
                .iter()
                .map(|model| format!("{}/{}", model.provider, model.label()))
                .collect();
            names.sort_by(|a, b| locale_compare(a, b));
            Err(format!(
                "Model \"{text}\" is ambiguous across providers: {}. Use --provider or provider/model.",
                names.join(", ")
            ))
        }
        Status::NotFound => Err(format!(
            "Model \"{text}\" not found. Use --list-models to see available models."
        )),
    }
}

/// Resolves one reference, as the upstream `resolveModelReference` without its
/// custom-model target.
pub fn resolve_model_reference<'m>(
    reference: Reference<'_>,
    models: &'m [ChatModel],
) -> Resolution<'m> {
    let text = reference.text.trim_matches(is_js_whitespace);
    if text.is_empty() {
        return Resolution::not_found();
    }
    let constraint = reference.provider.map(str::to_lowercase);
    let pool: Vec<&ChatModel> = models
        .iter()
        .filter(|model| {
            constraint
                .as_ref()
                .is_none_or(|provider| model.provider.to_lowercase() == *provider)
        })
        .collect();
    resolve_text(text, reference, &pool)
}

/// A model a `--models` pattern selected, with the level a `:<level>` suffix
/// gave it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ScopedModel<'m> {
    pub model: &'m ChatModel,
    pub thinking: Option<PiThinkingLevel>,
}

/// The models `--models` selected, in the order its patterns found them,
/// and the warnings the patterns gave.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Scope<'m> {
    /// Each model once, with the level of the pattern that found it first.
    pub models: Vec<ScopedModel<'m>>,
    /// Texts without the `Warning: ` prefix, in pattern order.
    pub warnings: Vec<String>,
}

/// Splits a `--models` value into its patterns: on commas, with each
/// pattern trimmed and empty ones dropped.
pub fn parse_scope(raw: &str) -> Vec<String> {
    raw.split(',')
        .map(|pattern| pattern.trim_matches(is_js_whitespace))
        .filter(|pattern| !pattern.is_empty())
        .map(str::to_owned)
        .collect()
}

/// Resolves the `--models` patterns to the models Ctrl+P cycles through.
///
/// A pattern with `*`, `?` or `[` is a glob, with an optional valid
/// `:<level>` suffix for every model it matches; an invalid suffix stays
/// part of the glob. It is first looked up as an exact reference, so an id
/// such as `bracketed-model[1m]` names itself. Otherwise it matches, without
/// case, either `provider/id` or the bare id, where `*` and `?` never cross a
/// `/` and `**` alone between slashes does; `[...]` is a class (`[!...]` or
/// `[^...]` negated, an unclosed `[` literal), `{a,b}` an alternation while
/// braces without a comma, such as `{}` or `{a}`, and a brace without its
/// partner are text, `\` an escape, a leading `!` negates the pattern and a
/// leading `#` makes it match nothing. Globs here do not have extended forms
/// such as `+(a|b)`, `{1..3}` or the shell's `{a},b}`, a `${a,b}` is an
/// alternation rather than text, braces and commas inside a class do not
/// form alternations, letters outside ASCII match only in their own case,
/// and a wildcard may match an id segment that starts with `.`.
///
/// Any other pattern resolves as `--model` does, but a suffix that is not a
/// level only warns and is dropped. A pattern naming the same id on several
/// providers adds all of them, with a warning. A pattern that matches
/// nothing warns.
pub fn resolve_scope<'m>(patterns: &[String], models: &'m [ChatModel]) -> Scope<'m> {
    let mut scope = Scope::default();
    for pattern in patterns {
        if pattern.contains(['*', '?', '[']) {
            let (glob, thinking) = match split_thinking_suffix(pattern) {
                Some((base, level)) => (base, Some(level)),
                None => (pattern.as_str(), None),
            };
            let exact = resolve_model_reference(
                Reference {
                    text: glob,
                    provider: None,
                    suffix: Suffix::None,
                    fuzzy: false,
                },
                models,
            );
            let matches = match exact.status {
                Status::Resolved(model) => vec![model],
                Status::Ambiguous(candidates) => {
                    scope.warnings.push(ambiguous_pattern(pattern, &candidates));
                    candidates
                }
                Status::NotFound => {
                    let glob = ScopeGlob::new(glob);
                    models
                        .iter()
                        .filter(|model| {
                            glob.is_match(&format!("{}/{}", model.provider, model.id))
                                || glob.is_match(&model.id)
                        })
                        .collect()
                }
            };
            if matches.is_empty() {
                scope.warnings.push(no_match(pattern));
            }
            for model in matches {
                scope.add(model, thinking);
            }
            continue;
        }
        let resolution = resolve_model_reference(
            Reference {
                text: pattern,
                provider: None,
                suffix: Suffix::Lenient,
                fuzzy: true,
            },
            models,
        );
        let (matches, ambiguous) = match resolution.status {
            Status::NotFound => {
                scope.warnings.push(no_match(pattern));
                continue;
            }
            Status::Resolved(model) => (vec![model], false),
            Status::Ambiguous(candidates) => (candidates, true),
        };
        scope.warnings.extend(resolution.warning);
        if ambiguous {
            scope.warnings.push(ambiguous_pattern(pattern, &matches));
        }
        for model in matches {
            scope.add(model, resolution.thinking);
        }
    }
    scope
}

impl<'m> Scope<'m> {
    fn add(&mut self, model: &'m ChatModel, thinking: Option<PiThinkingLevel>) {
        if !self
            .models
            .iter()
            .any(|scoped| scoped.model.provider == model.provider && scoped.model.id == model.id)
        {
            self.models.push(ScopedModel { model, thinking });
        }
    }
}

fn no_match(pattern: &str) -> String {
    format!("No models match pattern \"{pattern}\"")
}

fn ambiguous_pattern(pattern: &str, candidates: &[&ChatModel]) -> String {
    let mut providers: Vec<&str> = Vec::new();
    for model in candidates {
        if !providers.contains(&model.provider.as_str()) {
            providers.push(&model.provider);
        }
    }
    providers.sort_by(|a, b| locale_compare(a, b));
    format!(
        "Pattern \"{pattern}\" matches several providers: {}. Use provider/id to choose one.",
        providers.join(", ")
    )
}

/// One `--models` glob, as [`resolve_scope`] describes it.
enum ScopeGlob {
    /// A leading `#`.
    Comment,
    Pattern {
        /// `None` for a glob that cannot be compiled, such as one with a
        /// reversed range, which matches nothing.
        matcher: Option<globset::GlobMatcher>,
        /// An odd number of leading `!`.
        negated: bool,
    },
}

impl ScopeGlob {
    fn new(glob: &str) -> Self {
        if glob.starts_with('#') {
            return Self::Comment;
        }
        let rest = glob.trim_start_matches('!');
        let negated = (glob.len() - rest.len()) % 2 == 1;
        let rest = literal_braces(rest);
        let matcher = globset::GlobBuilder::new(&rest)
            .case_insensitive(true)
            .literal_separator(true)
            .backslash_escape(true)
            .empty_alternates(true)
            .allow_unclosed_class(true)
            .build()
            .ok()
            .map(|glob| glob.compile_matcher());
        Self::Pattern { matcher, negated }
    }

    fn is_match(&self, text: &str) -> bool {
        match self {
            Self::Comment => false,
            Self::Pattern { matcher, negated } => {
                matcher
                    .as_ref()
                    .is_some_and(|matcher| matcher.is_match(text))
                    != *negated
            }
        }
    }
}

/// Escapes the braces that the reference's brace expansion keeps as text
/// but globset would read as an alternation: a pair whose top level has no
/// comma, such as `{}` or `{a}`, and a brace without its partner. Escaped
/// characters and character classes are skipped as globset reads them, so
/// no escape lands inside a class and the braces left are balanced
/// alternations.
fn literal_braces(glob: &str) -> String {
    let chars: Vec<char> = glob.chars().collect();
    let mut literal = vec![false; chars.len()];
    // Each open brace, and whether its top level has a comma yet.
    let mut open: Vec<(usize, bool)> = Vec::new();
    // Once a class is unclosed, globset reads no later `[` as a class.
    let mut classes = true;
    let mut index = 0;
    while index < chars.len() {
        match chars[index] {
            '\\' => index += 1,
            '[' if classes => match class_end(&chars, index) {
                Some(end) => index = end,
                None => classes = false,
            },
            '{' => open.push((index, false)),
            ',' => {
                if let Some((_, comma)) = open.last_mut() {
                    *comma = true;
                }
            }
            '}' => match open.pop() {
                Some((_, true)) => {}
                Some((start, false)) => {
                    literal[start] = true;
                    literal[index] = true;
                }
                None => literal[index] = true,
            },
            _ => {}
        }
        index += 1;
    }
    for (start, _) in open {
        literal[start] = true;
    }
    let mut escaped = String::with_capacity(glob.len() + 2);
    for (c, literal) in chars.into_iter().zip(literal) {
        if literal {
            escaped.push('\\');
        }
        escaped.push(c);
    }
    escaped
}

/// The index of the `]` that closes the class the `[` at `open` starts, as
/// globset reads it: a `]` right after the opening (and its `!` or `^`) is a
/// member, and so is a POSIX class such as `[:alpha:]`. `None` when the
/// class is unclosed.
fn class_end(chars: &[char], open: usize) -> Option<usize> {
    let mut index = open + 1;
    if matches!(chars.get(index), Some('!' | '^')) {
        index += 1;
    }
    let mut first = true;
    let mut in_range = false;
    while let Some(&c) = chars.get(index) {
        match c {
            ']' if !first => return Some(index),
            '-' if !first => in_range = !in_range,
            '[' if !in_range && chars.get(index + 1) == Some(&':') => {
                if let Some(end) = posix_class_end(chars, index + 1) {
                    index = end;
                }
            }
            _ => in_range = false,
        }
        first = false;
        index += 1;
    }
    None
}

/// The index of the `]` that ends a POSIX class name of at most eight
/// lowercase letters after the `:` at `colon`, as globset reads it.
fn posix_class_end(chars: &[char], colon: usize) -> Option<usize> {
    let mut index = colon + 1;
    let mut length = 0;
    loop {
        match *chars.get(index)? {
            ':' if chars.get(index + 1) == Some(&']') => return Some(index + 1),
            c if c.is_ascii_lowercase() && length < 8 => length += 1,
            _ => return None,
        }
        index += 1;
    }
}

fn resolve_text<'m>(text: &str, request: Reference<'_>, pool: &[&'m ChatModel]) -> Resolution<'m> {
    if let Some(status) = select_reference(text, pool, request.fuzzy) {
        return Resolution {
            status,
            thinking: None,
            warning: None,
        };
    }
    if request.fuzzy
        && let Some(status) = select_fuzzy(fuzzy_matches(text, pool))
    {
        return Resolution {
            status,
            thinking: None,
            warning: None,
        };
    }
    if request.suffix == Suffix::None {
        return Resolution::not_found();
    }
    if let Some((base, level)) = split_thinking_suffix(text) {
        let inner = resolve_text(base, request, pool);
        if inner.status == Status::NotFound {
            return inner;
        }
        // A warning from deeper inside means the level there was invalid.
        let thinking = inner.warning.is_none().then_some(level);
        return Resolution { thinking, ..inner };
    }
    // A strict suffix stays part of the id, so the lookup fails rather than
    // resolving a different model.
    if request.suffix == Suffix::Strict {
        return Resolution::not_found();
    }
    let Some(colon) = text.rfind(':') else {
        return Resolution::not_found();
    };
    let inner = resolve_text(&text[..colon], request, pool);
    if inner.status == Status::NotFound {
        return inner;
    }
    Resolution {
        thinking: None,
        warning: Some(format!(
            "Invalid thinking level \"{}\" in pattern \"{text}\". Using default instead.",
            &text[colon + 1..]
        )),
        ..inner
    }
}

fn split_thinking_suffix(text: &str) -> Option<(&str, ThinkingLevel)> {
    let colon = text.rfind(':')?;
    let level = ThinkingLevel::parse(&text[colon + 1..])?;
    Some((&text[..colon], level))
}

/// The longest known provider that prefixes `text` before a `/`, with the
/// trimmed rest. Provider names may contain `/` themselves. Offsets are
/// UTF-16 code units.
fn split_provider_prefix<'m>(text: &str, pool: &[&'m ChatModel]) -> Option<(&'m str, String)> {
    let lower: Vec<u16> = text.to_lowercase().encode_utf16().collect();
    let original: Vec<u16> = text.encode_utf16().collect();
    let mut best: Option<(&'m str, String)> = None;
    for model in pool {
        let provider = model.provider.as_str();
        let prefix: Vec<u16> = provider
            .trim_matches(is_js_whitespace)
            .to_lowercase()
            .encode_utf16()
            .collect();
        let length = provider.encode_utf16().count();
        if prefix.is_empty()
            || best
                .as_ref()
                .is_some_and(|(best, _)| best.encode_utf16().count() >= length)
        {
            continue;
        }
        let Some(slash) = lower
            .get(prefix.len()..)
            .and_then(|rest| rest.iter().position(|&unit| unit == u16::from(b'/')))
            .map(|offset| prefix.len() + offset)
        else {
            continue;
        };
        if js_trim_units(&lower[..slash]) != prefix.as_slice() {
            continue;
        }
        let rest = original.get(slash + 1..).unwrap_or_default();
        let model_text = String::from_utf16_lossy(js_trim_units(rest));
        if !model_text.is_empty() {
            best = Some((provider, model_text));
        }
    }
    best
}

fn js_trim_units(units: &[u16]) -> &[u16] {
    let space = |unit: &u16| char::from_u32(u32::from(*unit)).is_some_and(is_js_whitespace);
    let start = units
        .iter()
        .position(|unit| !space(unit))
        .unwrap_or(units.len());
    let end = units
        .iter()
        .rposition(|unit| !space(unit))
        .map_or(start, |end| end + 1);
    &units[start..end]
}

/// Whether `lower`, in lower case, is the model's id or its label.
fn names_exactly(model: &ChatModel, lower: &str) -> bool {
    model.id.to_lowercase() == lower
        || model
            .display_id
            .as_deref()
            .is_some_and(|label| label.to_lowercase() == lower)
}

/// An exact id or label, or a `provider/rest` hint. The rest may also be a
/// whole id on another provider, such as a gateway's `zai/glm-5`; with every
/// provider usable, the named provider wins.
fn select_reference<'m>(text: &str, pool: &[&'m ChatModel], fuzzy: bool) -> Option<Status<'m>> {
    let lower = text.to_lowercase();
    let raw: Vec<&'m ChatModel> = pool
        .iter()
        .copied()
        .filter(|model| names_exactly(model, &lower))
        .collect();
    let named = split_provider_prefix(text, pool).and_then(|(provider, model_text)| {
        let provider_models: Vec<&'m ChatModel> = pool
            .iter()
            .copied()
            .filter(|model| model.provider == provider)
            .collect();
        let lower_model_text = model_text.to_lowercase();
        // The provider's own literal id beats its fuzzy matches.
        provider_models
            .iter()
            .copied()
            .find(|model| names_exactly(model, &lower_model_text))
            .or_else(|| raw.iter().copied().find(|model| model.provider == provider))
            .or_else(|| {
                fuzzy
                    .then(|| best_fuzzy_match(&fuzzy_matches(&model_text, &provider_models)))
                    .flatten()
            })
    });
    let others: Vec<&'m ChatModel> = raw
        .iter()
        .copied()
        .filter(|model| !named.is_some_and(|named| std::ptr::eq(named, *model)))
        .collect();
    let candidates: Vec<&'m ChatModel> = named.into_iter().chain(others.iter().copied()).collect();
    let first = *candidates.first()?;
    if single_provider(&candidates) {
        return Some(Status::Resolved(first));
    }
    if let Some(named) = named {
        return Some(Status::Resolved(named));
    }
    if let [only] = others[..] {
        return Some(Status::Resolved(only));
    }
    Some(Status::Ambiguous(candidates))
}

fn fuzzy_matches<'m>(text: &str, models: &[&'m ChatModel]) -> Vec<&'m ChatModel> {
    let lower = text.to_lowercase();
    models
        .iter()
        .copied()
        .filter(|model| {
            model.id.to_lowercase().contains(&lower) || model.name.to_lowercase().contains(&lower)
        })
        .collect()
}

fn select_fuzzy(matches: Vec<&ChatModel>) -> Option<Status<'_>> {
    let best = best_fuzzy_match(&matches)?;
    // The same id on several providers would otherwise be decided by
    // catalog order.
    let tied: Vec<&ChatModel> = matches
        .into_iter()
        .filter(|model| model.id == best.id)
        .collect();
    Some(if single_provider(&tied) {
        Status::Resolved(best)
    } else {
        Status::Ambiguous(tied)
    })
}

/// Aliases first, such as `claude-sonnet-5-5` over
/// `claude-sonnet-5-5-20261001`, then the greatest id, the earliest on ties.
fn best_fuzzy_match<'m>(matches: &[&'m ChatModel]) -> Option<&'m ChatModel> {
    let aliases: Vec<&'m ChatModel> = matches
        .iter()
        .copied()
        .filter(|model| is_alias(&model.id))
        .collect();
    let pool = if aliases.is_empty() {
        matches
    } else {
        &aliases[..]
    };
    pool.iter().copied().reduce(|best, model| {
        if locale_compare(&model.id, &best.id) == Ordering::Greater {
            model
        } else {
            best
        }
    })
}

/// The upstream `id.endsWith("-latest") || !/-\d{8}$/.test(id)`.
fn is_alias(id: &str) -> bool {
    if id.ends_with("-latest") {
        return true;
    }
    let bytes = id.as_bytes();
    !(bytes.len() >= 9
        && bytes[bytes.len() - 9] == b'-'
        && bytes[bytes.len() - 8..].iter().all(u8::is_ascii_digit))
}

fn single_provider(models: &[&ChatModel]) -> bool {
    models
        .windows(2)
        .all(|pair| pair[0].provider == pair[1].provider)
}

/// JavaScript's `a.localeCompare(b)` under the root collation, which upstream uses
/// to order ids and providers. It is exact for ASCII and the C1 controls:
/// letters compare without case first, and whitespace and punctuation sort
/// before digits in ICU's order (tab, line feed, vertical tab, form feed,
/// carriage return, next line, then `` _-,;:!?.'"()[]{}@*/\&#%`^+<=>|~$``),
/// so `a_b` precedes `a-b` and both precede `ab`. Only then does lowercase
/// precede uppercase, position by position. The other control characters
/// are ignored. Other characters sort after ASCII by code point, which
/// approximates ICU's order.
pub fn locale_compare(a: &str, b: &str) -> Ordering {
    let keys = |text: &str| -> Vec<(u32, bool)> {
        text.chars()
            .filter_map(|c| primary_weight(c).map(|weight| (weight, c.is_ascii_uppercase())))
            .collect()
    };
    let (a, b) = (keys(a), keys(b));
    a.iter()
        .map(|key| key.0)
        .cmp(b.iter().map(|key| key.0))
        .then_with(|| a.iter().map(|key| key.1).cmp(b.iter().map(|key| key.1)))
}

/// `None` for a character the collation ignores.
fn primary_weight(c: char) -> Option<u32> {
    const VARIABLE: &str = "\t\n\u{b}\u{c}\r\u{85} _-,;:!?.'\"()[]{}@*/\\&#%`^+<=>|~$";
    if let Some(index) = VARIABLE.chars().position(|variable| variable == c) {
        return Some(index as u32);
    }
    if c.is_control() {
        return None;
    }
    let base = VARIABLE.chars().count() as u32;
    Some(match c {
        '0'..='9' => base + (c as u32 - '0' as u32),
        'a'..='z' | 'A'..='Z' => base + 10 + (c.to_ascii_lowercase() as u32 - 'a' as u32),
        _ => 0x100 + c as u32,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn model(provider: &str, id: &str) -> ChatModel {
        ChatModel {
            id: id.into(),
            name: id.into(),
            provider: provider.into(),
            ..ChatModel::default()
        }
    }

    #[test]
    fn external_models_match_their_label_alone_or_after_their_provider() {
        let claude = ChatModel {
            display_id: Some("claude-opus-5-5".into()),
            ..model("Claude", "claude/claude-opus-5-5")
        };
        let models = [model("oMLX", "qwen4"), claude];
        for text in [
            "claude/claude-opus-5-5",
            "claude-opus-5-5",
            "Claude/claude-opus-5-5",
            "CLAUDE-OPUS-5-5",
            "opus",
        ] {
            let found = resolve_cli_model(None, Some(text), &models)
                .unwrap()
                .unwrap();
            assert_eq!(found.model.id, "claude/claude-opus-5-5", "{text}");
        }
        let found = resolve_cli_model(Some("claude"), Some("claude-opus-5-5:high"), &models)
            .unwrap()
            .unwrap();
        assert_eq!(found.model.id, "claude/claude-opus-5-5");
        assert_eq!(found.thinking, Some(ThinkingLevel::High));
        assert_eq!(
            resolve_cli_model(Some("claude"), Some("qwen4"), &models).unwrap_err(),
            "Model \"qwen4\" not found. Use --list-models to see available models."
        );
        // The same label on two providers names both by label.
        let twin = ChatModel {
            display_id: Some("claude-opus-5-5".into()),
            ..model("Gateway", "gateway/claude-opus-5-5")
        };
        let models = [models[1].clone(), twin];
        assert_eq!(
            resolve_cli_model(None, Some("claude-opus-5-5"), &models).unwrap_err(),
            "Model \"claude-opus-5-5\" is ambiguous across providers: Claude/claude-opus-5-5, \
             Gateway/claude-opus-5-5. Use --provider or provider/model."
        );
    }

    #[test]
    fn aliases_are_ids_without_an_eight_digit_date() {
        assert!(is_alias("claude-sonnet-5-5"));
        assert!(is_alias("claude-haiku-5-5-latest"));
        assert!(is_alias("model-2026101"));
        assert!(is_alias("model20261001"));
        assert!(!is_alias("claude-sonnet-5-5-20261001"));
        assert!(!is_alias("-20261001"));
    }

    #[test]
    fn provider_prefixes_prefer_the_longest_known_provider() {
        let models = [model("gateway/eu", "x"), model("gateway", "x")];
        let pool: Vec<&ChatModel> = models.iter().collect();
        assert_eq!(
            split_provider_prefix("Gateway/EU / model ", &pool),
            Some(("gateway/eu", "model".into()))
        );
        assert_eq!(
            split_provider_prefix("gateway/model", &pool),
            Some(("gateway", "model".into()))
        );
        assert_eq!(split_provider_prefix("gateway/ ", &pool), None);
        assert_eq!(split_provider_prefix("other/model", &pool), None);
        // Lowercasing that changes the length never slices inside a character.
        assert_eq!(split_provider_prefix("\u{130}/x", &pool), None);
    }

    /// Braces the reference keeps as text are escaped for globset, and
    /// nothing is escaped inside a class or after a backslash.
    #[test]
    fn braces_without_a_comma_or_a_partner_are_text() {
        for (glob, expected) in [
            (r"{}*", r"\{\}*"),
            (r"{a}", r"\{a\}"),
            (r"x{}{a,b}", r"x\{\}{a,b}"),
            (r"{a,b}", r"{a,b}"),
            (r"{,primary}*", r"{,primary}*"),
            (r"{a,{}}*", r"{a,\{\}}*"),
            (r"{a{b,c}}", r"\{a{b,c}\}"),
            (r"{a,b{c}}", r"{a,b\{c\}}"),
            (r"{{y,z}", r"\{{y,z}"),
            (r"{p,{q}", r"\{p,\{q\}"),
            (r"{}}*", r"\{\}\}*"),
            (r"a},b", r"a\},b"),
            (r"\{}*", r"\{\}*"),
            (r"\{a,b\}", r"\{a,b\}"),
            // Classes, including a leading `]`, a negation and a POSIX
            // class, keep their braces and commas as members.
            (r"[{}]*", r"[{}]*"),
            (r"[]{}]", r"[]{}]"),
            (r"[!}]{x}", r"[!}]\{x\}"),
            (r"[[:alpha:]{]{a}", r"[[:alpha:]{]\{a\}"),
            (r"{a[,]b}", r"\{a[,]b\}"),
            (r"{a[}]b,c}", r"{a[}]b,c}"),
            // An unclosed class is a literal `[`, and its `]` member too.
            (r"[{a}", r"[\{a\}"),
            (r"[]{a}", r"[]\{a\}"),
            (r"[[:alpha:]{a}", r"[[:alpha:]\{a\}"),
        ] {
            assert_eq!(literal_braces(glob), expected, "{glob}");
            let rest = literal_braces(glob);
            assert!(
                globset::GlobBuilder::new(&rest)
                    .backslash_escape(true)
                    .empty_alternates(true)
                    .allow_unclosed_class(true)
                    .build()
                    .is_ok(),
                "{glob} -> {rest}"
            );
        }
        let glob = ScopeGlob::new("{}*");
        assert!(glob.is_match("{}x"));
        assert!(!glob.is_match("anything"));
        let glob = ScopeGlob::new("tagged{beta}*");
        assert!(glob.is_match("TAGGED{beta}-1"));
        assert!(!glob.is_match("taggedbeta"));
    }
}
