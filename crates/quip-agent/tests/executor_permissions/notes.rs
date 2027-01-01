//! What the model is told about its agent permissions. A restricted chat's
//! system prompt says what they allow and what restricts the rest; under
//! full access the requests stay as they were, so telling costs a
//! full-access chat nothing.
use super::*;
use quip_agent::executor::{
    CoordinatedCall, CoordinatedFuture, CoordinatedTools, PERMISSIONS_NOTE,
};
use std::{future::Future, path::Path};

/// The requests of the full-access turn below, recorded before the executor
/// told the model anything about its permissions.
const FULL_ACCESS_REQUESTS: &str = "tests/executor_permissions/full_access_requests.json";

/// `request` with each durable call ID, which is new in every run, replaced
/// by one placeholder.
fn without_call_ids(request: Value) -> Value {
    match request {
        Value::String(text) if text.starts_with("call_") && text.len() == 41 => {
            Value::String("call_<id>".into())
        }
        Value::Array(items) => Value::Array(items.into_iter().map(without_call_ids).collect()),
        Value::Object(fields) => Value::Object(
            fields
                .into_iter()
                .map(|(key, value)| (key, without_call_ids(value)))
                .collect(),
        ),
        other => other,
    }
}

/// A root chat under full access, as almost everyone runs, that calls a
/// tool and answers while the settings are saved again with the same
/// permissions. Its requests are the ones recorded before the executor told
/// the model anything about permissions, and the turn adds only its own
/// messages to the journal. `QUIP_BLESS_REQUESTS=1` records the requests
/// again, for a deliberate change to what every request carries.
#[tokio::test]
async fn a_full_access_turn_sends_the_recorded_requests_and_adds_only_its_messages() {
    let mut model = ScriptedModel::start(false).await;
    let mut fixture = Fixture::new(model.endpoint.clone());
    fixture.executor.permissions = Some(AgentPermissions::FULL);
    let ceiling = Ceiling::install(&mut fixture, AgentPermissions::FULL);
    // A root chat has an MCP adapter even with no server enabled.
    with_mcp(&mut fixture, &Arc::new(InferenceProbe::default()));
    let before = fixture.history().len();
    let script = async {
        let (stream, first) = model.next().await;
        ceiling.set(AgentPermissions::FULL);
        respond(
            stream,
            "text/event-stream",
            &tool_reply("look", "ls", json!({})).bytes,
        )
        .await;
        let (stream, second) = model.next().await;
        ceiling.set(AgentPermissions::FULL);
        say(stream, "Done.").await;
        [first, second]
    };
    let (outcome, requests) = tokio::time::timeout(Duration::from_secs(10), async {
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

    let requests = Value::Array(requests.into_iter().map(without_call_ids).collect());
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join(FULL_ACCESS_REQUESTS);
    if std::env::var_os("QUIP_BLESS_REQUESTS").is_some() {
        let text = serde_json::to_string_pretty(&requests).unwrap();
        std::fs::write(&path, text + "\n").unwrap();
    }
    let recorded: Value = serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
    assert!(
        requests == recorded,
        "the requests differ from {FULL_ACCESS_REQUESTS}:\n{}",
        serde_json::to_string_pretty(&requests).unwrap()
    );

    let added: Vec<_> = fixture.history()[before..]
        .iter()
        .map(|node| match &node.payload {
            NodePayload::Message(message) => message.role,
            other => panic!("only the turn's messages are added: {other:?}"),
        })
        .collect();
    assert_eq!(added, [Role::Assistant, Role::Tool, Role::Assistant]);
}

const NO_SPAWN: AgentPermissions = AgentPermissions {
    spawn: false,
    ..AgentPermissions::FULL
};

/// The sentences every section ends with.
const OFF_TOOLS: &str = " Tools that are off are not in your tool list. The user can change Quip \
     settings at any time, and a change applies at your next request. If you need something that \
     is off, say so.";

/// What a section adds for a chat that may start sub-agents.
const SUB_AGENTS: &str = " Sub-agents you start without a permissions argument get your \
     permissions and follow the same settings.";

/// What it adds instead when that chat may also write files or run shell
/// commands, which a research workspace keeps from its sub-agents.
const WRITING_SUB_AGENTS: &str = " Sub-agents you start without a permissions argument get your \
     permissions and follow the same settings, except that in a research workspace, which may be \
     the configured default, they get no file writes or shell commands.";

/// Coordinated-agent tools, which a chat that can start sub-agents has. The
/// scripted models here never call them.
struct NoAgents;

impl CoordinatedTools for NoAgents {
    fn call<'a>(
        &'a self,
        _: RunLease,
        _: ToolInvocationId,
        _: CoordinatedCall,
        _: &'a Cancellation,
    ) -> CoordinatedFuture<'a> {
        Box::pin(async { panic!("the scripted model never coordinates agents") })
    }
}

