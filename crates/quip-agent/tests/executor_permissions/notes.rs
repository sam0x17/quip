//! What the model is told about its agent permissions. A restricted chat's
//! system prompt says what they allow and what restricts the rest; under
//! full access the requests stay as they were, so telling costs a
//! full-access chat nothing.
use super::*;
use quip_agent::executor::{CoordinatedCall, CoordinatedFuture, CoordinatedTools};
use std::path::Path;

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
    let server = FakeServer::start(vec![answer("Done.")]).await;
    let mut fixture = Fixture::with_system(server.endpoint.clone(), false);
    configure(&mut fixture);
    let outcome = fixture
        .executor
        .execute(fixture.run.lease(), Cancellation::new())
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
                 {OFF_TOOLS}{SUB_AGENTS}"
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
