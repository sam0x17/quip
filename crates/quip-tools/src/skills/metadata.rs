use super::SkillError;
use std::{collections::BTreeSet, io::BufRead, ops::Range};
use yaml_rust2::{
    Yaml,
    parser::{Event, Parser, Tag},
    scanner::{ScanError, TScalarStyle},
};

/// The parser's text for a key without its `:`, which it notices only at
/// the next token.
const KEY_WITHOUT_COLON: &str = "simple key expect ':'";
/// The parser's text for a tab in the indentation of a line that continues
/// a plain value, which it reports where the value starts.
const TAB_IN_VALUE: &str = "while scanning a plain scalar, found a tab";
/// The parser's texts for a `[` or `{` value that does not parse: one that
/// never closes, which it notices at the end of the YAML or at a later line
/// such as the next key, or one with text after an item.
const FLOW_SEQUENCE: &str = "while parsing a flow sequence, expected ',' or ']'";
const FLOW_MAPPING: &str = "while parsing a flow mapping, did not find expected ',' or '}'";
/// The parser's text for a `:` on a later line than its key inside a `[` or
/// `{`, such as the next key's after a `[` that never closes.
const FLOW_COLON: &str = "illegal placement of ':' indicator";
/// The parser's text for a line inside a `[` or `{` that is not indented,
/// such as the next key's after a comment that follows a `[` that never
/// closes.
const FLOW_INDENT: &str = "invalid indentation in flow construct";
/// The reason for a `[` or `{` that never closes.
const UNCLOSED: &str = "a value starts with [ or { that never closes; quote the value";

#[derive(Debug)]
pub(super) struct Metadata {
    pub name: String,
    pub implicit_name: bool,
    pub description: String,
    pub disable_model_invocation: bool,
    pub external_companion: bool,
}

/// Only a direct key of the frontmatter's `metadata` mapping can mark a
/// companion. Nested collections count as one key or value, regardless of
/// how many events they contain.
enum MetadataSlot {
    Outside,
    Key,
    Destination,
    OtherValue,
}

impl MetadataSlot {
    fn item(&mut self, text: Option<&str>) -> bool {
        let companion =
            matches!(self, Self::Destination) && matches!(text, Some("claude" | "codex"));
        *self = match self {
            Self::Outside => Self::Outside,
            Self::Key if text == Some("quip-companion") => Self::Destination,
            Self::Key => Self::OtherValue,
            Self::Destination | Self::OtherValue => Self::Key,
        };
        companion
    }
}

/// A skill file's frontmatter as discovery reads it.
pub(super) struct Header {
    /// The file's bytes through the closing line, whose digest loading checks.
    pub source: Vec<u8>,
    /// The YAML between the opening and closing lines, without either: a
    /// closing `---` must not become a second YAML document, and indentation
    /// inside a scalar must retain its meaning.
    yaml: Range<usize>,
}

impl Header {
    pub fn yaml(&self) -> &[u8] {
        &self.source[self.yaml.clone()]
    }
}

/// Read up to the line that closes the frontmatter where the reference agent
/// 1.8.0's `extractFrontmatter` (`dist/utils/frontmatter.js`) closes it, so the
/// frontmatter [`body`](super::body) strips is the one discovery read.
///
/// After at most one byte order mark, the first line must be `---`, and only
/// whitespace may follow the dashes. The frontmatter ends at the next line
/// that starts with `---`, whatever follows the dashes there; a YAML `...`
/// line does not end it. A carriage return ends a line as a line feed does.
/// The reference agent also opens frontmatter on a first line such as `----`
/// or `--- # note`. Discovery refuses such a file, as it refuses some YAML
/// that the reference agent reads.
///
/// Stop at the closing line. Buffered filesystem reads may read ahead, but no
/// instruction body is parsed, retained, or included in the catalog.
pub(super) fn header(reader: &mut impl BufRead, limit: usize) -> Result<Header, SkillError> {
    let mut source = Vec::new();
    let count = line(reader, &mut source, limit)?;
    let text = utf8(&source)?;
    let yaml_start = after_lone_returns(text).next().unwrap_or(count);
    let first = &text[..yaml_start];
    // One mark is dropped. After a second, the text does not start with dashes.
    if first.strip_prefix('\u{feff}').unwrap_or(first).trim_end() != "---" {
        return Err(SkillError::Invalid("skill needs YAML frontmatter"));
    }
    let mut start = yaml_start;
    loop {
        if let Some(end) = closing_line(&source, start)? {
            return Ok(Header {
                yaml: yaml_start..end,
                source,
            });
        }
        start = source.len();
        if line(reader, &mut source, limit)? == 0 {
            return Err(SkillError::Invalid("skill frontmatter is unclosed"));
        }
    }
}