/// An external adapter of `tool`, never discovered or called here.
fn adapter(fixture: &Fixture, tool: &str) -> Arc<Discovering> {
    Arc::new(Discovering::new(
        fixture,
        &Arc::new(InferenceProbe::default()),
        tool.into(),
        false,
    ))
}

/// Runs a new chat's first turn, set up by `configure`, and returns the
/// permissions section of its first patch and the system prompt its request
/// carried.
async fn first_section(configure: impl FnOnce(&mut Fixture)) -> (Option<String>, String) {
    first_section_with(configure, None).await
}

/// [`first_section`] for a goal attempt with `goal` as its instructions,
/// when given.
async fn first_section_with(
    configure: impl FnOnce(&mut Fixture),
    goal: Option<&str>,
) -> (Option<String>, String) {
    let server = FakeServer::start(vec![answer("Done.")]).await;
    let mut fixture = Fixture::with_system(server.endpoint.clone(), false);
    configure(&mut fixture);
    let outcome = fixture
        .executor
        .execute_with_goal_prompt(fixture.run.lease(), Cancellation::new(), goal)
        .await
        .unwrap();
    assert_eq!(outcome, TurnOutcome::Completed);
    let [request] = <[Value; 1]>::try_from(server.finish().await).unwrap();
    let patches = system_patches(&fixture);
    assert_eq!(patches.len(), 1, "the section is part of the first patch");
    let section = section(&patches[0]).map(|text| text.unwrap().to_owned());
    let prompt = request["messages"][0]["content"]
        .as_str()
        .unwrap()
        .to_owned();
    (section, prompt)
}

/// Sets a new chat up before its first turn.
type Configure<'a> = Box<dyn FnOnce(&mut Fixture) + 'a>;

