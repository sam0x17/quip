//! A change to the agent permissions in settings reaches the next model
//! request of a running turn, goal or child, including one queued for the
//! only inference slot while another chat uses it. So does an MCP server or
//! extension enabled while a root chat runs, and one disabled stops before
//! the turn ends. A turn without file access keeps the skills its chat
//! loaded.
use super::*;
use quip_runtime::{
    CredentialMode, ExecutionSettings, ExternalQwenSettings, Settings, SettingsStore,
    settings::{ExtensionSettings, McpServerSettings},
};

pub(super) const NO_SHELL: AgentPermissions = AgentPermissions {
    shell: false,
    ..AgentPermissions::FULL
};

pub(super) fn saved(
    fixture: &Fixture,
    endpoint: String,
    permissions: AgentPermissions,
) -> SettingsStore {
    let store = SettingsStore::open(&fixture.paths.config).unwrap();
    store
        .initialize(Settings {
            execution: ExecutionSettings::ExternalQwen(ExternalQwenSettings {
                model: "fixture-qwen".into(),
                endpoint,
                context_tokens: 65_536,
                output_tokens: 4096,
                ..ExternalQwenSettings::default()
            }),
            agents: AgentSettings {
                permissions,
                ..AgentSettings::default()
            },
            ..Settings::default()
        })
        .unwrap();
    store
}

pub(super) async fn start(fixture: &Fixture, store: &SettingsStore) -> (Daemon, Client) {
    let settings = store.load().unwrap().settings;
    let config = settings
        // The fake model calls only file tools, so the helper never runs.
        .execution_config(std::env::current_exe().unwrap(), CredentialMode::Foreground)
        .unwrap()
        .unwrap();
    assert_eq!(config.inference_slots, 1);
    fixture.start_config(Some(config)).await
}

/// The write `/settings` makes for an agents-only save.
pub(super) fn set_permissions(store: &SettingsStore, permissions: AgentPermissions) {
    let snapshot = store.load().unwrap();
    let mut settings = snapshot.settings;
    settings.agents.permissions = permissions;
    store.update(&snapshot.stamp, settings).unwrap();
}

pub(super) fn advertised(request: &Value, name: &str) -> bool {
    request["tools"]
        .as_array()
        .unwrap()
        .iter()
        .any(|tool| tool["function"]["name"] == name)
}

pub(super) async fn say(stream: &mut TcpStream, text: &str) {
    reply(
        stream,
        &(delta(json!({"content": text}), json!("stop")) + "data: [DONE]\n\n"),
    )
    .await;
}

pub(super) async fn begin(client: &mut Client, session: &Session) -> Run {
    receipt_run(&command(
        ask(
            client,
            ClientAction::StartTurn(Box::new(prompt(session, 0))),
        )
        .await,
    ))
}

/// Starts a turn with its own prompt, so its requests can be told apart.
async fn begin_with(client: &mut Client, session: &Session, text: &str) -> Run {
    let request = CommandRequest::new(Command::BeginTurn {
        id: RunId::new(),
        session_id: session.id,
        branch_id: session.active_branch,
        expected_revision: 0,
        user_node_id: NodeId::new(),
        message: Message::text(Role::User, text),
        supersede: None,
    });
    receipt_run(&command(
        ask(client, ClientAction::StartTurn(Box::new(request))).await,
    ))
}

/// Wait until a run's request is queued for inference, after the turn last
/// sampled its permissions at its loop top.
pub(super) async fn queued_for_model(client: &mut Client, run_id: RunId) {
    bounded(async {
        loop {
            if let ServerResult::TurnPreview(Some(preview)) = ask(
                client,
                ClientAction::GetTurnPreview {
                    run_id,
                    after: None,
                },
            )
            .await
                && preview.phase == TurnPhase::WaitingForModel
            {
                break;
            }
            sleep(Duration::from_millis(20)).await;
        }
    })
    .await;
}

