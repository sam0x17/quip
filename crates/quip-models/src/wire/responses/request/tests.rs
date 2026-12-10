use super::*;
use crate::{ToolCall, external::http::Family};
use quip_external_config::claude::credentials::BaseUrl;
use quip_types::ToolDefinition;

const MODEL: &str = "gpt-5.5";

fn key() -> EndpointKey {
    EndpointKey::new(
        Family::OpenAiResponses,
        &BaseUrl::parse("https://api.openai.com/v1").unwrap(),
    )
}

fn other_key() -> EndpointKey {
    EndpointKey::new(
        Family::OpenAiResponses,
        &BaseUrl::parse("https://gateway.example.com/v1").unwrap(),
    )
}

#[derive(Default)]
struct Options {
    effort: Option<&'static str>,
    summary: Option<&'static str>,
    verbosity: Option<&'static str>,
    prompt_cache_key: Option<&'static str>,
    strip_seals: bool,
    no_images: bool,
}

fn build_with(request: &CompletionRequest, options: &Options) -> Result<ResponsesRequest> {
    build_full(request, options, None)
}

fn build_full(
    request: &CompletionRequest,
    options: &Options,
    seals: Option<&SealMemory>,
) -> Result<ResponsesRequest> {
    let endpoint = key();
    let limits = StreamLimits::default();
    let plan = plan(options, &endpoint, &limits, seals);
    let built = build(request, &plan)?;
    assert_eq!(built.items, count_items(request, &plan), "item count");
    assert_eq!(
        built.items,
        built.body["input"].as_array().unwrap().len(),
        "items field",
    );
    Ok(built)
}

fn plan<'a>(
    options: &Options,
    endpoint: &'a EndpointKey,
    limits: &'a StreamLimits,
    seals: Option<&'a SealMemory>,
) -> RequestPlan<'a> {
    RequestPlan {
        model: MODEL,
        endpoint,
        effort: options.effort,
        summary: options.summary,
        verbosity: options.verbosity,
        prompt_cache_key: options.prompt_cache_key,
        strip_seals: options.strip_seals,
        seals,
        images: !options.no_images,
        limits,
    }
}

fn request(messages: Vec<RequestMessage>) -> CompletionRequest {
    CompletionRequest {
        messages,
        tools: Vec::new(),
        reasoning: None,
        sampling: None,
        max_output_tokens: None,
    }
}

fn assistant(parts: Vec<AssistantPart>) -> RequestMessage {
    RequestMessage::Assistant { parts }
}

fn seal(payload: &str) -> ReasoningSeal {
    ReasoningSeal {
        family: SealFamily::OpenAiResponses,
        model: MODEL.into(),
        endpoint: key().as_str().into(),
        kind: SealKind::Encrypted,
        payload: payload.into(),
        item_id: Some("rs_1".into()),
        summary: vec!["Reading the file.".into(), "Then the tests.".into()],
    }
}

fn thinking(seal: ReasoningSeal) -> AssistantPart {
    AssistantPart::Thinking {
        text: seal.summary.join("\n\n"),
        seal: Some(Box::new(seal)),
    }
}

fn call(id: &str, name: &str, arguments: Value) -> ToolCall {
    ToolCall {
        id: id.into(),
        name: name.into(),
        arguments,
    }
}

fn read_tool() -> ToolDefinition {
    ToolDefinition {
        name: "read".into(),
        description: "Read a file.".into(),
        parameters: json!({"type": "object", "properties": {"path": {"type": "string"}}}),
    }
}

fn png() -> ImageSource {
    ImageSource::Inline {
        media_type: "image/png".into(),
        bytes: vec![0x89, b'P', b'N', b'G'],
    }
}