/// The first line from `start` on that starts with `---`: the line at
/// `start`, or one after a carriage return that is not part of a CRLF.
fn closing_line(source: &[u8], start: usize) -> Result<Option<usize>, SkillError> {
    let text = utf8(&source[start..])?;
    Ok(std::iter::once(0)
        .chain(after_lone_returns(text))
        .find(|&at| text[at..].starts_with("---"))
        .map(|at| start + at))
}

fn utf8(bytes: &[u8]) -> Result<&str, SkillError> {
    std::str::from_utf8(bytes).map_err(|_| SkillError::Invalid("skill frontmatter is not UTF-8"))
}

/// Where a line starts after each carriage return in `text` that is not part
/// of a CRLF, which is read as a line feed.
fn after_lone_returns(text: &str) -> impl Iterator<Item = usize> + '_ {
    let bytes = text.as_bytes();
    bytes.iter().enumerate().filter_map(move |(at, &byte)| {
        (byte == b'\r' && bytes.get(at + 1).is_some_and(|&next| next != b'\n')).then_some(at + 1)
    })
}

fn line(
    reader: &mut impl BufRead,
    source: &mut Vec<u8>,
    limit: usize,
) -> Result<usize, SkillError> {
    use std::io::Read;
    let remaining = limit.saturating_sub(source.len());
    let count = reader
        .take(remaining as u64 + 1)
        .read_until(b'\n', source)?;
    if count > remaining {
        return Err(SkillError::Limit(
            "skill frontmatter exceeds its byte limit",
        ));
    }
    Ok(count)
}

