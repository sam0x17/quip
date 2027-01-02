use super::*;
use crate::external::http::Family;
use quip_external_config::claude::credentials::BaseUrl;
use serde_json::json;

fn endpoint() -> EndpointKey {
    EndpointKey::new(
        Family::OpenAiResponses,
        &BaseUrl::parse("https://api.openai.com/v1").unwrap(),
    )
}

fn mapper() -> EventMapper {
    EventMapper::new("gpt-5.5", endpoint(), StreamLimits::default())
}

fn added(index: u64, item: Value) -> Value {
    json!({"type": "response.output_item.added", "output_index": index, "item": item})
}

fn done(index: u64, item: Value) -> Value {
    json!({"type": "response.output_item.done", "output_index": index, "item": item})
}

fn text_delta(index: u64, delta: &str) -> Value {
    json!({"type": "response.output_text.delta", "item_id": "msg_1", "output_index": index,
           "content_index": 0, "delta": delta})
}

fn summary_delta(index: u64, summary: u64, delta: &str) -> Value {
    json!({"type": "response.reasoning_summary_text.delta", "item_id": "rs_1",
           "output_index": index, "summary_index": summary, "delta": delta})
}

fn arguments_delta(index: u64, delta: &str) -> Value {
    json!({"type": "response.function_call_arguments.delta", "item_id": "fc_1",
           "output_index": index, "delta": delta})
}

fn completed() -> Value {
    json!({"type": "response.completed", "response": {"id": "resp_1", "status": "completed",
        "model": "gpt-5.5-2026-04-01",
        "usage": {"input_tokens": 5200, "input_tokens_details": {"cached_tokens": 4096},
                  "output_tokens": 58, "output_tokens_details": {"reasoning_tokens": 31},
                  "total_tokens": 5258}}})
}

fn incomplete(reason: &str) -> Value {
    json!({"type": "response.incomplete", "response": {"id": "resp_1", "status": "incomplete",
        "incomplete_details": {"reason": reason},
        "usage": {"input_tokens": 10, "output_tokens": 4}}})
}

fn feed(mapper: &mut EventMapper, events: &[Value]) -> Vec<ModelEvent> {
    events
        .iter()
        .flat_map(|event| mapper.on_event(event).unwrap())
        .collect()
}

fn call_item(call_id: &str, name: &str, arguments: &str) -> Value {
    json!({"type": "function_call", "id": "fc_1", "call_id": call_id, "name": name,
           "arguments": arguments})
}

