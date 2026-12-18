//! The Anthropic Messages provider against the loopback fake: request
//! goldens, stream mapping, the §9.1 error rows, strip-and-retry, the
//! `?beta=true` fallback and the privacy sentinels (EP §5.2, §5.4, §9.1,
//! §11).
//!
//! The request goldens live in `tests/fixtures/external/anthropic/`. Run
//! the tests with `QUIP_UPDATE_GOLDENS=1` to rewrite them after an intended
//! change, then review the diff.

mod support;

use quip_external_config::{
    Secret,
    claude::{
        credentials::{
            AuthPlan, BaseUrl, Billing, ClaudeEndpoint, Credential, CustomHeader, Origin,
            TransportEnv,
        },
        env::EnvSource,
        knobs::{CacheTtl, EffortKnob},
        models::{ModelSource, ResolvedClaudeModel},
    },
    command::CredentialValue,
};
use quip_models::{
    AssistantPart, BlockKind, CompletionRequest, ErrorKind, FinishReason, ImageSource, ModelError,
    ModelEvent, ModelProvider, RequestMessage, TokenCountExactness, ToolCall, TransientCause,
    UserContent,
    external::http::HttpPlan,
    vision::{ImageTokenProfile, read_image_dimensions, resized_size},
    wire::anthropic::{
        AnthropicProvider, AnthropicSettings, AnthropicStream, Reachability,
        discovery::DiscoveredModel,
        memory::{BetaQuery, CountTokensSupport, SealMemory},
        model::{ModelTraits, ThinkingDisplay},
    },
};
use quip_types::{ReasoningSeal, SealFamily, SealKind, ToolDefinition};
use serde_json::{Map, Value, json};
use std::{io::Cursor, path::PathBuf, sync::Arc, time::Duration};
use support::{
    fake_providers::{Body, CapturedRequest, FakeAnthropic, Scripted, SseFrame, anthropic},
    sentinel::Sentinel,
};

const OPUS: &str = "claude-opus-5-5";

fn resolved(id: &str) -> ResolvedClaudeModel {
    ResolvedClaudeModel {
        id: id.into(),
        alias_of: None,
        one_m: false,
        source: ModelSource::Requested,
    }
}

fn settings(id: &str) -> AnthropicSettings {
    AnthropicSettings::new(id, ModelTraits::from_table(&resolved(id)))
}

fn credential(variable: &'static str, value: &str) -> Credential {
    Credential {
        value: CredentialValue::Fixed(Secret::new(value)),
        origin: Origin {
            variable,
            source: EnvSource::Shell,
        },
    }
}

fn api_key(value: &str) -> AuthPlan {
    AuthPlan {
        bearer: None,
        api_key: Some(credential("ANTHROPIC_API_KEY", value)),
    }
}

fn endpoint(base: &str, auth: AuthPlan, headers: Vec<CustomHeader>) -> ClaudeEndpoint {
    ClaudeEndpoint {
        base_url: BaseUrl::parse(base).unwrap(),
        base_url_origin: None,
        auth,
        headers,
        betas: Vec::new(),
        transport: TransportEnv::default(),
        billing: Billing::Metered,
    }
}

fn provider_at(base: &str, settings: AnthropicSettings) -> AnthropicProvider {
    AnthropicProvider::new(
        endpoint(base, api_key("test-api-key-not-a-secret"), Vec::new()),
        settings,
    )
    .unwrap()
}

fn provider(fake: &FakeAnthropic, settings: AnthropicSettings) -> AnthropicProvider {
    provider_at(&fake.base_url(), settings)
}

fn request(messages: Vec<RequestMessage>) -> CompletionRequest {
    CompletionRequest {
        messages,
        ..CompletionRequest::default()
    }
}

fn simple() -> CompletionRequest {
    request(vec![
        RequestMessage::system("You are Quip."),
        RequestMessage::user("hi"),
    ])
}

fn tool(name: &str, description: &str) -> ToolDefinition {
    ToolDefinition {
        name: name.into(),
        description: description.into(),
        parameters: json!({
            "type": "object",
            "properties": {"path": {"type": "string"}},
            "required": ["path"],
        }),
    }
}

fn seal(kind: SealKind, payload: &str, endpoint: &str) -> Option<Box<ReasoningSeal>> {
    Some(Box::new(ReasoningSeal {
        family: SealFamily::Anthropic,
        model: OPUS.into(),
        endpoint: endpoint.into(),
        kind,
        payload: payload.into(),
        item_id: None,
        summary: Vec::new(),
    }))
}

/// A conversation whose assistant turn carries a seal bound to `endpoint`.
fn sealed(endpoint: &str) -> CompletionRequest {
    request(vec![
        RequestMessage::system("You are Quip."),
        RequestMessage::user("Read the file."),
        RequestMessage::Assistant {
            parts: vec![
                AssistantPart::Thinking {
                    text: "I should read it.".into(),
                    seal: seal(SealKind::Signature, "sig-sealed-0001", endpoint),
                },
                AssistantPart::text("Done."),
            ],
        },
        RequestMessage::user("Thanks. Now summarize it."),
    ])
}

/// A PNG signature and IHDR declaring the given size. Nothing decodes
/// pixels.
fn png(width: u32, height: u32) -> Vec<u8> {
    let mut bytes = b"\x89PNG\r\n\x1a\n\0\0\0\x0dIHDR".to_vec();
    bytes.extend_from_slice(&width.to_be_bytes());
    bytes.extend_from_slice(&height.to_be_bytes());
    bytes.extend_from_slice(&[8, 6, 0, 0, 0, 0, 0, 0, 0]);
    bytes
}

async fn drain(stream: &mut AnthropicStream) -> (Vec<ModelEvent>, Option<ModelError>) {
    let mut events = Vec::new();
    loop {
        match stream.next_event().await {
            Ok(Some(event)) => events.push(event),
            Ok(None) => return (events, None),
            Err(error) => return (events, Some(error)),
        }
    }
}

/// The parts of a captured request a golden pins: the method, path, query,
/// the protocol headers and the body. The credential, `host`,
/// `content-length` and `user-agent` (which names the crate version) are
/// checked elsewhere.
fn wire(captured: &CapturedRequest) -> Value {
    let mut headers = Map::new();
    for name in [
        "content-type",
        "accept",
        "anthropic-version",
        "anthropic-beta",
    ] {
        if let Some(value) = captured.header(name) {
            headers.insert(name.into(), json!(value));
        }
    }
    json!({
        "method": captured.method,
        "path": captured.path(),
        "query": captured.query(),
        "headers": headers,
        "body": captured.json(),
    })
}

/// Compares `actual` with the golden `name`, or rewrites the golden under
/// `QUIP_UPDATE_GOLDENS=1`. Key order counts: the body is what the prompt
/// cache sees.
fn golden(name: &str, actual: &Value) {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/external/anthropic")
        .join(format!("{name}.json"));
    let rendered = format!("{}\n", serde_json::to_string_pretty(actual).unwrap());
    if std::env::var("QUIP_UPDATE_GOLDENS").as_deref() == Ok("1") {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, rendered).unwrap();
        return;
    }
    let stored = std::fs::read_to_string(&path).unwrap_or_else(|_| {
        panic!(
            "{} is missing; run with QUIP_UPDATE_GOLDENS=1 to write it",
            path.display()
        )
    });
    let expected: Value = serde_json::from_str(&stored).unwrap();
    let expected = format!("{}\n", serde_json::to_string_pretty(&expected).unwrap());
    assert!(
        expected == rendered,
        "{name} differs from its golden; run with QUIP_UPDATE_GOLDENS=1 to accept the change.\n\
         --- expected\n{expected}--- actual\n{rendered}"
    );
}

/// Streams `request` to the end and returns what the fake captured for it.
async fn capture_drained(
    fake: &FakeAnthropic,
    provider: &AnthropicProvider,
    request: CompletionRequest,
) -> CapturedRequest {
    let before = fake.requests().len();
    fake.push(anthropic::text(provider.model(), "ok"));
    let mut stream = provider.stream(request).await.unwrap();
    let (_, error) = drain(&mut stream).await;
    assert!(error.is_none(), "{error:?}");
    fake.requests()[before].clone()
}

/// [`capture_drained`] through the runtime's `ModelProvider`.
async fn capture_drained_model(
    fake: &FakeAnthropic,
    provider: &ModelProvider,
    request: CompletionRequest,
) -> CapturedRequest {
    let before = fake.requests().len();
    fake.push(anthropic::text(provider.model(), "ok"));
    provider.complete(request).await.unwrap();
    fake.requests()[before].clone()
}

/// EP §5.2.2's synthetic request: system, tools, a sealed thinking block
/// for this endpoint, one sealed for another, a tool call and its result,
/// and an image, on a preserved-thinking model with a chat effort.
#[tokio::test]
async fn the_synthetic_conversation_matches_its_golden() {
    let fake = FakeAnthropic::start().await;
    let mut settings = settings(OPUS);
    settings.effort = Some("high".into());
    let provider = provider(&fake, settings);
    let here = provider.endpoint_key().as_str().to_owned();
    let mut conversation = request(vec![
        RequestMessage::system("You are Quip, a coding agent."),
        RequestMessage::system("The project is a Rust workspace."),
        RequestMessage::user("Read src/lib.rs and fix the failing test."),
        RequestMessage::Assistant {
            parts: vec![
                AssistantPart::Thinking {
                    text: "I should read the file first.".into(),
                    seal: seal(SealKind::Signature, "sig-here-0001", &here),
                },
                AssistantPart::Thinking {
                    text: String::new(),
                    seal: seal(SealKind::Redacted, "redacted-here-0002", &here),
                },
                AssistantPart::Thinking {
                    text: "From another endpoint.".into(),
                    seal: seal(SealKind::Signature, "sig-elsewhere", "0123456789abcdef"),
                },
                AssistantPart::text("Reading the file."),
                AssistantPart::tool_call(ToolCall {
                    id: "toolu_01".into(),
                    name: "read".into(),
                    arguments: json!({"path": "src/lib.rs"}),
                }),
                AssistantPart::tool_call(ToolCall {
                    id: "call.with:dots".into(),
                    name: "mcp.server/read".into(),
                    arguments: json!({"path": "Cargo.toml"}),
                }),
            ],
        },
        RequestMessage::tool("toolu_01", "fn add(a: i32, b: i32) -> i32 { a - b }"),
        RequestMessage::Tool {
            call_id: "call.with:dots".into(),
            content: "[workspace]".into(),
            images: vec![ImageSource::Inline {
                media_type: "image/png".into(),
                bytes: png(800, 600),
            }],
            image_frame: None,
        },
        RequestMessage::User {
            content: vec![
                UserContent::Text("Here is the failing output.".into()),
                UserContent::Image(ImageSource::Inline {
                    media_type: "image/png".into(),
                    bytes: png(1920, 1080),
                }),
            ],
        },
    ]);
    conversation.tools = vec![tool("read", "Read a file."), tool("edit", "Edit a file.")];
    let captured = capture_drained(&fake, &provider, conversation).await;
    golden("synthetic-conversation", &wire(&captured));
}

