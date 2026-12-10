use base64::{Engine, engine::general_purpose::STANDARD};
use quip_store::{BlobStore, StoreError};
use quip_types::{
    ContentBlock, MAX_TEXT_BLOB_PREVIEW_BYTES, Message, Role, SystemPatch, TextBlobKind,
    TokenUsage, ToolDefinition,
};
use serde_json::Value;

#[derive(Debug, thiserror::Error)]
pub(super) enum ContentError {
    #[error("{0}")]
    Invalid(&'static str),
    #[error(transparent)]
    Store(#[from] StoreError),
}

pub(super) struct ContentConverter<'a> {
    pub blobs: &'a BlobStore,
}

impl ContentConverter<'_> {
    pub(super) fn message(&self, raw: &Value) -> Result<Message, ContentError> {
        let role = match raw["role"].as_str() {
            Some("user" | "custom") => Role::User,
            Some("assistant") => Role::Assistant,
            Some("toolResult") => Role::Tool,
            _ => {
                return Err(ContentError::Invalid(
                    "unsupported conversation message role",
                ));
            }
        };
        let tool_call_id = if role == Role::Tool {
            // Pi retains this flag in transcript metadata. The OpenAI request
            // contains the result content and correlation ID.
            if !raw["isError"].is_null() && !raw["isError"].is_boolean() {
                return Err(ContentError::Invalid(
                    "tool result error flag is not boolean",
                ));
            }
            Some(call_id(&raw["toolCallId"])?.to_owned())
        } else {
            None
        };
        Ok(Message {
            role,
            content: self.blocks(&raw["content"], role, true)?,
            tool_call_id,
            model: optional_string(&raw["model"], "message model is not a string")?,
            usage: token_usage(&raw["usage"])?,
        })
    }

    pub(super) fn blocks(
        &self,
        raw: &Value,
        role: Role,
        scalar_allowed: bool,
    ) -> Result<Vec<ContentBlock>, ContentError> {
        match raw {
            Value::Null => Ok(Vec::new()),
            Value::String(text) if scalar_allowed => Ok(vec![self.text(text, TextBlobKind::Text)?]),
            Value::Array(blocks) => blocks.iter().map(|block| self.block(block, role)).collect(),
            _ => Err(ContentError::Invalid("invalid message content shape")),
        }
    }

    fn block(&self, block: &Value, role: Role) -> Result<ContentBlock, ContentError> {
        match block["type"].as_str() {
            Some("text") => self.text(
                required_string(&block["text"], "text block needs text")?,
                TextBlobKind::Text,
            ),
            Some("thinking") if role == Role::Assistant => self.text(
                required_string(&block["thinking"], "thinking block needs text")?,
                TextBlobKind::Thinking,
            ),
            Some("image") if matches!(role, Role::User | Role::Tool) => self.image(block),
            Some("toolCall") if role == Role::Assistant => {
                let arguments = &block["arguments"];
                if !arguments.is_object() {
                    return Err(ContentError::Invalid(
                        "tool call arguments must be an object",
                    ));
                }
                Ok(ContentBlock::ToolCall {
                    call_id: call_id(&block["id"])?.to_owned(),
                    name: tool_name(&block["name"])?.to_owned(),
                    arguments: arguments.clone(),
                })
            }
            _ => Err(ContentError::Invalid(
                "unsupported block or block role for native replay",
            )),
        }
    }

    fn text(&self, text: &str, kind: TextBlobKind) -> Result<ContentBlock, ContentError> {
        if text.len() <= MAX_TEXT_BLOB_PREVIEW_BYTES {
            return Ok(match kind {
                TextBlobKind::Text => ContentBlock::text(text),
                TextBlobKind::Thinking => ContentBlock::thinking(text),
            });
        }
        let mut end = MAX_TEXT_BLOB_PREVIEW_BYTES;
        while !text.is_char_boundary(end) {
            end -= 1;
        }
        let source = self
            .blobs
            .put(text.as_bytes(), "text/plain", text.len() as u64)?;
        Ok(ContentBlock::TextBlob {
            source,
            preview: text[..end].into(),
            kind,
            seal: None,
        })
    }

