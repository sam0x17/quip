//! A permission change reaches the next model request, including one that
//! waited for an admission slot, a compaction or token counting.
use super::*;
use quip_agent::executor::{ExternalToolFuture, ExternalTools};
use quip_tools::{ToolError, ToolResult, native::browser::LIGHTPANDA_TOOL_PREFIX};
use std::collections::BTreeSet;
use tokio::sync::mpsc;

const NO_SHELL: AgentPermissions = AgentPermissions {
    shell: false,
    ..AgentPermissions::FULL
};

const NO_BROWSER: AgentPermissions = AgentPermissions {
    browser: false,
    ..AgentPermissions::FULL
};

/// The global settings ceiling, changed by the test while the turn runs.
struct Ceiling(Arc<Mutex<AgentPermissions>>);

impl Ceiling {
    fn install(fixture: &mut Fixture, initial: AgentPermissions) -> Self {
        let current = Arc::new(Mutex::new(initial));
        let read = current.clone();
        fixture.executor.permission_ceiling = Some(Arc::new(move || *read.lock().unwrap()));
        Self(current)
    }

    fn set(&self, permissions: AgentPermissions) {
        *self.0.lock().unwrap() = permissions;
    }
}

/// A model endpoint that hands each request to the test, which answers it
/// after doing whatever the scenario needs while the executor waits.
struct ScriptedModel {
    endpoint: EndpointConfig,
    incoming: mpsc::UnboundedReceiver<(TcpStream, Value)>,
    task: JoinHandle<()>,
}

impl ScriptedModel {
    async fn start(tokenizer: bool) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let mut endpoint =
            EndpointConfig::new(&format!("http://{address}/v1/chat/completions")).unwrap();
        if tokenizer {
            endpoint = endpoint
                .with_tokenizer_endpoint(&format!("http://{address}/tokenize"))
                .unwrap();
        }
        let (sender, incoming) = mpsc::unbounded_channel();
        let task = tokio::spawn(async move {
            loop {
                let (stream, _) = listener.accept().await.unwrap();
                if sender.send(read_request(stream).await).is_err() {
                    break;
                }
            }
        });
        Self {
            endpoint,
            incoming,
            task,
        }
    }

    async fn next(&mut self) -> (TcpStream, Value) {
        tokio::time::timeout(Duration::from_secs(10), self.incoming.recv())
            .await
            .expect("the executor must send its next request")
            .unwrap()
    }
}

impl Drop for ScriptedModel {
    fn drop(&mut self) {
        self.task.abort();
    }
}

async fn respond(mut stream: TcpStream, content_type: &str, bytes: &[u8]) {
    stream
        .write_all(
            format!(
                "HTTP/1.1 200 OK\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                bytes.len()
            )
            .as_bytes(),
        )
        .await
        .unwrap();
    stream.write_all(bytes).await.unwrap();
}

async fn say(stream: TcpStream, text: &str) {
    respond(stream, "text/event-stream", &answer(text).bytes).await;
}

async fn count(stream: TcpStream) {
    respond(
        stream,
        "application/json",
        br#"{"count":3,"tokens":[1,2,3]}"#,
    )
    .await;
}

fn is_count(request: &Value) -> bool {
    request.get("add_generation_prompt").is_some()
}

fn tool_names(request: &Value) -> BTreeSet<String> {
    request["tools"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|tool| tool["function"]["name"].as_str().map(str::to_owned))
        .collect()
}

fn names(names: &[&str]) -> BTreeSet<String> {
    names.iter().map(|name| (*name).to_owned()).collect()
}

fn system_patches(fixture: &Fixture) -> Vec<SystemPatch> {
    fixture
        .history()
        .into_iter()
        .filter_map(|node| match node.payload {
            NodePayload::SystemPatch(patch) => Some(patch),
            _ => None,
        })
        .collect()
}

fn added(patch: &SystemPatch) -> BTreeSet<String> {
    patch
        .tools_added
        .iter()
        .map(|tool| tool.name.clone())
        .collect()
}

