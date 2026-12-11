//! Parsing and argument substitution for upstream-compatible Markdown prompt templates.
//! The upstream license accompanies this module in `UPSTREAM-LICENSE`.

use regex::{Captures, Regex};
use std::{collections::HashMap, sync::LazyLock};
use yaml_rust2::{
    YamlLoader,
    parser::{Event, Parser},
};

pub(super) const MAX_TEMPLATE_BYTES: usize = 256 * 1024;
const MAX_FRONTMATTER_BYTES: usize = 16 * 1024;
const MAX_EXPANSION_BYTES: usize = 4 * 1024 * 1024;

pub(super) fn parse(raw: &str) -> Result<(String, Option<String>, String), &'static str> {
    if raw.len() > MAX_TEMPLATE_BYTES {
        return Err("prompt template exceeds 256 KiB");
    }
    let text = raw
        .strip_prefix('\u{feff}')
        .unwrap_or(raw)
        .replace("\r\n", "\n")
        .replace('\r', "\n");
    let mut body = text.as_str();
    let mut description = None;
    let mut hint = None;
    if let Some((header, rest)) = text
        .strip_prefix("---")
        .and_then(|text| text.split_once("\n---"))
    {
        // The parser consumes the character following the opening dashes, normally a newline.
        let mut header_chars = header.chars();
        header_chars.next();
        let yaml = header_chars.as_str();
        (description, hint) = frontmatter(yaml)?;
        body = rest.trim_matches(js_whitespace);
    }
    let description = description.unwrap_or_else(|| {
        let line = body
            .split('\n')
            .find(|line| !line.trim_matches(js_whitespace).is_empty())
            .unwrap_or("");
        // The 60-character preview counts UTF-16 code units.
        let mut units = line.encode_utf16();
        let mut preview = String::from_utf16_lossy(&units.by_ref().take(60).collect::<Vec<_>>());
        if units.next().is_some() {
            preview.push_str("...");
        }
        preview
    });
    Ok((description, hint, body.to_owned()))
}

fn frontmatter(header: &str) -> Result<(Option<String>, Option<String>), &'static str> {
    const INVALID: &str = "invalid prompt template YAML frontmatter";
    if header.len() > MAX_FRONTMATTER_BYTES {
        return Err("prompt template frontmatter exceeds 16 KiB");
    }
    // The YAML loader recursively materializes aliases. Check their expanded
    // size and nesting with the iterative event parser before building the tree.
    #[derive(Clone, Copy)]
    struct Size {
        bytes: usize,
        depth: usize,
    }
    let mut scopes = Vec::<(usize, Size)>::new();
    let mut anchors = HashMap::<usize, Size>::new();
    let mut parser = Parser::new_from_str(header);
    loop {
        let (event, _) = parser.next_token().map_err(|_| INVALID)?;
        let (anchor, size) = match event {
            Event::StreamEnd => break,
            Event::SequenceStart(id, _) | Event::MappingStart(id, _) => {
                if scopes.len() >= 32 {
                    return Err("prompt template frontmatter nesting exceeds 32 levels");
                }
                scopes.push((
                    id,
                    Size {
                        bytes: 64,
                        depth: 1,
                    },
                ));
                continue;
            }
            Event::SequenceEnd | Event::MappingEnd => scopes.pop().ok_or(INVALID)?,
            Event::Scalar(value, _, id, _) => (
                id,
                Size {
                    bytes: 64 + value.len(),
                    depth: 1,
                },
            ),
            Event::Alias(id) => (0, *anchors.get(&id).ok_or(INVALID)?),
            _ => continue,
        };
        if anchor != 0 {
            anchors.insert(anchor, size);
        }
        if let Some((_, parent)) = scopes.last_mut() {
            parent.bytes += size.bytes;
            parent.depth = parent.depth.max(1 + size.depth);
            if parent.bytes > MAX_TEMPLATE_BYTES || parent.depth > 32 {
                return Err("expanded prompt template frontmatter exceeds its limit");
            }
        }
    }
    let docs = YamlLoader::load_from_str(header).map_err(|_| INVALID)?;
    let doc = match docs.as_slice() {
        [] => return Ok((None, None)),
        [doc] => doc,
        _ => return Err(INVALID),
    };
    let string = |key: &str| {
        doc[key]
            .as_str()
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
    };
    Ok((string("description"), string("argument-hint")))
}

