//! The codex-pipe provider's C2 behaviour against `quip-fake-codex-appserver`
//! (CP §6, §11, §12): Codex's turn errors as EP's classes, the interrupt at
//! Codex's first visible retry, the pre-flight echo audit, and the
//! projection goldens with Codex's normalizations.
//!
//! The goldens live in `tests/fixtures/external/codex_pipe/`; run with
//! `QUIP_UPDATE_GOLDENS=1` to rewrite them after an intended change.

#[path = "support/codex_fake.rs"]
mod codex_fake;

use codex_fake::*;
use quip_models::{
    AssistantPart, ErrorKind, RequestMessage, TransientCause,
    wire::{
        codex_pipe::{
            CodexPipeSettings, HISTORY_METADATA, PURITY, PureCatalog, RATE_LIMIT_FLOOR_MS,
        },
        seals::SealMemory,
    },
};
use quip_types::{ReasoningSeal, SealFamily, SealKind};
use serde_json::{Value, json};

/// A usage limit stops the run with Codex's message, which names the reset
/// time; nothing retries it.
#[tokio::test(flavor = "multi_thread")]
async fn a_usage_limit_is_quota_exhausted_with_codex_message() {
    let mut fake = Fake::start("usage_limit");
    let provider = fake.provider(fake.settings(PROVIDER));
    let mut stream = provider.stream(hello()).await.unwrap();
    let (_, error) = drain(&mut stream).await;
    let error = error.expect("the turn failed");
    assert_eq!(error.kind, ErrorKind::QuotaExhausted);
    assert!(
        error.message.contains("try again at 3:05 PM"),
        "{}",
        error.message
    );
    assert!(!error.is_transient());
    let record = fake.released(1).await;
    no_violations(&record);
    assert_eq!(len(&record, "requests"), 1);
}

/// A rate limit is retried by Quip after the message's hint.
#[tokio::test(flavor = "multi_thread")]
async fn a_rate_limit_waits_for_the_hint() {
    let mut fake = Fake::start("rate_limited");
    let provider = fake.provider(fake.settings(PROVIDER));
    let mut stream = provider.stream(hello()).await.unwrap();
    let (_, error) = drain(&mut stream).await;
    let error = error.expect("the turn failed");
    assert_eq!(error.kind, ErrorKind::RateLimited);
    assert_eq!(error.transient, Some(TransientCause::RateLimited));
    assert_eq!(error.retry_after_ms, Some(7_000));
    assert!(error.retry_after_ms >= Some(RATE_LIMIT_FLOOR_MS));
    fake.released(1).await;
}

/// At the first error Codex says it will retry, the step fails as
/// transient and the turn is interrupted, so Codex makes no further
/// request and Quip's model-retry decides (CP §11.2, §25 D3).
#[tokio::test(flavor = "multi_thread")]
async fn the_first_visible_retry_interrupts_the_turn() {
    let mut fake = Fake::start("stream_retry");
    let provider = fake.provider(fake.settings(PROVIDER));
    let mut stream = provider.stream(hello()).await.unwrap();
    let turn = stream.turn_id().as_str().to_owned();
    let (events, error) = drain(&mut stream).await;
    assert!(texts(&events).is_empty());
    let error = error.expect("the step failed");
    assert!(error.is_transient(), "{error:?}");
    assert_eq!(error.kind, ErrorKind::Backend);
    assert!(stream.codex_retried());
    let record = fake.released(1).await;
    no_violations(&record);
    assert_eq!(len(&record, "requests"), 1);
    assert!(
        record["interrupts"]
            .as_array()
            .unwrap()
            .iter()
            .any(|interrupt| interrupt["turn"] == turn.as_str()),
        "{}",
        summary(&record)
    );
}

