use super::*;
use crate::external::http::Family;
use quip_external_config::claude::credentials::BaseUrl;
use serde_json::json;

fn endpoint() -> EndpointKey {
    EndpointKey::new(
        Family::Anthropic,
        &BaseUrl::parse("https://llm-gateway.example.com").unwrap(),
    )
}

fn mapper() -> EventMapper {
    EventMapper::new("claude-opus-5-5", endpoint(), StreamLimits::default())
}

fn start(model: &str) -> Value {
    json!({"type": "message_start", "message": {"id": "msg_1", "model": model,
        "usage": {"input_tokens": 14, "cache_read_input_tokens": 4096,
                  "cache_creation_input_tokens": 322, "output_tokens": 1}}})
}

fn block_start(index: u64, block: Value) -> Value {
    json!({"type": "content_block_start", "index": index, "content_block": block})
}

fn delta(index: u64, delta: Value) -> Value {
    json!({"type": "content_block_delta", "index": index, "delta": delta})
}

fn stop(index: u64) -> Value {
    json!({"type": "content_block_stop", "index": index})
}

fn finish(reason: &str, output: u64) -> Value {
    json!({"type": "message_delta", "delta": {"stop_reason": reason}, "usage": {"output_tokens": output}})
}

fn feed(mapper: &mut EventMapper, events: &[Value]) -> Vec<ModelEvent> {
    events
        .iter()
        .flat_map(|event| mapper.on_event(event).unwrap())
        .collect()
}