pub(super) fn expand(body: &str, raw_args: &str, max_bytes: usize) -> Result<String, &'static str> {
    if body.len() > MAX_TEMPLATE_BYTES || raw_args.len() > MAX_EXPANSION_BYTES {
        return Err("prompt template input exceeds its byte limit");
    }
    let args = Arguments::parse(raw_args);
    let limit = max_bytes.min(MAX_EXPANSION_BYTES);
    let mut result = String::new();
    let mut append = |text: &str| {
        if text.len() > limit - result.len() {
            return Err("expanded prompt template exceeds its byte limit");
        }
        result.push_str(text);
        Ok(())
    };
    static BRACED: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(
        r"\$\{(?<target>[0-9]+|ARGUMENTS|@):-(?<default>[^}]*)\}|\$\{@:(?<start>[0-9]+)(?::(?<length>[0-9]+))?\}|\$(?<simple>ARGUMENTS|@|[0-9]+)"
    ).expect("valid template placeholder pattern")
    });
    static SIMPLE: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"\$(?<simple>ARGUMENTS|@|[0-9]+)").expect("valid simple placeholder pattern")
    });
    // After the last closing brace, an unterminated default can never match.
    // Repeated simple replacements there must not rescan for its missing end.
    let (braced, simple) = body.split_at(body.rfind('}').map_or(0, |index| index + 1));
    for (text, pattern) in [(braced, &*BRACED), (simple, &*SIMPLE)] {
        let mut end = 0;
        for captures in pattern.captures_iter(text) {
            let placeholder = captures.get(0).expect("complete match");
            append(&text[end..placeholder.start()])?;
            append(args.replacement(&captures))?;
            end = placeholder.end();
        }
        append(&text[end..])?;
    }
    Ok(result)
}

pub(super) fn js_whitespace(c: char) -> bool {
    (c.is_whitespace() && c != '\u{0085}') || c == '\u{feff}'
}

// Keep the all-argument string and token boundaries once. Every positional
// substitution and slice then borrows directly from it, including empty args.
struct Arguments {
    joined: String,
    offsets: Vec<usize>,
}

impl Arguments {
    fn parse(mut rest: &str) -> Self {
        let mut args = Self {
            joined: String::new(),
            offsets: Vec::new(),
        };
        loop {
            rest = rest.trim_start_matches(js_whitespace);
            if rest.is_empty() {
                return args;
            }
            if !args.offsets.is_empty() {
                args.joined.push(' ');
            }
            args.offsets.push(args.joined.len());
            if let Some(quote @ ('\'' | '"')) = rest.chars().next() {
                let quoted = &rest[1..];
                // A missing closing quote makes the opening quote literal. Once
                // this search fails, no later token could begin with this quote.
                if let Some((end, _)) = quoted
                    .match_indices(quote)
                    .find(|(i, _)| *i == 0 || quoted.as_bytes()[i - 1] != b'\\')
                {
                    let escape = if quote == '"' { "\\\"" } else { "\\'" };
                    args.joined
                        .push_str(&quoted[..end].replace(escape, &quote.to_string()));
                    rest = &quoted[end + 1..];
                }
            }
            let end = rest.find(js_whitespace).unwrap_or(rest.len());
            args.joined.push_str(&rest[..end]);
            rest = &rest[end..];
        }
    }

    fn slice(&self, start: usize, length: usize) -> &str {
        let Some(&first) = self.offsets.get(start) else {
            return "";
        };
        if length == 0 {
            return "";
        }
        let end = self
            .offsets
            .get(start.saturating_add(length))
            .map_or(self.joined.len(), |next| next - 1);
        &self.joined[first..end]
    }

    fn value(&self, target: &str) -> &str {
        match target {
            "ARGUMENTS" | "@" => &self.joined,
            number => number
                .parse::<usize>()
                .ok()
                .and_then(|n| n.checked_sub(1))
                .map_or("", |index| self.slice(index, 1)),
        }
    }

