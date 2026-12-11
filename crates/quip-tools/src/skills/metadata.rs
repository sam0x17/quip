use super::SkillError;
use std::{collections::BTreeSet, io::BufRead, ops::Range};
use yaml_rust2::{
    Yaml,
    parser::{Event, Parser, Tag},
    scanner::TScalarStyle,
};

#[derive(Debug)]
pub(super) struct Metadata {
    pub name: String,
    pub description: String,
    pub disable_model_invocation: bool,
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
    let mut parser = Parser::new_from_str(utf8(yaml)?);
    let mut depth = 0usize;
    let mut documents = 0usize;
    let mut root_seen = false;
    let mut keys = BTreeSet::new();
    let mut key: Option<String> = None;
    let mut name = None;
    let mut description = None;
    let mut disable_model_invocation = false;
    for _ in 0..16_384 {
        // Do not use Parser::load: that API recursively walks nested containers.
        let (event, _) = parser
            .next_token()
            .map_err(|_| SkillError::Invalid("invalid skill YAML frontmatter"))?;
        let mapping_start = matches!(event, Event::MappingStart(..));
        match event {
            Event::StreamStart | Event::DocumentEnd => {}
            Event::StreamEnd => {
                if !root_seen || depth != 0 || documents != 1 {
                    return Err(SkillError::Invalid("skill frontmatter must be one mapping"));
                }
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
                    description,
                    disable_model_invocation,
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