    fn image(&self, block: &Value) -> Result<ContentBlock, ContentError> {
        let mime = required_string(&block["mimeType"], "image block needs a MIME type")?;
        let data = required_string(&block["data"], "image block needs base64 data")?;
        let maximum = quip_models::StreamLimits::default().image_bytes;
        if data.len() > maximum.div_ceil(3) * 4 {
            return Err(ContentError::Invalid(
                "image exceeds the provider size limit",
            ));
        }
        let bytes = STANDARD
            .decode(data)
            .map_err(|_| ContentError::Invalid("image data is not valid base64"))?;
        if bytes.len() > maximum {
            return Err(ContentError::Invalid(
                "image exceeds the provider size limit",
            ));
        }
        if !image_matches(mime, &bytes) {
            return Err(ContentError::Invalid(
                "unsupported image MIME type or mismatching signature",
            ));
        }
        let source = self.blobs.put(bytes.as_slice(), mime, maximum as u64)?;
        Ok(ContentBlock::Image { source })
    }
}

pub(super) fn system_patch(raw: &Value) -> Result<SystemPatch, ContentError> {
    if raw["role"].as_str() != Some("system") {
        return Err(ContentError::Invalid("system patch needs a system message"));
    }
    let text = match &raw["content"] {
        Value::Null => None,
        Value::String(text) => Some(text.clone()),
        Value::Array(blocks) => {
            let parts = blocks
                .iter()
                .map(|block| {
                    if block["type"].as_str() != Some("text") {
                        return Err(ContentError::Invalid("system content must be text"));
                    }
                    required_string(&block["text"], "system text block needs text")
                })
                .collect::<Result<Vec<_>, _>>()?;
            Some(parts.join("\n"))
        }
        _ => return Err(ContentError::Invalid("invalid system content shape")),
    };
    let sections = match &raw["sections"] {
        Value::Null => Vec::new(),
        Value::Object(entries) => entries
            .iter()
            .map(|(name, value)| {
                let text = optional_string(value, "system section needs a string or null")?;
                Ok((name.clone(), text))
            })
            .collect::<Result<Vec<_>, ContentError>>()?,
        _ => return Err(ContentError::Invalid("system sections need an object")),
    };
    let tools_removed = optional_array(&raw["toolsRemoved"], "tool removals need an array")?
        .iter()
        .map(|tool| Ok(tool_name(&tool["name"])?.to_owned()))
        .collect::<Result<Vec<_>, ContentError>>()?;
    let tools_added = optional_array(&raw["toolsAdded"], "tool additions need an array")?
        .iter()
        .map(|tool| {
            if let Some(sampling) = tool.get("constrainedSampling")
                && sampling.as_bool() != Some(false)
                && !sampling.as_object().is_some_and(|fields| {
                    fields.len() == 2
                        && sampling["type"] == "json_schema"
                        && sampling["strict"] == "prefer"
                })
            {
                return Err(ContentError::Invalid(
                    "unsupported tool sampling constraint",
                ));
            }
            if !tool["parameters"].is_object() {
                return Err(ContentError::Invalid("tool schema needs object parameters"));
            }
            Ok(ToolDefinition {
                name: tool_name(&tool["name"])?.to_owned(),
                description: required_string(&tool["description"], "tool needs a description")?
                    .to_owned(),
                parameters: tool["parameters"].clone(),
            })
        })
        .collect::<Result<Vec<_>, ContentError>>()?;
    Ok(SystemPatch {
        sections,
        text,
        tools_added,
        tools_removed,
    })
}

fn required_string<'a>(value: &'a Value, error: &'static str) -> Result<&'a str, ContentError> {
    value.as_str().ok_or(ContentError::Invalid(error))
}

fn optional_string(value: &Value, error: &'static str) -> Result<Option<String>, ContentError> {
    if value.is_null() {
        Ok(None)
    } else {
        Ok(Some(required_string(value, error)?.to_owned()))
    }
}

fn optional_array<'a>(value: &'a Value, error: &'static str) -> Result<&'a [Value], ContentError> {
    match value {
        Value::Null => Ok(&[]),
        Value::Array(items) => Ok(items),
        _ => Err(ContentError::Invalid(error)),
    }
}

