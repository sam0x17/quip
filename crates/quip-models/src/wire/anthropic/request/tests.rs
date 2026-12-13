use super::*;
use crate::{ToolCall, wire::anthropic::model::ModelTraits};
use quip_external_config::claude::{
    credentials::BaseUrl,
    knobs::EffortKnob,
    models::{ModelSource, ResolvedClaudeModel},
};
use quip_types::ToolDefinition;

fn key() -> EndpointKey {
    EndpointKey::new(
        crate::external::http::Family::Anthropic,
        &BaseUrl::parse("https://llm-gateway.example.com").unwrap(),
    )
}

fn other_key() -> EndpointKey {
    EndpointKey::new(
        crate::external::http::Family::Anthropic,
        &BaseUrl::parse("https://other.example.com").unwrap(),
    )
}

struct Options {
    thinking: Thinking,
    display: ThinkingDisplay,
    block_binding: bool,
    context_management: bool,
    cache: Option<CacheTtl>,
    max_tokens: u64,
    extra_betas: Vec<String>,
    strip_seals: bool,
    images: bool,
}

impl Default for Options {
    fn default() -> Self {
        Self {
            thinking: Thinking::Off,
            display: ThinkingDisplay::Summarized,
            block_binding: false,
            context_management: false,
            cache: Some(CacheTtl::FiveMinutes),
            max_tokens: 32_000,
            extra_betas: Vec::new(),
            strip_seals: false,
            images: true,
        }
    }
}

fn build_with(request: &CompletionRequest, options: &Options) -> MessagesRequest {
    let endpoint = key();
    let limits = StreamLimits::default();
    build(
        request,
        &RequestPlan {
            model: "claude-opus-5-5",
            endpoint: &endpoint,
            thinking: &options.thinking,
            display: options.display,
            block_binding: options.block_binding,
            context_management: options.context_management,
            cache: options.cache,
            max_tokens: options.max_tokens,
            extra_betas: &options.extra_betas,
            strip_seals: options.strip_seals,
            seals: None,
            images: options.images,
            limits: &limits,
        },
    )
    .unwrap()
}

fn request(messages: Vec<RequestMessage>) -> CompletionRequest {
    CompletionRequest {
        messages,
        tools: Vec::new(),
        reasoning: None,
        sampling: None,
        max_output_tokens: None,
        id_slot: None,
        ignore_eos: false,
    }
}

fn assistant(parts: Vec<AssistantPart>) -> RequestMessage {
    RequestMessage::Assistant { parts }
}

fn simple() -> CompletionRequest {
    request(vec![
        RequestMessage::system("You are Quip."),
        RequestMessage::user("hi"),
    ])
}

fn seal(kind: SealKind, payload: &str, endpoint: &EndpointKey) -> Option<Box<ReasoningSeal>> {
    Some(Box::new(ReasoningSeal {
        family: SealFamily::Anthropic,
        model: "claude-opus-4-8".into(),
        endpoint: endpoint.as_str().into(),
        kind,
        payload: payload.into(),
        item_id: None,
        summary: Vec::new(),
    }))
}

fn call(id: &str, name: &str) -> ToolCall {
    ToolCall {
        id: id.into(),
        name: name.into(),
        arguments: json!({"path": "src/lib.rs"}),
    }
}

fn model(id: &str) -> ModelTraits {
    ModelTraits::from_table(&ResolvedClaudeModel {
        id: id.into(),
        alias_of: None,
        one_m: false,
        source: ModelSource::Requested,
    })
}