/// Run a turn whose first model request waits for the only admission slot,
/// held by another chat. `during` runs while the request waits; the slot is
/// then released. Returns that request and the system patches the context
/// had while it waited.
async fn queued_turn(
    fixture: &Fixture,
    gate: &InferenceProbe,
    model: &mut ScriptedModel,
    during: impl FnOnce(),
) -> (Value, Vec<SystemPatch>) {
    let slot = fixture
        .executor
        .admission
        .clone()
        .try_acquire_owned()
        .unwrap();
    let script = async {
        gate.acquired.notified().await;
        let waiting = system_patches(fixture);
        during();
        drop(slot);
        let (stream, request) = model.next().await;
        say(stream, "Done.").await;
        (request, waiting)
    };
    let (outcome, result) = tokio::time::timeout(Duration::from_secs(10), async {
        tokio::join!(
            fixture
                .executor
                .execute(fixture.run.lease(), Cancellation::new()),
            script
        )
    })
    .await
    .unwrap();
    assert_eq!(outcome.unwrap(), TurnOutcome::Completed);
    result
}

fn queued_fixture(
    model: &ScriptedModel,
    initial: AgentPermissions,
) -> (Fixture, Ceiling, Arc<InferenceProbe>) {
    // A new chat: its first patch carries the prompt and the scoped tools.
    let mut fixture = Fixture::with_system(model.endpoint.clone(), false);
    let ceiling = Ceiling::install(&mut fixture, initial);
    let gate = Arc::new(InferenceProbe::default());
    fixture.executor.inference_gate = Some(gate.clone());
    (fixture, ceiling, gate)
}

#[tokio::test]
async fn a_widening_while_queued_reaches_the_first_request_in_one_patch() {
    let mut model = ScriptedModel::start(false).await;
    let (fixture, ceiling, gate) = queued_fixture(&model, AgentPermissions::RESEARCH);
    let (request, waiting) = queued_turn(&fixture, &gate, &mut model, || {
        ceiling.set(AgentPermissions::FULL)
    })
    .await;
    assert_eq!(waiting.len(), 1, "the new chat's first patch");
    assert!(added(&waiting[0]).is_disjoint(&names(&["write", "edit", "bash"])));
    let tools = tool_names(&request);
    assert!(
        tools.is_superset(&names(&["read", "write", "edit", "bash"])),
        "{tools:?}"
    );
    let patches = system_patches(&fixture);
    assert_eq!(patches.len(), 2, "one patch for the widening");
    assert_eq!(added(&patches[1]), names(&["write", "edit", "bash"]));
    assert!(patches[1].tools_removed.is_empty());
    assert!(patches[1].sections.is_empty() && patches[1].text.is_none());
    assert_eq!(
        gate.calls.load(Ordering::SeqCst),
        1,
        "native tools are patched under the permit the request waited for"
    );
}

