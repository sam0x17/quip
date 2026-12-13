//! A small context with the browser's tool schemas: the fixed prompt fits
//! the window, so a turn compacts instead of blocking, and a fixed prompt
//! that cannot fit is refused before any request.
use super::*;
use quip_agent::executor::{ExternalToolFuture, ExternalTools};
use quip_tools::{ToolError, ToolResult, native::browser::LIGHTPANDA_TOOL_PREFIX};

/// The Linux CUDA preset: a 32,768-token window and a 1,024-token output
/// limit, which compacts at 24,576 tokens.
fn linux_preset() -> CompactionPolicy {
    CompactionPolicy::for_capacity(32_768, 1_024).unwrap()
}

const BROWSER_TOOLS: [&str; 13] = [
    "search",
    "goto",
    "markdown",
    "links",
    "tree",
    "extract",
    "evaluate",
    "click",
    "fill",
    "press",
    "scroll",
    "waitForSelector",
    "waitForState",
];

/// Lightpanda's thirteen tools, about 20,000 bytes of schemas, a little more
/// than the 16,002 bytes Lightpanda 1.0.7 sends.
struct Browser;

impl ExternalTools for Browser {
    fn definitions<'a>(
        &'a self,
        _: &'a Cancellation,
    ) -> ExternalToolFuture<'a, Vec<ToolDefinition>> {
        let sentence =
            "Load the page in the session's browser and return what the model asked for. ";
        Box::pin(async move {
            BROWSER_TOOLS
                .iter()
                .map(|name| ToolDefinition {
                    name: format!("{LIGHTPANDA_TOOL_PREFIX}{name}"),
                    description: sentence.repeat(10),
                    parameters: json!({
                        "type": "object",
                        "properties": {
                            "url": {"type": "string", "description": sentence.repeat(4)},
                            "selector": {"type": "string", "description": sentence.repeat(4)},
                            "timeout": {"type": "integer", "description": sentence.repeat(2)},
                        },
                        "required": ["url"],
                    }),
                })
                .collect()
        })
    }

    fn call<'a>(
        &'a self,
        _: &'a str,
        _: &'a Value,
        _: &'a ToolContext,
        _: &'a Cancellation,
    ) -> ExternalToolFuture<'a, Result<ToolResult, ToolError>> {
        Box::pin(async { panic!("the model never calls the browser here") })
    }
}

fn is_count(request: &Value) -> bool {
    request.get("add_generation_prompt").is_some()
}

fn is_summary(request: &Value) -> bool {
    request["reasoning_effort"] == "off" && request.get("tools").is_none()
}

/// A count of only the system prompt and tools, beside a one-space user message.
fn is_fixed_count(request: &Value) -> bool {
    let messages = request["messages"].as_array().unwrap();
    is_count(request)
        && messages.len() == 2
        && messages[0]["role"] == "system"
        && messages[1]["role"] == "user"
        && messages[1]["content"]
            .as_array()
            .is_some_and(|parts| parts.iter().all(|part| part["text"] == " "))
}

/// Answers every request: a count gets one token per `bytes_per_token`
/// bytes of the request, a summary request a short summary, and a
/// generation a short answer.
struct Model {
    endpoint: EndpointConfig,
    requests: Arc<Mutex<Vec<Value>>>,
    task: JoinHandle<()>,
}

impl Model {
    async fn start(bytes_per_token: Option<usize>) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let mut endpoint =
            EndpointConfig::new(&format!("http://{address}/v1/chat/completions")).unwrap();
        if bytes_per_token.is_some() {
            endpoint = endpoint
                .with_tokenizer_endpoint(&format!("http://{address}/v1/tokenize"))
                .unwrap();
        }
        let requests = Arc::new(Mutex::new(Vec::new()));
        let recorded = requests.clone();
        let task = tokio::spawn(async move {
            loop {
                let (stream, _) = listener.accept().await.unwrap();
                let (mut stream, request) = read_request(stream).await;
                let (content_type, bytes) = if is_count(&request) {
                    let per_token = bytes_per_token.expect("counting was not configured");
                    let tokens = request.to_string().len() / per_token;
                    let body = json!({"count": tokens, "tokens": vec![1; tokens]});
                    ("application/json", body.to_string().into_bytes())
                } else if is_summary(&request) {
                    (
                        "text/event-stream",
                        answer("The user asked for a report on long logs.").bytes,
                    )
                } else {
                    ("text/event-stream", answer("The report is done.").bytes)
                };
                recorded.lock().unwrap().push(request);
                stream.write_all(format!("HTTP/1.1 200 OK\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", bytes.len()).as_bytes()).await.unwrap();
                stream.write_all(&bytes).await.unwrap();
            }
        });
        Self {
            endpoint,
            requests,
            task,
        }
    }

    fn finish(self) -> Vec<Value> {
        self.task.abort();
        std::mem::take(&mut *self.requests.lock().unwrap())
    }
}

fn small_chat(model: &Model) -> Fixture {
    let mut fixture = Fixture::new(model.endpoint.clone());
    fixture.executor.policy = linux_preset();
    fixture.executor.browser = Some(Arc::new(Browser));
    fixture
}