/// A restricted chat is told what it may use, what restricts each thing it
/// may not, and that the user can change the settings; a chat with nothing
/// to be told gets no section. Only capabilities the chat has tools for are
/// named.
#[tokio::test]
async fn a_restricted_chat_is_told_what_its_permissions_allow_and_what_restricts_the_rest() {
    let goto = format!("{LIGHTPANDA_TOOL_PREFIX}goto");
    let cases: Vec<(&str, Configure<'_>, Option<String>)> = vec![
        (
            "a root chat under research settings",
            Box::new(|fixture: &mut Fixture| {
                fixture.executor.permissions = Some(AgentPermissions::FULL);
                Ceiling::install(fixture, AgentPermissions::RESEARCH);
            }),
            Some(format!(
                "Agent permissions now: reading files. Off: file writes and shell commands (Quip \
                 settings).{OFF_TOOLS}"
            )),
        ),
        (
            "a root chat with sub-agents under research settings",
            Box::new(|fixture: &mut Fixture| {
                fixture.executor.permissions = Some(AgentPermissions::FULL);
                fixture.executor.coordinated = Some(Arc::new(NoAgents));
                Ceiling::install(fixture, AgentPermissions::RESEARCH);
            }),
            Some(format!(
                "Agent permissions now: reading files and sub-agents. Off: file writes and shell \
                 commands (Quip settings).{OFF_TOOLS}{SUB_AGENTS}"
            )),
        ),
        (
            "a research child its parent kept from sub-agents, without the browser in settings",
            Box::new(|fixture: &mut Fixture| {
                fixture.executor.permissions = Some(NO_SPAWN);
                fixture.executor.research_workspace = true;
                fixture.executor.coordinated = Some(Arc::new(NoAgents));
                fixture.executor.browser = Some(adapter(fixture, &goto));
                Ceiling::install(
                    fixture,
                    AgentPermissions {
                        browser: false,
                        ..AgentPermissions::FULL
                    },
                );
            }),
            Some(format!(
                "Agent permissions now: reading files. Off: file writes and shell commands \
                 (research workspace); sub-agents (your parent's assignment); browser tools (Quip \
                 settings).{OFF_TOOLS}"
            )),
        ),
        (
            "a root chat with sub-agents and MCP, without the shell",
            Box::new(|fixture: &mut Fixture| {
                fixture.executor.permissions = Some(AgentPermissions::FULL);
                fixture.executor.coordinated = Some(Arc::new(NoAgents));
                fixture.executor.mcp = Some(adapter(fixture, NOTE_TOOL));
                Ceiling::install(fixture, NO_SHELL);
            }),
            Some(format!(
                "Agent permissions now: reading files, file writes and sub-agents. Off: shell \
                 commands (Quip settings). MCP and extension tools need full permissions.\
                 {OFF_TOOLS}{WRITING_SUB_AGENTS}"
            )),
        ),
        (
            "a chat without sub-agent tools whose MCP tools need the sub-agents turned off",
            Box::new(|fixture: &mut Fixture| {
                fixture.executor.mcp = Some(adapter(fixture, NOTE_TOOL));
                Ceiling::install(fixture, NO_SPAWN);
            }),
            Some(format!(
                "Agent permissions now: reading files, file writes and shell commands. MCP and \
                 extension tools need full permissions.{OFF_TOOLS}"
            )),
        ),
        (
            "a chat without sub-agent or external tools with the sub-agents turned off",
            Box::new(|fixture: &mut Fixture| {
                Ceiling::install(fixture, NO_SPAWN);
            }),
            None,
        ),
        (
            "a root chat with every adapter under full access",
            Box::new(|fixture: &mut Fixture| {
                fixture.executor.permissions = Some(AgentPermissions::FULL);
                fixture.executor.coordinated = Some(Arc::new(NoAgents));
                fixture.executor.browser = Some(adapter(fixture, &goto));
                fixture.executor.mcp = Some(adapter(fixture, NOTE_TOOL));
                Ceiling::install(fixture, AgentPermissions::FULL);
            }),
            None,
        ),
    ];
    for (case, configure, expected) in cases {
        let (section, prompt) = first_section(configure).await;
        assert_eq!(section, expected, "{case}");
        match expected {
            Some(text) => assert!(prompt.ends_with(&format!("\n\n{text}")), "{case}: {prompt}"),
            None => assert!(!prompt.contains("Agent permissions"), "{case}: {prompt}"),
        }
    }
}