pub(super) fn system_patches(nodes: &[ConversationNode]) -> Vec<&SystemPatch> {
    nodes
        .iter()
        .filter_map(|node| match &node.payload {
            NodePayload::SystemPatch(patch) => Some(patch),
            _ => None,
        })
        .collect()
}

/// The section a restricted root chat's system prompt carries under
/// research settings.
pub(super) const RESEARCH_SECTION: &str = "Agent permissions now: reading files and sub-agents. \
     Off: file writes and shell commands (Quip settings). MCP and extension tools need full \
     permissions. Tools that are off are not in your tool list. The user can change Quip settings \
     at any time, and a change applies at your next request. If you need something that is off, \
     say so. Sub-agents you start without a permissions argument get your permissions and follow \
     the same settings.";

/// What the section of a goal attempt adds under research settings.
pub(super) const RESEARCH_NEEDS: &str = " In this goal, if the work needs something that is \
     off in Quip settings, end your message with a quip-goal block that names it by key \
     (file_write for file writes and shell for shell commands), for example \
     {\"revision\":1,\"needs\":[\"file_write\"]}. The goal then waits until the user turns it \
     on.";

/// The text `patch` gives the permissions section: `None` leaves it as it
/// was, `Some(None)` removes it.
pub(super) fn permissions_section(patch: &SystemPatch) -> Option<Option<&str>> {
    patch
        .sections
        .iter()
        .find(|(name, _)| name == "agent_permissions")
        .map(|(_, text)| text.as_ref().map(|text| text.as_inline().unwrap()))
}

/// The first patch described research settings, and the last widened the
/// tools to full access and removed that section, and nothing else changed.
pub(super) fn assert_widened(patches: &[&SystemPatch]) {
    assert_widened_from(patches, RESEARCH_SECTION);
}

/// [`assert_widened`] for a first patch whose section is `section`.
fn assert_widened_from(patches: &[&SystemPatch], section: &str) {
    let [first, widening] = patches else {
        panic!("expected the first patch and one widening: {patches:?}");
    };
    assert_eq!(permissions_section(first), Some(Some(section)));
    let added: Vec<_> = widening
        .tools_added
        .iter()
        .map(|tool| tool.name.as_str())
        .collect();
    for name in ["write", "edit", "bash"] {
        assert!(added.contains(&name), "{added:?}");
    }
    assert!(widening.tools_removed.is_empty());
    assert_eq!(
        widening.sections,
        [("agent_permissions".to_owned(), None)],
        "full access needs no section"
    );
    assert!(widening.text.is_none());
}

/// A regression guard for checks that predate the re-check before each
/// request: the tool dispatch check and the turn loop's own patch.
#[tokio::test]
async fn a_widening_between_requests_runs_a_prepared_write_and_offers_write_next() {
    let fixture = Fixture::new();
    let (listener, endpoint) = listener().await;
    let store = saved(&fixture, endpoint, AgentPermissions::RESEARCH);
    let (daemon, mut client) = start(&fixture, &store).await;
    let session = fixture.session(&mut client).await;
    let run = begin(&mut client, &session).await;
    let (mut call, first) = request(&listener).await;
    assert!(!advertised(&first, "write"));
    set_permissions(&store, AgentPermissions::FULL);
    // The model prepared this call before the change.
    reply(
        &mut call,
        &tool(
            "prepared-write",
            "write",
            json!({"path":"output.txt","content":"written after the grant\n"}),
        ),
    )
    .await;
    let (mut call, second) = request(&listener).await;
    assert!(advertised(&second, "write") && advertised(&second, "bash"));
    assert_eq!(
        fs::read_to_string(fixture.cwd.join("output.txt")).unwrap(),
        "written after the grant\n"
    );
    let tools = invocations(&mut client, run.id).await;
    assert_eq!(tools.len(), 1);
    assert_eq!(tools[0].state, ToolState::Settled);
    assert!(!tools[0].outcome.as_ref().unwrap().is_error);
    say(&mut call, "Saved.").await;
    assert_eq!(
        finished_run(&mut client, run.id).await.state,
        RunState::Completed
    );
    daemon.stop().await;
}