#[test]
fn secret_arguments_must_agree_across_stream_and_final_items() {
    let raw = crate::secret_use::EXAMPLE;
    let duplicate = raw.replace(r#""owner":"#, r#""owner":"other","owner":"#);
    let item = |args: &str| call_item("call_a", "secret_request", args);
    for changed in [
        done(0, item(raw)),
        json!({"type":"response.function_call_arguments.done","output_index":0,"arguments":raw}),
        done(0, call_item("call_a", "read", &duplicate)),
        done(0, call_item("call_b", "secret_request", &duplicate)),
    ] {
        let mut stream = mapper();
        feed(
            &mut stream,
            &[added(0, item("")), arguments_delta(0, &duplicate)],
        );
        assert!(stream.partial().tool_calls[0].arguments.is_empty());
        assert_eq!(
            stream.on_event(&changed).unwrap_err(),
            crate::secret_use::invalid()
        );
    }
    for input in [raw, duplicate.as_str()] {
        let mut stream = mapper();
        feed(&mut stream, &[done(0, item(input)), completed()]);
        assert_eq!(stream.finish().is_ok(), input == raw);
    }
}

/// EP §5.3.2's synthetic stream, event by event.
#[test]
fn the_synthetic_stream_maps_to_its_events_and_journaled_parts() {
    let mut mapper = mapper();
    let events = feed(
        &mut mapper,
        &[
            json!({"type": "response.created",
                   "response": {"id": "resp_synth", "status": "in_progress"}}),
            added(
                0,
                json!({"type": "reasoning", "id": "rs_synth", "summary": []}),
            ),
            summary_delta(0, 0, "The module re-exports parse."),
            done(
                0,
                json!({"type": "reasoning", "id": "rs_synth",
                       "summary": [{"type": "summary_text", "text": "The module re-exports parse."}],
                       "encrypted_content": "ENCRYPTED-SYNTHETIC-2"}),
            ),
            added(
                1,
                json!({"type": "message", "id": "msg_synth", "role": "assistant", "content": [],
                       "phase": "final_answer"}),
            ),
            text_delta(1, "It exports `parse`."),
            done(
                1,
                json!({"type": "message", "id": "msg_synth", "role": "assistant",
                       "content": [{"type": "output_text", "text": "It exports `parse`."}],
                       "phase": "final_answer"}),
            ),
            completed(),
        ],
    );
    let seal = Box::new(ReasoningSeal {
        family: SealFamily::OpenAiResponses,
        model: "gpt-5.5".into(),
        endpoint: endpoint().as_str().into(),
        kind: SealKind::Encrypted,
        payload: "ENCRYPTED-SYNTHETIC-2".into(),
        item_id: Some("rs_synth".into()),
        summary: vec!["The module re-exports parse.".into()],
    });
    let usage = TokenUsage {
        input: 1_104,
        output: 58,
        cache_read: 4_096,
        cache_write: 0,
        generation: None,
    };
    assert_eq!(
        events,
        [
            ModelEvent::Boundary(BlockKind::Thinking),
            ModelEvent::Thinking("The module re-exports parse.".into()),
            ModelEvent::Seal(seal.clone()),
            ModelEvent::Boundary(BlockKind::Text),
            ModelEvent::Text("It exports `parse`.".into()),
            ModelEvent::Usage(usage.clone()),
            ModelEvent::Finish(FinishReason::Stop),
        ]
    );
    assert!(mapper.is_complete());
    assert_eq!(mapper.served_model(), Some("gpt-5.5-2026-04-01"));
    let response = mapper.finish().unwrap();
    assert_eq!(
        response.parts,
        [
            AssistantPart::Thinking {
                text: "The module re-exports parse.".into(),
                seal: Some(seal),
            },
            AssistantPart::Text {
                text: "It exports `parse`.".into(),
                item: Some(Box::new(ItemTag {
                    id: Some("msg_synth".into()),
                    phase: Some("final_answer".into()),
                    replay: None,
                })),
            },
        ]
    );
    assert_eq!(response.text, "It exports `parse`.");
    assert_eq!(response.thinking, "The module re-exports parse.");
    assert_eq!(response.usage, usage);
    assert_eq!(response.finish_reason, FinishReason::Stop);
    assert_eq!(response.refusal, None);
}

fn tag(id: Option<&str>, phase: Option<&str>) -> Option<Box<ItemTag>> {
    ItemTag {
        id: id.map(str::to_owned),
        phase: phase.map(str::to_owned),
        replay: None,
    }
    .boxed()
}

/// gpt-5.5 marks a preamble before a tool call `commentary`; the part keeps
/// that phase and each item's own id, which a later request sends back.
#[test]
fn messages_keep_their_id_and_phase_and_calls_their_id() {
    let mut mapper = mapper();
    feed(
        &mut mapper,
        &[
            added(0, json!({"type": "reasoning", "id": "rs_1", "summary": []})),
            done(
                0,
                json!({"type": "reasoning", "id": "rs_1", "summary": [],
                       "encrypted_content": "ENC-1"}),
            ),
            // The phase arrives with the item's start; its end leaves it
            // out.
            added(
                1,
                json!({"type": "message", "id": "msg_1", "role": "assistant", "content": [],
                       "phase": "commentary"}),
            ),
            text_delta(1, "I'll read it."),
            done(
                1,
                json!({"type": "message", "id": "msg_1", "role": "assistant",
                       "content": [{"type": "output_text", "text": "I'll read it."}]}),
            ),
            added(2, call_item("call_1", "read", "")),
            arguments_delta(2, "{\"path\":\"a\"}"),
            done(2, call_item("call_1", "read", "{\"path\":\"a\"}")),
            completed(),
        ],
    );
    let response = mapper.finish().unwrap();
    assert_eq!(
        response.parts[1..],
        [
            AssistantPart::Text {
                text: "I'll read it.".into(),
                item: tag(Some("msg_1"), Some("commentary")),
            },
            AssistantPart::ToolCall {
                call: ToolCall {
                    id: "call_1".into(),
                    name: "read".into(),
                    arguments: json!({"path": "a"}),
                },
                item: tag(Some("fc_1"), None),
            },
        ]
    );
    // The executable call is the same call, without the tag.
    assert_eq!(response.tool_calls[0].id, "call_1");
}

#[test]
fn an_item_end_overrides_its_start_and_odd_ids_and_phases_are_dropped() {
    let mut mapper = mapper();
    feed(
        &mut mapper,
        &[
            added(
                0,
                json!({"type": "message", "id": "msg_0", "role": "assistant", "content": [],
                       "phase": "commentary"}),
            ),
            text_delta(0, "Stable answer."),
            done(
                0,
                json!({"type": "message", "id": "msg_0", "role": "assistant",
                       "phase": "partial_answer",
                       "content": [{"type": "output_text", "text": "Stable answer."}]}),
            ),
            // Only its end: the item's text, id and phase still arrive.
            done(
                1,
                json!({"type": "message", "id": "msg_1", "role": "assistant",
                       "phase": "final_answer",
                       "content": [{"type": "output_text", "text": " Done."}]}),
            ),
            added(
                2,
                json!({"type": "message", "id": "msg 2", "role": "assistant", "content": [],
                       "phase": "Final Answer"}),
            ),
            text_delta(2, " Odd."),
            done(
                3,
                json!({"type": "message", "role": "assistant", "phase": 7,
                       "content": [{"type": "output_text", "text": " Bare."}]}),
            ),
            completed(),
        ],
    );
    let response = mapper.finish().unwrap();
    assert_eq!(
        response.parts,
        [
            AssistantPart::Text {
                text: "Stable answer.".into(),
                item: tag(Some("msg_0"), Some("partial_answer")),
            },
            AssistantPart::Text {
                text: " Done.".into(),
                item: tag(Some("msg_1"), Some("final_answer")),
            },
            AssistantPart::text(" Odd."),
            AssistantPart::text(" Bare."),
        ]
    );
}

#[test]
fn summary_parts_are_separated_and_raw_reasoning_streams_as_thinking() {
    let mut mapper = mapper();
    let events = feed(
        &mut mapper,
        &[
            added(0, json!({"type": "reasoning", "id": "rs_1", "summary": []})),
            summary_delta(0, 0, "First"),
            summary_delta(0, 0, " part."),
            json!({"type": "response.reasoning_summary_part.added", "output_index": 0,
                   "summary_index": 1, "part": {"type": "summary_text", "text": ""}}),
            summary_delta(0, 1, "Second part."),
            done(
                0,
                json!({"type": "reasoning", "id": "rs_1", "summary": [
                    {"type": "summary_text", "text": "First part."},
                    {"type": "summary_text", "text": "Second part."}],
                    "encrypted_content": "ENC"}),
            ),
            json!({"type": "response.reasoning_text.delta", "output_index": 1,
                   "content_index": 0, "delta": "raw thoughts"}),
            completed(),
        ],
    );
    let thinking: String = events
        .iter()
        .filter_map(|event| match event {
            ModelEvent::Thinking(text) => Some(text.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(thinking, "First part.\n\nSecond part.raw thoughts");
    let response = mapper.finish().unwrap();
    assert_eq!(response.thinking, thinking);
    let AssistantPart::Thinking { text, seal } = &response.parts[0] else {
        panic!("{:?}", response.parts);
    };
    assert_eq!(text, "First part.\n\nSecond part.");
    assert_eq!(
        seal.as_ref().unwrap().summary,
        ["First part.", "Second part."]
    );
    assert_eq!(
        response.parts[1],
        AssistantPart::Thinking {
            text: "raw thoughts".into(),
            seal: None
        }
    );
}

#[test]
fn function_calls_stream_their_arguments_and_the_final_ones_win() {
    let mut mapper = mapper();
    let events = feed(
        &mut mapper,
        &[
            added(0, call_item("call_a", "read", "")),
            arguments_delta(0, "{\"path\":"),
            arguments_delta(0, "\"src/lib.rs\"}"),
            added(1, call_item("call_b", "grep", "")),
            arguments_delta(1, "{\"pattern\":\"pars"),
            done(0, call_item("call_a", "read", "{\"path\":\"src/lib.rs\"}")),
            done(1, call_item("call_b", "grep", "{\"pattern\":\"parse\"}")),
            completed(),
        ],
    );
    assert_eq!(
        events[..3],
        [
            ModelEvent::Boundary(BlockKind::ToolCall),
            ModelEvent::ToolCallFragment {
                index: 0,
                id: Some("call_a".into()),
                name: Some("read".into()),
                arguments: String::new(),
            },
            ModelEvent::ToolCallFragment {
                index: 0,
                id: None,
                name: None,
                arguments: "{\"path\":".into(),
            },
        ]
    );
    assert!(events.contains(&ModelEvent::ToolCallFragment {
        index: 1,
        id: Some("call_b".into()),
        name: Some("grep".into()),
        arguments: String::new(),
    }));
    assert_eq!(
        events.last(),
        Some(&ModelEvent::Finish(FinishReason::ToolCalls))
    );
    let response = mapper.finish().unwrap();
    assert_eq!(response.finish_reason, FinishReason::ToolCalls);
    assert_eq!(
        response
            .tool_calls
            .iter()
            .map(|call| (call.id.as_str(), call.arguments.clone()))
            .collect::<Vec<_>>(),
        [
            ("call_a", json!({"path": "src/lib.rs"})),
            ("call_b", json!({"pattern": "parse"})),
        ]
    );
    assert_eq!(response.parts.len(), 2);
    assert_eq!(
        mapper.partial().tool_calls[1].arguments,
        "{\"pattern\":\"parse\"}"
    );
}

#[test]
fn items_that_arrive_only_when_done_still_stream_their_text() {
    let mut mapper = mapper();
    let events = feed(
        &mut mapper,
        &[
            done(
                0,
                json!({"type": "reasoning", "id": "rs_1", "summary": [
                    {"type": "summary_text", "text": "A"}, {"type": "summary_text", "text": "B"}],
                    "encrypted_content": "ENC"}),
            ),
            done(
                1,
                json!({"type": "message", "role": "assistant", "content": [
                    {"type": "output_text", "text": "Hello"},
                    {"type": "output_text", "text": " there"}]}),
            ),
            done(2, call_item("call_a", "read", "{}")),
            completed(),
        ],
    );
    assert!(events.contains(&ModelEvent::Thinking("A\n\nB".into())));
    assert!(events.contains(&ModelEvent::Text("Hello there".into())));
    let response = mapper.finish().unwrap();
    assert_eq!(response.text, "Hello there");
    assert_eq!(response.thinking, "A\n\nB");
    assert_eq!(response.tool_calls.len(), 1);
    assert_eq!(response.parts.len(), 3);
}

#[test]
fn a_refusal_streams_as_text() {
    let mut mapper = mapper();
    feed(
        &mut mapper,
        &[
            added(
                0,
                json!({"type": "message", "role": "assistant", "content": []}),
            ),
            json!({"type": "response.refusal.delta", "output_index": 0, "content_index": 0,
                   "delta": "I can't help with that."}),
            completed(),
        ],
    );
    assert_eq!(mapper.finish().unwrap().text, "I can't help with that.");
}

#[test]
fn seals_need_encrypted_content_within_the_size_limit_and_a_plain_id() {
    let huge = "E".repeat(MAX_SEAL_BYTES + 1);
    let mut mapper = mapper();
    let events = feed(
        &mut mapper,
        &[
            done(
                0,
                json!({"type": "reasoning", "id": "rs_1",
                       "summary": [{"type": "summary_text", "text": "no seal"}]}),
            ),
            done(
                1,
                json!({"type": "reasoning", "id": "rs_2", "summary": [],
                       "encrypted_content": huge}),
            ),
            done(
                2,
                json!({"type": "reasoning", "id": "rs 3\n", "summary": [],
                       "encrypted_content": "ENC"}),
            ),
            completed(),
        ],
    );
    let seals: Vec<_> = events
        .iter()
        .filter_map(|event| match event {
            ModelEvent::Seal(seal) => Some(seal),
            _ => None,
        })
        .collect();
    assert_eq!(seals.len(), 1);
    assert_eq!(seals[0].item_id, None);
    let response = mapper.finish().unwrap();
    assert_eq!(
        response.parts[0],
        AssistantPart::Thinking {
            text: "no seal".into(),
            seal: None
        }
    );
    // Reasoning with neither text nor a seal leaves no part.
    assert_eq!(response.parts.len(), 2);
}

#[test]
fn incomplete_responses_end_as_length_filter_or_a_retry() {
    let mut length = mapper();
    let events = feed(
        &mut length,
        &[
            added(
                0,
                json!({"type": "message", "role": "assistant", "content": []}),
            ),
            text_delta(0, "partial"),
            incomplete("max_output_tokens"),
        ],
    );
    assert_eq!(
        events.last(),
        Some(&ModelEvent::Finish(FinishReason::Length))
    );
    assert_eq!(length.end_reason(), Some(&EndReason::MaxOutputTokens));
    assert_eq!(length.finish().unwrap_err().kind, ErrorKind::Truncated);
    assert_eq!(length.partial().finish_reason, Some(FinishReason::Length));

    let mut filtered = mapper();
    feed(
        &mut filtered,
        &[
            added(0, call_item("call_a", "read", "")),
            arguments_delta(0, "{\"pa"),
            incomplete("content_filter"),
        ],
    );
    let response = filtered.finish().unwrap();
    assert_eq!(response.finish_reason, FinishReason::ContentFilter);
    assert_eq!(response.refusal.as_deref(), Some(CONTENT_FILTER_MESSAGE));
    assert!(response.tool_calls.is_empty());

    let mut interrupted = mapper();
    feed(&mut interrupted, &[incomplete("interrupted")]);
    let error = interrupted.finish().unwrap_err();
    assert_eq!(
        (error.kind, error.transient, error.provider_code.as_deref()),
        (
            ErrorKind::UncertainResponse,
            Some(TransientCause::StreamTruncated),
            Some("interrupted")
        )
    );
}

#[test]
fn a_stream_that_ends_early_is_a_transient_truncation() {
    let mut mapper = mapper();
    feed(
        &mut mapper,
        &[
            added(
                0,
                json!({"type": "message", "role": "assistant", "content": []}),
            ),
            text_delta(0, "half"),
        ],
    );
    let error = mapper.finish().unwrap_err();
    assert_eq!(
        (error.kind, error.transient),
        (
            ErrorKind::UncertainResponse,
            Some(TransientCause::StreamTruncated)
        )
    );
    assert_eq!(mapper.partial().text, "half");
    assert_eq!(
        StreamMapper::ended_early(&mapper),
        "the stream ended before response.completed"
    );
}

#[test]
fn failed_responses_and_error_events_are_classified() {
    let mut started = mapper();
    feed(
        &mut started,
        &[
            added(
                0,
                json!({"type": "message", "role": "assistant", "content": []}),
            ),
            text_delta(0, "started"),
        ],
    );
    let error = started
        .on_event(
            &json!({"type": "response.failed", "response": {"status": "failed",
            "error": {"code": "server_is_overloaded", "message": "busy"}}}),
        )
        .unwrap_err();
    assert_eq!(
        (error.kind, error.transient),
        (ErrorKind::Backend, Some(TransientCause::Overloaded))
    );
    assert_eq!(started.partial().text, "started");

    let flat = mapper()
        .on_event(&json!({"type": "error", "code": "context_length_exceeded",
                          "message": "too long", "param": null}))
        .unwrap_err();
    assert_eq!(flat.kind, ErrorKind::ContextOverflow);
    let nested = mapper()
        .on_event(
            &json!({"type": "error", "error": {"type": "invalid_request_error",
                          "code": "cyber_policy", "message": "flagged"}}),
        )
        .unwrap_err();
    assert_eq!(nested.kind, ErrorKind::Refused);
}

#[test]
fn a_failed_responses_message_is_scrubbed_with_the_endpoints_secrets() {
    const SECRET: &str = "QUIP-SSE-SECRET-0123456789";
    let mut mapper = mapper().with_scrub(ProviderScrub::new(|text| text.replace(SECRET, "[x]")));
    let error = mapper
        .on_event(&json!({"type": "response.failed", "response": {
            "error": {"code": "weird", "message": format!("bad key {SECRET}")}}}))
        .unwrap_err();
    assert!(!error.message.contains(SECRET), "{}", error.message);
    assert!(error.message.contains("[x]"));
}

#[test]
fn an_unrequested_tool_item_fails_the_stream() {
    for event in [
        added(
            0,
            json!({"type": "custom_tool_call", "call_id": "c", "name": "apply_patch"}),
        ),
        done(
            0,
            json!({"type": "custom_tool_call", "call_id": "c", "name": "apply_patch", "input": ""}),
        ),
        done(0, json!({"type": "web_search_call", "status": "completed"})),
    ] {
        let error = mapper().on_event(&event).unwrap_err();
        assert_eq!(error.kind, ErrorKind::Protocol);
        assert!(
            error.message.starts_with("unexpected "),
            "{}",
            error.message
        );
        assert!(error.message.ends_with("_call item"), "{}", error.message);
    }
}

#[test]
fn malformed_and_late_events_fail_and_unknown_ones_are_counted() {
    let mut mapper = mapper();
    assert!(mapper.on_event(&json!("not an object")).is_err());
    assert!(
        mapper
            .on_event(&json!({"type": "response.output_text.delta", "delta": "x"}))
            .is_err()
    );
    assert!(
        mapper
            .on_event(&json!({"type": "response.output_item.added", "output_index": 0}))
            .is_err()
    );
    feed(
        &mut mapper,
        &[
            added(0, call_item("call_a", "read", "")),
            json!({"type": "response.in_progress"}),
            json!({"type": "response.content_part.added"}),
            json!({"type": "response.something_new"}),
        ],
    );
    assert_eq!(mapper.unknown_events(), 1);
    assert_eq!(
        mapper.on_event(&text_delta(0, "text")).unwrap_err().kind,
        ErrorKind::Protocol
    );
    assert_eq!(
        mapper
            .on_event(&added(0, json!({"type": "message"})))
            .unwrap_err()
            .kind,
        ErrorKind::Protocol
    );
    assert!(mapper.on_event(&arguments_delta(9, "{}")).is_err());
    feed(&mut mapper, &[completed()]);
    assert!(
        mapper
            .on_event(&json!({"type": "response.keepalive"}))
            .unwrap()
            .is_empty()
    );
    assert_eq!(
        mapper.on_event(&completed()).unwrap_err().kind,
        ErrorKind::Protocol
    );
}

#[test]
fn invalid_calls_are_never_executable() {
    for (call, arguments, kind) in [
        (call_item("", "read", "{}"), "{}", ErrorKind::Protocol),
        (
            call_item("call_a", "bad name", "{}"),
            "{}",
            ErrorKind::Protocol,
        ),
        (
            call_item("call_a", "read", "[1]"),
            "[1]",
            ErrorKind::MalformedToolArguments,
        ),
        (
            call_item("call_a", "read", "{"),
            "{",
            ErrorKind::MalformedToolArguments,
        ),
    ] {
        let mut mapper = mapper();
        feed(
            &mut mapper,
            &[added(0, call), arguments_delta(0, arguments)],
        );
        assert_eq!(
            mapper.finish().unwrap_err().kind,
            ErrorKind::UncertainResponse
        );
        mapper.on_event(&completed()).unwrap();
        assert_eq!(mapper.finish().unwrap_err().kind, kind);
    }
    let mut duplicated = mapper();
    feed(
        &mut duplicated,
        &[
            added(0, call_item("call_a", "read", "{}")),
            added(1, call_item("call_a", "read", "{}")),
            completed(),
        ],
    );
    assert_eq!(duplicated.finish().unwrap_err().kind, ErrorKind::Protocol);
}

#[test]
fn the_stream_limits_hold() {
    let limits = StreamLimits {
        tool_calls: 1,
        tool_argument_bytes: 8,
        output_text_bytes: 4,
        ..StreamLimits::default()
    };
    let mut calls = EventMapper::new("gpt-5.5", endpoint(), limits.clone());
    feed(&mut calls, &[added(0, call_item("call_a", "read", ""))]);
    assert_eq!(
        calls
            .on_event(&added(1, call_item("call_b", "read", "")))
            .unwrap_err()
            .kind,
        ErrorKind::LimitExceeded
    );
    assert_eq!(
        calls
            .on_event(&arguments_delta(0, "{\"path\":\"x\"}"))
            .unwrap_err()
            .kind,
        ErrorKind::LimitExceeded
    );
    assert_eq!(
        calls
            .on_event(&done(0, call_item("call_a", "read", "{\"path\":\"long\"}")))
            .unwrap_err()
            .kind,
        ErrorKind::LimitExceeded
    );
    let mut text = EventMapper::new("gpt-5.5", endpoint(), limits);
    assert_eq!(
        text.on_event(&text_delta(0, "hello")).unwrap_err().kind,
        ErrorKind::LimitExceeded
    );
}

#[test]
fn usage_without_cached_tokens_and_with_an_odd_cache_count() {
    let mut plain = mapper();
    feed(
        &mut plain,
        &[json!({"type": "response.completed", "response": {
            "usage": {"input_tokens": 12, "output_tokens": 3}}})],
    );
    assert_eq!(
        plain.usage(),
        &TokenUsage {
            input: 12,
            output: 3,
            cache_read: 0,
            cache_write: 0,
            generation: None,
        }
    );
    let mut odd = mapper();
    feed(
        &mut odd,
        &[json!({"type": "response.completed", "response": {
            "usage": {"input_tokens": 5, "input_tokens_details": {"cached_tokens": 9},
                      "output_tokens": 1}}})],
    );
    assert_eq!((odd.usage().input, odd.usage().cache_read), (0, 5));
}