/// One request per EP §5.2.3 row through the provider: the `thinking`,
/// `output_config`, `context_management`, `max_tokens` and betas each
/// sends.
#[tokio::test]
async fn every_thinking_row_matches_its_golden() {
    let fake = FakeAnthropic::start().await;
    let level = |level: &str| Some(EffortKnob::Level(level.into()));
    type Row = (
        &'static str,
        &'static str,
        Option<&'static str>,
        Option<EffortKnob>,
        Option<u64>,
        ThinkingDisplay,
    );
    let rows: Vec<Row> = vec![
        (
            "adaptive, preserved set, chat effort",
            "claude-opus-5-5",
            Some("high"),
            level("low"),
            None,
            ThinkingDisplay::Summarized,
        ),
        (
            "adaptive, knob unset: the model's default effort",
            "claude-opus-5-5",
            None,
            None,
            None,
            ThinkingDisplay::Summarized,
        ),
        (
            "adaptive, knob at auto: no effort",
            "claude-fable-5-2",
            None,
            Some(EffortKnob::Auto),
            None,
            ThinkingDisplay::Summarized,
        ),
        (
            "adaptive, outside the preserved set, knob effort",
            "claude-opus-4-8",
            None,
            level("xhigh"),
            None,
            ThinkingDisplay::Summarized,
        ),
        (
            "adaptive, knob level not offered: the model's default",
            "claude-sonnet-4-6",
            None,
            level("xhigh"),
            None,
            ThinkingDisplay::Summarized,
        ),
        (
            "adaptive, display omitted",
            "claude-opus-5-5",
            Some("max"),
            None,
            None,
            ThinkingDisplay::Omitted,
        ),
        (
            "unknown model: adaptive without effort",
            "gateway-model",
            Some("high"),
            None,
            None,
            ThinkingDisplay::Summarized,
        ),
        (
            "budget, off",
            "claude-haiku-4-5",
            Some("off"),
            None,
            None,
            ThinkingDisplay::Summarized,
        ),
        (
            "budget, low",
            "claude-haiku-4-5",
            Some("low"),
            None,
            None,
            ThinkingDisplay::Summarized,
        ),
        (
            "budget, medium",
            "claude-haiku-4-5",
            Some("medium"),
            None,
            None,
            ThinkingDisplay::Summarized,
        ),
        (
            "budget, high from the model's default",
            "claude-haiku-4-5",
            None,
            None,
            None,
            ThinkingDisplay::Summarized,
        ),
        (
            "budget, capped at max_tokens - 1",
            "claude-haiku-4-5",
            Some("high"),
            None,
            Some(8_000),
            ThinkingDisplay::Summarized,
        ),
        (
            "budget, dropped below 1,024 tokens",
            "claude-haiku-4-5",
            Some("high"),
            None,
            Some(1_000),
            ThinkingDisplay::Summarized,
        ),
    ];
    let mut table = Map::new();
    for (name, model, effort, knob, cap, display) in rows {
        let mut settings = settings(model);
        settings.effort = effort.map(str::to_owned);
        settings.effort_knob = knob;
        settings.max_output_tokens = cap;
        settings.display = display;
        let provider = provider(&fake, settings);
        let captured = capture_drained(&fake, &provider, simple()).await;
        let body = captured.json();
        let field = |name: &str| body.get(name).cloned().unwrap_or(Value::Null);
        table.insert(
            name.into(),
            json!({
                "model": model,
                "max_tokens": field("max_tokens"),
                "thinking": field("thinking"),
                "output_config": field("output_config"),
                "context_management": field("context_management"),
                "anthropic-beta": captured.header("anthropic-beta"),
            }),
        );
    }
    golden("thinking-rows", &Value::Object(table));
}

/// The three cache settings: 5-minute breakpoints on the last tool, the
/// system block and the request; 1-hour ones; none.
#[tokio::test]
async fn cache_breakpoints_match_their_golden() {
    let fake = FakeAnthropic::start().await;
    let mut conversation = request(vec![
        RequestMessage::system("You are Quip."),
        RequestMessage::user("hi"),
        RequestMessage::assistant("Hello.", None, Vec::new()),
        RequestMessage::user("List the files."),
    ]);
    conversation.tools = vec![tool("read", "Read a file."), tool("list", "List files.")];
    let mut table = Map::new();
    for (name, cache) in [
        ("five minutes", Some(CacheTtl::FiveMinutes)),
        ("one hour", Some(CacheTtl::OneHour)),
        ("off", None),
    ] {
        // Haiku 4.5 at `off` sends no thinking, which keeps the body small.
        let mut settings = settings("claude-haiku-4-5");
        settings.effort = Some("off".into());
        settings.cache = cache;
        let provider = provider(&fake, settings);
        let captured = capture_drained(&fake, &provider, conversation.clone()).await;
        table.insert(name.into(), captured.json());
    }
    // A private chat's request is identical (EP §7.1): the prompt cache is
    // not durable content.
    let provider = ModelProvider::from(provider(&fake, {
        let mut settings = settings("claude-haiku-4-5");
        settings.effort = Some("off".into());
        settings
    }))
    .without_cache_store();
    let private = capture_drained_model(&fake, &provider, conversation.clone()).await;
    assert_eq!(&private.json(), table.get("five minutes").unwrap());
    golden("cache-breakpoints", &Value::Object(table));
}

/// `max_tokens`: the model's maximum, the `CLAUDE_CODE_MAX_OUTPUT_TOKENS`
/// cap, a request's own limit and a request above the cap; and
/// `request_max_tokens` against the API window. `ANTHROPIC_BETAS` follow
/// Quip's betas without duplicates.
#[tokio::test]
async fn max_tokens_and_extra_betas_match_their_golden() {
    let fake = FakeAnthropic::start().await;
    let mut table = Map::new();
    for (name, cap, asked) in [
        ("the model's maximum", None, None),
        ("the knob's cap", Some(16_000), None),
        ("the request's limit", Some(16_000), Some(2_048)),
        ("a request above the cap", Some(16_000), Some(100_000)),
    ] {
        let mut settings = settings(OPUS);
        settings.max_output_tokens = cap;
        let provider = provider(&fake, settings);
        let mut conversation = simple();
        conversation.max_output_tokens = asked;
        let captured = capture_drained(&fake, &provider, conversation).await;
        table.insert(name.into(), captured.json()["max_tokens"].clone());
    }
    let opus = provider(&fake, settings(OPUS));
    let haiku = provider(&fake, settings("claude-haiku-4-5"));
    let unknown = provider(&fake, settings("gateway-model"));
    table.insert(
        "request_max_tokens".into(),
        json!({
            "opus-5-5, 10k input": opus.request_max_tokens(10_000),
            "opus-5-5, 950k input": opus.request_max_tokens(950_000),
            "haiku-4-5, 150k input": haiku.request_max_tokens(150_000),
            "unknown, 190k input": unknown.request_max_tokens(190_000),
            "unknown, past the window": unknown.request_max_tokens(500_000),
        }),
    );

    let mut with_betas = endpoint(
        &fake.base_url(),
        api_key("test-api-key-not-a-secret"),
        Vec::new(),
    );
    with_betas.betas = vec![
        "custom-beta-2026-01-01".into(),
        "context-management-2025-06-27".into(),
        " ".into(),
    ];
    let provider = AnthropicProvider::new(with_betas, settings(OPUS)).unwrap();
    let captured = capture_drained(&fake, &provider, simple()).await;
    table.insert(
        "anthropic-beta with ANTHROPIC_BETAS".into(),
        json!(captured.header("anthropic-beta")),
    );
    golden("max-tokens-and-betas", &Value::Object(table));
}

/// Images per tier: the block sent, and the token estimate after the tier's
/// resize fit, `ceil(w/28) * ceil(h/28)`.
#[tokio::test]
async fn images_per_tier_match_their_golden() {
    let fake = FakeAnthropic::start().await;
    let sizes = [(1920, 1080), (4000, 3000), (1075, 1520), (100, 100)];
    let mut table = Map::new();
    for (model, profile) in [
        ("claude-opus-5-5", ImageTokenProfile::AnthropicHighRes),
        ("claude-sonnet-4-6", ImageTokenProfile::AnthropicStandard),
        ("claude-haiku-4-5", ImageTokenProfile::AnthropicStandard),
        ("gateway-model", ImageTokenProfile::AnthropicHighRes),
    ] {
        let provider = provider(&fake, settings(model));
        assert_eq!(provider.image_tokens(), profile, "{model}");
        let (edge, budget) = match profile {
            ImageTokenProfile::AnthropicHighRes => (2576, 4784),
            _ => (1568, 1568),
        };
        let mut tokens = Map::new();
        for (width, height) in sizes {
            let dimensions = read_image_dimensions(Cursor::new(png(width, height)));
            let counted = provider.image_tokens().image_tokens(dimensions);
            let (fit_width, fit_height) = resized_size(width, height, edge, budget);
            assert_eq!(
                counted,
                u64::from(fit_width.div_ceil(28)) * u64::from(fit_height.div_ceil(28)),
                "{model} {width}x{height}"
            );
            tokens.insert(format!("{width}x{height}"), json!(counted));
        }
        tokens.insert(
            "unknown size".into(),
            json!(provider.image_tokens().image_tokens(None)),
        );
        let conversation = request(vec![RequestMessage::User {
            content: vec![
                UserContent::Text("What is this?".into()),
                UserContent::Image(ImageSource::Inline {
                    media_type: "image/png".into(),
                    bytes: png(1920, 1080),
                }),
                UserContent::Image(ImageSource::DataUrl(
                    "data:image/png;base64,iVBORw0KGgo=".into(),
                )),
            ],
        }]);
        let captured = capture_drained(&fake, &provider, conversation).await;
        table.insert(
            model.into(),
            json!({
                "tier": format!("{profile:?}"),
                "tokens": tokens,
                "content": captured.json()["messages"][0]["content"],
            }),
        );
    }
    golden("images-per-tier", &Value::Object(table));
}