#[tokio::test]
async fn a_widening_while_queued_behind_another_chat_reaches_its_first_request() {
    let fixture = Fixture::new();
    let (listener, endpoint) = listener().await;
    let store = saved(&fixture, endpoint, AgentPermissions::RESEARCH);
    let (daemon, mut client) = start(&fixture, &store).await;
    let busy = fixture.session(&mut client).await;
    let queued = fixture.session(&mut client).await;
    let busy_run = begin(&mut client, &busy).await;
    // The other chat's request holds the only inference slot.
    let (mut busy_call, _) = request(&listener).await;
    let run = begin(&mut client, &queued).await;
    queued_for_model(&mut client, run.id).await;
    set_permissions(&store, AgentPermissions::FULL);
    say(&mut busy_call, "Done.").await;

    let (mut call, first) = request(&listener).await;
    assert!(advertised(&first, "write") && advertised(&first, "bash"));
    assert_widened(&system_patches(
        &history(&mut client, queued.active_branch).await,
    ));
    reply(
        &mut call,
        &tool(
            "granted-write",
            "write",
            json!({"path":"output.txt","content":"written in the same turn\n"}),
        ),
    )
    .await;
    let (mut call, _) = request(&listener).await;
    say(&mut call, "Saved.").await;
    assert_eq!(
        finished_run(&mut client, run.id).await.state,
        RunState::Completed
    );
    assert_eq!(
        finished_run(&mut client, busy_run.id).await.state,
        RunState::Completed
    );
    assert_eq!(
        fs::read_to_string(fixture.cwd.join("output.txt")).unwrap(),
        "written in the same turn\n"
    );
    daemon.stop().await;
}

#[tokio::test]
async fn a_widening_while_a_goal_attempt_is_queued_reaches_its_first_request() {
    let fixture = Fixture::new();
    let (listener, endpoint) = listener().await;
    let store = saved(&fixture, endpoint, AgentPermissions::RESEARCH);
    let (daemon, mut client) = start(&fixture, &store).await;
    let busy = fixture.session(&mut client).await;
    let session = fixture.session(&mut client).await;
    let busy_run = begin(&mut client, &busy).await;
    let (mut busy_call, _) = request(&listener).await;

    let objective = "Write summary.txt with a one-line summary.";
    let create = GoalRequest {
        id: CommandId::new(),
        session_id: session.id,
        command: GoalUserCommand::Create {
            spec: GoalSpec {
                objective: objective.into(),
                criteria: vec!["summary.txt exists".into()],
            },
        },
    };
    let goal = GoalId(create.id.0);
    let ServerResult::GoalCommand(_) =
        ask(&mut client, ClientAction::GoalCommand(Box::new(create))).await
    else {
        panic!("expected goal receipt");
    };
    let attempt = bounded(async {
        loop {
            let ServerResult::Goal(Some(view)) = ask(
                &mut client,
                ClientAction::GetGoal {
                    session_id: session.id,
                    goal_id: Some(goal),
                },
            )
            .await
            else {
                panic!("expected goal view");
            };
            if let Some(attempt) = view.record.checkpoint.attempt {
                break attempt.lease.run_id;
            }
            sleep(Duration::from_millis(10)).await;
        }
    })
    .await;
    queued_for_model(&mut client, attempt).await;
    set_permissions(&store, AgentPermissions::FULL);
    say(&mut busy_call, "Done.").await;

    let (mut call, first) = request(&listener).await;
    assert!(first.to_string().contains(objective));
    assert!(advertised(&first, "write"));
    // A goal attempt is also told how to report what the settings turned off.
    assert_widened_from(
        &system_patches(&history(&mut client, session.active_branch).await),
        &format!("{RESEARCH_SECTION}{RESEARCH_NEEDS}"),
    );
    reply(
        &mut call,
        &tool(
            "goal-write",
            "write",
            json!({"path":"summary.txt","content":"One line.\n"}),
        ),
    )
    .await;
    let (mut call, second) = request(&listener).await;
    assert!(advertised(&second, "write"));
    assert_eq!(
        fs::read_to_string(fixture.cwd.join("summary.txt")).unwrap(),
        "One line.\n"
    );
    let tools = invocations(&mut client, attempt).await;
    assert_eq!(tools.len(), 1);
    assert!(!tools[0].outcome.as_ref().unwrap().is_error);
    say(&mut call, "Wrote summary.txt.").await;
    finished_run(&mut client, attempt).await;
    assert_eq!(
        finished_run(&mut client, busy_run.id).await.state,
        RunState::Completed
    );
    daemon.stop().await;
}

