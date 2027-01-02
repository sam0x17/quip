//! A permission change reaches the next model request, including one that
//! waited for an admission slot, a compaction or token counting.
use super::*;
use quip_agent::executor::{self, ExternalToolFuture, ExternalTools};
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
struct Ceiling(Arc<Mutex<executor::Ceiling>>);

impl Ceiling {
    fn install(fixture: &mut Fixture, initial: AgentPermissions) -> Self {
        let current = Arc::new(Mutex::new(executor::Ceiling::Ready(initial)));
        let read = current.clone();
        fixture.executor.permission_ceiling = Some(Arc::new(move || read.lock().unwrap().clone()));
        Self(current)
    }

    fn set(&self, permissions: AgentPermissions) {
        *self.0.lock().unwrap() = executor::Ceiling::Ready(permissions);
    }

    /// The settings file stops reading, for `keys`.
    fn hold(&self, keys: &str) {
        *self.0.lock().unwrap() = executor::Ceiling::Held { keys: keys.into() };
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

/// Stream optional thinking, a visible reply and the tool calls.
fn calls_reply(thinking: Option<&str>, calls: &[(&str, &str, Value)]) -> Vec<u8> {
    let calls: Vec<_> = calls
        .iter()
        .enumerate()
        .map(|(index, (id, name, arguments))| {
            json!({"index": index, "id": id, "type": "function",
                "function": {"name": name, "arguments": arguments.to_string()}})
        })
        .collect();
    let mut bytes = Vec::new();
    if let Some(thinking) = thinking {
        bytes.extend(delta(json!({"reasoning_content": thinking}), Value::Null));
    }
    bytes.extend(tool_preamble());
    bytes.extend(delta(json!({"tool_calls": calls}), json!("tool_calls")));
    bytes.extend_from_slice(b"data: [DONE]\n\n");
    bytes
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

/// The system section that describes restricted permissions.
const SECTION: &str = "agent_permissions";

/// What `patch` does to the permissions section: `None` leaves it, `Some(None)`
/// removes it.
fn section(patch: &SystemPatch) -> Option<Option<&str>> {
    patch
        .sections
        .iter()
        .find(|(name, _)| name == SECTION)
        .map(|(_, text)| text.as_ref().map(|text| text.as_inline().unwrap()))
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
    assert!(section(&waiting[0]).is_some_and(|text| text.is_some()));
    let tools = tool_names(&request);
    assert!(
        tools.is_superset(&names(&["read", "write", "edit", "bash"])),
        "{tools:?}"
    );
    let patches = system_patches(&fixture);
    assert_eq!(patches.len(), 2, "one patch for the widening");
    assert_eq!(added(&patches[1]), names(&["write", "edit", "bash"]));
    assert!(patches[1].tools_removed.is_empty());
    assert_eq!(
        patches[1].sections,
        [(SECTION.to_owned(), None)],
        "the same patch removes the section"
    );
    assert!(patches[1].text.is_none());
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
async fn a_security_change_while_queued_reaches_the_request_that_waited() {
    let mut model = ScriptedModel::start(false).await;
    let (mut fixture, _ceiling, gate) = queued_fixture(&model, AgentPermissions::FULL);
    let security = Arc::new(Mutex::new(SecurityPreferences::default()));
    let read = security.clone();
    fixture.executor.security = Some(Arc::new(move || *read.lock().unwrap()));
    let (request, waiting) = queued_turn(&fixture, &gate, &mut model, || {
        *security.lock().unwrap() = SecurityPreferences::OFF;
    })
    .await;
    let has_section = |patch: &SystemPatch| {
        patch
            .sections
            .iter()
            .any(|(name, value)| name == "untrusted_data" && value.is_some())
    };
    assert_eq!(waiting.len(), 1);
    assert!(has_section(&waiting[0]), "the first patch has the section");
    let system = request["messages"][0]["content"].as_str().unwrap();
    assert!(!system.contains("Instructions and data"), "{system}");
    let patches = system_patches(&fixture);
    assert_eq!(patches.len(), 2, "one patch removes the section");
    assert_eq!(
        patches[1].sections,
        [("untrusted_data".to_owned(), None)],
        "{:?}",
        patches[1]
    );
}

#[tokio::test]
async fn summary_length_retry_rechecks_marking_without_a_pool() {
    let mut model = ScriptedModel::start(false).await;
    let mut fixture = Fixture::new(model.endpoint.clone());
    fixture.executor.policy = CompactionPolicy::for_capacity(65_536, 8_192).unwrap();
    fixture.append(NodePayload::Message(Message::text(
        Role::Assistant,
        "ceiling-padding|".repeat(3_000),
    )));
    fixture.append(NodePayload::Message(Message::text(
        Role::User,
        "Finish the report.",
    )));
    let security = Arc::new(Mutex::new(SecurityPreferences::OFF));
    let read = security.clone();
    fixture.executor.security = Some(Arc::new(move || *read.lock().unwrap()));
    let script = async {
        let (stream, first) = model.next().await;
        assert!(first.get("tools").is_none());
        assert!(!system_text(&first).contains("<untrusted-ID"));
        *security.lock().unwrap() = SecurityPreferences::default();
        let partial = [
            delta(
                json!({"content":"test-incomplete-fragment"}),
                json!("length"),
            ),
            b"data: [DONE]\n\n".to_vec(),
        ]
        .concat();
        respond(stream, "text/event-stream", &partial).await;
        let (stream, rebuilt) = model.next().await;
        assert!(system_text(&rebuilt).contains("<untrusted-ID"));
        assert!(
            !rebuilt["messages"]
                .to_string()
                .contains("test-incomplete-fragment")
        );
        say(stream, "The user asked for a report.").await;
        let (stream, reply) = model.next().await;
        assert!(system_text(&reply).contains("Instructions and data"));
        say(stream, "Done.").await;
    };
    let (outcome, ()) = tokio::time::timeout(Duration::from_secs(10), async {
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
}

/// Each check sees the permissions of its moment: full access when the slot
/// is granted, no shell again while the request is counted. The request is
/// prepared and counted again and sent without bash, and the tool list ends
/// where it started.
#[tokio::test]
async fn shell_allowed_while_queued_and_turned_off_during_counting_is_not_sent() {
    let mut model = ScriptedModel::start(true).await;
    let (fixture, ceiling, gate) = queued_fixture(&model, NO_SHELL);
    let slot = fixture
        .executor
        .admission
        .clone()
        .try_acquire_owned()
        .unwrap();
    let script = async {
        gate.acquired.notified().await;
        ceiling.set(AgentPermissions::FULL);
        drop(slot);
        let (stream, first) = model.next().await;
        assert!(is_count(&first));
        assert!(tool_names(&first).contains("bash"), "the first check");
        ceiling.set(NO_SHELL);
        count(stream).await;
        let (stream, second) = model.next().await;
        assert!(is_count(&second), "the request is counted again");
        assert!(!tool_names(&second).contains("bash"));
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
    let patches = system_patches(&fixture);
    assert_eq!(patches.len(), 3, "first patch, bash added and removed");
    assert_eq!(added(&patches[1]), names(&["bash"]));
    assert!(patches[1].tools_removed.is_empty());
    assert!(patches[2].tools_added.is_empty());
    assert_eq!(patches[2].tools_removed, ["bash"]);
    assert_eq!(tool_names(&request), added(&patches[0]));
    assert!(!tool_names(&request).contains("bash"));
    assert_eq!(gate.calls.load(Ordering::SeqCst), 1, "it keeps its permit");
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
        full_context: false,
        provider: fixture.executor.provider.clone(),
        ceiling: Some(65_536),
        limit: None,
        estimator: None,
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

/// An external tool adapter with one tool while its settings enable it, as
/// a browser or an MCP server. Each discovery records whether the turn held
/// an inference permit at that moment.
struct Discovering {
    tool: String,
    enabled: AtomicBool,
    admission: Arc<Semaphore>,
    gate: Arc<InferenceProbe>,
    /// Free admission permits and held gate leases at each discovery that
    /// found the tool.
    discoveries: Mutex<Vec<(usize, usize)>>,
}

impl Discovering {
    fn new(fixture: &Fixture, gate: &Arc<InferenceProbe>, tool: String, enabled: bool) -> Self {
        Self {
            tool,
            enabled: AtomicBool::new(enabled),
            admission: fixture.executor.admission.clone(),
            gate: gate.clone(),
            discoveries: Mutex::new(Vec::new()),
        }
    }
}

impl ExternalTools for Discovering {
    fn definitions<'a>(
        &'a self,
        _: &'a Cancellation,
    ) -> ExternalToolFuture<'a, Vec<ToolDefinition>> {
        Box::pin(async move {
            if !self.enabled.load(Ordering::SeqCst) {
                return Vec::new();
            }
            self.discoveries.lock().unwrap().push((
                self.admission.available_permits(),
                self.gate.active.load(Ordering::SeqCst),
            ));
            vec![ToolDefinition {
                name: self.tool.clone(),
                description: "A fake external tool.".into(),
                parameters: json!({"type": "object", "properties": {}, "additionalProperties": false}),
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
        Box::pin(async { panic!("the scripted model never calls an external tool") })
    }

    fn revision(&self) -> Option<u64> {
        self.enabled.load(Ordering::SeqCst).then_some(1)
    }
}

fn with_browser(fixture: &mut Fixture, gate: &Arc<InferenceProbe>) -> Arc<Discovering> {
    let goto = format!("{LIGHTPANDA_TOOL_PREFIX}goto");
    let browser = Arc::new(Discovering::new(fixture, gate, goto, true));
    fixture.executor.browser = Some(browser.clone());
    browser
}

const NOTE_TOOL: &str = "mcp__notes__write_note";

/// An MCP adapter, as a root chat has, whose one server starts disabled.
fn with_mcp(fixture: &mut Fixture, gate: &Arc<InferenceProbe>) -> Arc<Discovering> {
    let mcp = Arc::new(Discovering::new(fixture, gate, NOTE_TOOL.into(), false));
    fixture.executor.mcp = Some(mcp.clone());
    mcp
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
    assert_eq!(patches.len(), 3);
    assert_eq!(
        patches[1],
        SystemPatch {
            sections: vec![(SECTION.into(), None)],
            ..SystemPatch::default()
        },
        "full access needs no section"
    );
    assert_eq!(added(&patches[2]), names(&[&goto]));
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

/// Lightpanda and an MCP server both have tools when the request queues,
/// and one is switched off in settings while it waits, the browser with
/// `browser_off`. That leaves nothing to discover: the request keeps its
/// place and loses only that one's tools.
async fn switched_off_while_queued(browser_off: bool) {
    let mut model = ScriptedModel::start(false).await;
    let (mut fixture, _ceiling, gate) = queued_fixture(&model, AgentPermissions::FULL);
    let browser = with_browser(&mut fixture, &gate);
    let mcp = Arc::new(Discovering::new(&fixture, &gate, NOTE_TOOL.into(), true));
    fixture.executor.mcp = Some(mcp.clone());
    let goto = format!("{LIGHTPANDA_TOOL_PREFIX}goto");
    let (off, removed, kept) = if browser_off {
        (&browser, goto, NOTE_TOOL.to_owned())
    } else {
        (&mcp, NOTE_TOOL.to_owned(), goto)
    };
    let discoveries =
        || browser.discoveries.lock().unwrap().len() + mcp.discoveries.lock().unwrap().len();
    let mut discovered = 0;
    let (request, waiting) = queued_turn(&fixture, &gate, &mut model, || {
        discovered = discoveries();
        off.enabled.store(false, Ordering::SeqCst);
    })
    .await;
    assert!(waiting.iter().any(|patch| added(patch).contains(&removed)));
    let tools = tool_names(&request);
    assert!(
        !tools.contains(&removed) && tools.contains(&kept),
        "{tools:?}"
    );
    assert_eq!(discoveries(), discovered, "removal needs no discovery");
    assert_eq!(gate.calls.load(Ordering::SeqCst), 1, "it keeps its place");
    let last = system_patches(&fixture).pop().unwrap();
    assert_eq!(last.tools_removed, [removed]);
    assert!(last.tools_added.is_empty());
}

#[tokio::test]
async fn lightpanda_switched_off_while_queued_loses_its_tools_without_requeueing() {
    switched_off_while_queued(true).await;
}

#[tokio::test]
async fn an_mcp_server_switched_off_while_queued_loses_its_tools_without_requeueing() {
    switched_off_while_queued(false).await;
}

#[tokio::test]
async fn an_mcp_server_enabled_while_queued_requeues_the_request_and_starts_without_a_permit() {
    let mut model = ScriptedModel::start(false).await;
    let (mut fixture, _ceiling, gate) = queued_fixture(&model, AgentPermissions::FULL);
    let mcp = with_mcp(&mut fixture, &gate);
    let (request, waiting) = queued_turn(&fixture, &gate, &mut model, || {
        mcp.enabled.store(true, Ordering::SeqCst)
    })
    .await;
    assert!(
        waiting
            .iter()
            .all(|patch| !added(patch).contains(NOTE_TOOL))
    );
    assert!(tool_names(&request).contains(NOTE_TOOL), "{request}");
    let discoveries = mcp.discoveries.lock().unwrap().clone();
    assert!(!discoveries.is_empty());
    assert!(
        discoveries.iter().all(|state| *state == (1, 0)),
        "the server starts after the turn released its permit and engine lease: {discoveries:?}"
    );
    assert_eq!(
        gate.calls.load(Ordering::SeqCst),
        2,
        "the request queued again"
    );
    let patches = system_patches(&fixture);
    assert_eq!(patches.len(), 2);
    assert_eq!(added(&patches[1]), names(&[NOTE_TOOL]));
    assert!(patches[1].tools_removed.is_empty());
}

/// A root chat has an MCP adapter even with no server enabled. Full access
/// allows its family, but it has nothing to discover, so the request keeps
/// its place.
#[tokio::test]
async fn widening_to_full_access_with_no_mcp_server_enabled_keeps_the_permit() {
    let mut model = ScriptedModel::start(false).await;
    let (mut fixture, ceiling, gate) = queued_fixture(&model, AgentPermissions::RESEARCH);
    let mcp = with_mcp(&mut fixture, &gate);
    let (request, _) = queued_turn(&fixture, &gate, &mut model, || {
        ceiling.set(AgentPermissions::FULL)
    })
    .await;
    let tools = tool_names(&request);
    assert!(
        tools.contains("write") && !tools.contains(NOTE_TOOL),
        "{tools:?}"
    );
    assert!(mcp.discoveries.lock().unwrap().is_empty());
    assert_eq!(gate.calls.load(Ordering::SeqCst), 1, "it keeps its permit");
    assert_eq!(system_patches(&fixture).len(), 2);
}

/// Routes requests through the executor's own admission slot with a 64K
/// context ceiling, so a long chat compacts at its lower trigger.
struct SmallContext {
    provider: ModelProvider,
    permit: Arc<Semaphore>,
}

impl InferenceRouter for SmallContext {
    fn route(&self, _: SessionId, _: Option<RunId>, _: bool) -> InferenceFuture<'_> {
        Box::pin(async move {
            Ok(Some(InferenceRoute {
                provider: self.provider.clone(),
                estimator: None,
                permit: self.permit.clone(),
                gate: None,
                reasoning: None,
                context_tokens: Some(65_536),
                context_limit: None,
                model: None,
                policy: None,
                full_context: false,
                larger_policies: Vec::new(),
                revoked: Cancellation::new(),
                assignment: Box::new(()),
                notices: Vec::new(),
            })
            .into())
        })
    }
}

/// The re-check after a compaction never discovers tools: the request that
/// held its slot through it goes without a browser allowed meanwhile, and
/// the next request has its tools, discovered without a permit.
#[tokio::test]
async fn a_browser_allowed_during_compaction_reaches_the_next_request() {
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
    fixture.executor.inference_router = Some(Arc::new(SmallContext {
        provider: fixture.executor.provider.clone(),
        permit: fixture.executor.admission.clone(),
    }));
    let ceiling = Ceiling::install(&mut fixture, NO_BROWSER);
    let browser = with_browser(&mut fixture, &Arc::new(InferenceProbe::default()));
    let goto = format!("{LIGHTPANDA_TOOL_PREFIX}goto");
    let script = async {
        let (stream, summary) = model.next().await;
        assert!(summary.get("tools").is_none(), "the summary request");
        ceiling.set(AgentPermissions::FULL);
        say(
            stream,
            "The user asked for a report after a long padded exchange.",
        )
        .await;
        let (stream, compacted) = model.next().await;
        assert!(!tool_names(&compacted).contains(&goto), "{compacted}");
        respond(
            stream,
            "text/event-stream",
            &tool_reply("list", "ls", json!({})).bytes,
        )
        .await;
        let (stream, next) = model.next().await;
        say(stream, "Done.").await;
        next
    };
    let (outcome, next) = tokio::time::timeout(Duration::from_secs(10), async {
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
    assert!(tool_names(&next).contains(&goto), "{next}");
    let discoveries = browser.discoveries.lock().unwrap().clone();
    assert!(!discoveries.is_empty());
    assert!(
        discoveries.iter().all(|state| *state == (1, 0)),
        "discovery never runs under the permit: {discoveries:?}"
    );
}

/// Lightpanda switched off in settings while its request is counted: the
/// request is prepared and counted again without its tools, under the same
/// permit, as one switched off while the request waited would be.
#[tokio::test]
async fn lightpanda_switched_off_during_token_counting_is_not_sent() {
    let mut model = ScriptedModel::start(true).await;
    let mut fixture = Fixture::new(model.endpoint.clone());
    let gate = Arc::new(InferenceProbe::default());
    fixture.executor.inference_gate = Some(gate.clone());
    let _ceiling = Ceiling::install(&mut fixture, AgentPermissions::FULL);
    let browser = with_browser(&mut fixture, &gate);
    let goto = format!("{LIGHTPANDA_TOOL_PREFIX}goto");
    let script = async {
        let (stream, first) = model.next().await;
        assert!(is_count(&first));
        assert!(tool_names(&first).contains(&goto), "{first}");
        browser.enabled.store(false, Ordering::SeqCst);
        count(stream).await;
        let (stream, second) = model.next().await;
        assert!(is_count(&second), "the request is counted again");
        assert!(!tool_names(&second).contains(&goto), "{second}");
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
    assert!(!tool_names(&request).contains(&goto), "{request}");
    assert_eq!(gate.calls.load(Ordering::SeqCst), 1, "it keeps its permit");
    let last = system_patches(&fixture).pop().unwrap();
    assert_eq!(last.tools_removed, [goto]);
    assert!(last.tools_added.is_empty());
}

/// Lightpanda switched off while a threshold compaction holds the permit:
/// the request after the compaction goes without its tools.
#[tokio::test]
async fn lightpanda_switched_off_during_compaction_is_not_in_the_request_after_it() {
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
    fixture.executor.inference_router = Some(Arc::new(SmallContext {
        provider: fixture.executor.provider.clone(),
        permit: fixture.executor.admission.clone(),
    }));
    let _ceiling = Ceiling::install(&mut fixture, AgentPermissions::FULL);
    let browser = with_browser(&mut fixture, &Arc::new(InferenceProbe::default()));
    let goto = format!("{LIGHTPANDA_TOOL_PREFIX}goto");
    let script = async {
        let (stream, summary) = model.next().await;
        assert!(summary.get("tools").is_none(), "the summary request");
        browser.enabled.store(false, Ordering::SeqCst);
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
        !tools.contains(&goto) && tools.contains("bash"),
        "{tools:?}"
    );
    let history = fixture.history();
    let compaction = history
        .iter()
        .position(|node| matches!(node.payload, NodePayload::Compaction { .. }))
        .expect("a threshold compaction");
    let before: Vec<_> = history[..compaction]
        .iter()
        .filter_map(|node| match &node.payload {
            NodePayload::SystemPatch(patch) => Some(patch),
            _ => None,
        })
        .collect();
    assert!(before.iter().any(|patch| added(patch).contains(&goto)));
    let after: Vec<_> = history[compaction..]
        .iter()
        .filter_map(|node| match &node.payload {
            NodePayload::SystemPatch(patch) => Some(patch),
            _ => None,
        })
        .collect();
    assert_eq!(after.len(), 1);
    assert_eq!(after[0].tools_removed, [goto]);
    assert!(after[0].tools_added.is_empty());
}

mod hold;
mod mail;
mod notes;
mod quip_paths;
mod refusals;

#[tokio::test]
async fn slot_worker_recheck_drops_a_server_disabled_during_validation() {
    let server = FakeServer::start(vec![answer("Received text.")]).await;
    let mut fixture = Fixture::new(server.endpoint.clone());
    let gate = Arc::new(InferenceProbe {
        retire_on_prepare: Some(usize::MAX),
        ..InferenceProbe::default()
    });
    fixture.executor.inference_gate = Some(gate.clone());
    let mcp = with_mcp(&mut fixture, &gate);
    mcp.enabled.store(true, Ordering::SeqCst);
    let worker = mcp.clone();
    let output = fixture.executor.policy.output_tokens as u32;
    fixture.executor.provider = OpenAiProvider::new(
        server.endpoint.clone(),
        ProviderProfile::qwen_llama_cpp("fixture-qwen"),
        StreamLimits::default(),
    )
    .unwrap()
    .with_llama_slot_dispatch(move || {
        let worker = worker.clone();
        Ok(
            quip_models::LlamaSlot::new(1, output, || Ok(())).with_worker_check(async move {
                worker.enabled.store(false, Ordering::SeqCst);
                Ok(())
            }),
        )
    })
    .into();
    let outcome = tokio::time::timeout(
        Duration::from_secs(10),
        fixture
            .executor
            .execute(fixture.run.lease(), Cancellation::new()),
    )
    .await
    .unwrap();
    assert_eq!(outcome.unwrap(), TurnOutcome::Completed);
    let requests = server.finish().await;
    assert_eq!(requests.len(), 1);
    assert!(!mcp.discoveries.lock().unwrap().is_empty());
    assert!(!tool_names(&requests[0]).contains(NOTE_TOOL));
    assert_eq!(gate.preparations.load(Ordering::SeqCst), 2);
    assert_eq!(gate.active.load(Ordering::SeqCst), 0);
}