/// `fallback_name` names a skill whose frontmatter has no `name`; `None`
/// stands for a directory name that is not UTF-8.
pub(super) fn parse(yaml: &[u8], fallback_name: Option<&str>) -> Result<Metadata, SkillError> {
    let text = utf8(yaml)?;
    let mut parser = Parser::new_from_str(text);
    let mut depth = 0usize;
    let mut documents = 0usize;
    let mut root_seen = false;
    let mut keys = BTreeSet::new();
    let mut key: Option<String> = None;
    let mut name = None;
    let mut description = None;
    let mut disable_model_invocation = false;
    let mut metadata_slot = MetadataSlot::Outside;
    let mut external_companion = false;
    for _ in 0..16_384 {
        // Do not use Parser::load: that API recursively walks nested containers.
        let (event, _) = parser
            .next_token()
            .map_err(|error| invalid_yaml(text, &error))?;
        let mapping_start = matches!(event, Event::MappingStart(..));
        match event {
            Event::StreamStart | Event::DocumentEnd => {}
            Event::StreamEnd => {
                if !root_seen || depth != 0 || documents != 1 {
                    return Err(SkillError::Invalid("skill frontmatter must be one mapping"));
                }
                let implicit_name = name.is_none();
                let name = match name {
                    Some(name) => name,
                    None => fallback_name
                        .ok_or(SkillError::Invalid("skill directory name must be UTF-8"))?
                        .to_owned(),
                };
                let description: String =
                    description.ok_or(SkillError::Invalid("skill description is missing"))?;
                if name.trim().is_empty() || name.chars().any(char::is_control) {
                    return Err(SkillError::Invalid(
                        "skill name is empty or contains control characters",
                    ));
                }
                if description.trim().is_empty() || description.contains('\0') {
                    return Err(SkillError::Invalid(
                        "skill description is empty or contains NUL",
                    ));
                }
                return Ok(Metadata {
                    name,
                    implicit_name,
                    description,
                    disable_model_invocation,
                    external_companion,
                });
            }
            Event::DocumentStart => {
                documents += 1;
                if documents != 1 {
                    return Err(SkillError::Invalid("multiple frontmatter documents"));
                }
            }
            Event::MappingStart(anchor, tag) | Event::SequenceStart(anchor, tag) => {
                if anchor != 0 || tag.is_some() {
                    return Err(SkillError::Invalid(
                        "frontmatter collection tags and anchors are unsupported",
                    ));
                }
                if depth == 0 {
                    if root_seen || !mapping_start {
                        return Err(SkillError::Invalid("skill frontmatter must be a mapping"));
                    }
                    root_seen = true;
                } else if depth == 1 {
                    let key = key
                        .take()
                        .ok_or(SkillError::Invalid("frontmatter keys must be strings"))?;
                    if matches!(
                        key.as_str(),
                        "name" | "description" | "disable-model-invocation"
                    ) {
                        return Err(SkillError::Invalid("skill metadata fields must be scalars"));
                    }
                    if mapping_start && key == "metadata" {
                        metadata_slot = MetadataSlot::Key;
                    }
                } else if depth == 2 {
                    metadata_slot.item(None);
                }
                depth += 1;
                if depth > 32 {
                    return Err(SkillError::Limit("skill frontmatter nesting is too deep"));
                }
            }
            Event::MappingEnd | Event::SequenceEnd => {
                if depth == 0 || (depth == 1 && key.is_some()) {
                    return Err(SkillError::Invalid("invalid frontmatter mapping"));
                }
                if depth == 2 {
                    metadata_slot = MetadataSlot::Outside;
                }
                depth -= 1;
            }
            Event::Alias(_) => {
                return Err(SkillError::Invalid("frontmatter aliases are unsupported"));
            }
            Event::Scalar(value, style, anchor, tag) => {
                if anchor != 0 {
                    return Err(SkillError::Invalid("frontmatter anchors are unsupported"));
                }
                let scalar = scalar(value, style, tag)?;
                if depth == 0 {
                    return Err(SkillError::Invalid("skill frontmatter must be a mapping"));
                }
                if depth == 2 {
                    external_companion |= metadata_slot.item(scalar.as_str());
                }
                if depth != 1 {
                    continue;
                }
                if let Some(key) = key.take() {
                    match key.as_str() {
                        "name" => match scalar {
                            Yaml::String(value) if value.is_empty() => {}
                            Yaml::String(value) => name = Some(value),
                            Yaml::Null => {}
                            _ => return Err(SkillError::Invalid("skill name must be a string")),
                        },
                        "description" => match scalar {
                            Yaml::String(value) => description = Some(value),
                            _ => {
                                return Err(SkillError::Invalid(
                                    "skill description must be a string",
                                ));
                            }
                        },
                        "disable-model-invocation" => {
                            disable_model_invocation = scalar == Yaml::Boolean(true)
                        }
                        _ => {}
                    }
                } else {
                    let Yaml::String(value) = scalar else {
                        return Err(SkillError::Invalid("frontmatter keys must be strings"));
                    };
                    if !keys.insert(value.clone()) {
                        return Err(SkillError::Invalid("duplicate frontmatter key"));
                    }
                    key = Some(value);
                }
            }
            Event::Nothing => return Err(SkillError::Invalid("invalid frontmatter event")),
        }
    }
    Err(SkillError::Limit(
        "skill frontmatter contains too many YAML events",
    ))
}