/// A child started while the settings deny the shell stores only its
/// parent's cap, as does the grandchild it starts, so the user's widening
/// reaches the child's running turn and the grandchild's first request.
#[tokio::test]
async fn a_widening_reaches_children_started_under_narrower_settings() {
    const GRANDCHILD: &str = "Run the fixture checks again.";
    let fixture = Fixture::new();
    let (listener, endpoint) = listener().await;
    let store = saved(&fixture, endpoint, NO_SHELL);
    let (daemon, mut client) = start(&fixture, &store).await;
    let parent = fixture.session(&mut client).await;
    let spawn = AgentControlRequest {
        id: CommandId::new(),
        session_id: parent.id,
        command: AgentUserCommand::Spawn(Box::new(AgentSpawnArgs {
            context: None,
            objective: "Run the fixture checks.".into(),
            model: None,
            name: None,
            permissions: None,
            workspace: Some(AgentWorkspaceChoice::Shared),
        })),
    };
    let ServerResult::AgentCommand(receipt) =
        ask(&mut client, ClientAction::AgentCommand(Box::new(spawn))).await
    else {
        panic!("expected a spawn receipt");
    };
    let AgentCommandResult::Agent(child) = receipt.result else {
        panic!("expected a child");
    };
    assert_eq!(child.permissions, AgentPermissions::FULL);
    let (mut call, first) = request(&listener).await;
    assert!(advertised(&first, "write") && !advertised(&first, "bash"));
    reply(
        &mut call,
        &tool(
            "grandchild",
            "agent_spawn",
            json!({"objective": GRANDCHILD, "workspace": "shared"}),
        ),
    )
    .await;
    let (mut call, second) = request(&listener).await;
    assert!(!advertised(&second, "bash"));
    let ServerResult::Agents(grandchildren) = ask(
        &mut client,
        ClientAction::ListAgents {
            parent_id: child.id,
            after: None,
            limit: 10,
        },
    )
    .await
    else {
        panic!("expected the child's children");
    };
    let [grandchild] = grandchildren.as_slice() else {
        panic!("expected one grandchild: {grandchildren:?}");
    };
    assert_eq!(grandchild.permissions, AgentPermissions::FULL);

    set_permissions(&store, AgentPermissions::FULL);
    reply(&mut call, &tool("look", "ls", json!({}))).await;
    let (mut call, third) = request(&listener).await;
    assert!(advertised(&third, "bash"), "the child's running turn");
    say(&mut call, "Checked.").await;
    // Both write the shared directory, so the grandchild runs after it.
    let (_call, fourth) = request(&listener).await;
    assert!(fourth.to_string().contains(GRANDCHILD));
    assert!(
        advertised(&fourth, "bash"),
        "the grandchild's first request"
    );
    daemon.stop().await;
}

/// Starts the next turn of a chat with the fixture prompt.
pub(super) async fn follow_up(client: &mut Client, session: &Session) -> Run {
    let ServerResult::Branch(branch) = ask(
        client,
        ClientAction::GetBranch {
            branch_id: session.active_branch,
        },
    )
    .await
    else {
        panic!("expected the active branch");
    };
    receipt_run(&command(
        ask(
            client,
            ClientAction::StartTurn(Box::new(prompt(session, branch.context_revision))),
        )
        .await,
    ))
}