/// One row of EP §5.2.3 per case: the exact `thinking`, `output_config`,
/// `context_management` and betas each sends.
#[test]
fn every_thinking_row_sends_its_exact_fields() {
    let level = |level: &str| Some(EffortKnob::Level(level.into()));
    /// Name, model, chat effort, knob, `max_tokens`, `thinking`,
    /// `output_config` and betas.
    type Row = (
        &'static str,
        &'static str,
        Option<&'static str>,
        Option<EffortKnob>,
        u64,
        Value,
        Value,
        Vec<&'static str>,
    );
    let rows: Vec<Row> = vec![
        (
            "adaptive, preserved set, chat effort",
            "claude-opus-5-5",
            Some("high"),
            level("low"),
            32_000,
            json!({"type": "adaptive", "display": "summarized",
                   "block_binding": {"prefix_mismatch_behavior": "drop_block"}}),
            json!({"effort": "high"}),
            vec![CONTEXT_MANAGEMENT_BETA, BINDING_BETA],
        ),
        (
            "adaptive, outside the set, knob effort",
            "claude-opus-4-8",
            None,
            level("xhigh"),
            32_000,
            json!({"type": "adaptive", "display": "summarized"}),
            json!({"effort": "xhigh"}),
            vec![CONTEXT_MANAGEMENT_BETA],
        ),
        (
            "adaptive, the model's default effort",
            "claude-sonnet-4-6",
            None,
            level("xhigh"),
            32_000,
            json!({"type": "adaptive", "display": "summarized"}),
            json!({"effort": "high"}),
            vec![CONTEXT_MANAGEMENT_BETA],
        ),
        (
            "knob unset and no chat choice: the model's default effort",
            "claude-opus-5-5",
            None,
            None,
            32_000,
            json!({"type": "adaptive", "display": "summarized",
                   "block_binding": {"prefix_mismatch_behavior": "drop_block"}}),
            json!({"effort": "medium"}),
            vec![CONTEXT_MANAGEMENT_BETA, BINDING_BETA],
        ),
        (
            "auto and no chat choice",
            "claude-fable-5-2",
            None,
            Some(EffortKnob::Auto),
            32_000,
            json!({"type": "adaptive", "display": "summarized",
                   "block_binding": {"prefix_mismatch_behavior": "drop_block"}}),
            Value::Null,
            vec![CONTEXT_MANAGEMENT_BETA, BINDING_BETA],
        ),
        (
            "unknown model: adaptive, no effort",
            "gateway-model",
            Some("high"),
            level("high"),
            32_000,
            json!({"type": "adaptive", "display": "summarized"}),
            Value::Null,
            vec![],
        ),
        (
            "budget, off",
            "claude-haiku-4-5",
            Some("off"),
            Some(EffortKnob::Auto),
            32_000,
            Value::Null,
            Value::Null,
            vec![],
        ),
        (
            "budget, low",
            "claude-haiku-4-5",
            Some("low"),
            Some(EffortKnob::Auto),
            32_000,
            json!({"type": "enabled", "budget_tokens": 4096}),
            Value::Null,
            vec![CONTEXT_MANAGEMENT_BETA, INTERLEAVED_BETA],
        ),
        (
            "budget, medium",
            "claude-haiku-4-5",
            Some("medium"),
            Some(EffortKnob::Auto),
            32_000,
            json!({"type": "enabled", "budget_tokens": 10000}),
            Value::Null,
            vec![CONTEXT_MANAGEMENT_BETA, INTERLEAVED_BETA],
        ),
        (
            "budget, high from the default",
            "claude-haiku-4-5",
            None,
            Some(EffortKnob::Auto),
            32_000,
            json!({"type": "enabled", "budget_tokens": 20000}),
            Value::Null,
            vec![CONTEXT_MANAGEMENT_BETA, INTERLEAVED_BETA],
        ),
        (
            "budget, capped at max_tokens - 1",
            "claude-haiku-4-5",
            Some("high"),
            Some(EffortKnob::Auto),
            8_000,
            json!({"type": "enabled", "budget_tokens": 7999}),
            Value::Null,
            vec![CONTEXT_MANAGEMENT_BETA, INTERLEAVED_BETA],
        ),
    ];
    for (name, id, chosen, knob, max_tokens, thinking, output, betas) in rows {
        let traits = model(id);
        let built = build_with(
            &simple(),
            &Options {
                thinking: traits.thinking(chosen, knob.as_ref()),
                block_binding: traits.preserved_thinking,
                context_management: traits.context_management,
                max_tokens,
                ..Options::default()
            },
        );
        assert_eq!(built.body["thinking"], thinking, "{name}");
        assert_eq!(built.body["output_config"], output, "{name}");
        let managed = !thinking.is_null() && traits.context_management;
        assert_eq!(
            built.body["context_management"],
            if managed {
                json!({"edits": [{"type": "clear_thinking_20251015", "keep": "all"}]})
            } else {
                Value::Null
            },
            "{name}"
        );
        assert_eq!(built.betas, betas, "{name}");
        assert_eq!(built.body["max_tokens"], json!(max_tokens), "{name}");
    }
}