#[tokio::test]
async fn a_narrowing_while_queued_removes_write_edit_and_bash() {
    let mut model = ScriptedModel::start(false).await;
    let (fixture, ceiling, gate) = queued_fixture(&model, AgentPermissions::FULL);
    let (request, waiting) = queued_turn(&fixture, &gate, &mut model, || {
        ceiling.set(AgentPermissions::RESEARCH)
    })
    .await;
    assert_eq!(waiting.len(), 1);
    let tools = tool_names(&request);
    assert!(tools.contains("read"), "{tools:?}");
    assert!(
        tools.is_disjoint(&names(&["write", "edit", "bash"])),
        "{tools:?}"
    );
    let patches = system_patches(&fixture);
    assert_eq!(patches.len(), 2);
    assert!(patches[1].tools_added.is_empty());
    assert_eq!(
        patches[1]
            .tools_removed
            .iter()
            .cloned()
            .collect::<BTreeSet<_>>(),
        names(&["write", "edit", "bash"])
    );
    assert_eq!(gate.calls.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn shell_toggled_on_and_off_during_one_wait_changes_nothing() {
    let mut requests = Vec::new();
    let mut histories = Vec::new();
    for toggle in [false, true] {
        let mut model = ScriptedModel::start(false).await;
        let (fixture, ceiling, gate) = queued_fixture(&model, NO_SHELL);
        let (request, _) = queued_turn(&fixture, &gate, &mut model, || {
            if toggle {
                ceiling.set(AgentPermissions::FULL);
                ceiling.set(NO_SHELL);
            }
        })
        .await;
        assert!(!tool_names(&request).contains("bash"));
        requests.push(request);
        histories.push(
            fixture
                .history()
                .into_iter()
                .map(|node| serde_json::to_value(node.payload).unwrap())
                .collect::<Vec<_>>(),
        );
        assert_eq!(system_patches(&fixture).len(), 1, "no patch for the toggle");
    }
    assert_eq!(
        requests[0], requests[1],
        "the request is byte-for-byte the one sent without the toggle"
    );
    assert_eq!(histories[0], histories[1]);
}

#[tokio::test]
async fn a_widening_during_threshold_compaction_reaches_the_request_after_it() {
    let mut model = ScriptedModel::start(false).await;
    let mut fixture = Fixture::new(model.endpoint.clone());
    // About 54K estimated tokens, above a 64K chat ceiling's 49,152-token trigger.
    fixture.append(NodePayload::Message(Message::text(
        Role::Assistant,
        "ceiling-padding|".repeat(3_000),
    )));
    fixture.append(NodePayload::Message(Message::text(
        Role::User,
        "Continue the report.",
    )));
    fixture.executor.inference_router = Some(Arc::new(CeilingRouter {
        provider: fixture.executor.provider.clone(),
        ceiling: Some(65_536),
    }));
    let ceiling = Ceiling::install(&mut fixture, AgentPermissions::RESEARCH);
    let script = async {
        let (stream, summary) = model.next().await;
        assert!(summary.get("tools").is_none(), "the summary request");
        ceiling.set(AgentPermissions::FULL);
        say(
            stream,
            "The user asked for a report after a long padded exchange.",
        )
        .await;
        let (stream, request) = model.next().await;
        say(stream, "Done.").await;
        request
    };
    let (outcome, request) = tokio::time::timeout(Duration::from_secs(10), async {
        tokio::join!(
            fixture
                .executor
                .execute(fixture.run.lease(), Cancellation::new()),
            script
        )
    })
    .await
    .unwrap();
    assert_eq!(outcome.unwrap(), TurnOutcome::Completed);
    let tools = tool_names(&request);
    assert!(
        tools.is_superset(&names(&["write", "edit", "bash"])),
        "{tools:?}"
    );
    assert!(
        !request["messages"]
            .to_string()
            .contains(&"ceiling-padding|".repeat(10)),
        "the request follows the compaction"
    );
    let history = fixture.history();
    let compaction = history
        .iter()
        .position(|node| matches!(node.payload, NodePayload::Compaction { .. }))
        .expect("a threshold compaction");
    let after: Vec<_> = history[compaction..]
        .iter()
        .filter_map(|node| match &node.payload {
            NodePayload::SystemPatch(patch) => Some(patch),
            _ => None,
        })
        .collect();
    assert_eq!(after.len(), 1);
    assert_eq!(added(after[0]), names(&["write", "edit", "bash"]));
}

#[tokio::test]
async fn a_change_during_token_counting_prepares_the_request_again() {
    let mut model = ScriptedModel::start(true).await;
    let mut fixture = Fixture::new(model.endpoint.clone());
    let gate = Arc::new(InferenceProbe::default());
    fixture.executor.inference_gate = Some(gate.clone());
    let ceiling = Ceiling::install(&mut fixture, AgentPermissions::RESEARCH);
    let script = async {
        let (stream, first) = model.next().await;
        assert!(is_count(&first));
        assert!(!tool_names(&first).contains("write"));
        ceiling.set(AgentPermissions::FULL);
        count(stream).await;
        let (stream, second) = model.next().await;
        assert!(is_count(&second), "the request is counted again");
        assert!(tool_names(&second).contains("write"));
        count(stream).await;
        let (stream, request) = model.next().await;
        assert!(!is_count(&request));
        say(stream, "Done.").await;
        request
    };
    let (outcome, request) = tokio::time::timeout(Duration::from_secs(10), async {
        tokio::join!(
            fixture
                .executor
                .execute(fixture.run.lease(), Cancellation::new()),
            script
        )
    })
    .await
    .unwrap();
    assert_eq!(outcome.unwrap(), TurnOutcome::Completed);
    assert!(
        tool_names(&request).is_superset(&names(&["write", "edit", "bash"])),
        "{request}"
    );
    assert_eq!(
        gate.calls.load(Ordering::SeqCst),
        1,
        "the request keeps its permit"
    );
    assert_eq!(fixture.executor.admission.available_permits(), 1);
}

/// A browser whose discovery records whether the turn held an inference
/// permit at that moment.
struct DiscoveringBrowser {
    admission: Arc<Semaphore>,
    gate: Arc<InferenceProbe>,
    /// Free admission permits and held gate leases at each discovery.
    discoveries: Mutex<Vec<(usize, usize)>>,
}

impl ExternalTools for DiscoveringBrowser {
    fn definitions<'a>(
        &'a self,
        _: &'a Cancellation,
    ) -> ExternalToolFuture<'a, Vec<ToolDefinition>> {
        Box::pin(async move {
            self.discoveries.lock().unwrap().push((
                self.admission.available_permits(),
                self.gate.active.load(Ordering::SeqCst),
            ));
            vec![ToolDefinition {
                name: format!("{LIGHTPANDA_TOOL_PREFIX}goto"),
                description: "Open a page.".into(),
                parameters: json!({"type": "object", "properties": {"url": {"type": "string"}},
                    "required": ["url"], "additionalProperties": false}),
            }]
        })
    }

    fn call<'a>(
        &'a self,
        _: &'a str,
        _: &'a Value,
        _: &'a ToolContext,
        _: &'a Cancellation,
    ) -> ExternalToolFuture<'a, Result<ToolResult, ToolError>> {
        Box::pin(async { panic!("the scripted model never calls the browser") })
    }
}