/// The error for frontmatter `yaml` that the parser refused with `error`:
/// the line of the skill file where the problem is and the parser's reason
/// in plain words. The YAML starts on the file's second line, after the
/// opening `---`. The parser's text is matched, never copied, since some of
/// it quotes the frontmatter.
fn invalid_yaml(yaml: &str, error: &ScanError) -> SkillError {
    let lines = lines(yaml);
    let marker = error.marker();
    // The parser counts lines from 1 and columns from 0.
    let at = marker.line().saturating_sub(1).min(lines.len() - 1);
    let content = |line: &&str| {
        let line = line.trim();
        !line.is_empty() && !line.starts_with('#')
    };
    let last_content_before = |at: usize| lines[..at].iter().rposition(content);
    // A `[` or `{` that never closes is on the line that opens it, however
    // far below it the parser stopped.
    if matches!(
        error.info(),
        FLOW_SEQUENCE | FLOW_MAPPING | FLOW_COLON | FLOW_INDENT
    ) && let Some(open) = unclosed(&lines, at, marker.col())
    {
        return SkillError::Frontmatter {
            line: open + 2,
            reason: UNCLOSED,
        };
    }
    let line = match error.info() {
        // The key is on the last line with text before the one the parser
        // stopped on, unless text comes before it there: a key too long.
        KEY_WITHOUT_COLON
            if lines[at]
                .chars()
                .take(marker.col())
                .all(char::is_whitespace) =>
        {
            last_content_before(at).unwrap_or(at)
        }
        TAB_IN_VALUE => lines
            .iter()
            .enumerate()
            .skip(at + 1)
            .find(|(_, line)| {
                line.chars()
                    .take_while(|character| character.is_whitespace())
                    .any(|character| character == '\t')
            })
            .map_or(at, |(line, _)| line),
        // A problem found at the end of the YAML is on the last line with
        // text.
        _ if !lines[at..].iter().any(content) => last_content_before(at).unwrap_or(at),
        _ => at,
    };
    SkillError::Frontmatter {
        line: line + 2,
        reason: reason(error.info()),
    }
}

/// The line of the innermost `[` or `{` still open where the parser stopped,
/// at character `col` of line `at`, when nothing after that closes it.
fn unclosed(lines: &[&str], at: usize, col: usize) -> Option<usize> {
    let mut open = Vec::new();
    // How many were open where the parser stopped.
    let mut depth = None;
    for (index, line) in lines.iter().enumerate() {
        for (column, bracket) in brackets(line) {
            if depth.is_none() && (index, column) >= (at, col) {
                depth = Some(open.len());
            }
            if matches!(bracket, '[' | '{') {
                open.push(index);
            } else {
                open.pop();
            }
            if depth.is_some_and(|depth| open.len() < depth) {
                return None;
            }
        }
    }
    let depth = depth.unwrap_or(open.len());
    depth.checked_sub(1).map(|top| open[top])
}

/// The brackets and braces of a line of YAML with their character columns,
/// leaving out those in a quoted value or a comment. A quote starts a value
/// at the start of the line or after a space, a bracket, a brace, a comma or
/// a colon, so the one in `it's` does not, and a value still open at the end
/// of the line is taken to end there.
fn brackets(line: &str) -> Vec<(usize, char)> {
    let mut found = Vec::new();
    let mut quote = None;
    let mut escaped = false;
    let mut previous: Option<char> = None;
    let mut characters = line.chars().enumerate().peekable();
    while let Some((column, character)) = characters.next() {
        match quote {
            Some('"') if escaped => escaped = false,
            Some('"') if character == '\\' => escaped = true,
            Some(open) if character == open => {
                // Two single quotes stand for one.
                if open == '\'' && characters.next_if(|(_, next)| *next == '\'').is_some() {
                    continue;
                }
                quote = None;
            }
            Some(_) => {}
            None => {
                let separated = previous.is_none_or(char::is_whitespace);
                match character {
                    '#' if separated => break,
                    '"' | '\''
                        if separated
                            || previous.is_some_and(|previous| "[]{},:".contains(previous)) =>
                    {
                        quote = Some(character);
                    }
                    '[' | ']' | '{' | '}' => found.push((column, character)),
                    _ => {}
                }
            }
        }
        previous = Some(character);
    }
    found
}

/// The lines of `yaml` as the parser counts them: a line feed, a carriage
/// return and the two together each end a line.
fn lines(yaml: &str) -> Vec<&str> {
    let mut lines = Vec::new();
    let mut rest = yaml;
    while let Some(at) = rest.find(['\r', '\n']) {
        lines.push(&rest[..at]);
        let end = if rest[at..].starts_with("\r\n") { 2 } else { 1 };
        rest = &rest[at + end..];
    }
    lines.push(rest);
    lines
}