#[test]
fn a_plain_request_sends_only_the_fixed_fields() {
    let built = build_with(
        &request(vec![
            RequestMessage::system("You are Quip."),
            RequestMessage::system("Be brief."),
            RequestMessage::user("hi"),
        ]),
        &Options::default(),
    )
    .unwrap();
    assert_eq!(
        built.body,
        json!({
            "model": "gpt-5.5",
            "instructions": "You are Quip.\n\nBe brief.",
            "input": [{"type": "message", "role": "user",
                       "content": [{"type": "input_text", "text": "hi"}]}],
            "store": false,
            "stream": true,
            "include": ["reasoning.encrypted_content"],
        })
    );
    let keys: Vec<_> = built.body.as_object().unwrap().keys().cloned().collect();
    assert_eq!(
        keys,
        [
            "model",
            "instructions",
            "input",
            "store",
            "stream",
            "include"
        ]
    );
    assert!(!built.carries_seals);
    assert_eq!(built.items, 1);
}

#[test]
fn every_control_lands_in_its_field_and_order() {
    let mut conversation = request(vec![RequestMessage::user("hi")]);
    conversation.tools = vec![read_tool()];
    let built = build_with(
        &conversation,
        &Options {
            effort: Some("high"),
            summary: Some("auto"),
            verbosity: Some("low"),
            prompt_cache_key: Some("0193a5d2-0000-7000-8000-00000000c0de"),
            ..Options::default()
        },
    )
    .unwrap();
    let keys: Vec<_> = built.body.as_object().unwrap().keys().cloned().collect();
    assert_eq!(
        keys,
        [
            "model",
            "input",
            "tools",
            "tool_choice",
            "parallel_tool_calls",
            "reasoning",
            "store",
            "stream",
            "include",
            "prompt_cache_key",
            "text",
        ]
    );
    assert_eq!(
        built.body["tools"],
        json!([{"type": "function", "name": "read", "description": "Read a file.",
                "strict": false,
                "parameters": {"type": "object", "properties": {"path": {"type": "string"}}}}])
    );
    assert_eq!(built.body["tool_choice"], "auto");
    assert_eq!(built.body["parallel_tool_calls"], true);
    assert_eq!(
        built.body["reasoning"],
        json!({"effort": "high", "summary": "auto"})
    );
    assert_eq!(built.body["text"], json!({"verbosity": "low"}));
    assert_eq!(
        built.body["prompt_cache_key"],
        "0193a5d2-0000-7000-8000-00000000c0de"
    );
    for absent in ["max_output_tokens", "temperature", "top_p", "service_tier"] {
        assert!(built.body.get(absent).is_none(), "{absent}");
    }
}

#[test]
fn effort_and_summary_are_sent_alone_and_never_invented() {
    let simple = request(vec![RequestMessage::user("hi")]);
    let effort = build_with(
        &simple,
        &Options {
            effort: Some("none"),
            ..Options::default()
        },
    )
    .unwrap();
    assert_eq!(effort.body["reasoning"], json!({"effort": "none"}));
    let summary = build_with(
        &simple,
        &Options {
            summary: Some("detailed"),
            ..Options::default()
        },
    )
    .unwrap();
    assert_eq!(summary.body["reasoning"], json!({"summary": "detailed"}));
    let neither = build_with(&simple, &Options::default()).unwrap();
    assert!(neither.body.get("reasoning").is_none());
    assert!(neither.body.get("text").is_none());
}

#[test]
fn a_later_system_message_becomes_a_developer_message_in_place() {
    let built = build_with(
        &request(vec![
            RequestMessage::system("You are Quip."),
            RequestMessage::user("hi"),
            RequestMessage::system("The user switched branches."),
            RequestMessage::system("   "),
            RequestMessage::user("go on"),
        ]),
        &Options::default(),
    )
    .unwrap();
    let input = built.body["input"].as_array().unwrap();
    assert_eq!(input.len(), 3);
    assert_eq!(
        input[1],
        json!({"type": "message", "role": "developer",
               "content": [{"type": "input_text", "text": "The user switched branches."}]})
    );
    assert_eq!(input[2]["content"][0]["text"], "go on");
}

#[test]
fn an_empty_user_message_says_so_and_no_instructions_are_sent_without_system_text() {
    let built = build_with(
        &request(vec![
            RequestMessage::system(" "),
            RequestMessage::User {
                content: vec![UserContent::Text("  ".into())],
            },
        ]),
        &Options::default(),
    )
    .unwrap();
    assert!(built.body.get("instructions").is_none());
    assert_eq!(built.body["input"][0]["content"][0]["text"], NO_CONTENT);
}

