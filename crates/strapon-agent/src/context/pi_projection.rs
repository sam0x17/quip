use super::{PiEntry, PiEntryKind, PiLeaf, PiSession, replay, string};
use crate::context::{
    IssueKind, MessageGroup, ProjectionError, ProjectionIssue,
    groups::{MessageShape, group_messages},
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PiModel {
    pub provider: String,
    #[serde(rename = "modelId")]
    pub model_id: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PiSourceContribution {
    pub entry_id: String,
    pub count: usize,
}

/// Compatibility snapshots retain heterogeneous Pi messages verbatim where
/// possible, including provider metadata, signatures, images, and usage fields.
/// They are not native `Message`s and must not be sent to a provider unchanged.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct PiContext {
    pub selected_entry_ids: Vec<String>,
    pub source_message_counts: Vec<PiSourceContribution>,
    pub thinking_level: String,
    pub model: Option<PiModel>,
    pub runtime_messages: Vec<Value>,
    pub llm_messages: Vec<Value>,
    pub collapsed_system_messages: Vec<Value>,
    pub current_system_message: Option<Value>,
    pub current_system_prompt: String,
    pub current_tools: Vec<Value>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct PiProjection {
    pub context: PiContext,
    /// These ranges index `context.collapsed_system_messages`.
    pub tool_groups: Vec<MessageGroup>,
    /// Unknown semantics anywhere in the source keep the imported session
    /// read-only, even when Pi omits that entry from this selected branch.
    pub issues: Vec<ProjectionIssue>,
}

impl PiProjection {
    pub fn is_read_only(&self) -> bool {
        !self.issues.is_empty()
    }
}

pub(super) fn project(
    session: &PiSession,
    leaf: PiLeaf<'_>,
) -> Result<PiProjection, ProjectionError> {
    let path = session.path(leaf)?;
    let mut issues = session.issues.clone();
    let mut thinking_level = "off".to_owned();
    let mut model = None;
    for entry in &path {
        match entry.kind {
            PiEntryKind::ThinkingLevelChange => {
                if let Some(value) = string(&entry.raw, "thinkingLevel") {
                    thinking_level = value.into();
                } else {
                    issue(
                        &mut issues,
                        entry,
                        IssueKind::InvalidContent,
                        "thinking change needs a level",
                    );
                }
            }
            PiEntryKind::ModelChange => {
                model = model_selection(&entry.raw, "modelId", entry, &mut issues)
            }
            PiEntryKind::Message if string(&entry.raw["message"], "role") == Some("assistant") => {
                model = model_selection(&entry.raw["message"], "model", entry, &mut issues);
            }
            _ => {}
        }
    }
    let selected = select(&path, &mut issues);
    let positions: BTreeMap<_, _> = path
        .iter()
        .enumerate()
        .map(|(index, entry)| {
            let editable = entry.kind == PiEntryKind::CustomMessage
                || entry.kind == PiEntryKind::Message
                    && matches!(
                        string(&entry.raw["message"], "role"),
                        Some("user" | "assistant" | "toolResult")
                    );
            (entry.id.as_str(), (index, editable))
        })
        .collect();
    let mut edits = BTreeMap::new();
    for entry in &selected {
        if entry.kind != PiEntryKind::ContextEdit {
            continue;
        }
        let Some(target) = string(&entry.raw, "targetId") else {
            issue(
                &mut issues,
                entry,
                IssueKind::InvalidReference,
                "context edit needs a target ID",
            );
            continue;
        };
        let valid_target = positions
            .get(target)
            .is_some_and(|(index, editable)| *editable && *index < positions[entry.id.as_str()].0);
        if !valid_target {
            issue(
                &mut issues,
                entry,
                IssueKind::InvalidReference,
                "context edit target is not an editable ancestor",
            );
        }
        match entry.raw.get("replacement") {
            Some(value)
                if value.is_null()
                    || value
                        .get("content")
                        .is_some_and(|content| content.is_string() || content.is_array()) =>
            {
                edits.insert(target, value);
            }
            _ => issue(
                &mut issues,
                entry,
                IssueKind::InvalidContent,
                "context edit needs null or an object containing string/array content",
            ),
        }
    }
    let mut runtime_messages = Vec::new();
    let mut source_message_counts = Vec::new();
    for (index, entry) in selected.iter().enumerate() {
        let mut messages = if entry.kind == PiEntryKind::Compaction && index > 0 {
            Vec::new()
        } else {
            entry_messages(entry, &mut issues)
        };
        if let Some(replacement) = edits.get(entry.id.as_str()) {
            if replacement.is_null() {
                messages.clear();
            } else {
                for message in &mut messages {
                    match string(message, "role") {
                        Some("assistant" | "toolResult") if replacement["content"].is_string() => {
                            message["content"] =
                                json!([{"type":"text", "text": replacement["content"]}]);
                        }
                        Some("user" | "assistant" | "toolResult" | "custom") => {
                            message["content"] = replacement["content"].clone()
                        }
                        _ => {}
                    }
                    validate_message(message, entry, &mut issues);
                }
            }
        }
        source_message_counts.push(PiSourceContribution {
            entry_id: entry.id.clone(),
            count: messages.len(),
        });
        runtime_messages.extend(messages);
    }
    let llm_messages = replay::to_llm(&runtime_messages);
    let (current_system_message, current_tools, current_system_prompt) =
        replay::system_state(&runtime_messages);
    let mut collapsed_system_messages = Vec::new();
    if let Some(message) = &current_system_message {
        collapsed_system_messages.push(message.clone());
    }
    collapsed_system_messages.extend(
        llm_messages
            .iter()
            .filter(|message| string(message, "role") != Some("system"))
            .cloned(),
    );
    let (tool_groups, group_issues) =
        group_messages(collapsed_system_messages.iter().map(|message| {
            let role = string(message, "role");
            MessageShape {
                calls: if role == Some("assistant") {
                    message["content"]
                        .as_array()
                        .into_iter()
                        .flatten()
                        .filter(|block| string(block, "type") == Some("toolCall"))
                        .map(|block| string(block, "id").unwrap_or_default().to_owned())
                        .collect()
                } else {
                    Vec::new()
                },
                is_tool: role == Some("toolResult"),
                result: string(message, "toolCallId").map(str::to_owned),
            }
        }));
    issues.extend(group_issues);
    let mut seen_issues = BTreeSet::new();
    issues.retain(|issue| {
        seen_issues.insert((issue.kind, issue.source_id.clone(), issue.detail.clone()))
    });
    Ok(PiProjection {
        context: PiContext {
            selected_entry_ids: selected.iter().map(|entry| entry.id.clone()).collect(),
            source_message_counts,
            thinking_level,
            model,
            runtime_messages,
            llm_messages,
            collapsed_system_messages,
            current_system_message,
            current_system_prompt,
            current_tools,
        },
        tool_groups,
        issues,
    })
}

fn model_selection(
    raw: &Value,
    model_key: &str,
    entry: &PiEntry,
    issues: &mut Vec<ProjectionIssue>,
) -> Option<PiModel> {
    match (string(raw, "provider"), string(raw, model_key)) {
        (Some(provider), Some(model)) => Some(PiModel {
            provider: provider.into(),
            model_id: model.into(),
        }),
        _ => {
            issue(
                issues,
                entry,
                IssueKind::InvalidContent,
                "model selection needs provider and model identifiers",
            );
            None
        }
    }
}

fn select<'a>(path: &[&'a PiEntry], issues: &mut Vec<ProjectionIssue>) -> Vec<&'a PiEntry> {
    let Some(index) = path
        .iter()
        .rposition(|entry| entry.kind == PiEntryKind::Compaction)
    else {
        return path.to_vec();
    };
    let checkpoint = path[index];
    let mut selected = vec![checkpoint];
    match string(&checkpoint.raw, "firstKeptEntryId") {
        Some(id) if id == checkpoint.id => {}
        Some(id) => {
            if let Some(start) = path[..index].iter().position(|entry| entry.id == id) {
                selected.extend(
                    path[start..index]
                        .iter()
                        .filter(|entry| {
                            !(entry.kind == PiEntryKind::Message
                                && string(&entry.raw["message"], "role") == Some("system"))
                        })
                        .copied(),
                );
            } else {
                issue(
                    issues,
                    checkpoint,
                    IssueKind::InvalidReference,
                    "compaction retention boundary is not on the earlier branch path",
                );
            }
        }
        None => issue(
            issues,
            checkpoint,
            IssueKind::InvalidReference,
            "compaction retention boundary is missing",
        ),
    }
    selected.extend_from_slice(&path[index + 1..]);
    selected
}