/// A goal attempt whose settings turn something off is also told to name
/// it in its report, by the keys of only what the settings turned off, so
/// the goal can wait for the user to turn it on. A chat without a goal, and
/// a goal attempt that the settings restrict in nothing, are not.
#[tokio::test]
async fn a_goal_attempt_is_told_to_report_what_the_settings_turned_off() {
    const GOAL: &str = "Continue this persistent goal.";
    let goto = format!("{LIGHTPANDA_TOOL_PREFIX}goto");
    let waits = " The goal then waits until the user turns it on.";
    let cases: Vec<(&str, Configure<'_>, Option<String>)> = vec![
        (
            "a root chat without the shell",
            Box::new(|fixture: &mut Fixture| {
                fixture.executor.permissions = Some(AgentPermissions::FULL);
                Ceiling::install(fixture, NO_SHELL);
            }),
            Some(format!(
                "Agent permissions now: reading files and file writes. Off: shell commands (Quip \
                 settings).{OFF_TOOLS} In this goal, if the work needs something that is off in \
                 Quip settings, end your message with a quip-goal block that names it by key \
                 (shell for shell commands), for example {{\"revision\":1,\"needs\":[\"shell\"]}}.\
                 {waits}"
            )),
        ),
        (
            "a root chat under research settings",
            Box::new(|fixture: &mut Fixture| {
                fixture.executor.permissions = Some(AgentPermissions::FULL);
                Ceiling::install(fixture, AgentPermissions::RESEARCH);
            }),
            Some(format!(
                "Agent permissions now: reading files. Off: file writes and shell commands (Quip \
                 settings).{OFF_TOOLS} In this goal, if the work needs something that is off in \
                 Quip settings, end your message with a quip-goal block that names it by key \
                 (file_write for file writes and shell for shell commands), for example \
                 {{\"revision\":1,\"needs\":[\"file_write\"]}}.{waits}"
            )),
        ),
        (
            "a research child without the browser in settings",
            Box::new(|fixture: &mut Fixture| {
                fixture.executor.permissions = Some(NO_SPAWN);
                fixture.executor.research_workspace = true;
                fixture.executor.coordinated = Some(Arc::new(NoAgents));
                fixture.executor.browser = Some(adapter(fixture, &goto));
                Ceiling::install(
                    fixture,
                    AgentPermissions {
                        browser: false,
                        ..AgentPermissions::FULL
                    },
                );
            }),
            Some(format!(
                "Agent permissions now: reading files. Off: file writes and shell commands \
                 (research workspace); sub-agents (your parent's assignment); browser tools (Quip \
                 settings).{OFF_TOOLS} In this goal, if the work needs something that is off in \
                 Quip settings, end your message with a quip-goal block that names it by key \
                 (browser for browser tools), for example {{\"revision\":1,\"needs\":[\"browser\"]}}.\
                 {waits}"
            )),
        ),
        (
            "a research child under full settings",
            Box::new(|fixture: &mut Fixture| {
                fixture.executor.permissions = Some(AgentPermissions::FULL);
                fixture.executor.research_workspace = true;
                Ceiling::install(fixture, AgentPermissions::FULL);
            }),
            Some(format!(
                "Agent permissions now: reading files. Off: file writes and shell commands \
                 (research workspace).{OFF_TOOLS}"
            )),
        ),
        (
            "a root chat under full access",
            Box::new(|fixture: &mut Fixture| {
                fixture.executor.permissions = Some(AgentPermissions::FULL);
                fixture.executor.coordinated = Some(Arc::new(NoAgents));
                Ceiling::install(fixture, AgentPermissions::FULL);
            }),
            None,
        ),
    ];
    for (case, configure, expected) in cases {
        let (section, prompt) = first_section_with(configure, Some(GOAL)).await;
        assert_eq!(section, expected, "{case}");
        assert!(prompt.contains(GOAL), "{case}: {prompt}");
        match expected {
            Some(text) => assert!(prompt.ends_with(&format!("\n\n{text}")), "{case}: {prompt}"),
            None => assert!(!prompt.contains("Agent permissions"), "{case}: {prompt}"),
        }
    }
    // Without a goal, the same chat is not told about reports.
    let (section, _) = first_section(|fixture: &mut Fixture| {
        fixture.executor.permissions = Some(AgentPermissions::FULL);
        Ceiling::install(fixture, NO_SHELL);
    })
    .await;
    assert!(!section.unwrap().contains("quip-goal"));
}

/// The note of a widening from research settings to full access.
const WIDENED: &str = "[Quip] Agent permissions changed. Now allowed: file writes, shell commands.";

/// The note of a narrowing from full access to settings without the shell.
const NARROWED: &str = "[Quip] Agent permissions changed. No longer allowed: shell commands.";

fn messages(request: &Value) -> &[Value] {
    request["messages"].as_array().unwrap()
}

fn system_prompt(request: &Value) -> &str {
    messages(request)[0]["content"].as_str().unwrap()
}

/// The roles of a request's messages after its system prompt.
fn roles(request: &Value) -> Vec<&str> {
    messages(request)[1..]
        .iter()
        .map(|message| message["role"].as_str().unwrap())
        .collect()
}

/// The custom messages carrying notes, and the context edits, in the
/// journal.
fn notes_and_edits(fixture: &Fixture) -> (Vec<ConversationNode>, Vec<ConversationNode>) {
    let history = fixture.history();
    let notes = history
        .iter()
        .filter(|node| matches!(&node.payload, NodePayload::CustomMessage { kind, .. } if kind == PERMISSIONS_NOTE))
        .cloned()
        .collect();
    let edits = history
        .into_iter()
        .filter(|node| matches!(node.payload, NodePayload::ContextEdit { .. }))
        .collect();
    (notes, edits)
}

/// Runs the fixture's turn against `script`, which plays the model.
async fn run_turn<T>(fixture: &Fixture, script: impl Future<Output = T>) -> T {
    run_leased(fixture, fixture.run.lease(), script).await
}