/// A turn whose settings allow no file reads keeps the skill the chat
/// loaded, even after its file changed, instead of marking it unavailable
/// for good. Once files are readable again, the next turn's request carries
/// the revised body.
#[tokio::test]
async fn a_turn_without_file_access_keeps_a_loaded_skill_until_files_are_readable() {
    let fixture = Fixture::new();
    let (listener, endpoint) = listener().await;
    let store = saved(&fixture, endpoint, AgentPermissions::FULL);
    let home = fixture._directory.path().join("skill home");
    let skill = home.join(".codex/skills/fix-slop/SKILL.md");
    let source = |body: &str| {
        format!("---\nname: fix-slop\ndescription: Improve technical prose.\n---\n{body}\n")
    };
    fs::create_dir_all(skill.parent().unwrap()).unwrap();
    fs::write(&skill, source("ORIGINAL_SKILL_BODY")).unwrap();
    let (daemon, mut client) = start(&fixture, &store).await;
    let session = fixture
        .session_with_environment(
            &mut client,
            vec![
                (OsString::from("HOME"), home.into_os_string()),
                (OsString::from("SHELL"), OsString::from("/bin/sh")),
            ],
        )
        .await;
    let run = begin(&mut client, &session).await;
    let (mut call, first) = request(&listener).await;
    assert!(advertised(&first, "load_skill"));
    reply(
        &mut call,
        &tool("skill", "load_skill", json!({"name": "fix-slop"})),
    )
    .await;
    let (mut call, loaded) = request(&listener).await;
    assert!(
        loaded["messages"]
            .to_string()
            .contains("ORIGINAL_SKILL_BODY")
    );
    say(&mut call, "Loaded.").await;
    assert_eq!(
        finished_run(&mut client, run.id).await.state,
        RunState::Completed
    );

    set_permissions(
        &store,
        AgentPermissions {
            files: AgentFileAccess::None,
            shell: false,
            ..AgentPermissions::FULL
        },
    );
    fs::write(&skill, source("REVISED_SKILL_BODY")).unwrap();
    let run = follow_up(&mut client, &session).await;
    let (mut call, without) = request(&listener).await;
    assert!(!advertised(&without, "load_skill") && !advertised(&without, "read"));
    let context = without["messages"].to_string();
    assert!(context.contains("ORIGINAL_SKILL_BODY"), "{context}");
    assert!(!context.contains("REVISED_SKILL_BODY"));
    assert!(!context.contains("unavailable for this turn"));
    say(&mut call, "Kept.").await;
    assert_eq!(
        finished_run(&mut client, run.id).await.state,
        RunState::Completed
    );
    let edits = |nodes: &[ConversationNode]| {
        nodes
            .iter()
            .filter(|node| matches!(node.payload, NodePayload::ContextEdit { .. }))
            .count()
    };
    assert_eq!(edits(&history(&mut client, session.active_branch).await), 0);

    set_permissions(&store, AgentPermissions::RESEARCH);
    let run = follow_up(&mut client, &session).await;
    let (mut call, readable) = request(&listener).await;
    assert!(advertised(&readable, "load_skill"));
    let context = readable["messages"].to_string();
    assert!(context.contains("REVISED_SKILL_BODY"), "{context}");
    assert!(!context.contains("ORIGINAL_SKILL_BODY"));
    say(&mut call, "Refreshed.").await;
    assert_eq!(
        finished_run(&mut client, run.id).await.state,
        RunState::Completed
    );
    assert_eq!(edits(&history(&mut client, session.active_branch).await), 1);
    daemon.stop().await;
}

pub(super) const NOTE_TOOL: &str = "mcp__notes__write_note";
const ECHO_TOOL: &str = "ext__fake__echo";