/// What Codex reported that the parsed blocks don't hold, a call's spacing
/// and a message's annotations, goes back on a fresh thread for the same
/// pipe endpoint and model (CP §6.3), and not for another model.
#[tokio::test(flavor = "multi_thread")]
async fn raw_items_replay_on_a_fresh_thread_for_the_same_endpoint_and_model() {
    let mut fake = Fake::start("raw_items");
    let provider = fake.provider(fake.settings(PROVIDER));
    let mut stream = provider.stream(hello()).await.unwrap();
    let (_, error) = drain(&mut stream).await;
    assert_eq!(error, None);
    let response = stream.into_result().unwrap();
    let call = response.tool_calls[0].clone();
    let follow_up = |parts| {
        request(
            vec![
                RequestMessage::system("You are Quip."),
                RequestMessage::user("hi"),
                RequestMessage::Assistant { parts },
                RequestMessage::tool(call.id.clone(), "contents"),
            ],
            &["read"],
        )
    };
    fake.released(1).await;
    let mut stream = provider
        .stream(follow_up(response.parts.clone()))
        .await
        .unwrap();
    let (_, error) = drain(&mut stream).await;
    assert_eq!(error, None);
    let record = fake.released(2).await;
    no_violations(&record);
    let input = record["requests"][1]["input"].as_array().unwrap().clone();
    let message = input
        .iter()
        .find(|item| item["role"] == "assistant")
        .unwrap();
    assert_eq!(
        message["content"][0]["annotations"][0]["url"],
        "https://docs.invalid/"
    );
    let replayed = input
        .iter()
        .find(|item| item["type"] == "function_call")
        .unwrap();
    assert_eq!(replayed["arguments"], "{\"path\": \"a.txt\",  \"n\": 1}");

    // The same parts for another model on the same pipe: Quip's own
    // projection, with no record.
    let parts = response.parts.clone();
    let renamed = provider.with_settings(CodexPipeSettings {
        model: "gpt-other".into(),
        ..fake.settings(PROVIDER)
    });
    let projected = renamed.project(&follow_up(parts)).unwrap();
    let call_item = projected
        .items
        .iter()
        .find(|item| item["type"] == "function_call")
        .unwrap();
    assert_eq!(call_item["arguments"], "{\"path\":\"a.txt\",\"n\":1}");
    let message = projected
        .items
        .iter()
        .find(|item| item["role"] == "assistant")
        .unwrap();
    assert_eq!(
        message["content"],
        serde_json::json!([{"type": "output_text", "text": "See the docs."}])
    );
}

/// A mismatched echo refuses the turn before any request: the fake counts
/// no `turn/start` and no request, and the error names the item by kind,
/// never by content (CP §12.1).
#[tokio::test(flavor = "multi_thread")]
async fn a_mismatched_echo_refuses_the_turn_before_any_request() {
    for (scenario, what) in [
        ("echo_extra_developer", "an extra developer message"),
        (
            "echo_functions_namespace",
            "Codex's own tools (the functions namespace)",
        ),
        ("echo_changed", "a user message Codex changed"),
    ] {
        let mut fake = Fake::start(scenario);
        let provider = fake.provider(fake.settings(PROVIDER));
        let error = provider.stream(hello()).await.unwrap_err();
        assert_eq!(error.kind, ErrorKind::Refused, "{scenario}");
        assert_eq!(error.provider_code.as_deref(), Some(PURITY), "{scenario}");
        assert!(
            error.message.contains(what),
            "{scenario}: {}",
            error.message
        );
        assert!(!error.message.contains("permissions"), "{}", error.message);
        assert!(!error.message.contains("exec_command"), "{}", error.message);
        let record = fake.released(1).await;
        no_violations(&record);
        assert!(frames(&record, "turn/start").is_empty(), "{scenario}");
        assert_eq!(len(&record, "requests"), 0, "{scenario}");
    }
}

/// A model that takes its tools in the request's `tools` field keeps
/// neither them nor the system prompt in its history, as real Codex 0.175
/// does for gpt-5.5: the only echo is the injected item's, and the request
/// starts with the system prompt, then the history.
#[tokio::test(flavor = "multi_thread")]
async fn a_model_without_the_lite_shape_has_no_scaffold_echoes() {
    let mut fake = Fake::start("text");
    let source = serde_json::json!({"models": [{"slug": MODEL}]});
    let catalog = PureCatalog::build(source.to_string().as_bytes(), &[MODEL])
        .unwrap()
        .write(&fake.state().join("catalog"))
        .unwrap();
    assert!(!catalog.lite(MODEL));
    let provider = fake.provider(CodexPipeSettings::new(MODEL, PROVIDER, catalog));
    let mut stream = provider.stream(hello()).await.unwrap();
    let (_, error) = drain(&mut stream).await;
    assert_eq!(error, None);
    assert_eq!(stream.echoes(), 1);
    drop(stream);
    let record = fake.released(1).await;
    no_violations(&record);
    let input = record["requests"][0]["input"].as_array().unwrap();
    let texts: Vec<(&str, &str)> = input
        .iter()
        .map(|item| {
            (
                item["role"].as_str().unwrap(),
                item["content"][0]["text"].as_str().unwrap(),
            )
        })
        .collect();
    assert_eq!(texts, [("developer", "You are Quip."), ("user", "hi")]);
}