    fn replacement<'a>(&'a self, captures: &Captures<'a>) -> &'a str {
        if let Some(simple) = captures.name("simple") {
            return self.value(simple.as_str());
        }
        if let Some(target) = captures.name("target") {
            let value = self.value(target.as_str());
            if value.is_empty() {
                return captures
                    .name("default")
                    .expect("default placeholder")
                    .as_str();
            }
            return value;
        }
        let decimal = |digits: &str| digits.parse::<usize>().unwrap_or(usize::MAX);
        let start =
            decimal(captures.name("start").expect("slice placeholder").as_str()).saturating_sub(1);
        let length = captures
            .name("length")
            .map_or(usize::MAX, |digits| decimal(digits.as_str()));
        self.slice(start, length)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn expanded(body: &str, args: &str) -> String {
        expand(body, args, 4096).unwrap()
    }

    #[test]
    fn strips_bom_normalizes_crlf_and_parses_quoted_and_folded_yaml() {
        let raw = "\u{feff}---\r\ndescription: >-\r\n  Check the\r\n  current branch\r\nargument-hint: '[task: name]'\r\n---\r\n\r\n $1 \r\n";
        assert_eq!(
            parse(raw).unwrap(),
            (
                "Check the current branch".into(),
                Some("[task: name]".into()),
                "$1".into()
            )
        );
        assert_eq!(
            parse("\n  useful body\r\n").unwrap(),
            ("  useful body".into(), None, "\n  useful body\n".into())
        );
        assert_eq!(parse("---\nunclosed").unwrap().2, "---\nunclosed");
        assert_eq!(parse("---\n---\n plain ").unwrap().2, "plain");
        let line = format!("{}😀tail", "a".repeat(59));
        assert_eq!(parse(&line).unwrap().0, format!("{}�...", "a".repeat(59)));
        assert_eq!(
            parse("---\ndescription: 42\nargument-hint: false\n---\nBody").unwrap(),
            ("Body".into(), None, "Body".into())
        );
        assert_eq!(
            parse("---\ndescription: &d Details\nargument-hint: *d\n---\nBody")
                .unwrap()
                .1
                .as_deref(),
            Some("Details")
        );
    }

    #[test]
    fn rejects_malformed_yaml_duplicate_keys_and_excessive_nesting() {
        for header in ["description: [oops", "description: one\ndescription: two"] {
            assert!(parse(&format!("---\n{header}\n---\nbody")).is_err());
        }
        let nested = format!("v: {}0{}", "[".repeat(2000), "]".repeat(2000));
        assert!(parse(&format!("---\n{nested}\n---\nbody")).is_err());
        let mut aliases = String::from("level0: &a0 [item]\n");
        for level in 1..24 {
            aliases.push_str(&format!(
                "level{level}: &a{level} [*a{}, *a{}]\n",
                level - 1,
                level - 1
            ));
        }
        assert!(parse(&format!("---\n{aliases}---\nbody")).is_err());
    }

    #[test]
    fn expands_upstream_quoted_unquoted_and_unclosed_args_with_unicode_whitespace() {
        assert_eq!(
            expanded(
                "$1|$2|$3|$4|$5|$6",
                r#"'red blue' "" café"cake don't "say \"hi\"" "ends"#
            ),
            "red blue||café\"cake|don't|say \"hi\"|\"ends"
        );
        assert_eq!(
            expanded("$1|$2|$3", r#""a b"suffix "no end"#),
            "a bsuffix|\"no|end"
        );
        assert_eq!(
            expanded("$1|$2|$3", "x\u{feff}one\u{0085}two\u{2003}z"),
            "x|one\u{0085}two|z"
        );
        assert_eq!(expanded("$1|$2", "'dangling word"), "'dangling|word");
    }

    #[test]
    fn defaults_and_slices_preserve_empty_arguments_and_substitute_only_once() {
        let args = r#""" "$3" 雪"#;
        assert_eq!(
            expanded("$@|$ARGUMENTS|$1|$02|$0", args),
            " $3 雪| $3 雪||$3|"
        );
        assert_eq!(
            expanded(
                "${1:-$2}|${2:-$1}|${4:-$@}|${@:-none}|${ARGUMENTS:-none}",
                args
            ),
            "$2|$3|$@| $3 雪| $3 雪"
        );
        assert_eq!(
            expanded("${@:0:2}|${@:2}|${@:2:1}|${@:2:0}|${@:99:1}", args),
            " $3|$3 雪|$3||"
        );
        assert_eq!(
            expanded("${@:-all} ${0:-zero} ${ARGUMENTS:-none}", "\"\""),
            "all zero none"
        );
        assert_eq!(
            expanded("$$1:$ARGUMENTSx:${1}:${@:0:-1}:$-:${2:-oops $1", "x"),
            "$x:xx:${1}:${@:0:-1}:$-:${2:-oops x"
        );
        let huge = "9".repeat(300);
        assert_eq!(
            expanded(&format!("${huge}:${{@:{huge}}}:${{@:2:{huge}}}"), "a b c"),
            "::b c"
        );
    }

    #[test]
    fn checks_expanded_bytes_and_input_limits_before_returning_partial_content() {
        assert_eq!(expand("[$2]", "ignored 雪", 5).unwrap(), "[雪]");
        assert!(expand("[$2]", "ignored 雪", 4).is_err());
        assert!(
            expand(
                &"$@".repeat(50_000),
                &"a".repeat(100_000),
                MAX_EXPANSION_BYTES
            )
            .is_err()
        );
        assert!(expand("small", &"x".repeat(MAX_EXPANSION_BYTES + 1), 128).is_err());
        assert!(parse(&"x".repeat(MAX_TEMPLATE_BYTES + 1)).is_err());
        let malformed_tail = "${1:-$0".repeat(8192);
        assert_eq!(
            expand(&malformed_tail, "", MAX_EXPANSION_BYTES).unwrap(),
            "${1:-".repeat(8192)
        );
    }
}