/// Runs the fixture's turn under `lease` against `script`, which plays the
/// model, until it completes.
async fn run_leased<T>(fixture: &Fixture, lease: RunLease, script: impl Future<Output = T>) -> T {
    let (outcome, result) = tokio::time::timeout(Duration::from_secs(10), async {
        tokio::join!(fixture.executor.execute(lease, Cancellation::new()), script)
    })
    .await
    .unwrap();
    assert_eq!(outcome.unwrap(), TurnOutcome::Completed);
    result
}

/// A new root chat under research settings.
fn research_chat(model: &ScriptedModel) -> (Fixture, Ceiling) {
    let mut fixture = Fixture::with_system(model.endpoint.clone(), false);
    fixture.executor.permissions = Some(AgentPermissions::FULL);
    let ceiling = Ceiling::install(&mut fixture, AgentPermissions::RESEARCH);
    (fixture, ceiling)
}

/// A widening while the model writes two tool calls reaches the next
/// request as one line at the end of the last tool result: no user message
/// enters the turn, nothing comes between the calls and their results, and
/// the patch that adds the tools removes the section.
#[tokio::test]
async fn a_mid_turn_widening_is_noted_in_the_last_tool_result() {
    let mut model = ScriptedModel::start(false).await;
    let (fixture, ceiling) = research_chat(&model);
    let second = run_turn(&fixture, async {
        let (stream, first) = model.next().await;
        assert!(
            system_prompt(&first).contains("Agent permissions now: reading files."),
            "{first}"
        );
        ceiling.set(AgentPermissions::FULL);
        let calls = [("look", "ls", json!({})), ("again", "ls", json!({}))];
        respond(stream, "text/event-stream", &calls_reply(None, &calls)).await;
        let (stream, second) = model.next().await;
        say(stream, "Done.").await;
        second
    })
    .await;

    assert!(!system_prompt(&second).contains("Agent permissions"));
    assert!(tool_names(&second).is_superset(&names(&["write", "edit", "bash"])));
    assert_eq!(roles(&second), ["user", "assistant", "tool", "tool"]);
    let messages = messages(&second);
    let calls = messages[2]["tool_calls"].as_array().unwrap();
    assert_eq!(messages[3]["tool_call_id"], calls[0]["id"]);
    assert_eq!(messages[3]["content"], "blobs/", "only the last result");
    assert_eq!(messages[4]["tool_call_id"], calls[1]["id"]);
    assert_eq!(messages[4]["content"], format!("blobs/\n{WIDENED}"));

    let patches = system_patches(&fixture);
    assert_eq!(patches.len(), 2);
    assert_eq!(added(&patches[1]), names(&["write", "edit", "bash"]));
    assert_eq!(section(&patches[1]), Some(None));
    let (notes, edits) = notes_and_edits(&fixture);
    assert!(notes.is_empty(), "no message enters the turn");
    let [edit] = edits.as_slice() else {
        panic!("expected one edit: {edits:?}");
    };
    let history = fixture.history();
    let results: Vec<_> = history
        .iter()
        .filter(|node| matches!(&node.payload, NodePayload::Message(message) if message.role == Role::Tool))
        .collect();
    let NodePayload::ContextEdit { target, .. } = &edit.payload else {
        unreachable!()
    };
    assert_eq!(*target, results[1].id);
    let position = |id| history.iter().position(|node| node.id == id).unwrap();
    assert!(position(edit.id) > position(results[1].id));
}

/// With reasoning replayed, notes of two changes in one turn leave every
/// message after the turn's first assistant message an assistant message or
/// a tool result, and the requests still carry that reasoning.
#[tokio::test]
async fn notes_in_a_turn_keep_its_reasoning_replayed() {
    let mut model = ScriptedModel::start(false).await;
    let (fixture, ceiling) = research_chat(&model);
    assert!(fixture.executor.request_options.replay_thinking);
    let third = run_turn(&fixture, async {
        let (stream, _) = model.next().await;
        ceiling.set(AgentPermissions::FULL);
        let calls = [("look", "ls", json!({}))];
        let reply = calls_reply(Some("First I look around."), &calls);
        respond(stream, "text/event-stream", &reply).await;
        let (stream, second) = model.next().await;
        assert_eq!(roles(&second), ["user", "assistant", "tool"]);
        assert_eq!(
            messages(&second)[2]["reasoning_content"],
            "First I look around."
        );
        assert_eq!(
            messages(&second)[3]["content"],
            format!("blobs/\n{WIDENED}")
        );
        ceiling.set(NO_SHELL);
        let calls = [("again", "ls", json!({}))];
        let reply = calls_reply(Some("Then I look again."), &calls);
        respond(stream, "text/event-stream", &reply).await;
        let (stream, third) = model.next().await;
        say(stream, "Done.").await;
        third
    })
    .await;
    assert_eq!(
        roles(&third),
        ["user", "assistant", "tool", "assistant", "tool"]
    );
    let messages = messages(&third);
    assert_eq!(messages[2]["reasoning_content"], "First I look around.");
    assert_eq!(messages[3]["content"], format!("blobs/\n{WIDENED}"));
    assert_eq!(messages[4]["reasoning_content"], "Then I look again.");
    assert_eq!(
        messages[5]["content"],
        "blobs/\n[Quip] Agent permissions changed. No longer allowed: shell commands."
    );
    assert!(!tool_names(&third).contains("bash"));
}