#[test]
fn no_thinking_omitted_display_and_a_tiny_budget() {
    let built = build_with(&simple(), &Options::default());
    assert!(built.body.get("thinking").is_none());
    assert!(built.betas.is_empty());
    let omitted = build_with(
        &simple(),
        &Options {
            thinking: Thinking::Adaptive { effort: None },
            display: ThinkingDisplay::Omitted,
            ..Options::default()
        },
    );
    assert_eq!(
        omitted.body["thinking"],
        json!({"type": "adaptive", "display": "omitted"})
    );
    // A budget below the API's 1,024 minimum after the cap sends no thinking.
    let tiny = build_with(
        &simple(),
        &Options {
            thinking: Thinking::Budget {
                budget_tokens: 4_096,
            },
            context_management: true,
            max_tokens: 1_000,
            ..Options::default()
        },
    );
    assert!(tiny.body.get("thinking").is_none());
    assert!(tiny.body.get("context_management").is_none());
    assert!(tiny.betas.is_empty());
}

#[test]
fn cache_breakpoints_mark_the_last_tool_the_system_block_and_the_request() {
    let mut request = simple();
    request.tools = vec![
        ToolDefinition {
            name: "read".into(),
            description: "Read a file.".into(),
            parameters: json!({"type": "object"}),
        },
        ToolDefinition {
            name: "write".into(),
            description: "Write a file.".into(),
            parameters: json!({"type": "object"}),
        },
    ];
    let five = build_with(&request, &Options::default());
    let marker = json!({"type": "ephemeral"});
    assert_eq!(five.body["system"][0]["cache_control"], marker);
    assert!(five.body["tools"][0].get("cache_control").is_none());
    assert_eq!(five.body["tools"][1]["cache_control"], marker);
    assert_eq!(five.body["cache_control"], marker);
    let hour = build_with(
        &request,
        &Options {
            cache: Some(CacheTtl::OneHour),
            ..Options::default()
        },
    );
    let marker = json!({"type": "ephemeral", "ttl": "1h"});
    assert_eq!(hour.body["system"][0]["cache_control"], marker);
    assert_eq!(hour.body["tools"][1]["cache_control"], marker);
    assert_eq!(hour.body["cache_control"], marker);
    let off = build_with(
        &request,
        &Options {
            cache: None,
            ..Options::default()
        },
    );
    let text = off.body.to_string();
    assert!(!text.contains("cache_control"), "{text}");
    assert_eq!(
        off.body["system"],
        json!([{"type": "text", "text": "You are Quip."}])
    );
    assert_eq!(
        off.body["tools"][0],
        json!({"name": "read", "description": "Read a file.",
               "input_schema": {"type": "object"}})
    );
    assert!(off.body.get("tool_choice").is_none());
    for field in ["temperature", "top_p", "top_k"] {
        assert!(off.body.get(field).is_none());
    }
}

/// The API answers a tool with a top-level `oneOf`, `anyOf` or `allOf` with
/// a 400 ("input_schema does not support oneOf, allOf, or anyOf at the top
/// level"), which every request with Quip's `read` met on the live gate.
#[test]
fn no_tool_reaches_the_api_with_a_top_level_combinator() {
    let mut request = simple();
    request.tools = vec![ToolDefinition {
        name: "read".into(),
        description: "Read a file.".into(),
        parameters: json!({"type": "object", "properties": {
            "path": {"type": "string"}, "blob": {"type": "object"}},
            "oneOf": [{"required": ["path"], "not": {"required": ["blob"]}},
                      {"required": ["blob"], "not": {"required": ["path"]}}]}),
    }];
    for options in [
        Options::default(),
        Options {
            cache: None,
            ..Options::default()
        },
    ] {
        let built = build_with(&request, &options);
        let tool = &built.body["tools"][0];
        for key in crate::wire::tools::TOP_LEVEL_COMBINATORS {
            assert!(tool["input_schema"].get(key).is_none(), "{tool}");
        }
        assert_eq!(
            tool["description"],
            "Input constraint: Provide parameters for exactly one of: (path) or (blob).\n\n\
             Read a file."
        );
        assert_eq!(
            tool["input_schema"]["properties"],
            json!({"path": {"type": "string"}, "blob": {"type": "object"}})
        );
    }
}