#[test]
fn assistant_parts_keep_their_order_with_reasoning_replayed_exactly() {
    let built = build_with(
        &request(vec![
            RequestMessage::user("What does src/lib.rs export?"),
            assistant(vec![
                thinking(seal("ENC-1")),
                AssistantPart::Text("Let me look.".into()),
                AssistantPart::ToolCall(call(
                    "call_0193a5d2-7c1e-7f00-8000-000000000001",
                    "read",
                    json!({"path": "src/lib.rs"}),
                )),
                AssistantPart::Text("  ".into()),
            ]),
            RequestMessage::tool(
                "call_0193a5d2-7c1e-7f00-8000-000000000001",
                "pub mod parser;",
            ),
        ]),
        &Options::default(),
    )
    .unwrap();
    let input = built.body["input"].as_array().unwrap();
    assert_eq!(
        input[1],
        json!({"type": "reasoning", "id": "rs_1",
               "summary": [{"type": "summary_text", "text": "Reading the file."},
                           {"type": "summary_text", "text": "Then the tests."}],
               "encrypted_content": "ENC-1"})
    );
    assert_eq!(
        input[2],
        json!({"type": "message", "role": "assistant",
               "content": [{"type": "output_text", "text": "Let me look."}]})
    );
    assert_eq!(
        input[3],
        json!({"type": "function_call",
               "call_id": "call_0193a5d2-7c1e-7f00-8000-000000000001",
               "name": "read", "arguments": "{\"path\":\"src/lib.rs\"}"})
    );
    assert_eq!(
        input[4],
        json!({"type": "function_call_output",
               "call_id": "call_0193a5d2-7c1e-7f00-8000-000000000001",
               "output": "pub mod parser;"})
    );
    assert_eq!(input.len(), 5);
    assert!(built.carries_seals);
    assert_eq!(built.seals, [seal_key("ENC-1")]);
}

#[test]
fn reasoning_is_replayed_only_from_this_endpoint_model_and_family() {
    let mut other_endpoint = seal("ENC-ENDPOINT");
    other_endpoint.endpoint = other_key().as_str().into();
    let mut other_model = seal("ENC-MODEL");
    other_model.model = "gpt-5.4".into();
    let mut anthropic = seal("ENC-FAMILY");
    anthropic.family = SealFamily::Anthropic;
    let mut signature = seal("ENC-KIND");
    signature.kind = SealKind::Signature;
    let mut empty = seal("");
    empty.summary.clear();
    let built = build_with(
        &request(vec![
            RequestMessage::user("hi"),
            assistant(vec![
                thinking(other_endpoint),
                thinking(other_model),
                thinking(anthropic),
                thinking(signature),
                thinking(empty),
                AssistantPart::thinking("unsealed thoughts"),
                thinking(seal("ENC-KEPT")),
                AssistantPart::Text("done".into()),
            ]),
        ]),
        &Options::default(),
    )
    .unwrap();
    let input = built.body["input"].as_array().unwrap();
    let reasoning: Vec<_> = input
        .iter()
        .filter(|item| item["type"] == "reasoning")
        .map(|item| item["encrypted_content"].as_str().unwrap())
        .collect();
    assert_eq!(reasoning, ["ENC-KEPT"]);
    assert_eq!(input.len(), 3);
    let text = built.body.to_string();
    assert!(!text.contains("unsealed thoughts"));
    assert!(!text.contains("ENC-ENDPOINT"));
}