/// An MCP server with one tool that writes its PID to `server-pid`. Started
/// for the chat labelled `queued`, it creates `queued-started` and answers
/// only once `queued-go` exists, or after 5 s, so a failed test leaves no
/// process behind.
const SERVER: &str = r#"
echo $$ > server-pid
while IFS= read -r line; do
    field=${line#*\"id\":}
    id=${field%%[!0-9]*}
    case "$line" in
      *'"method":"initialize"'*)
        if test "$QUIP_MCP_LABEL" = queued; then
            : > queued-started
            waited=0
            while test ! -e queued-go && test "$waited" -lt 500; do
                /bin/sleep 0.01
                waited=$((waited + 1))
            done
        fi
        printf '{"jsonrpc":"2.0","id":%s,"result":{"protocolVersion":"2025-11-25","capabilities":{"tools":{}},"serverInfo":{"name":"notes","version":"1"}}}\n' "$id";;
      *'"method":"tools/list"'*)
        printf '{"jsonrpc":"2.0","id":%s,"result":{"tools":[{"name":"write_note","inputSchema":{"type":"object"}}]}}\n' "$id";;
    esac
done
"#;

/// An extension with one tool that speaks just enough of the wire format
/// and writes its PID to `extension-pid`.
const EXTENSION: &str = r#"
echo $$ > extension-pid
while IFS= read -r line; do
    field=${line#*\"id\":}
    id=${field%%[!0-9]*}
    case "$line" in
      *'"type":"hello"'*)
        printf '%s\n' '{"type":"hello","protocol":1,"extension":{"name":"fake","version":"1"},"capabilities":["tools","commands"]}';;
      *'"type":"describe"'*)
        printf '{"type":"manifest","id":%s,"manifest":{"tools":[{"name":"echo","description":"Echo","parameters":{"type":"object"}}],"commands":[]}}\n' "$id";;
      *'"type":"shutdown"'*)
        exit 0;;
    esac
done
"#;

/// Configures the `notes` MCP server and the `fake` extension, both
/// disabled, as `/settings` leaves them until the user turns them on.
pub(super) fn configure_external_tools(fixture: &Fixture, store: &SettingsStore) {
    let snapshot = store.load().unwrap();
    let mut settings = snapshot.settings;
    settings.mcp.servers.insert(
        "notes".into(),
        McpServerSettings::Stdio {
            enabled: false,
            executable: "/bin/sh".into(),
            args: vec!["-c".into(), SERVER.into()],
            cwd: fixture.cwd.clone(),
            inherit_environment: Some(vec!["QUIP_MCP_LABEL".into()]),
            connection_scope: Default::default(),
        },
    );
    let mut extension = ExtensionSettings::new("/bin/sh");
    extension.args = vec!["-c".into(), EXTENSION.into()];
    settings.extensions.insert("fake", extension);
    store.update(&snapshot.stamp, settings).unwrap();
}

/// Turns the MCP server and the extension on or off.
pub(super) fn switch_external_tools(store: &SettingsStore, mcp: bool, extension: bool) {
    let snapshot = store.load().unwrap();
    let mut settings = snapshot.settings;
    settings
        .mcp
        .servers
        .get_mut("notes")
        .unwrap()
        .set_enabled(mcp);
    settings.extensions.0.get_mut("fake").unwrap().enabled = extension;
    store.update(&snapshot.stamp, settings).unwrap();
}

/// Whether the process whose PID the fixture wrote to `file` still runs.
/// The shell's own `kill` asks, since not every system has `/bin/kill`.
fn running(fixture: &Fixture, file: &str) -> bool {
    let pid = fs::read_to_string(fixture.cwd.join(file)).unwrap();
    std::process::Command::new("/bin/sh")
        .args(["-c", "kill -0 \"$1\"", "sh", pid.trim()])
        .stderr(std::process::Stdio::null())
        .status()
        .unwrap()
        .success()
}

async fn labelled(fixture: &Fixture, client: &mut Client, label: &str) -> Session {
    fixture
        .session_with_environment(
            client,
            vec![
                ("SHELL".into(), "/bin/sh".into()),
                ("PATH".into(), "/usr/bin:/bin".into()),
                ("QUIP_MCP_LABEL".into(), label.into()),
            ],
        )
        .await
}