#[test]
fn user_betas_follow_quips_without_duplicates() {
    let built = build_with(
        &simple(),
        &Options {
            thinking: Thinking::Adaptive { effort: None },
            block_binding: true,
            context_management: true,
            extra_betas: vec![
                " custom-beta-2026-01-01 ".into(),
                BINDING_BETA.into(),
                String::new(),
            ],
            ..Options::default()
        },
    );
    assert_eq!(
        built.betas,
        [
            CONTEXT_MANAGEMENT_BETA,
            BINDING_BETA,
            "custom-beta-2026-01-01"
        ]
    );
    assert_eq!(
        built.beta_header().as_deref(),
        Some(
            "context-management-2025-06-27,thinking-binding-controls-2026-08-01,custom-beta-2026-01-01"
        )
    );
}

#[test]
fn later_system_messages_become_notes_on_the_next_user_message() {
    let built = build_with(
        &request(vec![
            RequestMessage::system("first"),
            RequestMessage::system("second"),
            RequestMessage::user("question"),
            assistant(vec![AssistantPart::tool_call(call("call_1", "read"))]),
            RequestMessage::system("the user changed the model"),
            RequestMessage::tool("call_1", "pub mod parser;"),
            RequestMessage::user("and then?"),
            assistant(vec![AssistantPart::text("done")]),
            RequestMessage::system("trailing note"),
        ]),
        &Options {
            cache: None,
            ..Options::default()
        },
    );
    assert_eq!(
        built.body["system"],
        json!([{"type": "text", "text": "first\n\nsecond"}])
    );
    assert_eq!(
        built.body["messages"],
        json!([
            {"role": "user", "content": [{"type": "text", "text": "question"}]},
            {"role": "assistant", "content": [
                {"type": "tool_use", "id": "call_1", "name": "read", "input": {"path": "src/lib.rs"}}]},
            {"role": "user", "content": [
                {"type": "tool_result", "tool_use_id": "call_1",
                 "content": [{"type": "text", "text": "pub mod parser;"}]},
                {"type": "text", "text": "[System note]\nthe user changed the model"},
                {"type": "text", "text": "and then?"}]},
            {"role": "assistant", "content": [{"type": "text", "text": "done"}]},
            {"role": "user", "content": [{"type": "text", "text": "[System note]\ntrailing note"}]},
        ])
    );
}

#[test]
fn tool_results_merge_lead_their_message_and_mark_errors() {
    let built = build_with(
        &request(vec![
            RequestMessage::user("go"),
            assistant(vec![
                AssistantPart::tool_call(call("call_1", "read")),
                AssistantPart::tool_call(call("call_2", "read")),
            ]),
            RequestMessage::user("queued while the tools ran"),
            RequestMessage::tool("call_1", "Tool reported an error: no such file"),
            RequestMessage::Tool {
                call_id: "call_2".into(),
                content: String::new(),
                images: vec![ImageSource::Inline {
                    media_type: "image/png".into(),
                    bytes: vec![1, 2, 3],
                }],
                image_frame: None,
            },
        ]),
        &Options::default(),
    );
    assert_eq!(
        built.body["messages"][2],
        json!({"role": "user", "content": [
            {"type": "tool_result", "tool_use_id": "call_1", "is_error": true,
             "content": [{"type": "text", "text": "Tool reported an error: no such file"}]},
            {"type": "tool_result", "tool_use_id": "call_2",
             "content": [{"type": "image", "source": {"type": "base64",
                          "media_type": "image/png", "data": "AQID"}}]},
            {"type": "text", "text": "queued while the tools ran"},
        ]})
    );
}