fn with_browser(fixture: &mut Fixture, gate: &Arc<InferenceProbe>) -> Arc<DiscoveringBrowser> {
    let browser = Arc::new(DiscoveringBrowser {
        admission: fixture.executor.admission.clone(),
        gate: gate.clone(),
        discoveries: Mutex::new(Vec::new()),
    });
    fixture.executor.browser = Some(browser.clone());
    browser
}

#[tokio::test]
async fn a_newly_allowed_browser_requeues_the_request_and_discovers_without_a_permit() {
    let mut model = ScriptedModel::start(false).await;
    let (mut fixture, ceiling, gate) = queued_fixture(&model, NO_BROWSER);
    let browser = with_browser(&mut fixture, &gate);
    let (request, _) = queued_turn(&fixture, &gate, &mut model, || {
        assert!(browser.discoveries.lock().unwrap().is_empty());
        ceiling.set(AgentPermissions::FULL)
    })
    .await;
    let goto = format!("{LIGHTPANDA_TOOL_PREFIX}goto");
    assert!(tool_names(&request).contains(&goto), "{request}");
    let discoveries = browser.discoveries.lock().unwrap().clone();
    assert!(!discoveries.is_empty());
    assert!(
        discoveries.iter().all(|state| *state == (1, 0)),
        "discovery waits until the turn released its permit and engine lease: {discoveries:?}"
    );
    assert_eq!(
        gate.calls.load(Ordering::SeqCst),
        2,
        "the request queued again"
    );
    let patches = system_patches(&fixture);
    assert_eq!(patches.len(), 2);
    assert_eq!(added(&patches[1]), names(&[&goto]));
}

#[tokio::test]
async fn a_browser_turned_off_while_queued_loses_its_tools_without_requeueing() {
    let mut model = ScriptedModel::start(false).await;
    let (mut fixture, ceiling, gate) = queued_fixture(&model, AgentPermissions::FULL);
    let browser = with_browser(&mut fixture, &gate);
    let mut discovered = 0;
    let (request, waiting) = queued_turn(&fixture, &gate, &mut model, || {
        discovered = browser.discoveries.lock().unwrap().len();
        ceiling.set(NO_BROWSER)
    })
    .await;
    let goto = format!("{LIGHTPANDA_TOOL_PREFIX}goto");
    assert!(waiting.iter().any(|patch| added(patch).contains(&goto)));
    assert!(!tool_names(&request).contains(&goto), "{request}");
    assert_eq!(
        browser.discoveries.lock().unwrap().len(),
        discovered,
        "removal needs no discovery"
    );
    assert_eq!(gate.calls.load(Ordering::SeqCst), 1);
    let last = system_patches(&fixture).pop().unwrap();
    assert_eq!(last.tools_removed, [goto]);
    assert!(last.tools_added.is_empty());
}