/// A widening while the model writes its final answer leaves that answer
/// the end of its turn, with no further request. The next turn's first
/// request notes it after the user's message, in a hidden custom message; a
/// turn with no change has no note.
#[tokio::test]
async fn a_widening_during_a_final_answer_is_noted_after_the_next_user_message() {
    let mut model = ScriptedModel::start(false).await;
    let (mut fixture, ceiling) = research_chat(&model);
    run_turn(&fixture, async {
        let (stream, _) = model.next().await;
        ceiling.set(AgentPermissions::FULL);
        say(stream, "I can only read files.").await;
    })
    .await;
    assert!(notes_and_edits(&fixture).0.is_empty());
    crate::skill_execution::begin_followup(&mut fixture, "Write it now.");
    let first = run_turn(&fixture, async {
        let (stream, first) = model.next().await;
        say(stream, "Written.").await;
        first
    })
    .await;
    assert!(!system_prompt(&first).contains("Agent permissions"));
    assert!(tool_names(&first).contains("write"));
    assert_eq!(roles(&first), ["user", "assistant", "user", "user"]);
    let messages = messages(&first);
    assert_eq!(messages[3]["content"][0]["text"], "Write it now.");
    assert_eq!(
        messages[4]["content"],
        json!([{"type": "text", "text": WIDENED}])
    );
    let (notes, edits) = notes_and_edits(&fixture);
    assert!(edits.is_empty());
    let [note] = notes.as_slice() else {
        panic!("expected one note: {notes:?}");
    };
    assert!(matches!(
        note.payload,
        NodePayload::CustomMessage { display: false, .. }
    ));

    crate::skill_execution::begin_followup(&mut fixture, "Thanks.");
    let unchanged = run_turn(&fixture, async {
        let (stream, request) = model.next().await;
        say(stream, "You are welcome.").await;
        request
    })
    .await;
    assert_eq!(roles(&unchanged).last(), Some(&"user"));
    assert_eq!(notes_and_edits(&fixture).0.len(), 1, "no change, no note");
}

/// A note put at the end of the context is taken back when the permissions
/// return before the request is sent, here while it is counted.
#[tokio::test]
async fn a_note_is_taken_back_when_the_permissions_return_before_the_request_is_sent() {
    let mut model = ScriptedModel::start(true).await;
    // A chat that answered with every tool, now under settings without the
    // shell.
    let mut fixture = Fixture::new(model.endpoint.clone());
    fixture.executor.permissions = Some(AgentPermissions::FULL);
    let ceiling = Ceiling::install(&mut fixture, NO_SHELL);
    for (role, text) in [(Role::Assistant, "Ready."), (Role::User, "Go on.")] {
        fixture.append(NodePayload::Message(Message::text(role, text)));
    }
    let request = run_turn(&fixture, async {
        let (stream, mut counted) = model.next().await;
        quip_test_support::http::check_request_clock(&mut counted);
        assert!(is_count(&counted));
        assert_eq!(
            messages(&counted).last().unwrap()["content"],
            json!([{"type": "text",
                "text": "[Quip] Agent permissions changed. No longer allowed: shell commands."}])
        );
        ceiling.set(AgentPermissions::FULL);
        count(stream).await;
        let (stream, counted) = model.next().await;
        assert!(is_count(&counted));
        count(stream).await;
        let (stream, request) = model.next().await;
        say(stream, "Done.").await;
        request
    })
    .await;
    assert!(!is_count(&request));
    assert!(tool_names(&request).contains("bash"));
    assert_eq!(roles(&request), ["user", "assistant", "user"]);
    let (notes, edits) = notes_and_edits(&fixture);
    let [note] = notes.as_slice() else {
        panic!("expected the withdrawn note: {notes:?}");
    };
    let [edit] = edits.as_slice() else {
        panic!("expected one edit: {edits:?}");
    };
    assert_eq!(
        edit.payload,
        NodePayload::ContextEdit {
            target: note.id,
            replacement: None
        }
    );
}