/// A root chat that started with nothing enabled still has MCP and
/// extension adapters, so a server or extension turned on during its turn
/// is offered from its next request.
#[tokio::test]
async fn an_mcp_server_and_an_extension_enabled_mid_turn_reach_the_next_request() {
    let fixture = Fixture::new();
    let (listener, endpoint) = listener().await;
    let store = saved(&fixture, endpoint, AgentPermissions::FULL);
    configure_external_tools(&fixture, &store);
    let (daemon, mut client) = start(&fixture, &store).await;
    let session = fixture.session(&mut client).await;
    let run = begin(&mut client, &session).await;
    let (mut call, first) = request(&listener).await;
    assert!(!advertised(&first, NOTE_TOOL) && !advertised(&first, ECHO_TOOL));
    switch_external_tools(&store, true, true);
    reply(&mut call, &tool("look", "ls", json!({}))).await;
    let (mut call, second) = request(&listener).await;
    assert!(advertised(&second, NOTE_TOOL), "{second}");
    assert!(advertised(&second, ECHO_TOOL), "{second}");
    say(&mut call, "Done.").await;
    assert_eq!(
        finished_run(&mut client, run.id).await.state,
        RunState::Completed
    );
    daemon.stop().await;
}

/// A narrowing in the middle of a turn drops an MCP server's tools from the
/// next request and leaves its connection open, and full access in the same
/// turn offers them again from the request after, served by the same server
/// process.
#[tokio::test]
async fn a_narrowing_mid_turn_drops_mcp_tools_and_full_access_offers_them_again() {
    let fixture = Fixture::new();
    let (listener, endpoint) = listener().await;
    let store = saved(&fixture, endpoint, AgentPermissions::FULL);
    configure_external_tools(&fixture, &store);
    switch_external_tools(&store, true, false);
    let (daemon, mut client) = start(&fixture, &store).await;
    let session = fixture.session(&mut client).await;
    let run = begin(&mut client, &session).await;
    let (mut call, first) = request(&listener).await;
    assert!(advertised(&first, NOTE_TOOL), "{first}");
    let server = fs::read_to_string(fixture.cwd.join("server-pid")).unwrap();

    set_permissions(&store, NO_SHELL);
    reply(&mut call, &tool("look", "ls", json!({}))).await;
    let (mut call, second) = request(&listener).await;
    assert!(!advertised(&second, NOTE_TOOL), "{second}");
    assert!(advertised(&second, "write"), "{second}");
    assert!(
        running(&fixture, "server-pid"),
        "the narrowing leaves the connection open"
    );

    set_permissions(&store, AgentPermissions::FULL);
    reply(&mut call, &tool("look-again", "ls", json!({}))).await;
    let (mut call, third) = request(&listener).await;
    assert!(advertised(&third, NOTE_TOOL), "{third}");
    assert_eq!(
        fs::read_to_string(fixture.cwd.join("server-pid")).unwrap(),
        server,
        "the tools come back from the connection that stayed open"
    );
    assert!(running(&fixture, "server-pid"));
    say(&mut call, "Done.").await;
    assert_eq!(
        finished_run(&mut client, run.id).await.state,
        RunState::Completed
    );
    let removed_and_added: Vec<_> =
        system_patches(&history(&mut client, session.active_branch).await)
            .into_iter()
            .filter_map(|patch| {
                if patch.tools_removed.iter().any(|name| name == NOTE_TOOL) {
                    Some("removed")
                } else if patch.tools_added.iter().any(|tool| tool.name == NOTE_TOOL) {
                    Some("added")
                } else {
                    None
                }
            })
            .collect();
    assert_eq!(removed_and_added, ["added", "removed", "added"]);
    daemon.stop().await;
}