/// Only the protocol headers, the credential and the user agent: nothing
/// that identifies Claude Code.
#[tokio::test]
async fn requests_carry_no_claude_code_identity() {
    let fake = FakeAnthropic::start().await;
    let provider = provider(&fake, settings(OPUS));
    let captured = capture_drained(&fake, &provider, simple()).await;
    let mut names: Vec<&str> = captured
        .headers
        .iter()
        .map(|(name, _)| name.as_str())
        .collect();
    names.sort_unstable();
    assert_eq!(
        names,
        [
            "accept",
            "anthropic-beta",
            "anthropic-version",
            "content-length",
            "content-type",
            "host",
            "user-agent",
            "x-api-key",
        ]
    );
    let agent = captured.header("user-agent").unwrap();
    assert!(agent.starts_with("quip/"), "{agent}");
    let body = captured.json();
    assert!(body.get("metadata").is_none());
    let system = body["system"].to_string();
    assert!(!system.contains("Claude Code"), "{system}");
}

#[tokio::test]
async fn a_stream_maps_thinking_its_signature_text_and_usage() {
    let fake = FakeAnthropic::start().await;
    let provider = provider(&fake, settings(OPUS));
    fake.push(anthropic::thinking(
        OPUS,
        "Let me think.",
        "sig-abc",
        "The answer is 4.",
    ));
    let mut stream = provider.stream(simple()).await.unwrap();
    let (events, error) = drain(&mut stream).await;
    assert!(error.is_none(), "{error:?}");
    let expected_seal = ReasoningSeal {
        family: SealFamily::Anthropic,
        model: OPUS.into(),
        endpoint: provider.endpoint_key().as_str().into(),
        kind: SealKind::Signature,
        payload: "sig-abc".into(),
        item_id: None,
        summary: Vec::new(),
    };
    let visible: Vec<&ModelEvent> = events
        .iter()
        .filter(|event| !matches!(event, ModelEvent::Usage(_)))
        .collect();
    assert_eq!(visible[0], &ModelEvent::Boundary(BlockKind::Thinking));
    assert_eq!(visible[1], &ModelEvent::Thinking("Let me think.".into()));
    assert_eq!(
        visible[2],
        &ModelEvent::Seal(Box::new(expected_seal.clone()))
    );
    assert_eq!(visible[3], &ModelEvent::Boundary(BlockKind::Text));
    assert_eq!(
        visible.last().unwrap(),
        &&ModelEvent::Finish(FinishReason::Stop)
    );
    assert!(stream.result().is_some());
    assert_eq!(stream.served_model(), Some(OPUS));
    assert!(!stream.seals_stripped());
    let response = stream.into_result().unwrap();
    assert_eq!(response.text, "The answer is 4.");
    assert_eq!(response.thinking, "Let me think.");
    assert_eq!(response.finish_reason, FinishReason::Stop);
    assert_eq!(response.usage.output, 9);
    assert_eq!(
        response.parts,
        vec![
            AssistantPart::Thinking {
                text: "Let me think.".into(),
                seal: Some(Box::new(expected_seal)),
            },
            AssistantPart::text("The answer is 4."),
        ]
    );
    assert_eq!(response.refusal, None);
}

#[tokio::test]
async fn redacted_thinking_becomes_a_sealed_block_without_text() {
    let fake = FakeAnthropic::start().await;
    let provider = provider(&fake, settings(OPUS));
    let mut frames = anthropic::text(OPUS, "Done.").frames().to_vec();
    // Insert a redacted block at index 0 and renumber the text block.
    let start = frames.remove(0);
    let mut renumbered: Vec<SseFrame> = frames
        .into_iter()
        .map(|frame| match frame.parsed() {
            Some((name, mut data)) if data.get("index").is_some() => {
                data["index"] = json!(1);
                SseFrame::event(&name, data)
            }
            _ => frame,
        })
        .collect();
    renumbered.splice(
        0..0,
        [
            start,
            SseFrame::event(
                "content_block_start",
                json!({"type": "content_block_start", "index": 0,
                       "content_block": {"type": "redacted_thinking", "data": "opaque-redacted"}}),
            ),
            SseFrame::event(
                "content_block_stop",
                json!({"type": "content_block_stop", "index": 0}),
            ),
        ],
    );
    fake.push(Scripted::sse(renumbered));
    let mut stream = provider.stream(simple()).await.unwrap();
    let (events, error) = drain(&mut stream).await;
    assert!(error.is_none(), "{error:?}");
    assert!(events.iter().any(|event| matches!(
        event,
        ModelEvent::Seal(seal) if seal.kind == SealKind::Redacted && seal.payload == "opaque-redacted"
    )));
    let response = stream.into_result().unwrap();
    assert_eq!(response.thinking, "");
    assert!(matches!(
        &response.parts[0],
        AssistantPart::Thinking { text, seal: Some(seal) }
            if text.is_empty() && seal.kind == SealKind::Redacted
    ));
    assert_eq!(response.parts[1], AssistantPart::text("Done."));
}

#[tokio::test]
async fn a_tool_use_streams_its_arguments_and_finishes_with_tool_calls() {
    let fake = FakeAnthropic::start().await;
    let provider = provider(&fake, settings(OPUS));
    fake.push(anthropic::tool_use(
        OPUS,
        "toolu_9",
        "read",
        json!({"path": "src/main.rs", "limit": 40}),
    ));
    let mut stream = provider.stream(simple()).await.unwrap();
    let (events, error) = drain(&mut stream).await;
    assert!(error.is_none(), "{error:?}");
    let fragments: Vec<&ModelEvent> = events
        .iter()
        .filter(|event| matches!(event, ModelEvent::ToolCallFragment { .. }))
        .collect();
    assert!(fragments.len() >= 2, "{fragments:?}");
    assert!(matches!(
        fragments[0],
        ModelEvent::ToolCallFragment { index: 0, id: Some(id), name: Some(name), .. }
            if id == "toolu_9" && name == "read"
    ));
    let response = stream.into_result().unwrap();
    assert_eq!(response.finish_reason, FinishReason::ToolCalls);
    assert_eq!(
        response.tool_calls,
        vec![ToolCall {
            id: "toolu_9".into(),
            name: "read".into(),
            arguments: json!({"path": "src/main.rs", "limit": 40}),
        }]
    );
}

fn with_stop_reason(reason: &str) -> Scripted {
    let frames = anthropic::text(OPUS, "Partial answer").frames().to_vec();
    Scripted::sse(
        frames
            .into_iter()
            .map(|frame| match frame.parsed() {
                Some((name, mut data)) if name == "message_delta" => {
                    data["delta"]["stop_reason"] = json!(reason);
                    if reason == "refusal" {
                        data["delta"]["stop_details"] = json!({"category": "cyber"});
                    }
                    SseFrame::event(&name, data)
                }
                _ => frame,
            })
            .collect(),
    )
}

#[tokio::test]
async fn stop_reasons_end_the_turn_as_designed() {
    let fake = FakeAnthropic::start().await;
    let provider = provider(&fake, settings(OPUS));

    fake.push(with_stop_reason("stop_sequence"));
    let mut stream = provider.stream(simple()).await.unwrap();
    drain(&mut stream).await;
    assert_eq!(
        stream.into_result().unwrap().finish_reason,
        FinishReason::Stop
    );

    fake.push(with_stop_reason("max_tokens"));
    let mut stream = provider.stream(simple()).await.unwrap();
    let (_, error) = drain(&mut stream).await;
    assert_eq!(error.unwrap().kind, ErrorKind::Truncated);
    assert_eq!(stream.partial().text, "Partial answer");
    assert_eq!(stream.partial().finish_reason, Some(FinishReason::Length));

    fake.push(with_stop_reason("refusal"));
    let mut stream = provider.stream(simple()).await.unwrap();
    drain(&mut stream).await;
    let response = stream.into_result().unwrap();
    assert_eq!(response.finish_reason, FinishReason::ContentFilter);
    assert_eq!(
        response.refusal.as_deref(),
        Some("Claude declined to continue (cyber)")
    );

    fake.push(with_stop_reason("pause_turn"));
    let mut stream = provider.stream(simple()).await.unwrap();
    drain(&mut stream).await;
    assert_eq!(
        stream.into_result().unwrap().finish_reason,
        FinishReason::Other("pause_turn".into())
    );

    fake.push(with_stop_reason("model_context_window_exceeded"));
    let mut stream = provider.stream(simple()).await.unwrap();
    let (_, error) = drain(&mut stream).await;
    assert_eq!(error.unwrap().kind, ErrorKind::ContextOverflow);
}

#[tokio::test]
async fn an_overloaded_error_mid_stream_keeps_the_partial_text() {
    let fake = FakeAnthropic::start().await;
    let provider = provider(&fake, settings(OPUS));
    fake.push(anthropic::overloaded_after_text(OPUS, "Half of the"));
    let mut stream = provider.stream(simple()).await.unwrap();
    let (events, error) = drain(&mut stream).await;
    let error = error.expect("the stream fails");
    assert_eq!(error.kind, ErrorKind::Backend);
    assert_eq!(error.transient, Some(TransientCause::Overloaded));
    assert_eq!(error.provider_code.as_deref(), Some("overloaded_error"));
    assert!(events.contains(&ModelEvent::Text("Half ".into())));
    assert_eq!(stream.partial().text, "Half of the");
    assert!(stream.result().is_none());
    assert_eq!(stream.failure(), Some(&error));
}

async fn error_for(provider: &AnthropicProvider) -> ModelError {
    provider.stream(simple()).await.unwrap_err()
}

