use super::SkillError;
use std::{collections::BTreeSet, io::BufRead};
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

/// Stop at the closing delimiter. Buffered filesystem reads may read ahead, but
/// no instruction body is parsed, retained, or included in the catalog.
pub(super) fn header(reader: &mut impl BufRead, limit: usize) -> Result<Vec<u8>, SkillError> {
    let mut source = Vec::new();
    let first_end = line(reader, &mut source, limit)?;
    let first = std::str::from_utf8(&source[..first_end])
        .map_err(|_| SkillError::Invalid("skill frontmatter is not UTF-8"))?;
    if first.trim_start_matches('\u{feff}').trim_end() != "---" {
        return Err(SkillError::Invalid("skill needs YAML frontmatter"));
    }
    loop {
        let start = source.len();
        let count = line(reader, &mut source, limit)?;
        if count == 0 {
            return Err(SkillError::Invalid("skill frontmatter is unclosed"));
        }
        let value = std::str::from_utf8(&source[start..])
            .map_err(|_| SkillError::Invalid("skill frontmatter is not UTF-8"))?;
        if matches!(value.trim_end(), "---" | "...") {
            return Ok(source);
        }
    }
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

pub(super) fn parse(header: &[u8], fallback_name: &str) -> Result<Metadata, SkillError> {
    let text = std::str::from_utf8(header)
        .map_err(|_| SkillError::Invalid("skill frontmatter is not UTF-8"))?;
    // Both delimiters are removed. A closing --- must not become a second YAML
    // document, and indentation inside a scalar must retain its meaning.
    let start = text
        .find('\n')
        .ok_or(SkillError::Invalid("skill frontmatter is unclosed"))?
        + 1;
    let end = text
        .trim_end_matches(['\r', '\n'])
        .rfind('\n')
        .ok_or(SkillError::Invalid("skill frontmatter is unclosed"))?
        + 1;
    let mut parser = Parser::new_from_str(&text[start..end]);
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
                let name = name.unwrap_or_else(|| fallback_name.to_owned());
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
