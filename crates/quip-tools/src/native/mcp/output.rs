use super::McpError;
use crate::{
    ToolResult,
    native::{DisplayMode, OutputCapture, ToolContext, files::image_type},
};
use base64::{Engine as _, engine::general_purpose::STANDARD};
use quip_types::ContentBlock;
use rmcp::model::{CallToolResult, ContentBlock as McpContent, ResourceContents};
use serde_json::json;
use std::io::Cursor;

const MAX_CONTENT_BLOCKS: usize = 64;
const MAX_INLINE_STRUCTURED_BYTES: usize = 16 * 1024;

pub(super) fn convert(
    result: CallToolResult,
    context: &ToolContext,
) -> Result<ToolResult, McpError> {
    if result.content.len() > MAX_CONTENT_BLOCKS {
        return Err(McpError::ResponseLimit);
    }
    let mut output = OutputCapture::new(&context.limits, DisplayMode::Head)?;
    let mut attachments = Vec::new();
    for block in result.content {
        match block {
            McpContent::Text(text) => append_text(&mut output, &text.text)?,
            McpContent::Image(image) => {
                let data = decode(&image.data)?;
                if image_type(&data) != Some(image.mime_type.as_str()) {
                    return Err(McpError::Protocol("invalid or unsupported image result"));
                }
                attachments.push(ContentBlock::Image {
                    source: context.artifacts.store(
                        &image.mime_type,
                        &mut Cursor::new(data),
                        context.limits.max_artifact_bytes,
                    )?,
                });
            }
            McpContent::Audio(audio) => attachments.push(attachment(
                context,
                decode(&audio.data)?,
                Some(&audio.mime_type),
                "Audio returned by the MCP server",
            )?),
            McpContent::Resource(resource) => match resource.resource {
                ResourceContents::TextResourceContents { text, .. } => {
                    append_text(&mut output, &text)?
                }
                ResourceContents::BlobResourceContents {
                    mime_type, blob, ..
                } => attachments.push(attachment(
                    context,
                    decode(&blob)?,
                    mime_type.as_deref(),
                    "Embedded MCP resource",
                )?),
                _ => return Err(McpError::Protocol("unsupported resource content")),
            },
            McpContent::ResourceLink(resource) => append_text(
                &mut output,
                &format!("MCP resource link {} ({})", resource.name, resource.uri),
            )?,
            _ => return Err(McpError::Protocol("unsupported tool result content")),
        }
    }

    let mut metadata = json!({});
    if let Some(value) = result.structured_content {
        let json = serde_json::to_string(&value)
            .map_err(|_| McpError::Protocol("invalid structured result"))?;
        if output.captured_bytes() == 0 {
            append_text(&mut output, &json)?;
        } else if json.len() <= MAX_INLINE_STRUCTURED_BYTES {
            append_text(&mut output, &json)?;
            metadata["mcp_result"] = value;
        } else {
            attachments.push(attachment(
                context,
                json.into_bytes(),
                Some("application/json"),
                "Structured result returned by the MCP server",
            )?);
        }
    }
    let is_error = result.is_error.unwrap_or(false);
    let mut output = output.finish(context, metadata, is_error)?;
    if !attachments.is_empty()
        && matches!(output.content.as_slice(), [ContentBlock::Text { text }] if text.is_empty())
    {
        output.content.clear();
    }
    output.content.extend(attachments);
    Ok(output)
}

fn append_text(output: &mut OutputCapture, text: &str) -> Result<(), McpError> {
    if output.captured_bytes() != 0 {
        output.push(b"\n")?;
    }
    output.push(text.as_bytes())?;
    Ok(())
}

fn decode(data: &str) -> Result<Vec<u8>, McpError> {
    STANDARD
        .decode(data)
        .map_err(|_| McpError::Protocol("invalid base64 content"))
}

fn attachment(
    context: &ToolContext,
    data: Vec<u8>,
    media_type: Option<&str>,
    description: &str,
) -> Result<ContentBlock, McpError> {
    let media_type = media_type
        .filter(|name| {
            name.len() <= 128
                && name.split_once('/').is_some_and(|(kind, subtype)| {
                    [kind, subtype].into_iter().all(|part| {
                        !part.is_empty()
                            && part
                                .bytes()
                                .all(|byte| byte.is_ascii_alphanumeric() || b".+-_".contains(&byte))
                    })
                })
        })
        .unwrap_or("application/octet-stream");
    let source = context.artifacts.store(
        media_type,
        &mut Cursor::new(data),
        context.limits.max_artifact_bytes,
    )?;
    Ok(ContentBlock::Resource {
        source,
        description: description.into(),
    })
}