#[test]
fn a_stripped_or_rejected_seal_is_left_out_with_its_summary() {
    let conversation = request(vec![
        RequestMessage::user("hi"),
        assistant(vec![
            thinking(seal("ENC-OLD")),
            AssistantPart::Text("one".into()),
        ]),
        RequestMessage::user("again"),
        assistant(vec![
            thinking(seal("ENC-NEW")),
            AssistantPart::Text("two".into()),
        ]),
    ]);
    let stripped = build_with(
        &conversation,
        &Options {
            strip_seals: true,
            ..Options::default()
        },
    )
    .unwrap();
    assert!(!stripped.carries_seals);
    assert!(stripped.seals.is_empty());
    assert!(!stripped.body.to_string().contains("Reading the file."));

    let memory = SealMemory::default();
    memory.retire(&[seal_key("ENC-OLD")]);
    let later = build_full(&conversation, &Options::default(), Some(&memory)).unwrap();
    assert_eq!(later.seals, [seal_key("ENC-NEW")]);
    let text = later.body.to_string();
    assert!(!text.contains("ENC-OLD"));
    assert!(text.contains("ENC-NEW"));
}

#[test]
fn an_odd_item_id_is_left_out_but_the_reasoning_is_kept() {
    let mut odd = seal("ENC-1");
    odd.item_id = Some("rs 1\n".into());
    let mut none = seal("ENC-2");
    none.item_id = None;
    none.summary.clear();
    let built = build_with(
        &request(vec![
            RequestMessage::user("hi"),
            assistant(vec![
                thinking(odd),
                thinking(none),
                AssistantPart::Text("done".into()),
            ]),
        ]),
        &Options::default(),
    )
    .unwrap();
    assert_eq!(
        built.body["input"][1],
        json!({"type": "reasoning", "summary": [
            {"type": "summary_text", "text": "Reading the file."},
            {"type": "summary_text", "text": "Then the tests."}],
            "encrypted_content": "ENC-1"})
    );
    assert_eq!(
        built.body["input"][2],
        json!({"type": "reasoning", "summary": [], "encrypted_content": "ENC-2"})
    );
}

#[test]
fn reasoning_that_led_to_nothing_is_left_out() {
    let built = build_with(
        &request(vec![
            RequestMessage::user("hi"),
            assistant(vec![thinking(seal("ENC-ALONE"))]),
            RequestMessage::user("again"),
            assistant(vec![
                AssistantPart::Text("first".into()),
                thinking(seal("ENC-TRAILING")),
                AssistantPart::Text(" ".into()),
            ]),
        ]),
        &Options::default(),
    )
    .unwrap();
    let text = built.body.to_string();
    assert!(!text.contains("ENC-ALONE"));
    assert!(!text.contains("ENC-TRAILING"));
    assert!(!built.carries_seals);
    assert!(built.seals.is_empty());
    assert_eq!(built.items, 3);
}

#[test]
fn call_ids_and_history_names_the_api_refuses_become_stable_hashes() {
    let id = "toolu imported/with spaces";
    let built = build_with(
        &request(vec![
            RequestMessage::user("hi"),
            assistant(vec![AssistantPart::ToolCall(call(
                id,
                "mcp.server/tool",
                json!("not an object"),
            ))]),
            RequestMessage::tool(id, "ok"),
        ]),
        &Options::default(),
    )
    .unwrap();
    let input = built.body["input"].as_array().unwrap();
    assert_eq!(input[1]["call_id"], *wire_call_id(id));
    assert_eq!(input[2]["call_id"], *wire_call_id(id));
    assert!(input[1]["call_id"].as_str().unwrap().starts_with("q_"));
    assert_eq!(input[1]["name"], *wire_tool_name("mcp.server/tool"));
    assert_eq!(input[1]["arguments"], "{}");
}

#[test]
fn tool_output_with_images_is_a_list_of_text_and_image_parts() {
    let built = build_with(
        &request(vec![
            RequestMessage::user("look"),
            assistant(vec![AssistantPart::ToolCall(call(
                "call_1",
                "screenshot",
                json!({}),
            ))]),
            RequestMessage::Tool {
                call_id: "call_1".into(),
                content: "the screen".into(),
                images: vec![
                    png(),
                    ImageSource::DataUrl("data:image/jpeg;base64,/9j/".into()),
                ],
            },
            RequestMessage::Tool {
                call_id: "call_2".into(),
                content: String::new(),
                images: vec![png()],
            },
        ]),
        &Options::default(),
    )
    .unwrap();
    let input = built.body["input"].as_array().unwrap();
    assert_eq!(
        input[2]["output"],
        json!([
            {"type": "input_text", "text": "the screen"},
            {"type": "input_image", "image_url": "data:image/png;base64,iVBORw==", "detail": "auto"},
            {"type": "input_image", "image_url": "data:image/jpeg;base64,/9j/", "detail": "auto"},
        ])
    );
    assert_eq!(
        input[3]["output"],
        json!([{"type": "input_image", "image_url": "data:image/png;base64,iVBORw==",
                "detail": "auto"}])
    );
}