/// Answered calls have no pre-flight point: Codex sends the request as soon
/// as the last answer arrives. Its records of the outputs are checked after
/// the fact, and one Codex changed fails the step as impure (CP §12.1).
#[tokio::test(flavor = "multi_thread")]
async fn a_tool_result_codex_records_changed_fails_the_step_after_the_fact() {
    let mut fake = Fake::start("changed_output");
    let mut settings = fake.settings(PROVIDER);
    settings.session = Some("chat-1".into());
    let provider = fake.provider(settings);
    let opening = vec![
        RequestMessage::system("You are Quip."),
        RequestMessage::user("Look up two things."),
    ];
    let mut first = provider
        .stream(request(opening.clone(), &["read", "write"]))
        .await
        .unwrap();
    let (_, error) = drain(&mut first).await;
    assert_eq!(error, None);
    assert!(first.parked());
    let response = first.result().unwrap().clone();
    drop(first);
    let mut answered = opening;
    answered.push(RequestMessage::Assistant {
        parts: response.parts.clone(),
    });
    for (call, text) in [("call_1_1", "one"), ("call_1_2", "two")] {
        answered.push(RequestMessage::tool(call, text));
    }
    let mut second = provider
        .stream(request(answered, &["read", "write"]))
        .await
        .unwrap();
    let (_, error) = drain(&mut second).await;
    let error = error.expect("the step failed");
    assert_eq!(error.provider_code.as_deref(), Some(PURITY));
    assert!(
        error.message.contains("a tool result Codex changed"),
        "{}",
        error.message
    );
    assert!(second.audit_failed());
    assert!(!second.parked());
    drop(second);
    no_violations(&fake.released(1).await);
}

/// A bad request about replayed reasoning is retried once, on a fresh
/// thread, with every seal stripped; the chat's seal memory retires the
/// seals and the stream says so (CP §6.3).
#[tokio::test(flavor = "multi_thread")]
async fn a_bad_request_about_seals_is_retried_once_without_them() {
    let mut fake = Fake::start("bad_request_seals");
    let memory = std::sync::Arc::new(SealMemory::default());
    let mut settings = fake.settings(PROVIDER);
    settings.seals = Some(std::sync::Arc::clone(&memory));
    let provider = fake.provider(settings);
    let seal = ReasoningSeal {
        family: SealFamily::OpenAiResponses,
        model: MODEL.into(),
        endpoint: provider.endpoint_key().as_str().into(),
        kind: SealKind::Encrypted,
        payload: "gAAAA-earlier-sealed".into(),
        item_id: Some("rs_earlier".into()),
        summary: vec!["Earlier.".into()],
    };
    let history = request(
        vec![
            RequestMessage::system("You are Quip."),
            RequestMessage::user("hi"),
            RequestMessage::Assistant {
                parts: vec![
                    AssistantPart::Thinking {
                        text: "Earlier.".into(),
                        seal: Some(Box::new(seal)),
                    },
                    AssistantPart::text("Hello."),
                ],
            },
            RequestMessage::user("again"),
        ],
        &["read"],
    );
    assert!(provider.project(&history).unwrap().carries_seals);
    let mut stream = provider.stream(history).await.unwrap();
    let (events, error) = drain(&mut stream).await;
    assert_eq!(error, None);
    assert_eq!(texts(&events), ["Hello", " from Codex."]);
    assert!(stream.seals_stripped());
    assert!(memory.is_stale("gAAAA-earlier-sealed"));
    assert_eq!(memory.epoch(), 1);
    drop(stream);
    let record = fake.released(2).await;
    no_violations(&record);
    assert_eq!(record["threads_started"], 2);
    let requests = record["requests"].as_array().unwrap();
    assert_eq!(requests.len(), 2);
    let reasoning = |request: &serde_json::Value| {
        request["input"]
            .as_array()
            .unwrap()
            .iter()
            .any(|item| item["type"] == "reasoning")
    };
    assert!(reasoning(&requests[0]));
    assert!(!reasoning(&requests[1]));
}

/// A PNG of `width` by `height` pixels in one colour.
fn png(width: u32, height: u32) -> Vec<u8> {
    let mut bytes = Vec::new();
    image::DynamicImage::ImageRgba8(image::RgbaImage::from_pixel(
        width,
        height,
        image::Rgba([40, 80, 120, 255]),
    ))
    .write_to(
        &mut std::io::Cursor::new(&mut bytes),
        image::ImageFormat::Png,
    )
    .unwrap();
    bytes
}