#[tokio::test]
async fn steering_during_counting_retracts_an_unsent_permission_notice_after_revocation() {
    let mut model = ScriptedModel::start(true).await;
    let (fixture, ceiling) = research_chat(&model);
    run_turn(&fixture, async {
        let (stream, _) = model.next().await;
        count(stream).await;
        let (stream, _) = model.next().await;
        ceiling.set(AgentPermissions::FULL);
        let calls = [("look", "ls", json!({}))];
        respond(stream, "text/event-stream", &calls_reply(None, &calls)).await;
        let (stream, pending) = model.next().await;
        assert!(is_count(&pending));
        assert!(pending["messages"].to_string().contains(WIDENED));
        let question = "What did you find?";
        queue_execution::queue(&fixture, QueuedInputKind::Steering, question);
        ceiling.set(AgentPermissions::RESEARCH);
        count(stream).await;
        for counting in [true, false] {
            let (stream, request) = model.next().await;
            assert_eq!(is_count(&request), counting);
            let wire = request["messages"].to_string();
            assert_eq!(wire.matches(question).count(), 1);
            assert!(!wire.contains(WIDENED));
            assert!(!tool_names(&request).contains("bash"));
            assert_eq!(messages(&request)[3]["content"], "blobs/");
            if counting {
                count(stream).await;
            } else {
                say(stream, "Just the storage directory.").await;
            }
        }
    })
    .await;
}

#[tokio::test]
async fn steering_during_counting_keeps_one_unchanged_permission_notice() {
    let mut model = ScriptedModel::start(true).await;
    let mut fixture = Fixture::new(model.endpoint.clone());
    fixture.executor.permissions = Some(AgentPermissions::FULL);
    let _ceiling = Ceiling::install(&mut fixture, NO_SHELL);
    for (role, text) in [(Role::Assistant, "Ready."), (Role::User, "Go on.")] {
        fixture.append(NodePayload::Message(Message::text(role, text)));
    }
    run_turn(&fixture, async {
        let (stream, pending) = model.next().await;
        assert!(is_count(&pending));
        assert!(pending["messages"].to_string().contains(NARROWED));
        let question = "Can you run commands?";
        queue_execution::queue(&fixture, QueuedInputKind::Steering, question);
        count(stream).await;
        for counting in [true, false] {
            let (stream, request) = model.next().await;
            assert_eq!(is_count(&request), counting);
            let wire = request["messages"].to_string();
            assert_eq!(wire.matches(question).count(), 1);
            assert_eq!(wire.matches(NARROWED).count(), 1);
            assert!(!tool_names(&request).contains("bash"));
            if counting {
                count(stream).await;
            } else {
                say(stream, "Shell access is off.").await;
            }
        }
    })
    .await;
    assert_eq!(notes_and_edits(&fixture).0.len(), 1);
}

/// Resumes the fixture's paused run, as the user does after a pause and the
/// daemon after a restart, and returns its new lease.
fn resume(fixture: &Fixture) -> RunLease {
    let mut store = fixture.journal.store.lock().unwrap();
    let paused = store.get_run(fixture.run.id).unwrap();
    assert_eq!(paused.state, RunState::Paused);
    let resumed = store
        .execute(
            &CommandRequest::new(Command::ResumeRun {
                run_id: paused.id,
                expected_epoch: paused.epoch,
            }),
            2_000,
        )
        .unwrap();
    let CommandResult::Run(run) = resumed.result else {
        panic!("resume must return the new run lease");
    };
    run.lease()
}