#[test]
fn user_images_are_data_urls_with_auto_detail() {
    let built = build_with(
        &request(vec![RequestMessage::User {
            content: vec![
                UserContent::Text("what is this?".into()),
                UserContent::Image(png()),
            ],
        }]),
        &Options::default(),
    )
    .unwrap();
    assert_eq!(
        built.body["input"][0]["content"],
        json!([
            {"type": "input_text", "text": "what is this?"},
            {"type": "input_image", "image_url": "data:image/png;base64,iVBORw==", "detail": "auto"},
        ])
    );
}

#[test]
fn images_are_refused_for_a_text_model_an_odd_type_or_past_the_limits() {
    let with_image = request(vec![RequestMessage::User {
        content: vec![UserContent::Image(png())],
    }]);
    let refused = build_with(
        &with_image,
        &Options {
            no_images: true,
            ..Options::default()
        },
    )
    .unwrap_err();
    assert_eq!(refused.kind, ErrorKind::InvalidRequest);

    let svg = request(vec![RequestMessage::User {
        content: vec![UserContent::Image(ImageSource::Inline {
            media_type: "image/svg+xml".into(),
            bytes: b"<svg/>".to_vec(),
        })],
    }]);
    assert!(build_with(&svg, &Options::default()).is_err());

    let endpoint = key();
    let limits = StreamLimits {
        images: 1,
        ..StreamLimits::default()
    };
    let two = request(vec![RequestMessage::User {
        content: vec![UserContent::Image(png()), UserContent::Image(png())],
    }]);
    let error = build(&two, &plan(&Options::default(), &endpoint, &limits, None)).unwrap_err();
    assert_eq!(error.kind, ErrorKind::LimitExceeded);
}

#[test]
fn the_body_encodes_within_the_request_byte_limit() {
    let endpoint = key();
    let limits = StreamLimits {
        request_bytes: 64,
        ..StreamLimits::default()
    };
    let built = build(
        &request(vec![RequestMessage::user("x".repeat(100))]),
        &plan(&Options::default(), &endpoint, &limits, None),
    )
    .unwrap();
    assert_eq!(
        built.encode(&limits).unwrap_err().kind,
        ErrorKind::LimitExceeded
    );
    let roomy = StreamLimits::default();
    let bytes = built.encode(&roomy).unwrap();
    assert_eq!(serde_json::from_slice::<Value>(&bytes).unwrap(), built.body);
}

#[test]
fn items_are_counted_without_building() {
    let conversation = request(vec![
        RequestMessage::system("lead"),
        RequestMessage::user("a"),
        RequestMessage::system("note"),
        assistant(vec![
            thinking(seal("ENC-1")),
            AssistantPart::thinking("unsealed"),
            AssistantPart::Text("b".into()),
            AssistantPart::Text("".into()),
            AssistantPart::ToolCall(call("call_1", "read", json!({}))),
            AssistantPart::ToolCall(call("call_2", "read", json!({}))),
        ]),
        RequestMessage::tool("call_1", "1"),
        RequestMessage::tool("call_2", "2"),
    ]);
    let endpoint = key();
    let limits = StreamLimits::default();
    let options = Options::default();
    assert_eq!(
        count_items(&conversation, &plan(&options, &endpoint, &limits, None)),
        8
    );
    let stripped = Options {
        strip_seals: true,
        ..Options::default()
    };
    assert_eq!(
        count_items(&conversation, &plan(&stripped, &endpoint, &limits, None)),
        7
    );
    build_with(&conversation, &options).unwrap();
    build_with(&conversation, &stripped).unwrap();
}