/// EP §9.1's rows over HTTP.
#[tokio::test]
async fn http_errors_map_to_their_rows() {
    let fake = FakeAnthropic::start().await;
    let provider = provider(&fake, settings(OPUS));

    fake.push(anthropic::error(529, "overloaded_error", "Overloaded"));
    let error = error_for(&provider).await;
    assert_eq!(error.kind, ErrorKind::Backend);
    assert_eq!(error.status, Some(529));
    assert_eq!(error.transient, Some(TransientCause::Overloaded));
    assert_eq!(error.message, "Claude is overloaded");

    fake.push(anthropic::rate_limited(7));
    let error = error_for(&provider).await;
    assert_eq!(error.kind, ErrorKind::RateLimited);
    assert_eq!(error.transient, Some(TransientCause::RateLimited));
    assert_eq!(error.retry_after_ms, Some(7_000));
    assert_eq!(error.provider_code.as_deref(), Some("rate_limit_error"));

    let resets: quip_types::TimestampMs = 4_102_444_800_000;
    fake.push(Scripted::json(
        429,
        json!({"type": "error", "error": {"type": "rate_limit_error",
               "code": "usage_limit_reached", "message": "usage limit",
               "resets_at": 4_102_444_800u64}}),
    ));
    let error = error_for(&provider).await;
    assert_eq!(error.kind, ErrorKind::QuotaExhausted);
    assert_eq!(error.transient, None);
    assert_eq!(error.resets_at, Some(resets));
    assert!(
        error.message.starts_with("Usage limit reached; resets in"),
        "{}",
        error.message
    );

    fake.push(
        anthropic::error(402, "billing_error", "Your credit balance is too low.")
            .header("x-should-retry", "true"),
    );
    let error = error_for(&provider).await;
    assert_eq!(error.kind, ErrorKind::QuotaExhausted);
    assert_eq!(error.transient, None, "x-should-retry never retries quota");

    for status in [401, 403] {
        let kind = if status == 401 {
            "authentication_error"
        } else {
            "permission_error"
        };
        fake.push(anthropic::error(status, kind, "invalid x-api-key"));
        let error = error_for(&provider).await;
        assert_eq!(error.kind, ErrorKind::Authentication);
        assert_eq!(error.transient, None);
        assert_eq!(
            error.message,
            format!(
                "Claude rejected the API key from ANTHROPIC_API_KEY from the environment \
                 at 127.0.0.1 (HTTP {status}). Check it with `claude auth status`."
            )
        );
    }

    fake.push(anthropic::error(
        400,
        "invalid_request_error",
        "messages.0.content: Input should be a valid list",
    ));
    let error = error_for(&provider).await;
    assert_eq!(error.kind, ErrorKind::InvalidRequest);
    assert_eq!(
        error.message,
        "Claude rejected the request: messages.0.content: Input should be a valid list"
    );
    assert_eq!(
        error.provider_code.as_deref(),
        Some("invalid_request_error")
    );

    fake.push(anthropic::error(
        400,
        "invalid_request_error",
        "prompt is too long: 1012345 tokens > 1000000 maximum",
    ));
    let error = error_for(&provider).await;
    assert_eq!(error.kind, ErrorKind::ContextOverflow);

    fake.push(anthropic::error(
        404,
        "not_found_error",
        &format!("model: {OPUS}"),
    ));
    // The endpoint already answered without `?beta=true`, so a 404 is not
    // retried with it.
    let error = error_for(&provider).await;
    assert_eq!(error.kind, ErrorKind::InvalidRequest);
    assert_eq!(
        error.message,
        format!("{OPUS} isn't available at 127.0.0.1.")
    );

    fake.push(anthropic::error(500, "api_error", "Internal server error"));
    let error = error_for(&provider).await;
    assert_eq!(error.kind, ErrorKind::Backend);
    assert_eq!(error.transient, Some(TransientCause::ServerError));

    fake.push(
        anthropic::error(500, "api_error", "Internal server error")
            .header("x-should-retry", "false"),
    );
    let error = error_for(&provider).await;
    assert_eq!(error.transient, None, "x-should-retry: false wins");

    fake.push(Scripted::raw(200, "not an event stream").header("content-type", "text/plain"));
    let error = error_for(&provider).await;
    assert_eq!(error.kind, ErrorKind::Protocol);
    assert_eq!(fake.remaining(), 0);
}

#[tokio::test]
async fn an_invalid_signature_is_retried_once_without_seals() {
    let fake = FakeAnthropic::start().await;
    let provider = provider(&fake, settings(OPUS));
    let here = provider.endpoint_key().as_str().to_owned();
    fake.push(anthropic::error(
        400,
        "invalid_request_error",
        "messages.1.content.0: Invalid `signature` in `thinking` block",
    ));
    fake.push(anthropic::text(OPUS, "Summary."));
    // One `stream` call: the strip-and-retry happens inside it, so the
    // executor sees one attempt and its retry budget is untouched.
    let mut stream = provider.stream(sealed(&here)).await.unwrap();
    let (_, error) = drain(&mut stream).await;
    assert!(error.is_none(), "{error:?}");
    assert!(stream.seals_stripped());
    assert_eq!(stream.into_result().unwrap().text, "Summary.");
    let requests = fake.requests();
    assert_eq!(requests.len(), 2);
    let first = requests[0].json();
    assert_eq!(first["messages"][1]["content"][0]["type"], "thinking");
    assert_eq!(
        first["messages"][1]["content"][0]["signature"],
        "sig-sealed-0001"
    );
    let second = requests[1].json();
    assert_eq!(
        second["messages"][1]["content"],
        json!([{"type": "text", "text": "Done."}])
    );
    assert!(!String::from_utf8_lossy(&requests[1].body).contains("sig-sealed-0001"));
    // The rest of the request is unchanged.
    assert_eq!(first["thinking"], second["thinking"]);
    assert_eq!(first["system"], second["system"]);

    // A second 400 is the error: no further retry.
    fake.push(anthropic::error(
        400,
        "invalid_request_error",
        "Invalid `signature`",
    ));
    fake.push(anthropic::error(
        400,
        "invalid_request_error",
        "still invalid",
    ));
    let error = provider.stream(sealed(&here)).await.unwrap_err();
    assert_eq!(error.kind, ErrorKind::InvalidRequest);
    assert!(
        error.message.ends_with("still invalid"),
        "{}",
        error.message
    );
    assert_eq!(fake.requests().len(), 4);

    // Without seals, or for a context overflow, nothing is retried.
    fake.push(anthropic::error(
        400,
        "invalid_request_error",
        "Invalid `signature`",
    ));
    provider.stream(simple()).await.unwrap_err();
    assert_eq!(fake.requests().len(), 5);
    fake.push(anthropic::error(
        400,
        "invalid_request_error",
        "prompt is too long: 1012345 tokens > 1000000 maximum",
    ));
    let error = provider.stream(sealed(&here)).await.unwrap_err();
    assert_eq!(error.kind, ErrorKind::ContextOverflow);
    assert_eq!(fake.requests().len(), 6);

    // A seal bound to another endpoint is never sent, so its 400 is final.
    fake.push(anthropic::error(
        400,
        "invalid_request_error",
        "Invalid `signature`",
    ));
    provider
        .stream(sealed("0123456789abcdef"))
        .await
        .unwrap_err();
    assert_eq!(fake.requests().len(), 7);
    assert!(!String::from_utf8_lossy(&fake.requests()[6].body).contains("sig-sealed-0001"));

    // A 400 about something else is final at once, seals or not: no second
    // request that could not help.
    for message in [
        "max_tokens: 200000 > 128000, which is the maximum allowed number of output tokens",
        "messages.0.content.1.image.source.base64: invalid image",
    ] {
        fake.push(anthropic::error(400, "invalid_request_error", message));
        let error = provider.stream(sealed(&here)).await.unwrap_err();
        assert_eq!(error.kind, ErrorKind::InvalidRequest, "{message}");
    }
    assert_eq!(fake.requests().len(), 9);
}

#[tokio::test]
async fn a_rejected_seal_stays_out_of_the_chats_later_requests() {
    let fake = FakeAnthropic::start().await;
    let seals = Arc::new(SealMemory::default());
    let provider = provider(
        &fake,
        AnthropicSettings {
            seals: Some(Arc::clone(&seals)),
            ..settings(OPUS)
        },
    );
    let here = provider.endpoint_key().as_str().to_owned();
    fake.push(anthropic::error(
        400,
        "invalid_request_error",
        "messages.1.content.0: Invalid `signature` in `thinking` block",
    ));
    fake.push(anthropic::text(OPUS, "Summary."));
    fake.push(anthropic::text(OPUS, "Again."));
    let mut stream = provider.stream(sealed(&here)).await.unwrap();
    drain(&mut stream).await;
    assert!(stream.seals_stripped());
    assert_eq!(seals.epoch(), 1);
    assert!(seals.is_stale("sig-sealed-0001"));
    // The next request of the chat leaves the rejected seal out at once, so
    // it needs no second strip-and-retry, and a newer seal is still sent.
    let mut later = sealed(&here);
    later.messages.push(RequestMessage::Assistant {
        parts: vec![
            AssistantPart::Thinking {
                text: "Summarizing.".into(),
                seal: seal(SealKind::Signature, "sig-sealed-0002", &here),
            },
            AssistantPart::text("Summary."),
        ],
    });
    later.messages.push(RequestMessage::user("Shorter."));
    let mut stream = provider.stream(later).await.unwrap();
    drain(&mut stream).await;
    assert!(!stream.seals_stripped());
    assert_eq!(seals.epoch(), 1);
    let requests = fake.requests();
    assert_eq!(requests.len(), 3);
    let body = String::from_utf8_lossy(&requests[2].body).into_owned();
    assert!(!body.contains("sig-sealed-0001"), "{body}");
    assert!(body.contains("sig-sealed-0002"), "{body}");
}

#[tokio::test]
async fn beta_query_is_retried_once_after_a_404_and_remembered() {
    let fake = FakeAnthropic::start().await;
    let provider = provider_at(&format!("{}/gw/", fake.base_url()), settings(OPUS));
    assert_eq!(provider.memory().beta_query(), BetaQuery::Unknown);
    fake.push(anthropic::error(404, "not_found_error", "Not Found"));
    fake.push(anthropic::text(OPUS, "Hello."));
    let mut stream = provider.stream(simple()).await.unwrap();
    drain(&mut stream).await;
    assert_eq!(stream.into_result().unwrap().text, "Hello.");
    assert_eq!(provider.memory().beta_query(), BetaQuery::Needed);
    let targets: Vec<String> = fake
        .requests()
        .iter()
        .map(|request| request.target.clone())
        .collect();
    assert_eq!(targets, ["/gw/v1/messages", "/gw/v1/messages?beta=true"]);

    // Remembered: the next request, from a clone, sends the query at once.
    let clone = provider.with_settings(settings("claude-haiku-4-5"));
    fake.push(anthropic::text("claude-haiku-4-5", "Again."));
    let mut stream = clone.stream(simple()).await.unwrap();
    drain(&mut stream).await;
    assert_eq!(fake.requests()[2].target, "/gw/v1/messages?beta=true");

    // A later 404 is an error, not another probe.
    fake.push(anthropic::error(404, "not_found_error", "Not Found"));
    provider.stream(simple()).await.unwrap_err();
    assert_eq!(fake.requests().len(), 4);
}