fn data_url(media_type: &str, bytes: &[u8]) -> String {
    use base64::Engine as _;
    format!(
        "data:{media_type};base64,{}",
        base64::engine::general_purpose::STANDARD.encode(bytes)
    )
}

/// A 1 x 1 GIF, which Codex always re-encodes as PNG.
const GIF: &[u8] = b"GIF89a\x01\x00\x01\x00\x80\x00\x00\x00\x00\x00\xff\xff\xff!\xf9\x04\x01\x00\x00\x00\x00,\x00\x00\x00\x00\x01\x00\x01\x00\x00\x02\x02D\x01\x00;";

/// When Codex recorded the golden's items, in its history metadata.
const RECORDED: f64 = 1_765_400_000.25;

/// The history metadata Codex 0.175.0 stamps on an item injected on turn
/// `auto-compact-0`, as the spike's captures of the real binary show it:
/// the turn on every message, call, output and reasoning item; a creation
/// time on every message but an assistant one, and on every output; for a
/// message, one content kind per part, `unknown` unless `special` gives the
/// kind and provenance of one of Codex's own records.
fn history_metadata(item: &Value, special: Option<(&str, Value)>) -> Option<Value> {
    let kind = item["type"].as_str()?;
    let created = match kind {
        "message" => item["role"] != "assistant",
        "function_call_output" => true,
        "function_call" | "reasoning" => false,
        _ => return None,
    };
    let mut metadata = json!({"turn_id": "auto-compact-0"});
    if created {
        metadata["create_time"] = json!(RECORDED);
    }
    if kind == "message" {
        let parts = item["content"].as_array().map_or(0, Vec::len);
        let (name, provenance) = match special {
            Some((name, provenance)) => (name, Some(provenance)),
            None => ("unknown", None),
        };
        metadata["content_item_kinds"] = json!(vec![name; parts]);
        if let Some(provenance) = provenance {
            metadata["content_item_metadata"] =
                json!(vec![json!({"provenance": provenance}); parts]);
        }
    }
    Some(metadata)
}

/// The items as Codex 0.175.0 records them, in the shapes the spike's
/// captures of the real binary show, with every normalization of CP §6.2
/// the projection leaves it: an id on each item without one, `content` and
/// `encrypted_content` on reasoning, a GIF re-encoded as PNG, and Codex's
/// history metadata on each item. Images keep the `original` detail they
/// were sent with, as Codex records it for a model with its unified image
/// budget. Ids are numbered for the golden.
fn as_codex_records(items: &[Value]) -> Vec<Value> {
    let mut next = 0;
    items
        .iter()
        .map(|item| {
            let mut item = item.clone();
            let object = item.as_object_mut().unwrap();
            let prefix = match object["type"].as_str() {
                Some("message") => Some("msg"),
                Some("function_call") => Some("fc"),
                Some("function_call_output") => Some("fco"),
                _ => None,
            };
            if let Some(prefix) = prefix
                && !object.contains_key("id")
            {
                next += 1;
                object.insert("id".into(), json!(format!("{prefix}_codex{next:02}")));
            }
            if object["type"] == "reasoning" {
                object.entry("content").or_insert(Value::Null);
                object.entry("encrypted_content").or_insert(Value::Null);
            }
            for field in ["content", "output"] {
                let Some(Value::Array(parts)) = object.get_mut(field) else {
                    continue;
                };
                for part in parts
                    .iter_mut()
                    .filter(|part| part["type"] == "input_image")
                {
                    let part = part.as_object_mut().unwrap();
                    if part["image_url"]
                        .as_str()
                        .is_some_and(|url| url.starts_with("data:image/gif"))
                    {
                        part.insert("image_url".into(), json!(data_url("image/png", &png(1, 1))));
                    }
                }
            }
            if let Some(metadata) = history_metadata(&item, None) {
                item[HISTORY_METADATA] = metadata;
            }
            item
        })
        .collect()
}