pub(super) fn token_usage(value: &Value) -> Result<Option<TokenUsage>, ContentError> {
    if value.is_null() {
        return Ok(None);
    }
    if !value.is_object() {
        return Err(ContentError::Invalid("token usage needs an object"));
    }
    let count = |key| match value.get(key) {
        None => Ok(0),
        Some(value) => value.as_u64().ok_or(ContentError::Invalid(
            "token usage needs nonnegative integers",
        )),
    };
    Ok(Some(TokenUsage {
        input: count("input")?,
        output: count("output")?,
        cache_read: count("cacheRead")?,
        cache_write: count("cacheWrite")?,
    }))
}

fn tool_name(value: &Value) -> Result<&str, ContentError> {
    value
        .as_str()
        .filter(|name| {
            (1..=64).contains(&name.len())
                && name
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-'))
        })
        .ok_or(ContentError::Invalid(
            "tool name is invalid for the native provider",
        ))
}

fn call_id(value: &Value) -> Result<&str, ContentError> {
    value
        .as_str()
        .filter(|id| {
            (1..=256).contains(&id.len())
                && !id.chars().any(|ch| ch.is_control() || ch.is_whitespace())
        })
        .ok_or(ContentError::Invalid(
            "tool call ID is invalid for the native provider",
        ))
}

fn image_matches(mime: &str, bytes: &[u8]) -> bool {
    quip_types::image_media_type(bytes) == Some(mime)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::{fs, os::unix::fs::PermissionsExt};

    fn temporary_store() -> (tempfile::TempDir, BlobStore) {
        let temporary = tempfile::tempdir().unwrap();
        fs::set_permissions(temporary.path(), fs::Permissions::from_mode(0o700)).unwrap();
        let blobs = BlobStore::open(temporary.path().join("blobs")).unwrap();
        (temporary, blobs)
    }

    #[test]
    fn long_reasoning_keeps_exact_blob_and_valid_unicode_preview() {
        let (_temporary, blobs) = temporary_store();
        let converter = ContentConverter { blobs: &blobs };
        let reasoning = format!("{}🦀the rest", "x".repeat(MAX_TEXT_BLOB_PREVIEW_BYTES - 1));
        let converted = converter
            .message(&json!({
                "role": "assistant",
                "content": [{"type": "thinking", "thinking": reasoning}]
            }))
            .unwrap();
        let [
            ContentBlock::TextBlob {
                source,
                preview,
                kind,
                ..
            },
        ] = converted.content.as_slice()
        else {
            panic!("expected stored reasoning");
        };
        assert_eq!(*kind, TextBlobKind::Thinking);
        assert_eq!(preview, &reasoning[..MAX_TEXT_BLOB_PREVIEW_BYTES - 1]);
        assert_eq!(
            blobs.read_range(source, 0, reasoning.len()).unwrap(),
            reasoning.as_bytes()
        );
    }

    #[test]
    fn declared_image_mime_must_match_decoded_bytes() {
        let (_temporary, blobs) = temporary_store();
        let converter = ContentConverter { blobs: &blobs };
        for data in ["private-image-body#%^", "R0lGODlh"] {
            let raw = json!({
                "role": "user",
                "content": [{"type": "image", "mimeType": "image/png", "data": data}]
            });
            let error = converter.message(&raw).unwrap_err();
            assert!(matches!(error, ContentError::Invalid(_)));
            assert!(!error.to_string().contains(data));
        }
    }

    #[test]
    fn tool_error_flag_does_not_rewrite_historical_result_content() {
        let (_temporary, blobs) = temporary_store();
        let converter = ContentConverter { blobs: &blobs };
        let mut raw = json!({
            "role": "toolResult",
            "toolCallId": "historical-call",
            "content": [{"type": "text", "text": "Unable to find the file."}],
            "isError": true
        });
        let message = converter.message(&raw).unwrap();
        assert_eq!(message.tool_call_id.as_deref(), Some("historical-call"));
        assert_eq!(
            message.content,
            [ContentBlock::text("Unable to find the file.")]
        );
        raw["toolCallId"] = json!("id with spaces");
        assert!(matches!(
            converter.message(&raw),
            Err(ContentError::Invalid(_))
        ));
    }
}