fn entry_messages(entry: &PiEntry, issues: &mut Vec<ProjectionIssue>) -> Vec<Value> {
    match entry.kind {
        PiEntryKind::Message => {
            let mut message = entry.raw["message"].clone();
            let Some(role) = string(&message, "role").map(str::to_owned) else {
                issue(
                    issues,
                    entry,
                    IssueKind::InvalidContent,
                    "message needs a role",
                );
                return Vec::new();
            };
            if !matches!(
                role.as_str(),
                "system"
                    | "user"
                    | "assistant"
                    | "toolResult"
                    | "custom"
                    | "branchSummary"
                    | "compactionSummary"
                    | "bashExecution"
            ) {
                issue(
                    issues,
                    entry,
                    IssueKind::UnknownMessageRole,
                    "unsupported Pi runtime message role; raw message retained",
                );
            }
            if message.get("content").is_none_or(Value::is_null) {
                match role.as_str() {
                    "system" => message["content"] = json!(""),
                    "user" | "assistant" | "toolResult" => message["content"] = json!([]),
                    _ => {}
                }
            }
            validate_message(&message, entry, issues);
            vec![message]
        }
        PiEntryKind::CustomMessage => {
            let mut message = json!({"role":"custom", "content":entry.raw.get("content").filter(|value| !value.is_null()).cloned().unwrap_or_else(|| json!([])), "timestamp":entry.timestamp_ms});
            for key in ["customType", "display", "details"] {
                copy(&entry.raw, &mut message, key);
            }
            validate_message(&message, entry, issues);
            vec![message]
        }
        PiEntryKind::BranchSummary
            if string(&entry.raw, "summary").is_some_and(|summary| !summary.is_empty()) =>
        {
            let mut message = json!({"role":"branchSummary", "timestamp":entry.timestamp_ms});
            for key in ["summary", "fromId"] {
                copy(&entry.raw, &mut message, key);
            }
            vec![message]
        }
        PiEntryKind::Compaction => {
            let mut messages = Vec::new();
            if let Some(system) = entry
                .raw
                .get("systemMessage")
                .filter(|value| !value.is_null())
            {
                if string(system, "role") == Some("system") {
                    validate_message(system, entry, issues);
                    messages.push(system.clone());
                } else {
                    issue(
                        issues,
                        entry,
                        IssueKind::InvalidContent,
                        "compaction system checkpoint is not a system message",
                    );
                }
            }
            let mut summary = json!({"role":"compactionSummary", "timestamp":entry.timestamp_ms});
            for key in ["summary", "tokensBefore"] {
                copy(&entry.raw, &mut summary, key);
            }
            if string(&entry.raw, "summary").is_none() {
                issue(
                    issues,
                    entry,
                    IssueKind::InvalidContent,
                    "compaction needs summary text",
                );
            }
            messages.push(summary);
            messages
        }
        _ => Vec::new(),
    }
}