#[tokio::test]
async fn beta_query_is_not_needed_when_both_requests_404_or_the_first_works() {
    let fake = FakeAnthropic::start().await;
    let provider = provider(&fake, settings(OPUS));
    fake.push(anthropic::error(404, "not_found_error", "Not Found"));
    fake.push(anthropic::error(404, "not_found_error", "Not Found"));
    let error = provider.stream(simple()).await.unwrap_err();
    assert_eq!(error.kind, ErrorKind::InvalidRequest);
    assert_eq!(provider.memory().beta_query(), BetaQuery::NotNeeded);
    fake.push(anthropic::text(OPUS, "ok"));
    let mut stream = provider.stream(simple()).await.unwrap();
    drain(&mut stream).await;
    let targets: Vec<String> = fake
        .requests()
        .iter()
        .map(|request| request.target.clone())
        .collect();
    assert_eq!(
        targets,
        ["/v1/messages", "/v1/messages?beta=true", "/v1/messages"]
    );

    let fresh = FakeAnthropic::start().await;
    let provider = provider_at(&fresh.base_url(), settings(OPUS));
    fresh.push(anthropic::text(OPUS, "ok"));
    let mut stream = provider.stream(simple()).await.unwrap();
    drain(&mut stream).await;
    assert_eq!(provider.memory().beta_query(), BetaQuery::NotNeeded);
    fresh.push(anthropic::error(404, "not_found_error", "Not Found"));
    provider.stream(simple()).await.unwrap_err();
    assert_eq!(fresh.requests().len(), 2, "no probe once learned");
}

#[tokio::test]
async fn an_oauth_shaped_token_sends_nothing_through_the_provider() {
    let fake = FakeAnthropic::start().await;
    let token = Sentinel::oauth_shaped();
    let provider = AnthropicProvider::new(
        endpoint(
            &fake.base_url(),
            AuthPlan {
                bearer: Some(credential("ANTHROPIC_AUTH_TOKEN", token.as_str())),
                api_key: None,
            },
            Vec::new(),
        ),
        settings(OPUS),
    )
    .unwrap();
    fake.push(anthropic::text(OPUS, "never served"));
    let error = provider.stream(simple()).await.unwrap_err();
    assert_eq!(error.kind, ErrorKind::Refused);
    assert_eq!(
        error.provider_code.as_deref(),
        Some("claude.oauth_shaped_token")
    );
    assert!(!error.is_transient());
    token.assert_absent("the refusal", &error.message);
    assert!(fake.requests().is_empty(), "the fake received a request");
    assert_eq!(fake.remaining(), 1);
}

#[tokio::test]
async fn credentials_appear_only_in_their_headers_and_never_in_errors() {
    let fake = FakeAnthropic::start().await;
    let key = Sentinel::new();
    let gateway = Sentinel::new();
    let provider = AnthropicProvider::new(
        endpoint(
            &fake.base_url(),
            api_key(key.as_str()),
            vec![CustomHeader {
                name: "x-gateway-key".into(),
                value: Secret::new(gateway.as_str()),
            }],
        ),
        settings(OPUS),
    )
    .unwrap();
    let captured = capture_drained(&fake, &provider, simple()).await;
    assert_eq!(captured.header("x-api-key"), Some(key.as_str()));
    assert_eq!(captured.header("x-gateway-key"), Some(gateway.as_str()));
    for sentinel in [&key, &gateway] {
        sentinel.assert_absent("the target", &captured.target);
        sentinel.assert_absent("the body", &captured.body);
    }

    // A server that echoes the credentials back: the errors are scrubbed.
    let echo = format!(
        "invalid x-api-key {} (gateway {})",
        key.as_str(),
        gateway.as_str()
    );
    fake.push(anthropic::error(400, "invalid_request_error", &echo));
    let error = provider.stream(simple()).await.unwrap_err();
    assert_eq!(error.kind, ErrorKind::InvalidRequest);
    fake.push(anthropic::error(401, "authentication_error", &echo));
    let auth = provider.stream(simple()).await.unwrap_err();
    let mut frames = anthropic::text(OPUS, "x").frames().to_vec();
    frames.truncate(1);
    frames.push(SseFrame::event(
        "error",
        json!({"type": "error", "error": {"type": "api_error", "message": echo}}),
    ));
    fake.push(Scripted::sse(frames));
    let mut stream = provider.stream(simple()).await.unwrap();
    let (_, streamed) = drain(&mut stream).await;
    let streamed = streamed.expect("the stream fails");
    // A gateway that puts the token in the error's code, over HTTP and in
    // an SSE error event: the code is scrubbed like the message.
    fake.push(Scripted::json(
        400,
        json!({"type": "error", "error": {"type": "invalid_request_error",
            "code": gateway.as_str(), "message": "bad request"}}),
    ));
    let coded = provider.stream(simple()).await.unwrap_err();
    assert_eq!(coded.provider_code.as_deref(), Some("<redacted>"));
    let mut frames = anthropic::text(OPUS, "x").frames().to_vec();
    frames.truncate(1);
    frames.push(SseFrame::event(
        "error",
        json!({"type": "error", "error": {"type": "api_error",
            "details": {"error_code": key.as_str()}, "message": "m"}}),
    ));
    fake.push(Scripted::sse(frames));
    let mut coded_stream = provider.stream(simple()).await.unwrap();
    let (_, streamed_code) = drain(&mut coded_stream).await;
    let streamed_code = streamed_code.expect("the stream fails");
    assert_eq!(streamed_code.provider_code.as_deref(), Some("<redacted>"));
    // A refusal whose category is the token, and an unknown stop reason
    // that is the other one.
    let mut frames = anthropic::text(OPUS, "x").frames().to_vec();
    frames.truncate(frames.len() - 2);
    frames.push(SseFrame::event(
        "message_delta",
        json!({"type": "message_delta", "delta": {"stop_reason": "refusal",
            "stop_details": {"type": "refusal", "category": gateway.as_str()}},
            "usage": {"output_tokens": 1}}),
    ));
    frames.push(SseFrame::event(
        "message_stop",
        json!({"type": "message_stop"}),
    ));
    fake.push(Scripted::sse(frames));
    let mut refused = provider.stream(simple()).await.unwrap();
    let (refused_events, _) = drain(&mut refused).await;
    let refused = refused.into_result().unwrap();
    assert_eq!(
        refused.refusal.as_deref(),
        Some("Claude declined to continue (<redacted>)")
    );
    let mut frames = anthropic::text(OPUS, "x").frames().to_vec();
    frames.truncate(frames.len() - 2);
    frames.push(SseFrame::event(
        "message_delta",
        json!({"type": "message_delta", "delta": {"stop_reason": key.as_str()},
            "usage": {"output_tokens": 1}}),
    ));
    frames.push(SseFrame::event(
        "message_stop",
        json!({"type": "message_stop"}),
    ));
    fake.push(Scripted::sse(frames));
    let mut other = provider.stream(simple()).await.unwrap();
    let (other_events, _) = drain(&mut other).await;
    let other = other.into_result().unwrap();
    assert_eq!(
        other.finish_reason,
        FinishReason::Other("<redacted>".into())
    );
    for sentinel in [&key, &gateway] {
        for (what, error) in [
            ("400", &error),
            ("401", &auth),
            ("stream", &streamed),
            ("coded 400", &coded),
            ("coded stream", &streamed_code),
        ] {
            sentinel.assert_absent(what, &error.message);
            sentinel.assert_absent(what, format!("{error:?}"));
        }
        for (what, response) in [("refusal", &refused), ("other stop", &other)] {
            sentinel.assert_absent(what, format!("{response:?}"));
        }
        for (what, events) in [("refusal", &refused_events), ("other stop", &other_events)] {
            sentinel.assert_absent(what, format!("{events:?}"));
        }
        sentinel.assert_absent("the provider's Debug", format!("{provider:?}"));
        sentinel.assert_absent("the stream's Debug", format!("{stream:?}"));
    }
}

/// `ANTHROPIC_CUSTOM_HEADERS` can't replace the protocol headers a request
/// sets: the body carries fields that need Quip's betas. A custom
/// `anthropic-beta` still goes with a request that sets none.
#[tokio::test]
async fn custom_headers_never_replace_the_requests_protocol_headers() {
    let fake = FakeAnthropic::start().await;
    let custom = |name: &str, value: &str| CustomHeader {
        name: name.into(),
        value: Secret::new(value),
    };
    let provider = AnthropicProvider::new(
        endpoint(
            &fake.base_url(),
            api_key("test-api-key-not-a-secret"),
            vec![
                custom("anthropic-beta", "gateway-routing-beta"),
                custom("accept", "application/json"),
                custom("anthropic-version", "2099-01-01"),
                custom("x-gateway-route", "claude"),
            ],
        ),
        settings(OPUS),
    )
    .unwrap();
    let captured = capture_drained(&fake, &provider, simple()).await;
    let body = captured.json();
    assert!(body["context_management"].is_object());
    assert!(body["thinking"]["block_binding"].is_object());
    assert_eq!(
        captured.header("anthropic-beta"),
        Some("context-management-2025-06-27,thinking-binding-controls-2026-08-01")
    );
    assert_eq!(captured.header("accept"), Some("text/event-stream"));
    assert_eq!(captured.header("anthropic-version"), Some("2023-06-01"));
    assert_eq!(captured.header("x-gateway-route"), Some("claude"));
    for name in ["anthropic-beta", "accept", "anthropic-version"] {
        let count = captured
            .headers
            .iter()
            .filter(|(header, _)| header == name)
            .count();
        assert_eq!(count, 1, "{name}");
    }
    // Discovery sends no beta of its own, so the custom one goes with it.
    fake.push(Scripted::json(200, listing()));
    provider.discover().await.unwrap();
    let listed = fake.requests().last().unwrap().clone();
    assert_eq!(
        listed.header("anthropic-beta"),
        Some("gateway-routing-beta")
    );
    assert_eq!(listed.header("anthropic-version"), Some("2023-06-01"));
}

/// A gateway secret that straddles the 500-character cut of a provider
/// message is scrubbed before the cut, in an HTTP error body and in an SSE
/// `error` event alike.
#[tokio::test]
async fn a_secret_across_the_message_cut_never_survives_in_part() {
    let fake = FakeAnthropic::start().await;
    let gateway = Sentinel::new();
    let provider = AnthropicProvider::new(
        endpoint(
            &fake.base_url(),
            api_key("test-api-key-not-a-secret"),
            vec![CustomHeader {
                name: "x-gateway-key".into(),
                value: Secret::new(gateway.as_str()),
            }],
        ),
        settings(OPUS),
    )
    .unwrap();
    let echo = format!("{} {} trailing", "a".repeat(480), gateway.as_str());
    fake.push(anthropic::error(500, "api_error", &echo));
    let http = provider.stream(simple()).await.unwrap_err();
    let mut frames = anthropic::text(OPUS, "x").frames().to_vec();
    frames.truncate(1);
    frames.push(SseFrame::event(
        "error",
        json!({"type": "error", "error": {"type": "api_error", "message": echo}}),
    ));
    fake.push(Scripted::sse(frames));
    let mut stream = provider.stream(simple()).await.unwrap();
    let (_, streamed) = drain(&mut stream).await;
    let streamed = streamed.expect("the stream fails");
    for (what, error) in [("HTTP 500", &http), ("SSE error", &streamed)] {
        assert_eq!(error.kind, ErrorKind::Backend, "{what}");
        assert!(
            error.message.contains("<redacted>"),
            "{what}: {}",
            error.message
        );
        gateway.assert_absent(what, &error.message);
        gateway.assert_absent(what, format!("{error:?}"));
    }
}