/// The projection of a history with every element of CP §6.1, and Codex's
/// records of it with every normalization of CP §6.2, match the goldens;
/// the audit accepts those records and refuses each change that isn't a
/// normalization. A replay record and a seal go back only to this pipe
/// endpoint and model: another model on the endpoint gets the parsed text
/// and the reasoning's summary, and another endpoint neither.
#[tokio::test(flavor = "multi_thread")]
async fn the_projection_and_codex_records_of_it_match_the_goldens() {
    use quip_models::wire::codex_pipe::{
        ImageDetail, Scaffold, audit, check_pairs, fit_images, history_name,
    };
    use quip_models::{ImageSource, ToolCall, UserContent};
    use quip_types::{ItemReplay, ItemTag};

    let fake = Fake::start("text");
    let provider = fake.provider(fake.settings(PROVIDER));
    let endpoint = provider.endpoint_key().as_str().to_owned();
    let seal = |model: &str, endpoint: &str, id: &str, summary: &str| {
        Some(Box::new(ReasoningSeal {
            family: SealFamily::OpenAiResponses,
            model: model.into(),
            endpoint: endpoint.into(),
            kind: SealKind::Encrypted,
            payload: format!("gAAAA-golden-{id}"),
            item_id: Some(id.into()),
            summary: vec![summary.into()],
        }))
    };
    let tag = |id: &str, phase: Option<&str>, model: &str, raw: Value| {
        Some(Box::new(ItemTag {
            id: Some(id.into()),
            phase: phase.map(str::to_owned),
            replay: Some(Box::new(ItemReplay {
                endpoint: endpoint.clone(),
                model: model.into(),
                raw: raw.to_string(),
            })),
        }))
    };
    let annotated = json!([{"type": "output_text", "text": "See the docs.", "annotations": [
        {"type": "url_citation", "start_index": 8, "end_index": 12,
         "url": "https://docs.invalid/", "title": "Docs"}]}]);
    let image = |bytes: &[u8], media_type: &str| ImageSource::Inline {
        media_type: media_type.into(),
        bytes: bytes.to_vec(),
    };
    let history = request(
        vec![
            RequestMessage::system("You are Quip."),
            RequestMessage::User {
                content: vec![
                    UserContent::Text("Look at these.".into()),
                    UserContent::Image(image(&png(4, 3), "image/png")),
                    // Labelled by its bytes, not by what it claims.
                    UserContent::Image(image(GIF, "image/png")),
                    UserContent::Image(image(&png(3000, 10), "image/png")),
                ],
            },
            // This pipe endpoint and model: the seal, the ids, the phase and
            // the replay records.
            RequestMessage::Assistant {
                parts: vec![
                    AssistantPart::Thinking {
                        text: "Planned.".into(),
                        seal: seal(MODEL, &endpoint, "rs_golden_1", "Planned."),
                    },
                    AssistantPart::Text {
                        text: "See the docs.".into(),
                        item: tag("msg_golden_1", Some("commentary"), MODEL, annotated.clone()),
                    },
                    AssistantPart::ToolCall {
                        call: ToolCall {
                            id: "call_golden_1".into(),
                            name: "read".into(),
                            arguments: json!({"path": "a.txt", "n": 1}),
                        },
                        item: tag(
                            "fc_golden_1",
                            None,
                            MODEL,
                            json!("{\"path\": \"a.txt\",  \"n\": 1}"),
                        ),
                    },
                ],
            },
            RequestMessage::tool("call_golden_1", "contents of a.txt"),
            RequestMessage::system("The user stepped away."),
            // Another model on this endpoint: no record, the summary only.
            RequestMessage::Assistant {
                parts: vec![
                    AssistantPart::Thinking {
                        text: "Older.".into(),
                        seal: seal("gpt-older", &endpoint, "rs_golden_2", "Older."),
                    },
                    AssistantPart::Text {
                        text: "See the docs.".into(),
                        item: tag("msg_golden_2", Some("final_answer"), "gpt-older", annotated),
                    },
                ],
            },
            RequestMessage::user("And now?"),
            // Another endpoint, and an imported call id.
            RequestMessage::Assistant {
                parts: vec![
                    AssistantPart::Thinking {
                        text: "Direct.".into(),
                        seal: seal(MODEL, "0123456789abcdef", "rs_golden_3", "Direct."),
                    },
                    AssistantPart::ToolCall {
                        call: ToolCall {
                            id: "toolu_01GoldenImported".into(),
                            name: "write".into(),
                            arguments: json!({"n": 2}),
                        },
                        item: None,
                    },
                ],
            },
            RequestMessage::Tool {
                call_id: "toolu_01GoldenImported".into(),
                content: "written".into(),
                images: vec![image(&png(2, 2), "image/png")],
                image_frame: None,
            },
            RequestMessage::user("Go on."),
        ],
        &["write", "read"],
    );
    let projected = provider.project(&history).unwrap();
    let mut sent = projected.items.clone();
    let detail = provider.image_detail();
    assert_eq!(detail, ImageDetail::Original);
    fit_images(&mut sent, detail).unwrap();
    check_pairs(&sent).unwrap();
    golden(
        "projection",
        &json!({
            "base_instructions": projected.base_instructions,
            "tools": serde_json::to_value(&projected.tools).unwrap(),
            "carries_seals": projected.carries_seals,
            "items": sent,
        }),
    );
    // What the golden shows: only this endpoint and model's seal and
    // records go back.
    let reasoning: Vec<&str> = sent
        .iter()
        .filter(|item| item["type"] == "reasoning")
        .filter_map(|item| item["id"].as_str())
        .collect();
    assert_eq!(reasoning, ["rs_golden_1"]);
    let messages: Vec<&Value> = sent
        .iter()
        .filter(|item| item["role"] == "assistant")
        .collect();
    assert_eq!(
        messages[0]["content"][0]["annotations"][0]["url"],
        "https://docs.invalid/"
    );
    assert_eq!(
        messages[1]["content"],
        json!([{"type": "output_text", "text": "See the docs."}])
    );
    assert!(messages[1].get("id").is_none());
    let scaffold = Scaffold {
        base_instructions: &projected.base_instructions,
        tools: vec![history_name("read"), history_name("write")],
        in_history: true,
        agents: false,
    };
    // The scaffold as Codex records it, its tools sorted by name, and the
    // system prompt marked as Codex's own.
    let mut instructions = json!({"type": "message", "id": "msg_codex", "role": "developer",
                                  "content": [{"type": "input_text", "text": "You are Quip."}]});
    instructions[HISTORY_METADATA] = history_metadata(
        &instructions,
        Some((
            "model.base_instructions",
            json!({"hook": false, "type": "harness"}),
        )),
    )
    .unwrap();
    let mut records = vec![
        json!({"type": "additional_tools", "id": "at_codex", "role": "developer", "tools": [
            {"type": "namespace", "name": "quip", "description": "Quip tools", "tools": [
                {"type": "function", "name": history_name("read")},
                {"type": "function", "name": history_name("write")}]}]}),
        instructions,
    ];
    records.extend(as_codex_records(&sent));
    golden("codex_records", &json!(records));
    audit(&records, Some(&scaffold), &sent, detail).unwrap();

    // Anything else Codex might do is refused, by kind.
    let position = |kind: &str| {
        records
            .iter()
            .position(|item| item["type"] == kind)
            .unwrap()
    };
    let user = 2;
    let refused = |change: &dyn Fn(&mut Vec<Value>)| {
        let mut changed = records.clone();
        change(&mut changed);
        audit(&changed, Some(&scaffold), &sent, detail).unwrap_err()
    };
    assert_eq!(
        refused(&|records| records[position("reasoning")]["content"] = json!([])),
        "a reasoning item Codex changed"
    );
    assert_eq!(
        refused(&|records| {
            records[user]["content"][1] = json!({"type": "input_text",
                "text": "image content omitted because it could not be processed"});
        }),
        "an image Codex replaced with text"
    );
    assert_eq!(
        refused(&|records| {
            records[user]["content"][1]["image_url"] = json!(data_url("image/png", &png(2, 2)));
        }),
        "an image Codex changed"
    );
    assert_eq!(
        refused(&|records| {
            let tools = records[0]["tools"][0]["tools"].as_array_mut().unwrap();
            tools.reverse();
        }),
        "tools other than Quip's"
    );
    assert_eq!(
        refused(&|records| records[user]["content"][0]["text"] = json!("Look at these. ")),
        "a user message Codex changed"
    );
    assert_eq!(
        refused(&|records| {
            let call = position("function_call");
            records.insert(
                call + 1,
                json!({"type": "function_call_output", "call_id": "call_golden_1",
                       "output": "aborted"}),
            );
        }),
        "an extra tool result"
    );
    assert_eq!(
        refused(&|records| {
            let call = position("function_call");
            records[call]["arguments"] = json!("{\"path\":\"a.txt\",\"n\":1}");
        }),
        "a tool call Codex changed"
    );

    // The orphan guard: a call without its output never reaches Codex.
    let mut orphan = sent.clone();
    let output = orphan
        .iter()
        .position(|item| item["type"] == "function_call_output")
        .unwrap();
    orphan.remove(output);
    assert!(check_pairs(&orphan).is_err());
}