/// The parser's reason for refusing frontmatter, from its `info`, in plain
/// words, with the usual fix when there is one.
fn reason(info: &str) -> &'static str {
    match info {
        // Inside a `[` or `{` that closes, a key spans lines.
        "mapping values are not allowed in this context" | FLOW_COLON => {
            "a value contains ': '; quote the value"
        }
        "invalid trailing content after double-quoted scalar" => {
            "text follows a closing quote; quote the whole value with the other kind of quote"
        }
        KEY_WITHOUT_COLON => "a line is not 'key: value'; indent it to continue the value above",
        "while parsing a block mapping, did not find expected key" => {
            "a line does not fit the keys above it; check its indentation, \
             and quote a value that starts with [ or {"
        }
        "plain scalar cannot start with '-' followed by ,[]{}"
        | "while scanning an anchor or alias, did not find expected alphabetic or numeric character"
        | "while parsing node, found unknown anchor"
        // `- ` and `? ` at the start of a value.
        | "block sequence entries are not allowed in this context"
        | "mapping keys are not allowed in this context" => {
            "a value starts with a character YAML reserves; quote the value"
        }
        info if info.starts_with("unexpected character") => {
            "a value starts with a character YAML reserves; quote the value"
        }
        // The `[` or `{` closes; one that does not is `UNCLOSED`.
        FLOW_SEQUENCE | FLOW_MAPPING => {
            "a value starts with [ or { and is not a valid list or mapping; quote the value"
        }
        "while scanning a quoted scalar, found unexpected end of stream"
        | "while scanning a quoted scalar, found unexpected document indicator"
        | "invalid indentation in quoted scalar" => "a quoted value has no closing quote",
        TAB_IN_VALUE
        | "tabs disallowed within this context (block indentation)"
        | "tabs disallowed in this context"
        | "tab cannot be used as indentation"
        | "a block scalar content cannot start with a tab" => {
            "a tab indents a line; indent with spaces"
        }
        "while scanning a block scalar, did not find expected comment or line break" => {
            "text follows | or > on its line; start the text on the next line, indented"
        }
        "while parsing a quoted scalar, found unknown escape character"
        | "while parsing a quoted scalar, found invalid Unicode character escape code"
        | "while parsing a quoted scalar, did not find expected hexadecimal number" => {
            "a double-quoted value has an unknown \\ escape; use single quotes"
        }
        "comments must be separated from other tokens by whitespace" => {
            "a # that starts a comment needs a space before it"
        }
        "invalid indentation"
        | FLOW_INDENT
        | "wrongly indented line in block scalar"
        | "while parsing a block collection, did not find expected '-' indicator" => {
            "a line is indented inconsistently"
        }
        _ => "the YAML is not valid",
    }
}

fn scalar(value: String, style: TScalarStyle, tag: Option<Tag>) -> Result<Yaml, SkillError> {
    if let Some(tag) = tag {
        if tag.handle != "tag:yaml.org,2002:" {
            return Err(SkillError::Invalid(
                "custom frontmatter tags are unsupported",
            ));
        }
        return match tag.suffix.as_str() {
            "str" => Ok(Yaml::String(value)),
            "bool" if matches!(value.as_str(), "true" | "True" | "TRUE") => Ok(Yaml::Boolean(true)),
            "bool" if matches!(value.as_str(), "false" | "False" | "FALSE") => {
                Ok(Yaml::Boolean(false))
            }
            "int" | "float" | "null" => Ok(Yaml::BadValue),
            _ => Err(SkillError::Invalid(
                "invalid or unsupported frontmatter scalar tag",
            )),
        };
    }
    Ok(if style == TScalarStyle::Plain {
        // YAML 1.2 recognizes these null spellings; yaml-rust2's convenience
        // classifier currently recognizes only lowercase null.
        if matches!(value.as_str(), "Null" | "NULL") {
            Yaml::Null
        } else {
            Yaml::from_str(&value)
        }
    } else {
        Yaml::String(value)
    })
}