#[tokio::test]
async fn a_silent_stream_fails_after_the_idle_timeout() {
    let fake = FakeAnthropic::start().await;
    let plan = HttpPlan::claude(
        BaseUrl::parse(&fake.base_url()).unwrap(),
        api_key("test-api-key-not-a-secret"),
        Vec::new(),
        TransportEnv::default(),
    )
    .with_idle_timeout(Duration::from_millis(200));
    let provider = AnthropicProvider::from_plan(plan, Vec::new(), settings(OPUS)).unwrap();
    fake.push(Scripted {
        status: 200,
        headers: Vec::new(),
        body: Body::Idle,
        delay: Duration::ZERO,
    });
    let mut stream = provider.stream(simple()).await.unwrap();
    let error = stream.next_event().await.unwrap_err();
    assert_eq!(error.kind, ErrorKind::Transport);
    assert_eq!(error.transient, Some(TransientCause::Timeout));
}

#[tokio::test]
async fn the_model_provider_streams_and_sizes_claude_requests() {
    let fake = FakeAnthropic::start().await;
    let anthropic = provider(&fake, settings(OPUS));
    let model = ModelProvider::from(anthropic);
    assert_eq!(model.model(), OPUS);
    assert_eq!(model.image_tokens(), ImageTokenProfile::AnthropicHighRes);
    assert_eq!(model.request_output_tokens(0, 10_000), Some(128_000));
    assert_eq!(model.summary_reasoning(), None);
    fake.push(anthropic::text(OPUS, "Hello there."));
    let mut stream = model.stream(simple()).await.unwrap();
    let mut text = String::new();
    while let Some(event) = stream.next_event().await.unwrap() {
        if let ModelEvent::Text(piece) = event {
            text.push_str(&piece);
        }
    }
    assert_eq!(text, "Hello there.");
    assert!(!stream.seals_stripped());
    assert_eq!(stream.into_result().unwrap().text, "Hello there.");
    fake.push(anthropic::text(OPUS, "Complete."));
    assert_eq!(model.complete(simple()).await.unwrap().text, "Complete.");
    let private = model.without_cache_store();
    fake.push(anthropic::text(OPUS, "ok"));
    private.complete(simple()).await.unwrap();
    let body = fake.requests().last().unwrap().json();
    assert_eq!(body["cache_control"], json!({"type": "ephemeral"}));
}

#[tokio::test]
async fn count_tokens_counts_the_messages_body_and_remembers_refusals() {
    let fake = FakeAnthropic::start().await;
    let provider = provider(&fake, settings(OPUS));
    // A gateway that hasn't answered yet isn't asked by the estimator.
    assert!(!provider.counts_tokens());
    fake.push(Scripted::json(200, json!({"input_tokens": 1234})));
    let count = provider.count_tokens(&simple()).await.unwrap();
    assert_eq!(count.input_tokens, 1234);
    assert_eq!(count.exactness, TokenCountExactness::ProviderCounted);
    assert_eq!(count.backend_max_model_len, None);
    assert!(provider.counts_tokens());
    assert_eq!(
        provider.memory().count_tokens(),
        CountTokensSupport::Supported
    );
    let captured = &fake.requests()[0];
    assert_eq!(captured.target, "/v1/messages/count_tokens");
    assert_ne!(captured.header("accept"), Some("text/event-stream"));
    let body = captured.json();
    for field in ["max_tokens", "stream", "cache_control"] {
        assert!(body.get(field).is_none(), "{field}");
    }
    assert_eq!(body["model"], OPUS);
    assert_eq!(body["thinking"]["type"], "adaptive");
    assert_eq!(body["system"][0]["text"], "You are Quip.");
    assert_eq!(
        captured.header("anthropic-beta"),
        Some("context-management-2025-06-27,thinking-binding-controls-2026-08-01")
    );

    // Other failures are errors and change nothing.
    fake.push(anthropic::error(529, "overloaded_error", "Overloaded"));
    let error = provider.count_tokens(&simple()).await.unwrap_err();
    assert_eq!(error.transient, Some(TransientCause::Overloaded));
    assert!(provider.counts_tokens());

    for status in [404, 405, 501] {
        let fake = FakeAnthropic::start().await;
        let provider = provider_at(&fake.base_url(), settings(OPUS));
        fake.push(Scripted::json(status, json!({"error": "nope"})));
        let error = provider.count_tokens(&simple()).await.unwrap_err();
        assert_eq!(error.kind, ErrorKind::Unsupported, "{status}");
        assert_eq!(
            provider.memory().count_tokens(),
            CountTokensSupport::Unsupported
        );
        assert!(!provider.counts_tokens());
        // Remembered: no second request, and no `?beta=true` probe either.
        let error = provider.count_tokens(&simple()).await.unwrap_err();
        assert_eq!(error.kind, ErrorKind::Unsupported);
        assert_eq!(fake.requests().len(), 1, "{status}");
        assert_eq!(provider.memory().beta_query(), BetaQuery::Unknown);
    }

    // The first-party host is asked until it refuses (no request is sent).
    let first_party = provider_at("https://api.anthropic.com", settings(OPUS));
    assert!(first_party.counts_tokens());

    // The executor's every-turn count stays off for Claude.
    assert!(!ModelProvider::from(provider).supports_token_counting());
}

#[tokio::test]
async fn count_tokens_sends_the_beta_query_the_messages_path_needed() {
    let fake = FakeAnthropic::start().await;
    let provider = provider(&fake, settings(OPUS));
    fake.push(anthropic::error(404, "not_found_error", "Not Found"));
    fake.push(anthropic::text(OPUS, "ok"));
    let mut stream = provider.stream(simple()).await.unwrap();
    drain(&mut stream).await;
    assert_eq!(provider.memory().beta_query(), BetaQuery::Needed);
    fake.push(Scripted::json(200, json!({"input_tokens": 7})));
    provider.count_tokens(&simple()).await.unwrap();
    assert_eq!(
        fake.requests()[2].target,
        "/v1/messages/count_tokens?beta=true"
    );
}

fn listing() -> Value {
    json!({
        "data": [{
            "id": "claude-opus-5-5",
            "display_name": "Claude Opus 5.5",
            "max_input_tokens": 1_000_000,
            "max_tokens": 128_000,
            "capabilities": {
                "image_input": {"supported": true},
                "thinking": {"supported": true, "types": {
                    "enabled": {"supported": false}, "adaptive": {"supported": true}}},
                "effort": {"supported": true, "low": {"supported": true},
                           "medium": {"supported": true}, "high": {"supported": true},
                           "xhigh": {"supported": true}, "max": {"supported": true}},
                "context_management": {"clear_thinking_20251015": {"supported": true}}
            }
        }],
        "has_more": false,
        "first_id": "claude-opus-5-5",
        "last_id": "claude-opus-5-5"
    })
}

#[tokio::test]
async fn discovery_lists_models_once_per_ten_minutes() {
    let fake = FakeAnthropic::start().await;
    let provider = provider(&fake, settings(OPUS));
    fake.push(Scripted::json(200, listing()));
    let models = provider.discover().await.unwrap().unwrap();
    assert_eq!(models.len(), 1);
    let found = DiscoveredModel::find(&models, OPUS).unwrap();
    assert_eq!(found.max_input_tokens, Some(1_000_000));
    assert_eq!(
        found.efforts.as_deref(),
        Some(&["low", "medium", "high", "xhigh", "max"].map(String::from)[..])
    );
    let traits = ModelTraits::from_table(&resolved(OPUS)).with_discovery(found);
    assert_eq!(traits, ModelTraits::from_table(&resolved(OPUS)));
    // Cached: a clone sharing the memory sends nothing.
    let again = provider
        .with_settings(settings("claude-haiku-4-5"))
        .discover()
        .await
        .unwrap();
    assert_eq!(again, Some(models));
    let requests = fake.requests();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].method, "GET");
    assert_eq!(requests[0].target, "/v1/models?limit=1000");
    assert_eq!(requests[0].header("anthropic-version"), Some("2023-06-01"));
    assert_eq!(requests[0].header("anthropic-beta"), None);
    assert_eq!(
        requests[0].header("x-api-key"),
        Some("test-api-key-not-a-secret")
    );
    assert!(requests[0].body.is_empty());
}

/// A gateway whose `/v1/models` answers in the OpenAI shape describes no
/// capability: requests keep the table's thinking, effort and images.
#[tokio::test]
async fn an_openai_shaped_listing_keeps_the_tables_capabilities() {
    let fake = FakeAnthropic::start().await;
    let provider = provider(&fake, settings(OPUS));
    fake.push(Scripted::json(
        200,
        json!({"object": "list", "data": [
            {"id": OPUS, "object": "model", "created": 1_780_000_000, "owned_by": "anthropic"}
        ]}),
    ));
    let models = provider.discover().await.unwrap().unwrap();
    let found = DiscoveredModel::find(&models, OPUS).unwrap();
    let traits = ModelTraits::from_table(&resolved(OPUS)).with_discovery(found);
    assert_eq!(traits, ModelTraits::from_table(&resolved(OPUS)));
    let routed = provider.with_settings(AnthropicSettings::new(OPUS, traits));
    let conversation = request(vec![RequestMessage::User {
        content: vec![
            UserContent::Text("What is this?".into()),
            UserContent::Image(ImageSource::Inline {
                media_type: "image/png".into(),
                bytes: png(8, 8),
            }),
        ],
    }]);
    let captured = capture_drained(&fake, &routed, conversation).await;
    let body = captured.json();
    assert_eq!(body["messages"][0]["content"][1]["type"], "image");
    assert_eq!(body["thinking"]["type"], "adaptive");
    assert_eq!(body["output_config"]["effort"], "medium");
    assert!(body["context_management"].is_object());
}