#[test]
fn secret_arguments_require_original_unique_input_across_deltas() {
    let raw = crate::secret_use::EXAMPLE.replace(r#""owner":"#, r#""owner":"other","owner":"#);
    let tool = |input: Value| {
        block_start(
            0,
            json!({
                "type":"tool_use", "id":"toolu_1", "name":"secret_request", "input":input
            }),
        )
    };
    let mut missing = mapper();
    missing.on_event(&start("fixture")).unwrap();
    assert!(missing.on_event(&tool(json!({"unexpected":true}))).is_err());
    for input in [raw.as_str(), crate::secret_use::EXAMPLE] {
        let mut stream = mapper();
        let events = feed(
            &mut stream,
            &[
                start("fixture"),
                tool(json!({})),
                delta(
                    0,
                    json!({"type":"input_json_delta","partial_json": &input[..72]}),
                ),
                delta(
                    0,
                    json!({"type":"input_json_delta","partial_json": &input[72..]}),
                ),
                stop(0),
                finish("tool_use", 5),
                json!({"type":"message_stop"}),
            ],
        );
        assert!(!events.iter().any(
            |e| matches!(e, ModelEvent::ToolCallFragment { arguments, .. } if !arguments.is_empty())
        ));
        assert!(stream.partial().tool_calls[0].arguments.is_empty());
        assert_eq!(stream.finish().is_ok(), input != raw);
    }
}

/// EP §5.2.5's synthetic stream, event by event.
#[test]
fn the_synthetic_stream_maps_to_its_events_and_journaled_parts() {
    let mut mapper = mapper();
    let events = feed(
        &mut mapper,
        &[
            start("claude-opus-5-5"),
            block_start(
                0,
                json!({"type": "thinking", "thinking": "", "signature": ""}),
            ),
            delta(
                0,
                json!({"type": "thinking_delta", "thinking": "The parser module is re-exported."}),
            ),
            delta(
                0,
                json!({"type": "signature_delta", "signature": "SIG-SYNTHETIC-2"}),
            ),
            stop(0),
            block_start(1, json!({"type": "text", "text": ""})),
            delta(
                1,
                json!({"type": "text_delta", "text": "It exports `parse` from `parser`."}),
            ),
            stop(1),
            json!({"type": "ping"}),
            finish("end_turn", 41),
            json!({"type": "message_stop"}),
        ],
    );
    let seal = Box::new(ReasoningSeal {
        family: SealFamily::Anthropic,
        model: "claude-opus-5-5".into(),
        endpoint: endpoint().as_str().into(),
        kind: SealKind::Signature,
        payload: "SIG-SYNTHETIC-2".into(),
        item_id: None,
        summary: Vec::new(),
    });
    let start_usage = TokenUsage {
        input: 14,
        output: 1,
        cache_read: 4096,
        cache_write: 322,
        generation: None,
    };
    let end_usage = TokenUsage {
        output: 41,
        ..start_usage.clone()
    };
    assert_eq!(
        events,
        [
            ModelEvent::Usage(start_usage),
            ModelEvent::Boundary(BlockKind::Thinking),
            ModelEvent::Thinking("The parser module is re-exported.".into()),
            ModelEvent::Seal(seal.clone()),
            ModelEvent::Boundary(BlockKind::Text),
            ModelEvent::Text("It exports `parse` from `parser`.".into()),
            ModelEvent::Usage(end_usage.clone()),
            ModelEvent::Finish(FinishReason::Stop),
        ]
    );
    assert!(mapper.is_complete());
    assert_eq!(mapper.served_model(), Some("claude-opus-5-5"));
    let response = mapper.finish().unwrap();
    assert_eq!(response.finish_reason, FinishReason::Stop);
    assert_eq!(response.usage, end_usage);
    assert_eq!(response.text, "It exports `parse` from `parser`.");
    assert_eq!(response.thinking, "The parser module is re-exported.");
    assert_eq!(response.refusal, None);
    assert_eq!(
        response.parts,
        [
            AssistantPart::Thinking {
                text: "The parser module is re-exported.".into(),
                seal: Some(seal),
            },
            AssistantPart::text("It exports `parse` from `parser`."),
        ]
    );
}

#[test]
fn redacted_thinking_and_tool_use_deltas_assemble_in_block_order() {
    let mut mapper = mapper();
    let events = feed(
        &mut mapper,
        &[
            start("claude-opus-5-5-20261101"),
            block_start(
                0,
                json!({"type": "redacted_thinking", "data": "REDACTED-DATA"}),
            ),
            stop(0),
            block_start(
                1,
                json!({"type": "tool_use", "id": "toolu_1", "name": "read", "input": {}}),
            ),
            delta(
                1,
                json!({"type": "input_json_delta", "partial_json": "{\"path\": \"src/"}),
            ),
            delta(
                1,
                json!({"type": "input_json_delta", "partial_json": "lib.rs\"}"}),
            ),
            stop(1),
            block_start(
                2,
                json!({"type": "tool_use", "id": "toolu_2", "name": "ls", "input": {}}),
            ),
            stop(2),
            finish("tool_use", 7),
            json!({"type": "message_stop"}),
        ],
    );
    let redacted = Box::new(ReasoningSeal {
        family: SealFamily::Anthropic,
        model: "claude-opus-5-5-20261101".into(),
        endpoint: endpoint().as_str().into(),
        kind: SealKind::Redacted,
        payload: "REDACTED-DATA".into(),
        item_id: None,
        summary: Vec::new(),
    });
    assert_eq!(
        events[1..7],
        [
            ModelEvent::Boundary(BlockKind::Thinking),
            ModelEvent::Seal(redacted.clone()),
            ModelEvent::Boundary(BlockKind::ToolCall),
            ModelEvent::ToolCallFragment {
                index: 0,
                id: Some("toolu_1".into()),
                name: Some("read".into()),
                arguments: String::new(),
            },
            ModelEvent::ToolCallFragment {
                index: 0,
                id: None,
                name: None,
                arguments: "{\"path\": \"src/".into(),
            },
            ModelEvent::ToolCallFragment {
                index: 0,
                id: None,
                name: None,
                arguments: "lib.rs\"}".into(),
            },
        ]
    );
    let response = mapper.finish().unwrap();
    assert_eq!(response.finish_reason, FinishReason::ToolCalls);
    let read = ToolCall {
        id: "toolu_1".into(),
        name: "read".into(),
        arguments: json!({"path": "src/lib.rs"}),
    };
    let ls = ToolCall {
        id: "toolu_2".into(),
        name: "ls".into(),
        arguments: json!({}),
    };
    assert_eq!(response.tool_calls, [read.clone(), ls.clone()]);
    assert_eq!(
        response.parts,
        [
            AssistantPart::Thinking {
                text: String::new(),
                seal: Some(redacted),
            },
            AssistantPart::tool_call(read),
            AssistantPart::tool_call(ls),
        ]
    );
}

#[test]
fn stop_reasons_map_to_finishes_errors_and_a_terminal_refusal() {
    let run = |reason: &str, details: Option<Value>| {
        let mut mapper = mapper();
        let mut finish = finish(reason, 3);
        if let Some(details) = details {
            finish["delta"]["stop_details"] = details;
        }
        feed(
            &mut mapper,
            &[
                start("claude-opus-5-5"),
                block_start(0, json!({"type": "text", "text": "partial"})),
                stop(0),
                finish,
                json!({"type": "message_stop"}),
            ],
        );
        mapper
    };
    for (reason, finish) in [
        ("end_turn", FinishReason::Stop),
        ("stop_sequence", FinishReason::Stop),
        ("pause_turn", FinishReason::Other("pause_turn".into())),
        ("something_new", FinishReason::Other("something_new".into())),
    ] {
        let response = run(reason, None).finish().unwrap();
        assert_eq!(response.finish_reason, finish, "{reason}");
    }
    let truncated = run("max_tokens", None);
    assert_eq!(
        truncated.partial().finish_reason,
        Some(FinishReason::Length)
    );
    assert_eq!(truncated.partial().text, "partial");
    assert_eq!(truncated.finish().unwrap_err().kind, ErrorKind::Truncated);
    let overflow = run("model_context_window_exceeded", None)
        .finish()
        .unwrap_err();
    assert_eq!(overflow.kind, ErrorKind::ContextOverflow);
    let refused = run("refusal", Some(json!({"category": "cyber"})))
        .finish()
        .unwrap();
    assert_eq!(refused.finish_reason, FinishReason::ContentFilter);
    assert_eq!(refused.text, "partial");
    assert_eq!(
        refused.refusal.as_deref(),
        Some("Claude declined to continue (cyber)")
    );
    let bare = run("refusal", None).finish().unwrap();
    assert_eq!(bare.refusal.as_deref(), Some("Claude declined to continue"));
}

#[test]
fn a_refusal_after_a_complete_tool_call_executes_nothing() {
    let mut mapper = mapper();
    feed(
        &mut mapper,
        &[
            start("claude-opus-5-5"),
            block_start(0, json!({"type": "text", "text": "Reading it."})),
            stop(0),
            block_start(
                1,
                json!({"type": "tool_use", "id": "toolu_1", "name": "read", "input": {}}),
            ),
            delta(
                1,
                json!({"type": "input_json_delta", "partial_json": "{\"path\": \"a\"}"}),
            ),
            stop(1),
            finish("refusal", 3),
            json!({"type": "message_stop"}),
        ],
    );
    let refused = mapper.finish().unwrap();
    assert_eq!(refused.finish_reason, FinishReason::ContentFilter);
    assert!(refused.refusal.is_some());
    assert!(refused.tool_calls.is_empty());
    assert_eq!(refused.parts, [AssistantPart::text("Reading it.")]);
    // The call stays readable in the partial, for display only.
    assert_eq!(mapper.partial().tool_calls.len(), 1);
    assert_eq!(
        mapper.partial().tool_calls[0].arguments,
        "{\"path\": \"a\"}"
    );

    // A refusal that cut a call off mid-input is still a refusal, not a
    // protocol error about the call's JSON.
    let mut cut = self::mapper();
    feed(
        &mut cut,
        &[
            start("claude-opus-5-5"),
            block_start(
                0,
                json!({"type": "tool_use", "id": "toolu_1", "name": "read", "input": {}}),
            ),
            delta(
                0,
                json!({"type": "input_json_delta", "partial_json": "{\"pa"}),
            ),
            stop(0),
            finish("refusal", 3),
            json!({"type": "message_stop"}),
        ],
    );
    let refused = cut.finish().unwrap();
    assert!(refused.refusal.is_some());
    assert!(refused.tool_calls.is_empty() && refused.parts.is_empty());
}

#[test]
fn a_mid_stream_error_event_fails_with_the_partial_kept() {
    let mut mapper = mapper();
    feed(
        &mut mapper,
        &[
            start("claude-opus-5-5"),
            block_start(0, json!({"type": "text", "text": ""})),
            delta(0, json!({"type": "text_delta", "text": "half an answer"})),
        ],
    );
    let error = mapper
        .on_event(&json!({"type": "error", "error": {"type": "overloaded_error", "message": "Overloaded"}}))
        .unwrap_err();
    assert_eq!(error.kind, ErrorKind::Backend);
    assert_eq!(error.transient, Some(TransientCause::Overloaded));
    assert_eq!(error.provider_code.as_deref(), Some("overloaded_error"));
    assert_eq!(mapper.partial().text, "half an answer");
    assert!(mapper.has_output());
    let truncated = mapper.finish().unwrap_err();
    assert_eq!(truncated.transient, Some(TransientCause::StreamTruncated));
}

#[test]
fn unknown_events_are_counted_and_malformed_ones_fail() {
    let mut mapper = mapper();
    feed(
        &mut mapper,
        &[
            start("claude-opus-5-5"),
            json!({"type": "a_future_event"}),
            block_start(0, json!({"type": "server_tool_use", "id": "srv_1"})),
            delta(0, json!({"type": "input_json_delta", "partial_json": "{}"})),
            block_start(1, json!({"type": "text", "text": ""})),
            delta(1, json!({"type": "citations_delta", "citation": {}})),
        ],
    );
    assert_eq!(mapper.unknown_events(), 4);
    assert_eq!(
        mapper
            .on_event(&delta(
                1,
                json!({"type": "thinking_delta", "thinking": "x"})
            ))
            .unwrap_err()
            .kind,
        ErrorKind::Protocol
    );
    let mut early = self::mapper();
    assert_eq!(
        early
            .on_event(&block_start(0, json!({"type": "text"})))
            .unwrap_err()
            .kind,
        ErrorKind::Protocol
    );
    let mut twice = self::mapper();
    twice.on_event(&start("m")).unwrap();
    assert!(twice.on_event(&start("m")).is_err());
    assert!(self::mapper().on_event(&json!("not an object")).is_err());
}

#[test]
fn thinking_without_a_signature_stays_unsealed_and_oversized_seals_are_dropped() {
    let mut mapper = mapper();
    let huge = "S".repeat(MAX_SEAL_BYTES + 1);
    let events = feed(
        &mut mapper,
        &[
            start("claude-opus-5-5"),
            block_start(
                0,
                json!({"type": "thinking", "thinking": "plain", "signature": ""}),
            ),
            stop(0),
            block_start(
                1,
                json!({"type": "thinking", "thinking": "big", "signature": ""}),
            ),
            delta(1, json!({"type": "signature_delta", "signature": huge})),
            stop(1),
            block_start(2, json!({"type": "text", "text": "done"})),
            stop(2),
            finish("end_turn", 2),
            json!({"type": "message_stop"}),
        ],
    );
    assert!(
        !events
            .iter()
            .any(|event| matches!(event, ModelEvent::Seal(_)))
    );
    let response = mapper.finish().unwrap();
    assert_eq!(
        response.parts,
        [
            AssistantPart::thinking("plain"),
            AssistantPart::thinking("big"),
            AssistantPart::text("done"),
        ]
    );
}

#[test]
fn output_limits_and_invalid_tool_calls_fail() {
    let limits = StreamLimits {
        output_text_bytes: 4,
        tool_calls: 1,
        ..StreamLimits::default()
    };
    let mut mapper = EventMapper::new("m", endpoint(), limits);
    mapper.on_event(&start("m")).unwrap();
    mapper
        .on_event(&block_start(0, json!({"type": "text", "text": ""})))
        .unwrap();
    let error = mapper
        .on_event(&delta(0, json!({"type": "text_delta", "text": "too long"})))
        .unwrap_err();
    assert_eq!(error.kind, ErrorKind::LimitExceeded);
    mapper
        .on_event(&block_start(
            1,
            json!({"type": "tool_use", "id": "a", "name": "read"}),
        ))
        .unwrap();
    let error = mapper
        .on_event(&block_start(
            2,
            json!({"type": "tool_use", "id": "b", "name": "read"}),
        ))
        .unwrap_err();
    assert_eq!(error.kind, ErrorKind::LimitExceeded);

    let mut bad = self::mapper();
    feed(
        &mut bad,
        &[
            start("m"),
            block_start(
                0,
                json!({"type": "tool_use", "id": "toolu_1", "name": "read"}),
            ),
            delta(
                0,
                json!({"type": "input_json_delta", "partial_json": "{\"unterminated"}),
            ),
            stop(0),
            finish("tool_use", 1),
        ],
    );
    assert_eq!(bad.finish().unwrap_err().kind, ErrorKind::UncertainResponse);
    bad.on_event(&json!({"type": "message_stop"})).unwrap();
    assert_eq!(
        bad.finish().unwrap_err().kind,
        ErrorKind::MalformedToolArguments
    );
}