/// A widening during a tool call is patched into the context at the loop
/// top, before the next request waits for its slot. A pause during that
/// wait, as a restart would, leaves the patch unsent, so the request the
/// resumed turn sends still notes the change.
#[tokio::test]
async fn a_widening_patched_before_a_pause_is_noted_when_the_turn_resumes() {
    let mut model = ScriptedModel::start(false).await;
    let (mut fixture, ceiling) = research_chat(&model);
    let gate = Arc::new(InferenceProbe::default());
    fixture.executor.inference_gate = Some(gate.clone());
    let cancellation = Cancellation::new();
    let script = async {
        let (stream, _) = model.next().await;
        gate.acquired.notified().await;
        // Waits behind the request for the only slot, so it holds the slot
        // when the turn asks for it again.
        let mut slot = Box::pin(fixture.executor.admission.clone().acquire_owned());
        tokio::select! {
            biased;
            _ = &mut slot => panic!("the request holds the slot"),
            () = std::future::ready(()) => {}
        }
        ceiling.set(AgentPermissions::FULL);
        let calls = [("look", "ls", json!({}))];
        respond(stream, "text/event-stream", &calls_reply(None, &calls)).await;
        let slot = slot.await.unwrap();
        gate.acquired.notified().await;
        cancellation.cancel();
        slot
    };
    let (outcome, slot) = tokio::time::timeout(Duration::from_secs(10), async {
        tokio::join!(
            fixture
                .executor
                .execute(fixture.run.lease(), cancellation.clone()),
            script
        )
    })
    .await
    .unwrap();
    assert_eq!(
        outcome.unwrap(),
        TurnOutcome::Paused {
            reason: "turn cancelled while waiting for model admission".into()
        }
    );
    drop(slot);
    let patches = system_patches(&fixture);
    assert_eq!(section(patches.last().unwrap()), Some(None), "patched");

    let lease = resume(&fixture);
    let request = run_leased(&fixture, lease, async {
        let (stream, request) = model.next().await;
        say(stream, "Done.").await;
        request
    })
    .await;
    assert_eq!(roles(&request), ["user", "assistant", "tool"]);
    assert_eq!(
        messages(&request)[3]["content"],
        format!("blobs/\n{WIDENED}")
    );
    assert_eq!(system_patches(&fixture).len(), patches.len());
}

/// A note put at the end of the context before a pause is the one the
/// resumed turn sends: it is not put there again.
#[tokio::test]
async fn a_note_put_there_before_a_pause_is_sent_once_when_the_turn_resumes() {
    let mut model = ScriptedModel::start(true).await;
    // A chat that had every tool, now under settings without the shell.
    let mut fixture = Fixture::new(model.endpoint.clone());
    fixture.executor.permissions = Some(AgentPermissions::FULL);
    let ceiling = Ceiling::install(&mut fixture, AgentPermissions::FULL);
    let cancellation = Cancellation::new();
    let script = async {
        let (stream, counted) = model.next().await;
        assert!(is_count(&counted));
        count(stream).await;
        let (stream, _) = model.next().await;
        ceiling.set(NO_SHELL);
        let calls = [("look", "ls", json!({}))];
        respond(stream, "text/event-stream", &calls_reply(None, &calls)).await;
        // The note is in the context while the next request is counted.
        let (_stream, counted) = model.next().await;
        assert!(is_count(&counted));
        let last = messages(&counted).last().unwrap();
        assert!(last["content"].to_string().contains(NARROWED), "{last}");
        cancellation.cancel();
    };
    let (outcome, ()) = tokio::time::timeout(Duration::from_secs(10), async {
        tokio::join!(
            fixture
                .executor
                .execute(fixture.run.lease(), cancellation.clone()),
            script
        )
    })
    .await
    .unwrap();
    assert!(
        matches!(outcome.unwrap(), TurnOutcome::Paused { .. }),
        "paused while counting"
    );

    let lease = resume(&fixture);
    let request = run_leased(&fixture, lease, async {
        let (stream, counted) = model.next().await;
        assert!(is_count(&counted));
        count(stream).await;
        let (stream, request) = model.next().await;
        say(stream, "Done.").await;
        request
    })
    .await;
    assert!(!tool_names(&request).contains("bash"));
    let last = messages(&request).last().unwrap();
    assert_eq!(last["role"], "tool");
    assert_eq!(
        last["content"].as_str().unwrap().matches(NARROWED).count(),
        1,
        "{last}"
    );
    let (notes, edits) = notes_and_edits(&fixture);
    assert!(notes.is_empty());
    assert_eq!(edits.len(), 1);
}