#[test]
fn an_error_inside_an_untrusted_data_wrapper_is_still_marked() {
    let wrapped = |text: &str| {
        format!("<untrusted-abcdefghij source=\"read\" ref=\"x\">\n{text}\n</untrusted-abcdefghij>")
    };
    let built = build_with(
        &request(vec![
            RequestMessage::user("go"),
            assistant(vec![AssistantPart::tool_call(call("call_1", "read"))]),
            RequestMessage::tool("call_1", wrapped("Tool reported an error:\nno such file")),
        ]),
        &Options::default(),
    );
    assert_eq!(
        built.body["messages"][2]["content"][0]["is_error"],
        json!(true)
    );
    // Only data that starts with the prefix marks the result.
    let quoted = build_with(
        &request(vec![
            RequestMessage::user("go"),
            assistant(vec![AssistantPart::tool_call(call("call_1", "read"))]),
            RequestMessage::tool(
                "call_1",
                wrapped("notes\nTool reported an error: quoted from a file"),
            ),
        ]),
        &Options::default(),
    );
    assert!(
        quoted.body["messages"][2]["content"][0]
            .get("is_error")
            .is_none()
    );
}

#[test]
fn seals_replay_only_from_this_endpoint_and_unsealed_thinking_is_left_out() {
    let here = key();
    let elsewhere = other_key();
    let history = |strip_seals| {
        build_with(
            &request(vec![
                RequestMessage::user("q"),
                assistant(vec![
                    AssistantPart::Thinking {
                        text: "kept".into(),
                        seal: seal(SealKind::Signature, "SIG-1", &here),
                    },
                    AssistantPart::Thinking {
                        text: String::new(),
                        seal: seal(SealKind::Redacted, "REDACTED-1", &here),
                    },
                    AssistantPart::Thinking {
                        text: "another account".into(),
                        seal: seal(SealKind::Signature, "SIG-2", &elsewhere),
                    },
                    AssistantPart::Thinking {
                        text: "local reasoning".into(),
                        seal: None,
                    },
                    AssistantPart::text("answer"),
                ]),
                RequestMessage::user("next"),
            ]),
            &Options {
                strip_seals,
                ..Options::default()
            },
        )
    };
    let built = history(false);
    assert!(built.carries_seals);
    assert_eq!(
        built.body["messages"][1]["content"],
        json!([
            {"type": "thinking", "thinking": "kept", "signature": "SIG-1"},
            {"type": "redacted_thinking", "data": "REDACTED-1"},
            {"type": "text", "text": "answer"},
        ])
    );
    let stripped = history(true);
    assert!(!stripped.carries_seals);
    assert_eq!(
        stripped.body["messages"][1]["content"],
        json!([{"type": "text", "text": "answer"}])
    );
    // A thinking-only assistant message is dropped and its neighbours merge.
    let thinking_only = build_with(
        &request(vec![
            RequestMessage::user("a"),
            assistant(vec![AssistantPart::Thinking {
                text: "t".into(),
                seal: seal(SealKind::Signature, "SIG", &here),
            }]),
            RequestMessage::user("b"),
        ]),
        &Options::default(),
    );
    assert!(!thinking_only.carries_seals);
    assert_eq!(
        thinking_only.body["messages"],
        json!([{"role": "user", "content": [
            {"type": "text", "text": "a"}, {"type": "text", "text": "b"}]}])
    );
}

#[test]
fn the_request_starts_with_a_user_message_and_ends_without_an_assistant_one() {
    let built = build_with(
        &request(vec![
            assistant(vec![AssistantPart::text("greeting")]),
            RequestMessage::user("   "),
            assistant(vec![AssistantPart::text("prefill")]),
        ]),
        &Options::default(),
    );
    assert_eq!(
        built.body["messages"],
        json!([
            {"role": "user", "content": [{"type": "text", "text": "(no content)"}]},
            {"role": "assistant", "content": [{"type": "text", "text": "greeting"}]},
            {"role": "user", "content": [{"type": "text", "text": "(no content)"}]},
        ])
    );
    let empty = build_with(
        &request(vec![RequestMessage::system("s")]),
        &Options::default(),
    );
    assert_eq!(
        empty.body["messages"],
        json!([{"role": "user", "content": [{"type": "text", "text": "(no content)"}]}])
    );
}

