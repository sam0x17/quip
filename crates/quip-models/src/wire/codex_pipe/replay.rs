//! The pipe's raw replay records (CP §6.3): what Codex reported for an
//! output item that the parsed block alone wouldn't send back the same way.
//!
//! The parsed blocks drive display, the journal and every other target; the
//! block's [`ItemTag`] keeps the item's id and phase, and a reasoning seal
//! its encrypted content and summary parts. What neither holds is the
//! model-visible field as the backend wrote it: a call's `arguments` string,
//! with the model's own spacing and key order, which Quip otherwise
//! re-serializes compactly, and a message's `content` parts, when they
//! carry annotations or are more than one `output_text`. When that field
//! differs from Quip's own replay of the block, the block's tag keeps it as
//! an [`ItemReplay`] under the pipe's endpoint key and the model, and the
//! Responses builder sends it back only to the same endpoint and model,
//! never with seals stripped. A field over [`MAX_ITEM_REPLAY_BYTES`] isn't
//! kept.
//!
//! Not recorded: a reasoning item's raw `content`, which the seal leaves
//! out and Codex echoes as `null` for an encrypted item, and items of types
//! Quip doesn't replay, whose presence keeps a session thread from being
//! continued instead (CP §5.2).

use crate::{
    AssistantPart,
    external::http::EndpointKey,
    wire::{ids::wire_call_id, responses::request::tool_arguments},
};
use quip_types::{ItemReplay, ItemTag, MAX_ITEM_REPLAY_BYTES};
use serde_json::{Value, json};

/// Gives each part of a response whose output item, among `outputs` as
/// Codex reported them, Quip would replay differently, a replay record for
/// `endpoint` and `model`.
pub fn attach(parts: &mut [AssistantPart], outputs: &[Value], endpoint: &EndpointKey, model: &str) {
    let messages: Vec<&Value> = outputs
        .iter()
        .filter(|item| kind(item) == Some("message") && role(item) == Some("assistant"))
        .collect();
    let calls: Vec<&Value> = outputs
        .iter()
        .filter(|item| kind(item) == Some("function_call"))
        .collect();
    let mut next_message = 0;
    let record = |raw: String| {
        (raw.len() <= MAX_ITEM_REPLAY_BYTES).then(|| {
            Box::new(ItemReplay {
                endpoint: endpoint.as_str().to_owned(),
                model: model.to_owned(),
                raw,
            })
        })
    };
    for part in parts {
        match part {
            AssistantPart::Text { text, item } => {
                let id = item.as_deref().and_then(|tag| tag.id.as_deref());
                let found = id
                    .and_then(|id| {
                        messages
                            .iter()
                            .position(|raw| raw.get("id").and_then(Value::as_str) == Some(id))
                    })
                    .or_else(|| (next_message < messages.len()).then_some(next_message));
                let Some(index) = found else { continue };
                next_message = index + 1;
                let Some(content) = messages[index].get("content") else {
                    continue;
                };
                let ours = json!([{"type": "output_text", "text": text}]);
                if canonical_content(content) == ours {
                    continue;
                }
                if let Some(replay) = record(content.to_string()) {
                    set(item, replay);
                }
            }
            AssistantPart::ToolCall { call, item } => {
                let wire = wire_call_id(&call.id);
                let Some(raw) = calls
                    .iter()
                    .find(|raw| raw.get("call_id").and_then(Value::as_str) == Some(wire.as_ref()))
                else {
                    continue;
                };
                let Some(arguments) = raw.get("arguments").and_then(Value::as_str) else {
                    continue;
                };
                if arguments == tool_arguments(&call.arguments) {
                    continue;
                }
                if let Some(replay) = record(Value::String(arguments.to_owned()).to_string()) {
                    set(item, replay);
                }
            }
            AssistantPart::Thinking { .. } => {}
        }
    }
}

fn set(item: &mut Option<Box<ItemTag>>, replay: Box<ItemReplay>) {
    item.get_or_insert_with(Default::default).replay = Some(replay);
}

/// A message's content parts without the empty `annotations` and
/// `logprobs` lists the backend adds, which Quip's replay leaves out.
fn canonical_content(content: &Value) -> Value {
    let Some(parts) = content.as_array() else {
        return content.clone();
    };
    Value::Array(
        parts
            .iter()
            .map(|part| {
                let mut part = part.clone();
                if let Some(object) = part.as_object_mut() {
                    for key in ["annotations", "logprobs"] {
                        if object
                            .get(key)
                            .and_then(Value::as_array)
                            .is_some_and(Vec::is_empty)
                        {
                            object.remove(key);
                        }
                    }
                }
                part
            })
            .collect(),
    )
}

fn kind(item: &Value) -> Option<&str> {
    item.get("type").and_then(Value::as_str)
}