#[tokio::test]
async fn discovery_falls_back_on_a_gateway_without_the_models_api() {
    for status in [401, 403, 404] {
        let fake = FakeAnthropic::start().await;
        let provider = provider(&fake, settings(OPUS));
        fake.push(anthropic::error(status, "not_found_error", "nope"));
        assert_eq!(provider.discover().await.unwrap(), None, "{status}");
        // The fallback is cached too.
        assert_eq!(provider.discover().await.unwrap(), None);
        assert_eq!(fake.requests().len(), 1);
    }
    let fake = FakeAnthropic::start().await;
    let provider = provider(&fake, settings(OPUS));
    fake.push(anthropic::error(500, "api_error", "boom"));
    fake.push(Scripted::json(200, listing()));
    let error = provider.discover().await.unwrap_err();
    assert_eq!(error.kind, ErrorKind::Backend);
    // A server error isn't cached: the next call asks again.
    assert!(provider.discover().await.unwrap().is_some());
    fake.push(Scripted::raw(200, "not json"));
    let fresh = provider_at(&fake.base_url(), settings(OPUS));
    assert_eq!(
        fresh.discover().await.unwrap_err().kind,
        ErrorKind::Protocol
    );
}

/// `quip provider check` and doctor (EP §8.1): one free `GET /v1/models`
/// with `limit=1`, never cached, mapped by status.
#[tokio::test]
async fn a_probe_names_reachable_rejected_and_unreachable_endpoints() {
    let fake = FakeAnthropic::start().await;
    let provider = provider(&fake, settings(OPUS));
    fake.push(Scripted::json(200, listing()));
    assert_eq!(provider.probe().await.unwrap(), Reachability::Listed(200));
    for (status, expected) in [
        (404, Reachability::NoModelsApi),
        (401, Reachability::Rejected(401)),
        (403, Reachability::Rejected(403)),
        (500, Reachability::Status(500)),
    ] {
        fake.push(anthropic::error(status, "error", "no"));
        assert_eq!(provider.probe().await.unwrap(), expected, "{status}");
    }
    let requests = fake.requests();
    assert_eq!(requests.len(), 5, "each probe asks again");
    assert_eq!(requests[0].method, "GET");
    assert_eq!(requests[0].target, "/v1/models?limit=1");
    assert_eq!(requests[0].header("anthropic-version"), Some("2023-06-01"));
    assert_eq!(
        requests[0].header("x-api-key"),
        Some("test-api-key-not-a-secret")
    );
    // Discovery's cache is untouched by a probe.
    fake.push(Scripted::json(200, listing()));
    assert!(provider.discover().await.unwrap().is_some());

    // Nothing listens: a transport error, which names no credential.
    let closed = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let address = closed.local_addr().unwrap();
    drop(closed);
    let unreachable = provider_at(&format!("http://{address}"), settings(OPUS));
    let error = unreachable.probe().await.unwrap_err();
    assert_eq!(error.kind, ErrorKind::Transport);
    assert!(!error.message.contains("test-api-key-not-a-secret"));
}

#[tokio::test]
async fn pings_unknown_events_and_parallel_tool_calls_stream_cleanly() {
    let fake = FakeAnthropic::start().await;
    let provider = provider(&fake, settings(OPUS));
    let first = anthropic::tool_use(OPUS, "toolu_a", "read", json!({"path": "a.rs"}));
    let second = anthropic::tool_use(OPUS, "toolu_b", "list", json!({"path": "src"}));
    // Two tool_use blocks in one message, with a ping, an SSE comment and an
    // event type this build doesn't know between them.
    let mut frames: Vec<SseFrame> = first.frames()[..5].to_vec();
    frames.push(SseFrame::event("ping", json!({"type": "ping"})));
    frames.push(SseFrame::comment("keep-alive"));
    frames.push(SseFrame::event(
        "content_block_citation",
        json!({"type": "content_block_citation", "index": 0}),
    ));
    frames.extend(second.frames()[1..5].iter().map(|frame| {
        let (name, mut data) = frame.parsed().unwrap();
        data["index"] = json!(1);
        SseFrame::event(&name, data)
    }));
    frames.extend(first.frames()[5..].iter().cloned());
    fake.push(Scripted::sse(frames));
    let mut stream = provider.stream(simple()).await.unwrap();
    let (_, error) = drain(&mut stream).await;
    assert!(error.is_none(), "{error:?}");
    let response = stream.into_result().unwrap();
    assert_eq!(response.finish_reason, FinishReason::ToolCalls);
    let calls: Vec<(&str, &str)> = response
        .tool_calls
        .iter()
        .map(|call| (call.id.as_str(), call.name.as_str()))
        .collect();
    assert_eq!(calls, [("toolu_a", "read"), ("toolu_b", "list")]);
    assert_eq!(response.tool_calls[1].arguments, json!({"path": "src"}));

    // A stream of pings that is cut off is truncated, not complete.
    fake.push(anthropic::ping_only(3));
    let mut stream = provider.stream(simple()).await.unwrap();
    let (events, error) = drain(&mut stream).await;
    assert!(events.is_empty());
    let error = error.expect("the stream fails");
    assert!(error.is_transient(), "{error:?}");
}

#[tokio::test]
async fn an_overloaded_error_before_any_output_fails_the_attempt() {
    let fake = FakeAnthropic::start().await;
    let provider = provider(&fake, settings(OPUS));
    let mut frames = anthropic::text(OPUS, "x").frames().to_vec();
    frames.truncate(1);
    frames.push(SseFrame::event(
        "error",
        json!({"type": "error", "error": {"type": "overloaded_error", "message": "Overloaded"}}),
    ));
    fake.push(Scripted::sse(frames));
    let mut stream = provider.stream(simple()).await.unwrap();
    let (events, error) = drain(&mut stream).await;
    // Only `message_start`'s usage came before the error.
    assert!(
        events
            .iter()
            .all(|event| matches!(event, ModelEvent::Usage(_))),
        "{events:?}"
    );
    let error = error.expect("the stream fails");
    assert_eq!(error.kind, ErrorKind::Backend);
    assert_eq!(error.transient, Some(TransientCause::Overloaded));
    assert_eq!(stream.partial().text, "");

    fake.push(Scripted::json(
        429,
        json!({"type": "error", "error": {"type": "rate_limit_error",
               "code": "enforced_spend_limit_reached",
               "message": "spend limit reached"}}),
    ));
    let error = provider.stream(simple()).await.unwrap_err();
    assert_eq!(error.kind, ErrorKind::QuotaExhausted);
    assert_eq!(error.transient, None);
    assert_eq!(
        error.message,
        "Spend limit reached for this API organization."
    );
}

#[tokio::test]
async fn subscription_rate_limit_headers_raise_one_notice() {
    let fake = FakeAnthropic::start().await;
    let provider = provider(&fake, settings(OPUS));
    assert!(!provider.memory().take_subscription_notice());
    for _ in 0..2 {
        fake.push(
            anthropic::text(OPUS, "ok")
                .header("anthropic-ratelimit-unified-status", "allowed")
                .header("anthropic-ratelimit-unified-reset", "1767225600"),
        );
        let mut stream = provider.stream(simple()).await.unwrap();
        drain(&mut stream).await;
    }
    assert!(provider.memory().take_subscription_notice());
    assert!(!provider.memory().take_subscription_notice());
}

#[tokio::test]
async fn count_tokens_gives_up_after_five_seconds() {
    let fake = FakeAnthropic::start().await;
    let provider = provider(&fake, settings(OPUS));
    fake.push(Scripted::json(200, json!({"input_tokens": 1})).after(Duration::from_secs(8)));
    let started = std::time::Instant::now();
    let error = provider.count_tokens(&simple()).await.unwrap_err();
    let waited = started.elapsed();
    assert_eq!(error.kind, ErrorKind::Transport);
    assert_eq!(error.transient, Some(TransientCause::Timeout));
    assert!(
        waited >= Duration::from_millis(4_900) && waited < Duration::from_secs(8),
        "{waited:?}"
    );
    // A timeout teaches nothing about support.
    assert_eq!(
        provider.memory().count_tokens(),
        CountTokensSupport::Unknown
    );
}

/// What `future` returned and how long it took.
async fn timed<T>(future: impl Future<Output = T>) -> (T, Duration) {
    let started = std::time::Instant::now();
    let value = future.await;
    (value, started.elapsed())
}

/// A server that sends 200 headers and then stalls: the bound covers the
/// whole exchange, not only the wait for headers.
fn stalled_json() -> Scripted {
    Scripted {
        status: 200,
        headers: vec![("content-type".into(), "application/json".into())],
        body: Body::Idle,
        delay: Duration::ZERO,
    }
}

#[tokio::test]
async fn count_tokens_and_discovery_bound_a_stalled_body() {
    let fake = FakeAnthropic::start().await;
    let provider = provider(&fake, settings(OPUS));
    fake.push(stalled_json());
    fake.push(stalled_json());
    // Both at once, so the test waits ten seconds, not fifteen.
    let ((counted, count_wait), (listed, list_wait)) = tokio::join!(
        timed(async { provider.count_tokens(&simple()).await.unwrap_err() }),
        timed(async { provider.discover().await.unwrap_err() }),
    );
    for (what, error, waited, bound) in [
        ("count_tokens", &counted, count_wait, Duration::from_secs(5)),
        ("discovery", &listed, list_wait, Duration::from_secs(10)),
    ] {
        assert_eq!(
            (error.kind, error.transient),
            (ErrorKind::Transport, Some(TransientCause::Timeout)),
            "{what}"
        );
        assert!(
            waited >= bound - Duration::from_millis(100) && waited < bound + Duration::from_secs(2),
            "{what}: {waited:?}"
        );
    }
    // Neither failure is remembered.
    assert_eq!(
        provider.memory().count_tokens(),
        CountTokensSupport::Unknown
    );
    assert_eq!(provider.memory().models(), None);
}

/// The gateway fallback's test double: sends a refused request to
/// `provider` and counts the refusals, the answers and the served
/// reports; `persisted` stands for the runtime's memory that the endpoint
/// served Quip before a restart.
#[derive(Default)]
struct Fallback {
    provider: Option<ModelProvider>,
    permit: Option<Arc<tokio::sync::Semaphore>>,
    persisted: std::sync::atomic::AtomicBool,
    refused: std::sync::atomic::AtomicUsize,
    served: std::sync::atomic::AtomicUsize,
    answered: Arc<std::sync::atomic::AtomicUsize>,
}

impl Fallback {
    fn to(provider: ModelProvider) -> Arc<Self> {
        Arc::new(Self {
            provider: Some(provider),
            ..Self::default()
        })
    }

    fn counts(&self) -> (usize, usize, usize) {
        use std::sync::atomic::Ordering::SeqCst;
        (
            self.refused.load(SeqCst),
            self.answered.load(SeqCst),
            self.served.load(SeqCst),
        )
    }
}

impl quip_models::wire::anthropic::RefusalFallback for Fallback {
    fn served_before(&self) -> bool {
        self.persisted.load(std::sync::atomic::Ordering::SeqCst)
    }

    fn served(&self) {
        self.served
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        self.persisted
            .store(true, std::sync::atomic::Ordering::SeqCst);
    }