async fn run(fixture: &Fixture) -> TurnOutcome {
    tokio::time::timeout(
        Duration::from_secs(30),
        fixture
            .executor
            .execute(fixture.run.lease(), Cancellation::new()),
    )
    .await
    .unwrap()
    .unwrap()
}

fn compactions(fixture: &Fixture) -> usize {
    fixture
        .history()
        .iter()
        .filter(|node| matches!(node.payload, NodePayload::Compaction { .. }))
        .count()
}

fn browser_tools(request: &Value) -> usize {
    request["tools"].as_array().map_or(0, |tools| {
        tools
            .iter()
            .filter(|tool| {
                tool["function"]["name"]
                    .as_str()
                    .unwrap()
                    .starts_with(LIGHTPANDA_TOOL_PREFIX)
            })
            .count()
    })
}

/// By the engine's count the context passes the trigger. The plan used to
/// subtract the fixed prompt's byte estimate (about 26,000 tokens here) from
/// the 24,576-token trigger and block instead of compacting.
#[tokio::test]
async fn a_long_turn_on_a_32k_chat_with_browser_tools_compacts_by_the_engine_count() {
    let model = Model::start(Some(4)).await;
    let fixture = small_chat(&model);
    // About 30,000 tokens by the engine's count: above the trigger.
    fixture.append(NodePayload::Message(Message::text(
        Role::Assistant,
        "log line: page_count(31, 10) returned 3, expected 4\n".repeat(2_200),
    )));
    fixture.append(NodePayload::Message(Message::text(
        Role::User,
        "Summarize the failures.",
    )));
    let outcome = run(&fixture).await;
    assert!(matches!(outcome, TurnOutcome::Completed), "{outcome:?}");
    assert_eq!(compactions(&fixture), 1);
    let requests = model.finish();
    let fixed = requests
        .iter()
        .filter(|request| is_fixed_count(request))
        .collect::<Vec<_>>();
    assert_eq!(fixed.len(), 1, "the fixed prompt is counted once");
    assert_eq!(browser_tools(fixed[0]), BROWSER_TOOLS.len());
    assert!(requests.iter().any(is_summary));
    let generation = requests.last().unwrap();
    assert!(!is_count(generation) && !is_summary(generation));
    assert_eq!(browser_tools(generation), BROWSER_TOOLS.len());
    assert!(
        !generation["messages"]
            .to_string()
            .contains(&"page_count(31, 10)".repeat(2)),
        "the long output was summarized"
    );
}

/// Without a tokenizer the byte estimate of the fixed prompt alone used to
/// exceed the trigger, so even the first turn blocked.
#[tokio::test]
async fn a_32k_chat_with_browser_tools_runs_without_a_tokenizer() {
    let model = Model::start(None).await;
    let fixture = small_chat(&model);
    let outcome = run(&fixture).await;
    assert!(matches!(outcome, TurnOutcome::Completed), "{outcome:?}");
    assert_eq!(compactions(&fixture), 0);
    let requests = model.finish();
    assert_eq!(requests.len(), 1);
    assert_eq!(browser_tools(&requests[0]), BROWSER_TOOLS.len());
}

/// About 60,000 bytes of instructions beside the browser's tools leave no
/// room for a summary below the trigger, so the turn is refused before any
/// request with what would let it run, not by a failed compaction later.
#[tokio::test]
async fn a_fixed_prompt_with_no_room_for_a_summary_is_refused_before_any_request() {
    let model = Model::start(None).await;
    let mut fixture = small_chat(&model);
    fixture.executor.custom_system_prompt = "Keep this project rule in mind. ".repeat(1_900).into();
    let outcome = run(&fixture).await;
    let TurnOutcome::Blocked { reason } = outcome else {
        panic!("expected a blocked turn, got {outcome:?}");
    };
    assert!(
        reason
            .starts_with("the 32768-token context cannot hold the system prompt and tool schemas"),
        "{reason}"
    );
    assert!(
        reason.contains("below its 24576-token compaction trigger"),
        "{reason}"
    );
    assert!(
        reason.contains("raise the context to 65536 tokens or more"),
        "{reason}"
    );
    assert!(
        reason.contains("turn off the Lightpanda browser"),
        "{reason}"
    );
    assert!(reason.contains("`tokenizer_endpoint`"), "{reason}");
    assert_eq!(fixture.saved_run().state, RunState::Blocked);
    assert_eq!(compactions(&fixture), 0);
    assert!(model.finish().is_empty(), "no model request is sent");
}

/// Where the engine counts tokens, a fixed prompt its estimate would refuse
/// is counted first, and runs when the count leaves room.
#[tokio::test]
async fn the_engine_count_runs_a_chat_the_estimate_would_refuse() {
    let model = Model::start(Some(8)).await;
    let mut fixture = small_chat(&model);
    fixture.executor.custom_system_prompt = "Keep this project rule in mind. ".repeat(1_900).into();
    let outcome = run(&fixture).await;
    assert!(matches!(outcome, TurnOutcome::Completed), "{outcome:?}");
    let requests = model.finish();
    assert_eq!(requests.len(), 3, "{requests:?}");
    assert!(is_fixed_count(&requests[0]));
    assert!(is_count(&requests[1]) && !is_fixed_count(&requests[1]));
    assert_eq!(browser_tools(&requests[2]), BROWSER_TOOLS.len());
}