fn role(item: &Value) -> Option<&str> {
    item.get("role").and_then(Value::as_str)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        CompletionRequest, RequestMessage, StreamLimits, ToolCall,
        wire::responses::request::{RequestPlan, build},
    };
    use std::path::Path;

    fn parts() -> Vec<AssistantPart> {
        vec![
            AssistantPart::Text {
                text: "See [docs].".into(),
                item: ItemTag {
                    id: Some("msg_1".into()),
                    phase: Some("commentary".into()),
                    replay: None,
                }
                .boxed(),
            },
            AssistantPart::Text {
                text: "Plain.".into(),
                item: None,
            },
            AssistantPart::ToolCall {
                call: ToolCall {
                    id: "call_1".into(),
                    name: "read".into(),
                    arguments: json!({"path": "a", "n": 1}),
                },
                item: None,
            },
            AssistantPart::ToolCall {
                call: ToolCall {
                    id: "call_2".into(),
                    name: "read".into(),
                    arguments: json!({"path": "b"}),
                },
                item: None,
            },
        ]
    }

    fn outputs() -> Vec<Value> {
        vec![
            json!({"type": "message", "id": "msg_1", "role": "assistant", "phase": "commentary",
                   "content": [{"type": "output_text", "text": "See [docs].",
                                "annotations": [{"type": "url_citation", "url": "https://example.invalid/"}]}]}),
            json!({"type": "message", "id": "msg_2", "role": "assistant",
                   "content": [{"type": "output_text", "text": "Plain.", "annotations": []}]}),
            json!({"type": "function_call", "id": "fc_1", "call_id": "call_1", "name": "read",
                   "namespace": "quip", "arguments": "{\"path\": \"a\", \"n\": 1}"}),
            json!({"type": "function_call", "id": "fc_2", "call_id": "call_2", "name": "read",
                   "namespace": "quip", "arguments": "{\"path\":\"b\"}"}),
        ]
    }

    fn replayed(
        parts: &[AssistantPart],
        endpoint: &EndpointKey,
        model: &str,
        strip: bool,
    ) -> Vec<Value> {
        let limits = StreamLimits::default();
        let plan = RequestPlan {
            model,
            endpoint,
            effort: None,
            summary: None,
            verbosity: None,
            prompt_cache_key: None,
            strip_seals: strip,
            seals: None,
            images: true,
            limits: &limits,
        };
        let request = CompletionRequest {
            messages: vec![RequestMessage::Assistant {
                parts: parts.to_vec(),
            }],
            ..CompletionRequest::default()
        };
        build(&request, &plan).unwrap().body["input"]
            .as_array()
            .unwrap()
            .clone()
    }

    #[test]
    fn only_what_quip_would_change_is_recorded() {
        let endpoint = EndpointKey::codex_pipe(Path::new("/nonexistent-home"), "gw");
        let mut parts = parts();
        attach(&mut parts, &outputs(), &endpoint, "gpt-test");
        let replays: Vec<Option<&ItemReplay>> = parts
            .iter()
            .map(|part| match part {
                AssistantPart::Text { item, .. } | AssistantPart::ToolCall { item, .. } => {
                    item.as_deref().and_then(|tag| tag.replay.as_deref())
                }
                AssistantPart::Thinking { .. } => None,
            })
            .collect();
        assert!(replays[0].is_some(), "annotations");
        assert!(replays[1].is_none(), "empty annotations change nothing");
        assert!(replays[2].is_some(), "the model's spacing");
        assert!(replays[3].is_none(), "already compact");
        let first = replays[0].unwrap();
        assert_eq!(
            (first.endpoint.as_str(), first.model.as_str()),
            (endpoint.as_str(), "gpt-test")
        );
        // The tag keeps its id and phase.
        assert!(
            matches!(&parts[0], AssistantPart::Text { item: Some(tag), .. }
            if tag.id.as_deref() == Some("msg_1") && tag.phase.as_deref() == Some("commentary"))
        );
    }

    /// The record replays only for the pipe endpoint and model it came
    /// from: not for another model, another home or provider, the direct
    /// path, or a request with seals stripped.
    #[test]
    fn records_replay_only_for_the_same_pipe_endpoint_and_model() {
        let endpoint = EndpointKey::codex_pipe(Path::new("/nonexistent-home"), "gw");
        let mut parts = parts();
        attach(&mut parts, &outputs(), &endpoint, "gpt-test");
        let same = replayed(&parts, &endpoint, "gpt-test", false);
        assert_eq!(same[0]["content"], outputs()[0]["content"]);
        assert_eq!(same[2]["arguments"], "{\"path\": \"a\", \"n\": 1}");

        let direct = EndpointKey::new(
            crate::external::http::Family::OpenAiResponses,
            &quip_external_config::claude::credentials::BaseUrl::parse("https://api.openai.com/v1")
                .unwrap(),
        );
        let others = [
            (
                EndpointKey::codex_pipe(Path::new("/nonexistent-home"), "gw"),
                "gpt-other",
                false,
            ),
            (
                EndpointKey::codex_pipe(Path::new("/other-home"), "gw"),
                "gpt-test",
                false,
            ),
            (
                EndpointKey::codex_pipe(Path::new("/nonexistent-home"), "openai"),
                "gpt-test",
                false,
            ),
            (direct, "gpt-test", false),
            (endpoint.clone(), "gpt-test", true),
        ];
        for (key, model, strip) in &others {
            let items = replayed(&parts, key, model, *strip);
            assert_eq!(
                items[0]["content"],
                json!([{"type": "output_text", "text": "See [docs]."}]),
                "{model} {strip}"
            );
            assert_eq!(
                items[2]["arguments"], "{\"path\":\"a\",\"n\":1}",
                "{model} {strip}"
            );
        }
    }

    #[test]
    fn a_record_over_the_cap_is_not_kept() {
        let endpoint = EndpointKey::codex_pipe(Path::new("/nonexistent-home"), "gw");
        let mut parts = vec![AssistantPart::tool_call(ToolCall {
            id: "call_1".into(),
            name: "write".into(),
            arguments: json!({"text": "x".repeat(MAX_ITEM_REPLAY_BYTES)}),
        })];
        let raw = format!("{{\"text\": \"{}\"}}", "x".repeat(MAX_ITEM_REPLAY_BYTES));
        let outputs = [
            json!({"type": "function_call", "call_id": "call_1", "name": "write", "arguments": raw}),
        ];
        attach(&mut parts, &outputs, &endpoint, "gpt-test");
        assert!(matches!(
            &parts[0],
            AssistantPart::ToolCall { item: None, .. }
        ));
    }
}