    fn refused(&self, host: &str) -> Option<quip_models::wire::anthropic::RefusalRoute> {
        assert_eq!(host, "127.0.0.1");
        self.refused
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let answered = Arc::clone(&self.answered);
        Some(quip_models::wire::anthropic::RefusalRoute {
            provider: self.provider.clone()?,
            permit: self.permit.clone(),
            answered: Box::new(move || {
                answered.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                vec!["Claude gateway 127.0.0.1 refuses Quip's direct requests.".into()]
            }),
        })
    }
}

async fn drain_all(stream: &mut quip_models::CompletionStream) -> Vec<ModelEvent> {
    let mut events = Vec::new();
    while let Some(event) = stream.next_event().await.unwrap() {
        events.push(event);
    }
    events
}

fn with_fallback(gateway: &FakeAnthropic, fallback: &Arc<Fallback>) -> ModelProvider {
    ModelProvider::from(provider(gateway, settings(OPUS)).with_fallback(
        Arc::clone(fallback) as Arc<dyn quip_models::wire::anthropic::RefusalFallback>
    ))
}

fn unavailable() -> Scripted {
    Scripted::raw(503, "Service temporarily unavailable")
}

/// Two 503s in a row from a gateway that has never served Quip go to the
/// fallback before anything was streamed, which runs its answer hook only
/// once the other route answered; a summary's fallback shows no notice; a
/// fallback that can't start, or that fails before any output, leaves the
/// gateway's own error.
#[tokio::test]
async fn a_refusing_gateway_falls_back_after_a_second_refusal_before_any_output() {
    let gateway = FakeAnthropic::start().await;
    let session = FakeAnthropic::start().await;
    let fallback = Fallback::to(ModelProvider::from(provider(&session, settings(OPUS))));
    let direct = with_fallback(&gateway, &fallback);

    gateway.push(unavailable()).push(unavailable());
    session.push(anthropic::text(OPUS, "through the session"));
    let mut stream = direct.stream(simple()).await.unwrap();
    let events = drain_all(&mut stream).await;
    assert_eq!(
        events.last(),
        Some(&ModelEvent::Notice(
            "Claude gateway 127.0.0.1 refuses Quip's direct requests.".into()
        ))
    );
    assert_eq!(stream.into_result().unwrap().text, "through the session");
    assert_eq!(fallback.counts(), (1, 1, 0));
    assert_eq!((gateway.requests().len(), session.requests().len()), (2, 1));

    // A summary's fallback shows no notice.
    gateway.push(unavailable()).push(unavailable());
    session.push(anthropic::text(OPUS, "quiet"));
    let mut stream = direct.without_notices().stream(simple()).await.unwrap();
    let events = drain_all(&mut stream).await;
    assert!(
        !events
            .iter()
            .any(|event| matches!(event, ModelEvent::Notice(_)))
    );
    assert_eq!(fallback.counts(), (2, 2, 0));

    // A fallback that can't start: the gateway's own 503, no answer hook.
    gateway.push(unavailable()).push(unavailable());
    session.push(Scripted::raw(500, "session broke"));
    let error = direct.stream(simple()).await.unwrap_err();
    assert_eq!(error.transient, Some(TransientCause::ServerError));
    assert_eq!(fallback.counts(), (3, 2, 0));

    // One that starts and fails before any output: the gateway's 503 too,
    // for the executor to retry as an outage.
    gateway.push(unavailable()).push(unavailable());
    session.push(Scripted::sse(vec![SseFrame::event(
        "error",
        json!({"type": "error", "error": {"type": "api_error", "message": "upstream broke"}}),
    )]));
    let mut stream = direct.stream(simple()).await.unwrap();
    let error = stream.next_event().await.unwrap_err();
    assert_eq!(error.transient, Some(TransientCause::ServerError));
    assert!(!error.message.contains("upstream broke"), "{error:?}");
    assert_eq!(fallback.counts(), (4, 2, 0));

    // Without a fallback, the refusal fails as before, after one request.
    let plain = ModelProvider::from(provider(&gateway, settings(OPUS)));
    let before = gateway.requests().len();
    gateway.push(unavailable());
    assert_eq!(
        plain.stream(simple()).await.unwrap_err().transient,
        Some(TransientCause::ServerError)
    );
    assert_eq!(gateway.requests().len(), before + 1);
}

/// The first response from a new gateway can already identify a service
/// outage. Leave the next POST to the executor's retry policy.
#[tokio::test]
async fn an_explicit_outage_does_not_probe_or_switch_an_untried_gateway() {
    let gateway = FakeAnthropic::start().await;
    let session = FakeAnthropic::start().await;
    let fallback = Fallback::to(ModelProvider::from(provider(&session, settings(OPUS))));
    let direct = with_fallback(&gateway, &fallback);
    let code = "service_unavailable_error";
    for outage in [
        anthropic::error(503, code, "Service temporarily unavailable"),
        anthropic::error(503, code, "Claude Code is temporarily unavailable"),
        Scripted::json(
            503,
            json!({"type":"error","error":{"type":"api_error","code":code}}),
        ),
    ] {
        let before = gateway.requests().len();
        gateway.push(outage);
        let error = direct.stream(simple()).await.unwrap_err();
        assert_eq!(error.status, Some(503));
        assert_eq!(error.provider_code.as_deref(), Some(code));
        assert_eq!(error.transient, Some(TransientCause::ServerError));
        assert_eq!(gateway.requests().len(), before + 1);
        assert!(session.requests().is_empty());
        assert_eq!(fallback.counts(), (0, 0, 0));
    }

    // A more specific provider code may accompany a service error.
    gateway.push(Scripted::json(
        503,
        json!({"type":"error","error":{"type":code,"details":{"error_code":"pool_busy"}}}),
    ));
    let error = direct.stream(simple()).await.unwrap_err();
    assert_eq!(error.provider_code.as_deref(), Some("pool_busy"));
    assert_eq!(error.transient, Some(TransientCause::ServerError));
    assert_eq!(gateway.requests().len(), 4);
    assert!(session.requests().is_empty());
    assert_eq!(fallback.counts(), (0, 0, 0));

    // An actual client restriction still calls for the session transport.
    gateway.push(anthropic::error(503, code, "Claude Code clients only"));
    session.push(anthropic::text(OPUS, "through the session"));
    let mut stream = direct.stream(simple()).await.unwrap();
    drain_all(&mut stream).await;
    assert_eq!(stream.into_result().unwrap().text, "through the session");
    assert_eq!(gateway.requests().len(), 5);
    assert_eq!(fallback.counts(), (1, 1, 0));
}

/// What is not a refusal: a 503 that clears on the second request, a 503
/// with `retry-after` or `x-should-retry: true`, and any 503 from a gateway
/// that has served Quip, in this daemon or, as the runtime remembers,
/// before a restart. A body that says the gateway serves only Claude Code
/// is a refusal at once.
#[tokio::test]
async fn an_outage_is_not_a_refusal_even_after_a_restart() {
    let gateway = FakeAnthropic::start().await;
    let session = FakeAnthropic::start().await;
    let fallback = Fallback::to(ModelProvider::from(provider(&session, settings(OPUS))));
    let direct = with_fallback(&gateway, &fallback);

    // Outage signals: one request each, no fallback.
    for signal in [("retry-after", "5"), ("x-should-retry", "true")] {
        let before = gateway.requests().len();
        gateway.push(unavailable().header(signal.0, signal.1));
        let error = direct.stream(simple()).await.unwrap_err();
        assert_eq!(error.transient, Some(TransientCause::ServerError));
        assert_eq!(gateway.requests().len(), before + 1, "{signal:?}");
    }
    assert_eq!(fallback.counts(), (0, 0, 0));

    // A 503 that clears on the second request is served directly, which
    // the runtime is told once.
    gateway.push(unavailable());
    gateway.push(anthropic::text(OPUS, "direct"));
    let mut stream = direct.stream(simple()).await.unwrap();
    drain_all(&mut stream).await;
    assert_eq!(stream.into_result().unwrap().text, "direct");
    assert_eq!(fallback.counts(), (0, 0, 1));
    gateway.push(anthropic::text(OPUS, "again"));
    drain_all(&mut direct.stream(simple()).await.unwrap()).await;
    assert_eq!(fallback.counts(), (0, 0, 1));

    // After a restart, with a fresh endpoint memory, the remembered fact
    // keeps a 503 an outage.
    let restarted = with_fallback(&gateway, &fallback);
    let before = gateway.requests().len();
    gateway.push(unavailable());
    let error = restarted.stream(simple()).await.unwrap_err();
    assert_eq!(error.transient, Some(TransientCause::ServerError));
    assert_eq!(gateway.requests().len(), before + 1);
    assert_eq!(fallback.counts(), (0, 0, 1));

    // Unless its body says the gateway serves only Claude Code: no second
    // request is needed.
    gateway.push(anthropic::error(
        503,
        "api_error",
        "This gateway serves Claude Code clients only",
    ));
    session.push(anthropic::text(OPUS, "through the session"));
    let mut stream = restarted.stream(simple()).await.unwrap();
    drain_all(&mut stream).await;
    assert_eq!(stream.into_result().unwrap().text, "through the session");
    assert_eq!(gateway.requests().len(), before + 2);
    assert_eq!(fallback.counts(), (1, 1, 1));
}

/// A refused request waits for the other route's own permit, so refused
/// requests that start together never run there past its cap.
#[tokio::test]
async fn a_refused_request_takes_the_fallback_routes_permit() {
    let gateway = FakeAnthropic::start().await;
    let session = FakeAnthropic::start().await;
    let permit = Arc::new(tokio::sync::Semaphore::new(1));
    let fallback = Arc::new(Fallback {
        provider: Some(ModelProvider::from(provider(&session, settings(OPUS)))),
        permit: Some(Arc::clone(&permit)),
        ..Fallback::default()
    });
    let direct = with_fallback(&gateway, &fallback);
    let held = Arc::clone(&permit).acquire_owned().await.unwrap();
    gateway.push(unavailable()).push(unavailable());
    session.push(anthropic::text(OPUS, "after the permit"));
    let waiting = tokio::spawn({
        let direct = direct.clone();
        async move {
            let mut stream = direct.stream(simple()).await.unwrap();
            drain_all(&mut stream).await;
            stream.into_result().unwrap().text
        }
    });
    tokio::time::sleep(Duration::from_millis(1_000)).await;
    assert!(!waiting.is_finished());
    assert!(session.requests().is_empty());
    drop(held);
    assert_eq!(waiting.await.unwrap(), "after the permit");
    // The stream held the permit until it was dropped.
    assert_eq!(permit.available_permits(), 1);
}