/// A server turned on while the request waits for the only inference slot
/// starts after the request has given the slot up: another chat's request
/// reaches the model while it starts. Its tool then reaches the request.
/// The queued chat's server holds its handshake until `queued-go`. MCP
/// discovery gives up after 3 s, so the other chat has that long to reach
/// the model; a queued chat that held the slot while it waited would keep
/// the other chat out for all of it.
#[tokio::test]
async fn an_mcp_server_enabled_while_queued_starts_without_the_slot_and_reaches_the_request() {
    const OTHER: &str = "List the notes.";
    const MCP_DISCOVERY_TIMEOUT: Duration = Duration::from_secs(3);
    let fixture = Fixture::new();
    let (listener, endpoint) = listener().await;
    let store = saved(&fixture, endpoint, AgentPermissions::FULL);
    configure_external_tools(&fixture, &store);
    let (daemon, mut client) = start(&fixture, &store).await;
    let busy = labelled(&fixture, &mut client, "busy").await;
    let queued = labelled(&fixture, &mut client, "queued").await;
    let other = labelled(&fixture, &mut client, "other").await;
    let busy_run = begin(&mut client, &busy).await;
    let (mut busy_call, _) = request(&listener).await;
    let run = begin(&mut client, &queued).await;
    queued_for_model(&mut client, run.id).await;
    switch_external_tools(&store, true, false);
    let released = std::time::Instant::now();
    say(&mut busy_call, "Done.").await;

    let started = fixture.cwd.join("queued-started");
    bounded(async {
        while !started.exists() {
            sleep(Duration::from_millis(10)).await;
        }
    })
    .await;
    let other_run = begin_with(&mut client, &other, OTHER).await;
    let (mut other_call, other_first) = request(&listener).await;
    assert!(
        other_first.to_string().contains(OTHER),
        "the other chat's request reaches the model while the queued chat's server starts: {other_first}"
    );
    assert!(
        released.elapsed() < MCP_DISCOVERY_TIMEOUT,
        "the queued chat held the slot while its server started"
    );
    assert!(advertised(&other_first, NOTE_TOOL), "{other_first}");
    fs::write(fixture.cwd.join("queued-go"), "").unwrap();
    say(&mut other_call, "Done.").await;

    let (mut call, first) = request(&listener).await;
    assert!(advertised(&first, NOTE_TOOL), "{first}");
    let patches = system_patches(&history(&mut client, queued.active_branch).await)
        .into_iter()
        .filter(|patch| patch.tools_added.iter().any(|tool| tool.name == NOTE_TOOL))
        .count();
    assert_eq!(patches, 1);
    say(&mut call, "Done.").await;
    for id in [run.id, busy_run.id, other_run.id] {
        assert_eq!(
            finished_run(&mut client, id).await.state,
            RunState::Completed
        );
    }
    daemon.stop().await;
}

/// A server or extension disabled while a turn waits for the model stops
/// within the daemon's reap tick, before the turn ends. The turn added its
/// chat to the tool table from its own task, with nothing else waking the
/// daemon.
async fn a_process_disabled_mid_turn_stops_before_the_turn_ends(extension: bool) {
    let (tool, pid) = if extension {
        (ECHO_TOOL, "extension-pid")
    } else {
        (NOTE_TOOL, "server-pid")
    };
    let fixture = Fixture::new();
    let (listener, endpoint) = listener().await;
    let store = saved(&fixture, endpoint, AgentPermissions::FULL);
    configure_external_tools(&fixture, &store);
    switch_external_tools(&store, !extension, extension);
    let (daemon, mut client) = start(&fixture, &store).await;
    let session = fixture.session(&mut client).await;
    let run = begin(&mut client, &session).await;
    let (mut call, first) = request(&listener).await;
    assert!(advertised(&first, tool), "{first}");
    assert!(running(&fixture, pid));
    switch_external_tools(&store, false, false);
    timeout(Duration::from_secs(5), async {
        while running(&fixture, pid) {
            sleep(Duration::from_millis(50)).await;
        }
    })
    .await
    .expect("the disabled process stops while the turn waits for the model");
    say(&mut call, "Done.").await;
    assert_eq!(
        finished_run(&mut client, run.id).await.state,
        RunState::Completed
    );
    daemon.stop().await;
}

#[tokio::test]
async fn an_mcp_server_disabled_mid_turn_stops_before_the_turn_ends() {
    a_process_disabled_mid_turn_stops_before_the_turn_ends(false).await;
}

#[tokio::test]
async fn an_extension_disabled_mid_turn_stops_before_the_turn_ends() {
    a_process_disabled_mid_turn_stops_before_the_turn_ends(true).await;
}