pub(super) fn validate_import(entries: &[PiEntry]) -> Vec<ProjectionIssue> {
    let mut issues = Vec::new();
    let by_id: BTreeMap<_, _> = entries
        .iter()
        .map(|entry| (entry.id.as_str(), entry))
        .collect();
    for entry in entries {
        match entry.kind {
            PiEntryKind::Message => validate_message(&entry.raw["message"], entry, &mut issues),
            PiEntryKind::CustomMessage => {
                let content = entry
                    .raw
                    .get("content")
                    .filter(|value| !value.is_null())
                    .cloned()
                    .unwrap_or_else(|| json!([]));
                validate_message(
                    &json!({"role":"custom", "content":content}),
                    entry,
                    &mut issues,
                );
            }
            PiEntryKind::Compaction => {
                if string(&entry.raw, "summary").is_none_or(|summary| summary.trim().is_empty()) {
                    issue(
                        &mut issues,
                        entry,
                        IssueKind::InvalidContent,
                        "compaction requires nonempty summary text",
                    );
                }
                if let Some(system) = entry
                    .raw
                    .get("systemMessage")
                    .filter(|value| !value.is_null())
                {
                    if string(system, "role") != Some("system") {
                        issue(
                            &mut issues,
                            entry,
                            IssueKind::InvalidContent,
                            "compaction system checkpoint is not a system message",
                        );
                    }
                    validate_message(system, entry, &mut issues);
                }
            }
            PiEntryKind::BranchSummary if string(&entry.raw, "summary").is_none() => {
                issue(
                    &mut issues,
                    entry,
                    IssueKind::InvalidContent,
                    "branch summary requires string content",
                );
            }
            PiEntryKind::ContextEdit => {
                let target = string(&entry.raw, "targetId").and_then(|id| by_id.get(id));
                if let Some(replacement) = entry
                    .raw
                    .get("replacement")
                    .filter(|value| !value.is_null())
                {
                    if let Some(content) = replacement.get("content") {
                        let role = target
                            .and_then(|target| {
                                if target.kind == PiEntryKind::CustomMessage {
                                    Some("custom")
                                } else {
                                    string(&target.raw["message"], "role")
                                }
                            })
                            .unwrap_or("user");
                        let content =
                            if matches!(role, "assistant" | "toolResult") && content.is_string() {
                                json!([{"type":"text", "text":content}])
                            } else {
                                content.clone()
                            };
                        validate_message(
                            &json!({"role":role, "content":content}),
                            entry,
                            &mut issues,
                        );
                    } else {
                        issue(
                            &mut issues,
                            entry,
                            IssueKind::InvalidContent,
                            "context edit replacement needs content",
                        );
                    }
                }
            }
            _ => {}
        }
    }
    issues
}