#[test]
fn foreign_ids_and_names_map_to_stable_wire_forms() {
    assert_eq!(wire_call_id("call_0193a5d2-7c1e"), "call_0193a5d2-7c1e");
    let long = "x".repeat(65);
    for id in ["fc.item:1", long.as_str(), "call 1"] {
        let mapped = wire_call_id(id);
        assert!(mapped.starts_with("q_") && mapped.len() == 28, "{mapped}");
        assert!(valid_wire_call_id(&mapped));
        assert_eq!(mapped, wire_call_id(id), "deterministic");
    }
    // Python: base64.b32encode(hashlib.sha256(b"fc.item:1").digest())[:26].
    assert_eq!(wire_call_id("fc.item:1"), "q_TDQI2BQKBVQGNMQXPJ7VXNK4LL");
    assert_eq!(wire_tool_name("read"), "read");
    // Python: "t_" + hashlib.sha256(b"mcp.server/read").hexdigest()[:16].
    assert_eq!(wire_tool_name("mcp.server/read"), "t_6e9b686531e7349a");
    let built = build_with(
        &request(vec![
            RequestMessage::user("q"),
            assistant(vec![AssistantPart::tool_call(call(
                "fc.item:1",
                "mcp.server/read",
            ))]),
            RequestMessage::tool("fc.item:1", "ok"),
        ]),
        &Options::default(),
    );
    assert_eq!(
        built.body["messages"][1]["content"][0]["id"],
        built.body["messages"][2]["content"][0]["tool_use_id"]
    );
    assert_eq!(
        built.body["messages"][1]["content"][0]["name"],
        "t_6e9b686531e7349a"
    );
}

#[test]
fn images_are_base64_blocks_within_the_limits() {
    let png = ImageSource::Inline {
        media_type: "image/png".into(),
        bytes: vec![0x89, b'P', b'N', b'G'],
    };
    let data_url = ImageSource::DataUrl("data:image/jpeg;base64,/9j/4A==".into());
    let built = build_with(
        &request(vec![RequestMessage::User {
            content: vec![
                UserContent::Text("look".into()),
                UserContent::Image(png.clone()),
                UserContent::Image(data_url),
            ],
        }]),
        &Options::default(),
    );
    assert_eq!(
        built.body["messages"][0]["content"],
        json!([
            {"type": "text", "text": "look"},
            {"type": "image", "source": {"type": "base64", "media_type": "image/png", "data": "iVBORw=="}},
            {"type": "image", "source": {"type": "base64", "media_type": "image/jpeg", "data": "/9j/4A=="}},
        ])
    );
    let endpoint = key();
    let limits = StreamLimits {
        images: 1,
        ..StreamLimits::default()
    };
    let plan = RequestPlan {
        model: "m",
        endpoint: &endpoint,
        thinking: &Thinking::Off,
        display: ThinkingDisplay::Summarized,
        block_binding: false,
        context_management: false,
        cache: None,
        max_tokens: 1_000,
        extra_betas: &[],
        strip_seals: false,
        seals: None,
        images: true,
        limits: &limits,
    };
    let two = request(vec![RequestMessage::User {
        content: vec![
            UserContent::Image(png.clone()),
            UserContent::Image(png.clone()),
        ],
    }]);
    assert_eq!(
        build(&two, &plan).unwrap_err().kind,
        ErrorKind::LimitExceeded
    );
    let blind = RequestPlan {
        images: false,
        ..plan.clone()
    };
    let one = request(vec![RequestMessage::User {
        content: vec![UserContent::Image(png)],
    }]);
    assert_eq!(
        build(&one, &blind).unwrap_err().kind,
        ErrorKind::InvalidRequest
    );
    let gif = request(vec![RequestMessage::User {
        content: vec![UserContent::Image(ImageSource::Inline {
            media_type: "image/svg+xml".into(),
            bytes: vec![1],
        })],
    }]);
    assert_eq!(
        build(&gif, &plan).unwrap_err().kind,
        ErrorKind::InvalidRequest
    );
}

#[test]
fn count_tokens_drops_the_generation_fields() {
    let built = build_with(&simple(), &Options::default());
    let limits = StreamLimits::default();
    let body: Value = serde_json::from_slice(&built.count_tokens_body(&limits).unwrap()).unwrap();
    assert!(body.get("max_tokens").is_none());
    assert!(body.get("stream").is_none());
    assert!(body.get("cache_control").is_none());
    assert_eq!(body["system"], built.body["system"]);
    assert_eq!(body["messages"], built.body["messages"]);
    let small = StreamLimits {
        request_bytes: 16,
        ..StreamLimits::default()
    };
    assert_eq!(
        built.encode(&small).unwrap_err().kind,
        ErrorKind::LimitExceeded
    );
}