fn validate_message(message: &Value, entry: &PiEntry, issues: &mut Vec<ProjectionIssue>) {
    let role = string(message, "role");
    if !matches!(
        role,
        Some(
            "system"
                | "user"
                | "assistant"
                | "toolResult"
                | "custom"
                | "branchSummary"
                | "compactionSummary"
                | "bashExecution"
        )
    ) {
        issue(
            issues,
            entry,
            IssueKind::UnknownMessageRole,
            "unsupported Pi runtime message role; raw message retained",
        );
    }
    if let Some(content) = message.get("content") {
        if let Some(blocks) = content.as_array() {
            for block in blocks {
                let valid = match string(block, "type") {
                    Some("text") => string(block, "text").is_some(),
                    Some("thinking") => {
                        role == Some("assistant") && string(block, "thinking").is_some()
                    }
                    Some("image") => {
                        matches!(role, Some("user" | "toolResult" | "custom"))
                            && nonempty(block, "mimeType")
                            && nonempty(block, "data")
                    }
                    Some("toolCall") => {
                        role == Some("assistant")
                            && nonempty(block, "id")
                            && nonempty(block, "name")
                            && block["arguments"].is_object()
                    }
                    _ => {
                        issue(
                            issues,
                            entry,
                            IssueKind::UnknownContentBlock,
                            "unsupported Pi content block; raw block retained",
                        );
                        continue;
                    }
                };
                if !valid {
                    issue(
                        issues,
                        entry,
                        IssueKind::InvalidContent,
                        "content block has missing fields or is not supported in this message role",
                    );
                }
            }
        } else if !(content.is_string()
            || content.is_null()
                && matches!(role, Some("system" | "user" | "assistant" | "toolResult")))
        {
            issue(
                issues,
                entry,
                IssueKind::InvalidContent,
                "message content is not string/array content",
            );
        }
    }
    if role == Some("system") {
        if message
            .get("timestamp")
            .is_none_or(|timestamp| !timestamp.is_number())
        {
            issue(
                issues,
                entry,
                IssueKind::InvalidContent,
                "system message needs a timestamp for lossless Pi prompt replay",
            );
        }
        if let Some(sections) = message.get("sections")
            && !sections.is_null()
            && (!sections.is_object()
                || sections.as_object().is_some_and(|map| {
                    map.values()
                        .any(|value| !value.is_string() && !value.is_null())
                }))
        {
            issue(
                issues,
                entry,
                IssueKind::InvalidContent,
                "system sections require string or null values",
            );
        }
        for field in ["toolsAdded", "toolsRemoved"] {
            if let Some(tools) = message.get(field)
                && !tools.is_null()
                && (!tools.is_array()
                    || tools.as_array().is_some_and(|items| {
                        items.iter().any(|tool| {
                            !nonempty(tool, "name")
                                || field == "toolsAdded"
                                    && (string(tool, "description").is_none()
                                        || !tool["parameters"].is_object())
                        })
                    }))
            {
                issue(
                    issues,
                    entry,
                    IssueKind::InvalidContent,
                    "system tool deltas require named declarations",
                );
            }
        }
    }
}

fn nonempty(value: &Value, key: &str) -> bool {
    string(value, key).is_some_and(|value| !value.is_empty())
}

fn copy(source: &Value, target: &mut Value, key: &str) {
    if let Some(value) = source.get(key) {
        target[key] = value.clone();
    }
}

fn issue(issues: &mut Vec<ProjectionIssue>, entry: &PiEntry, kind: IssueKind, detail: &str) {
    issues.push(ProjectionIssue::new(kind, Some(entry.id.clone()), detail));
}
