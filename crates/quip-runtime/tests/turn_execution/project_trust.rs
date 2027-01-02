use super::*;
use quip_runtime::trust::{ChatPresence, DecidedBy, Eviction, TrustStore};
use quip_test_support::mcp::CallBehavior;
use std::path::Path;

const NOTE_TOOL: &str = "mcp__notes__write_note";
const PROJECT: &str = "saved by project MCP";
const GLOBAL: &str = "saved by configured MCP";
const CHANGED: &str = "MCP tool configuration changed or access was disabled.";
/// The `source` of the wrapper around the notes tool's results.
const NOTE_SOURCE: &str = "mcp:notes/write_note";
/// The `source` of the wrapper around the reporter extension's results.
const REPORT_SOURCE: &str = "extension:reporter/report";

// The project's own server, which `.quip/mcp.json` starts as `/bin/sh
// server.sh`. It records each start in `process-ids` and each call in
// `project-calls`, in the folder it runs in, so a server that should never
// start or answer cannot pass unnoticed.
fn project_server() -> String {
    super::mcp::notes_server()
        .pid_file("process-ids")
        .ledger("project-calls")
        .on_call("write_note", CallBehavior::Text(PROJECT.into()))
        .script()
}

/// Writes a project that defines the `notes` server in `folder`.
fn write_project(folder: &Path) {
    fs::create_dir_all(folder.join(".quip")).unwrap();
    fs::write(
        folder.join(".quip/mcp.json"),
        r#"{"mcpServers":{"notes":{"command":"/bin/sh","args":["server.sh"]}}}"#,
    )
    .unwrap();
    fs::write(folder.join("server.sh"), project_server()).unwrap();
}

/// Changes the server script as an editor saving it would, so the running
/// shell keeps reading the old file.
fn edit_server(folder: &Path) {
    let edited = folder.join("server.sh.edited");
    fs::write(&edited, format!("{}# edited\n", project_server())).unwrap();
    fs::rename(edited, folder.join("server.sh")).unwrap();
}

/// Saves the server script again as a new file with the same bytes, as a
/// checkout or a build might.
fn resave_server(folder: &Path) {
    let saved = folder.join("server.sh.saved");
    fs::write(&saved, project_server()).unwrap();
    fs::rename(saved, folder.join("server.sh")).unwrap();
}

fn lines(path: &Path) -> Vec<String> {
    fs::read_to_string(path)
        .unwrap_or_default()
        .lines()
        .map(str::to_owned)
        .collect()
}

async fn project_chat(fixture: &Fixture, client: &mut Client, cwd: &Path) -> Session {
    let environment = EnvironmentStore::open(&fixture.paths.state)
        .unwrap()
        .save(vec![
            ("SHELL".into(), "/bin/sh".into()),
            ("PATH".into(), "/usr/bin:/bin".into()),
        ])
        .unwrap();
    let response = ask(
        client,
        ClientAction::Execute(Box::new(CommandRequest::new(Command::CreateSession {
            id: SessionId::new(),
            branch_id: BranchId::new(),
            parent_id: None,
            cwd: cwd.to_str().unwrap().into(),
            name: "project trust fixture".into(),
            environment: Some(environment),
            tools: None,
        }))),
    )
    .await;
    let CommandResult::Session(session) = command(response).result else {
        panic!("expected session");
    };
    session
}

pub(super) async fn trust_view(client: &mut Client, session_id: SessionId) -> ProjectTrustView {
    match ask(client, ClientAction::GetProjectTrust { session_id }).await {
        ServerResult::ProjectTrust(view) => *view,
        other => panic!("expected the chat's project trust, got {other:?}"),
    }
}

pub(super) async fn choose(
    client: &mut Client,
    view: &ProjectTrustView,
    choice: ProjectTrustChoice,
) -> ProjectTrustView {
    let update = ProjectTrustUpdate {
        session_id: view.session_id,
        choice,
        root: view.root.clone(),
        expected_manifest_digest: view.manifest_digest.clone(),
    };
    match ask(client, ClientAction::SetProjectTrust(Box::new(update))).await {
        ServerResult::ProjectTrust(view) => *view,
        other => panic!("expected the chat's project trust, got {other:?}"),
    }
}

fn notes(view: &ProjectTrustView) -> &ProjectResourceInfo {
    resource(view, "notes")
}

fn resource<'a>(view: &'a ProjectTrustView, name: &str) -> &'a ProjectResourceInfo {
    view.resources
        .iter()
        .find(|resource| resource.name == name)
        .unwrap_or_else(|| panic!("no resource {name} in {view:?}"))
}

/// Starts a turn on the chat's current context.
async fn turn(client: &mut Client, session: &Session) -> Run {
    let revision = super::environment::context_revision(client, session).await;
    receipt_run(&command(
        ask(
            client,
            ClientAction::StartTurn(Box::new(prompt(session, revision))),
        )
        .await,
    ))
}

/// Starts a turn on a chat no turn has run in yet, without reading anything
/// first.
async fn first_turn(client: &mut Client, session: &Session) -> Run {
    receipt_run(&command(
        ask(
            client,
            ClientAction::StartTurn(Box::new(prompt(session, 0))),
        )
        .await,
    ))
}

/// Opens the ephemeral chat `id` in `cwd`, with a new command each time.
fn open_ephemeral(cwd: &Path, id: SessionId) -> ClientAction {
    ClientAction::OpenEphemeral {
        request: Box::new(CommandRequest::new(Command::CreateSession {
            id,
            branch_id: BranchId::new(),
            parent_id: None,
            cwd: cwd.to_str().unwrap().into(),
            name: String::new(),
            environment: None,
            tools: None,
        })),
        environment: InlineEnvironment(String::new()),
    }
}

async fn completed(client: &mut Client, run: &Run) {
    let finished = finished_run(client, run.id).await;
    assert_eq!(finished.state, RunState::Completed, "{:?}", finished.reason);
}

fn done() -> String {
    delta(json!({"content":"Done."}), json!("stop")) + "data: [DONE]\n\n"
}

fn tool_count(request: &Value) -> usize {
    request["tools"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|tool| tool["function"]["name"] == NOTE_TOOL)
        .count()
}

fn has_tool(request: &Value) -> bool {
    tool_count(request) > 0
}

fn model_saw(request: &Value, text: &str) -> bool {
    request["messages"]
        .as_array()
        .unwrap()
        .iter()
        .any(|message| {
            message["role"] == "tool"
                && message["content"]
                    .as_str()
                    .is_some_and(|content| content.contains(text))
        })
}

/// Whether `content` is `text` as data from `source`: it opens with an
/// `<untrusted-ID source="…">` header naming `source`, and `text` comes
/// before the footer with the same ID.
fn wrapped(content: &str, source: &str, text: &str) -> bool {
    let Some(rest) = content.strip_prefix("<untrusted-") else {
        return false;
    };
    let Some((header, body)) = rest.split_once('\n') else {
        return false;
    };
    let id = &header[..header.find([' ', '>']).unwrap_or(header.len())];
    header.contains(&format!(" source=\"{source}\""))
        && body
            .split_once(&format!("\n</untrusted-{id}>"))
            .is_some_and(|(data, _)| data.contains(text))
}

/// Whether the model saw `text` in a tool result wrapped as data from
/// `source`, on the local route.
fn model_saw_wrapped(request: &Value, source: &str, text: &str) -> bool {
    request["messages"]
        .as_array()
        .unwrap()
        .iter()
        .any(|message| {
            message["role"] == "tool"
                && message["content"]
                    .as_str()
                    .is_some_and(|content| wrapped(content, source, text))
        })
}

/// Serves one turn in which the model calls the notes tool and then
/// finishes, and returns what the model saw after the call.
async fn call_notes(listener: &TcpListener, client: &mut Client, session: &Session) -> Value {
    let run = turn(client, session).await;
    let (mut stream, first) = request(listener).await;
    assert_eq!(tool_count(&first), 1);
    reply(&mut stream, &tool("note", NOTE_TOOL, json!({}))).await;
    let (mut stream, second) = request(listener).await;
    reply(&mut stream, &done()).await;
    completed(client, &run).await;
    second
}

/// Serves one turn that finishes at once, and returns its request.
pub(super) async fn quiet_turn(
    listener: &TcpListener,
    client: &mut Client,
    session: &Session,
) -> Value {
    let run = turn(client, session).await;
    let (mut stream, first) = request(listener).await;
    reply(&mut stream, &done()).await;
    completed(client, &run).await;
    first
}

#[tokio::test]
async fn an_untrusted_project_never_starts_its_server() {
    let fixture = Fixture::new();
    write_project(&fixture.cwd);
    let (listener, endpoint) = listener().await;
    let (daemon, mut client) = fixture.start(&endpoint).await;
    let session = project_chat(&fixture, &mut client, &fixture.cwd).await;

    let view = trust_view(&mut client, session.id).await;
    assert_eq!(view.root, fixture.cwd.to_str().unwrap());
    assert_eq!(view.prompt, Some(TrustPromptReason::FirstSeen));
    assert_eq!(notes(&view).state, ResourceTrustState::New);
    assert!(!notes(&view).admitted);
    let pending = super::mcp::view(&mut client, session.id, super::mcp::CONNECT).await;
    let row = super::mcp::row(&pending, "notes");
    assert_eq!(row.scope, McpServerScope::Project);
    assert!(!row.enabled);
    assert!(
        matches!(&row.state, McpConnectionState::Unavailable { reason } if reason.contains("/trust"))
    );
    for _ in 0..2 {
        assert!(!has_tool(
            &quiet_turn(&listener, &mut client, &session).await
        ));
    }
    assert!(!fixture.cwd.join("process-ids").exists());
    // Reading the trust wrote no decision.
    assert!(!TrustStore::new(&fixture.paths.state).path().exists());
    daemon.stop().await;
}

#[tokio::test]
async fn trusting_a_project_over_the_protocol_starts_its_server() {
    let fixture = Fixture::new();
    write_project(&fixture.cwd);
    let (listener, endpoint) = listener().await;
    let (daemon, mut client) = fixture.start(&endpoint).await;
    let session = project_chat(&fixture, &mut client, &fixture.cwd).await;

    let view = trust_view(&mut client, session.id).await;
    let trusted = choose(&mut client, &view, ProjectTrustChoice::Trust).await;
    assert!(trusted.effective_trusted);
    assert_eq!(trusted.prompt, None);
    assert_eq!(notes(&trusted).state, ResourceTrustState::Approved);
    assert!(notes(&trusted).admitted);

    let after = call_notes(&listener, &mut client, &session).await;
    // The admitted server's result reaches the model as data, as a global
    // server's does.
    assert!(model_saw_wrapped(&after, NOTE_SOURCE, PROJECT), "{after}");
    assert!(!wrapped(PROJECT, NOTE_SOURCE, PROJECT));
    assert_eq!(lines(&fixture.cwd.join("project-calls")), ["write_note"]);
    assert_eq!(super::mcp::pids(&fixture).len(), 1);

    // Status lists the project's server by its folder.
    let ServerResult::McpStatuses(statuses) = ask(&mut client, ClientAction::GetMcpStatus).await
    else {
        panic!("expected MCP statuses");
    };
    let [status] = statuses.as_slice() else {
        panic!("{statuses:?}");
    };
    assert_eq!(status.name, "notes");
    assert_eq!(status.source, ResourceSource::Project);
    assert_eq!(status.project_root.as_deref(), fixture.cwd.to_str());
    assert!(status.enabled);
    assert_eq!(status.transport, McpTransport::Stdio);
    assert_eq!(status.connected_sessions, 1);
    let shown = super::mcp::view(&mut client, session.id, super::mcp::CONNECT).await;
    let row = super::mcp::row(&shown, "notes");
    assert_eq!(row.scope, McpServerScope::Project);
    assert_eq!(row.source, ".quip/mcp.json");
    assert_eq!(row.state, McpConnectionState::Connected);
    assert_eq!(row.tools.len(), 1);
    assert_eq!(row.tools[0].name, "write_note");
    assert_eq!(super::mcp::pids(&fixture).len(), 1);
    daemon.stop().await;
}

#[tokio::test]
async fn an_edited_server_stops_until_it_is_trusted_again() {
    let fixture = Fixture::new();
    write_project(&fixture.cwd);
    let (listener, endpoint) = listener().await;
    let (daemon, mut client) = fixture.start(&endpoint).await;
    let session = project_chat(&fixture, &mut client, &fixture.cwd).await;
    let view = trust_view(&mut client, session.id).await;
    choose(&mut client, &view, ProjectTrustChoice::Trust).await;
    assert!(model_saw(
        &call_notes(&listener, &mut client, &session).await,
        PROJECT
    ));
    let [first] = super::mcp::pids(&fixture).try_into().unwrap();
    assert!(super::mcp::alive(&first));

    // The next request leaves the tool out and closes the running server,
    // and nothing starts it again.
    edit_server(&fixture.cwd);
    let shown = super::mcp::view(&mut client, session.id, super::mcp::LOOK).await;
    let row = super::mcp::row(&shown, "notes");
    assert!(!row.enabled);
    assert!(row.tools.is_empty());
    assert!(
        matches!(&row.state, McpConnectionState::Unavailable { reason } if reason.contains("changed"))
    );
    assert!(!has_tool(
        &quiet_turn(&listener, &mut client, &session).await
    ));
    super::mcp::exited(&first).await;
    assert!(!has_tool(
        &quiet_turn(&listener, &mut client, &session).await
    ));
    assert_eq!(super::mcp::pids(&fixture), std::slice::from_ref(&first));
    let changed = trust_view(&mut client, session.id).await;
    assert_eq!(changed.prompt, Some(TrustPromptReason::Changed));
    assert_eq!(
        notes(&changed).state,
        ResourceTrustState::Changed {
            parts: vec![ChangedPart::Referenced]
        }
    );
    assert!(!notes(&changed).admitted);

    // Trusting the edited server restores its tool.
    let trusted = choose(&mut client, &changed, ProjectTrustChoice::Trust).await;
    assert!(notes(&trusted).admitted);
    assert!(model_saw(
        &call_notes(&listener, &mut client, &session).await,
        PROJECT
    ));
    let pids = super::mcp::pids(&fixture);
    assert_eq!(pids.len(), 2);
    assert_ne!(pids[1], first);
    daemon.stop().await;
}

/// A decision binds the server's files by path and content, so a file
/// saved again with the same bytes keeps the running server.
#[tokio::test]
async fn a_server_saved_again_with_the_same_bytes_keeps_running() {
    let fixture = Fixture::new();
    write_project(&fixture.cwd);
    let (listener, endpoint) = listener().await;
    let (daemon, mut client) = fixture.start(&endpoint).await;
    let session = project_chat(&fixture, &mut client, &fixture.cwd).await;
    let view = trust_view(&mut client, session.id).await;
    choose(&mut client, &view, ProjectTrustChoice::Trust).await;
    assert!(model_saw(
        &call_notes(&listener, &mut client, &session).await,
        PROJECT
    ));
    let [first] = super::mcp::pids(&fixture).try_into().unwrap();

    resave_server(&fixture.cwd);
    assert!(model_saw(
        &call_notes(&listener, &mut client, &session).await,
        PROJECT
    ));
    assert_eq!(
        lines(&fixture.cwd.join("project-calls")),
        ["write_note", "write_note"]
    );
    assert_eq!(super::mcp::pids(&fixture), std::slice::from_ref(&first));
    assert!(super::mcp::alive(&first));
    daemon.stop().await;
}

#[tokio::test]
async fn a_revocation_saved_elsewhere_refuses_the_next_call() {
    let fixture = Fixture::new();
    write_project(&fixture.cwd);
    let (listener, endpoint) = listener().await;
    let (daemon, mut client) = fixture.start(&endpoint).await;
    let session = project_chat(&fixture, &mut client, &fixture.cwd).await;
    let view = trust_view(&mut client, session.id).await;
    choose(&mut client, &view, ProjectTrustChoice::Trust).await;

    let run = turn(&mut client, &session).await;
    let (mut stream, first) = request(&listener).await;
    assert!(has_tool(&first));
    // The CLI saves the folder as untrusted while the model answers.
    TrustStore::new(&fixture.paths.state)
        .update(
            &|_| ChatPresence::Unknown,
            Eviction::UntrustedGrants,
            |change| {
                change.set_record(&view.root, false, DecidedBy::Cli, None);
                Ok(())
            },
        )
        .unwrap();
    reply(&mut stream, &tool("revoked", NOTE_TOOL, json!({}))).await;
    let (mut stream, second) = request(&listener).await;
    assert!(model_saw(&second, CHANGED));
    assert!(!has_tool(&second));
    reply(&mut stream, &done()).await;
    completed(&mut client, &run).await;

    let tools = invocations(&mut client, run.id).await;
    let [refused] = tools.as_slice() else {
        panic!("{tools:?}");
    };
    assert_eq!(refused.state, ToolState::Settled);
    assert!(!fixture.cwd.join("project-calls").exists());
    // The revocation also closes the server it no longer admits.
    let [pid] = super::mcp::pids(&fixture).try_into().unwrap();
    super::mcp::exited(&pid).await;
    let revoked = trust_view(&mut client, session.id).await;
    assert_eq!(notes(&revoked).state, ResourceTrustState::Disabled);
    daemon.stop().await;
}

#[tokio::test]
async fn a_chats_grant_lasts_as_long_as_the_chat() {
    let fixture = Fixture::new();
    write_project(&fixture.cwd);
    let (listener, endpoint) = listener().await;
    let (daemon, mut client) = fixture.start(&endpoint).await;
    let store = TrustStore::new(&fixture.paths.state);

    // A persistent chat's grant is saved and survives a restart.
    let session = project_chat(&fixture, &mut client, &fixture.cwd).await;
    let view = trust_view(&mut client, session.id).await;
    let granted = choose(&mut client, &view, ProjectTrustChoice::TrustSession).await;
    assert_eq!(granted.session_grant, Some(true));
    assert!(notes(&granted).admitted);
    assert!(store.snapshot().grant(session.id).is_some());
    drop(client);
    daemon.stop().await;
    let (daemon, mut client) = fixture.start(&endpoint).await;
    let restarted = trust_view(&mut client, session.id).await;
    assert_eq!(restarted.session_grant, Some(true));
    assert!(notes(&restarted).admitted);
    assert!(model_saw(
        &call_notes(&listener, &mut client, &session).await,
        PROJECT
    ));

    // An ephemeral chat's grant is never saved, and goes with the chat.
    let id = SessionId::new();
    let mut owner = bounded(Client::connect(&fixture.paths)).await.unwrap();
    let CommandResult::Session(ephemeral) =
        command(ask(&mut owner, open_ephemeral(&fixture.cwd, id)).await).result
    else {
        panic!("expected the ephemeral chat");
    };
    let view = trust_view(&mut owner, ephemeral.id).await;
    assert!(!notes(&view).admitted);
    let granted = choose(&mut owner, &view, ProjectTrustChoice::TrustSession).await;
    let shown = super::mcp::view(&mut owner, id, super::mcp::LOOK).await;
    assert!(super::mcp::row(&shown, "notes").enabled);
    assert_eq!(granted.session_grant, Some(true));
    assert!(notes(&granted).admitted);
    assert!(store.snapshot().grant(ephemeral.id).is_none());
    let run = first_turn(&mut owner, &ephemeral).await;
    let (mut stream, first) = request(&listener).await;
    assert!(has_tool(&first));
    reply(&mut stream, &done()).await;
    completed(&mut owner, &run).await;
    drop(owner);

    // Once the chat has ended its id is free again, and a chat opened with
    // it starts with no grant.
    let mut next = bounded(Client::connect(&fixture.paths)).await.unwrap();
    let reopened = bounded(async {
        loop {
            match next.request(open_ephemeral(&fixture.cwd, id)).await {
                Ok(created) => break command(created),
                Err(RuntimeError::Remote(error)) if error.code == ErrorCode::Conflict => {
                    sleep(Duration::from_millis(5)).await;
                }
                Err(error) => panic!("expected the chat, got {error:?}"),
            }
        }
    })
    .await;
    let CommandResult::Session(reopened) = reopened.result else {
        panic!("expected the ephemeral chat");
    };
    assert_eq!(reopened.id, id);
    let fresh = trust_view(&mut next, id).await;
    assert_eq!(fresh.session_grant, None);
    assert!(!notes(&fresh).admitted);
    let shown = super::mcp::view(&mut next, id, super::mcp::LOOK).await;
    assert!(!super::mcp::row(&shown, "notes").enabled);
    let run = first_turn(&mut next, &reopened).await;
    let (mut stream, first) = request(&listener).await;
    assert!(!has_tool(&first));
    reply(&mut stream, &done()).await;
    completed(&mut next, &run).await;
    drop(next);
    daemon.stop().await;
}

#[tokio::test]
async fn the_mcp_manager_checks_shadowing_before_attach_and_again_for_stale_controls() {
    use super::mcp::{CONNECT, LOOK, pids, row, settled, view};
    let fixture = Fixture::new();
    super::mcp::initialize(&fixture);
    write_project(&fixture.cwd);
    let (listener, endpoint) = listener().await;
    let (daemon, mut client) = fixture.start(&endpoint).await;
    let session = super::mcp::chat(&fixture, &mut client, "global").await;
    let id = session.id;
    let initial = view(&mut client, id, LOOK).await;
    let global = row(&initial, "notes");
    assert_eq!(global.scope, McpServerScope::Global);
    assert!(
        initial
            .notices
            .iter()
            .any(|notice| notice.contains("/trust"))
    );
    let decision = trust_view(&mut client, id).await;
    let trusted = choose(&mut client, &decision, ProjectTrustChoice::Trust).await;
    let attached = view(&mut client, id, CONNECT).await;
    let project = row(&attached, "notes");
    assert_eq!(project.scope, McpServerScope::GlobalWithProjectOverride);
    assert_eq!(project.source, attached.settings_path);
    assert_eq!(project.override_source.as_deref(), Some(".quip/mcp.json"));
    assert_eq!(project.state, McpConnectionState::Starting);
    assert!(project.enabled);
    assert_ne!(project.server, global.server);

    let stale = |row: &McpServerView| {
        [
            McpSessionAction::Reconnect {
                server: row.server.clone(),
                expected_attempt: Some(row.attempt),
            },
            McpSessionAction::Sync {
                server: row.server.clone(),
            },
        ]
    };
    for action in stale(global).into_iter().chain([CONNECT, LOOK]) {
        let shown = view(&mut client, id, action).await;
        assert_eq!(row(&shown, "notes"), project);
    }
    assert!(pids(&fixture).is_empty());
    assert!(model_saw(
        &call_notes(&listener, &mut client, &session).await,
        PROJECT
    ));
    let shown = view(&mut client, id, CONNECT).await;
    let connected = row(&shown, "notes");
    assert_eq!(connected.state, McpConnectionState::Connected);
    assert_eq!(connected.server, project.server);
    assert_eq!(connected.tools.len(), 1);

    choose(&mut client, &trusted, ProjectTrustChoice::Untrust).await;
    for action in stale(connected).into_iter().chain([LOOK]) {
        let shown = view(&mut client, id, action).await;
        let fallback = row(&shown, "notes");
        assert_eq!(fallback.scope, McpServerScope::Global);
        assert_eq!(fallback.state, McpConnectionState::Starting);
        assert!(fallback.tools.is_empty());
    }
    assert_eq!(pids(&fixture).len(), 1);
    view(&mut client, id, CONNECT).await;
    let shown = settled(&mut client, id).await;
    assert_eq!(row(&shown, "notes").state, McpConnectionState::Connected);
    assert_eq!(pids(&fixture).len(), 2);
    daemon.stop().await;
}

#[tokio::test]
async fn the_mcp_manager_never_copies_project_arguments_or_credentials_into_the_view() {
    let fixture = Fixture::new();
    write_project(&fixture.cwd);
    let file = fixture.cwd.join(".quip/mcp.json");
    let contents = r#"{"mcpServers":{
        "notes":{"command":"/bin/sh","args":["server.sh","private-argument"],"env":{"VALUE":"private-variable"}},
        "docs":{"url":"https://example.invalid/docs?key=private-query"},
        "invalid":{"url":"https://example.invalid/docs#private-fragment"}
    }}"#;
    fs::write(&file, contents).unwrap();
    let (_listener, endpoint) = listener().await;
    let (daemon, mut client) = fixture.start(&endpoint).await;
    let session = project_chat(&fixture, &mut client, &fixture.cwd).await;
    let shown = super::mcp::view(&mut client, session.id, super::mcp::LOOK).await;
    assert_eq!(
        super::mcp::row(&shown, "docs").target,
        "https://example.invalid/docs?key=…"
    );
    assert!(!super::mcp::row(&shown, "invalid").enabled);
    assert!(!serde_json::to_string(&shown).unwrap().contains("private-"));
    assert_eq!(fs::read_to_string(&file).unwrap(), contents);
    assert!(!TrustStore::new(&fixture.paths.state).path().exists());
    assert!(super::mcp::pids(&fixture).is_empty());
    daemon.stop().await;
}

#[tokio::test]
async fn a_child_manager_uses_its_own_global_connection_in_a_trusted_project() {
    use super::mcp::{CONNECT, pids, row, settled, view};
    use quip_runtime::settings::{McpConnectionScope, McpServerSettings};
    let fixture = Fixture::new();
    let (store, snapshot) = super::mcp::initialize(&fixture);
    let mut settings = snapshot.settings;
    let McpServerSettings::Stdio {
        connection_scope, ..
    } = settings.mcp.servers.get_mut("notes").unwrap()
    else {
        panic!("expected a stdio server");
    };
    *connection_scope = McpConnectionScope::Chat;
    store.update(&snapshot.stamp, settings).unwrap();
    write_project(&fixture.cwd);
    let (_listener, endpoint) = listener().await;
    let (daemon, mut client) = fixture.start(&endpoint).await;
    let root = super::mcp::chat(&fixture, &mut client, "root").await;
    let pending = trust_view(&mut client, root.id).await;
    choose(&mut client, &pending, ProjectTrustChoice::Trust).await;
    let shown = view(&mut client, root.id, CONNECT).await;
    assert_eq!(
        row(&shown, "notes").scope,
        McpServerScope::GlobalWithProjectOverride
    );
    let response = ask(
        &mut client,
        ClientAction::Execute(Box::new(CommandRequest::new(Command::CreateSession {
            id: SessionId::new(),
            branch_id: BranchId::new(),
            parent_id: Some(root.id),
            cwd: root.cwd,
            name: "child".into(),
            environment: root.environment,
            tools: None,
        }))),
    )
    .await;
    let CommandResult::Session(child) = command(response).result else {
        panic!("expected the child chat");
    };
    view(&mut client, child.id, CONNECT).await;
    let shown = settled(&mut client, child.id).await;
    let global = row(&shown, "notes");
    assert_eq!(global.scope, McpServerScope::Global);
    assert_eq!(global.state, McpConnectionState::Connected);
    assert_eq!(pids(&fixture).len(), 1);
    let shown = view(&mut client, root.id, CONNECT).await;
    assert!(row(&shown, "notes").tools.is_empty());
    daemon.stop().await;
}

#[tokio::test]
async fn an_admitted_project_server_replaces_the_global_one() {
    let fixture = Fixture::new();
    super::mcp::initialize(&fixture);
    write_project(&fixture.cwd);
    let (listener, endpoint) = listener().await;
    let (daemon, mut client) = fixture.start(&endpoint).await;
    let session = super::mcp::chat(&fixture, &mut client, "global").await;

    // Pending, the project server leaves the global one in place.
    assert!(model_saw(
        &call_notes(&listener, &mut client, &session).await,
        GLOBAL
    ));
    let [global] = super::mcp::pids(&fixture).try_into().unwrap();
    assert!(!fixture.cwd.join("project-calls").exists());

    let view = trust_view(&mut client, session.id).await;
    choose(&mut client, &view, ProjectTrustChoice::Trust).await;
    assert!(model_saw(
        &call_notes(&listener, &mut client, &session).await,
        PROJECT
    ));
    assert_eq!(lines(&fixture.cwd.join("project-calls")), ["write_note"]);
    assert_eq!(super::mcp::notes_calls(&fixture), ["write_note global"]);
    super::mcp::exited(&global).await;
    daemon.stop().await;
}

#[tokio::test]
async fn prompt_templates_load_without_trust() {
    let fixture = Fixture::new();
    fs::create_dir_all(fixture.cwd.join(".quip/prompts")).unwrap();
    fs::write(fixture.cwd.join(".quip/prompts/review.md"), "Review $1.").unwrap();
    let (_listener, endpoint) = listener().await;
    let (daemon, mut client) = fixture.start(&endpoint).await;
    let session = project_chat(&fixture, &mut client, &fixture.cwd).await;
    let expand = |session: &Session| ClientAction::ExpandPromptTemplate {
        session_id: session.id,
        input: "/review notes".into(),
        templates_only: false,
    };

    // A project with templates only has nothing to decide.
    let view = trust_view(&mut client, session.id).await;
    assert!(view.resources.is_empty());
    assert_eq!(view.prompt, None);
    assert!(matches!(
        ask(&mut client, expand(&session)).await,
        ServerResult::ExpandedPrompt(Some(text)) if text == "Review notes."
    ));

    // Untrusted, a project's templates still expand.
    write_project(&fixture.cwd);
    let view = trust_view(&mut client, session.id).await;
    let untrusted = choose(&mut client, &view, ProjectTrustChoice::Untrust).await;
    assert!(!untrusted.effective_trusted);
    assert_eq!(untrusted.prompt, None);
    assert_eq!(notes(&untrusted).state, ResourceTrustState::Disabled);
    assert!(matches!(
        ask(&mut client, expand(&session)).await,
        ServerResult::ExpandedPrompt(Some(text)) if text == "Review notes."
    ));
    daemon.stop().await;
}

#[tokio::test]
async fn a_new_chat_under_a_trusted_parent_admits_what_its_folder_had() {
    let fixture = Fixture::new();
    let (first, second) = (fixture.cwd.join("first"), fixture.cwd.join("second"));
    write_project(&first);
    let (listener, endpoint) = listener().await;
    let (daemon, mut client) = fixture.start(&endpoint).await;
    let session = project_chat(&fixture, &mut client, &first).await;
    let view = trust_view(&mut client, session.id).await;
    assert_eq!(view.parent.as_deref(), fixture.cwd.to_str());
    let trusted = choose(&mut client, &view, ProjectTrustChoice::TrustParent).await;
    assert!(notes(&trusted).admitted);

    // The new chat's folder is recorded as it was when the chat was made.
    write_project(&second);
    let chat = project_chat(&fixture, &mut client, &second).await;
    let view = trust_view(&mut client, chat.id).await;
    assert_eq!(view.prompt, None);
    assert_eq!(notes(&view).state, ResourceTrustState::Approved);
    assert!(notes(&view).admitted);
    let record = TrustStore::new(&fixture.paths.state)
        .snapshot()
        .file
        .records
        .get(second.to_str().unwrap())
        .cloned()
        .unwrap();
    assert_eq!(
        record.decided_by,
        DecidedBy::Baseline(fixture.cwd.to_str().unwrap().into())
    );
    let request = quiet_turn(&listener, &mut client, &chat).await;
    assert!(has_tool(&request));

    // A server added afterwards waits for a decision.
    fs::write(
        second.join(".quip/mcp.json"),
        r#"{"mcpServers":{"notes":{"command":"/bin/sh","args":["server.sh"]},"more":{"command":"/bin/sh","args":["server.sh"]}}}"#,
    )
    .unwrap();
    let view = trust_view(&mut client, chat.id).await;
    assert_eq!(view.prompt, Some(TrustPromptReason::Changed));
    assert!(notes(&view).admitted);
    assert_eq!(resource(&view, "more").state, ResourceTrustState::New);
    assert!(!resource(&view, "more").admitted);
    let request = quiet_turn(&listener, &mut client, &chat).await;
    let names: Vec<_> = request["tools"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|tool| tool["function"]["name"].as_str())
        .filter(|name| name.starts_with("mcp__"))
        .collect();
    assert_eq!(names, [NOTE_TOOL]);
    daemon.stop().await;
}

#[tokio::test]
async fn a_first_turn_sent_at_once_offers_what_the_new_chats_folder_had() {
    let fixture = Fixture::new();
    let first = fixture.cwd.join("first");
    write_project(&first);
    let (listener, endpoint) = listener().await;
    let (daemon, mut client) = fixture.start(&endpoint).await;
    let session = project_chat(&fixture, &mut client, &first).await;
    let view = trust_view(&mut client, session.id).await;
    choose(&mut client, &view, ProjectTrustChoice::TrustParent).await;

    // A client that starts the first turn as soon as the chat exists, as
    // print mode does, gets the folder's tools in that turn's first request.
    let second = fixture.cwd.join("second");
    write_project(&second);
    let chat = project_chat(&fixture, &mut client, &second).await;
    let run = first_turn(&mut client, &chat).await;
    let (mut stream, first_request) = request(&listener).await;
    assert!(has_tool(&first_request));
    reply(&mut stream, &done()).await;
    completed(&mut client, &run).await;

    // So does an ephemeral chat.
    let third = fixture.cwd.join("third");
    write_project(&third);
    let mut owner = bounded(Client::connect(&fixture.paths)).await.unwrap();
    let open = open_ephemeral(&third, SessionId::new());
    let CommandResult::Session(ephemeral) = command(ask(&mut owner, open).await).result else {
        panic!("expected the ephemeral chat");
    };
    let run = first_turn(&mut owner, &ephemeral).await;
    let (mut stream, first_request) = request(&listener).await;
    assert!(has_tool(&first_request));
    reply(&mut stream, &done()).await;
    completed(&mut owner, &run).await;

    let snapshot = TrustStore::new(&fixture.paths.state).snapshot();
    for folder in [&second, &third] {
        assert_eq!(
            snapshot.file.records[folder.to_str().unwrap()].decided_by,
            DecidedBy::Baseline(fixture.cwd.to_str().unwrap().into())
        );
    }
    drop(owner);
    daemon.stop().await;
}

/// The project's own extension, `.quip/extensions/reporter`: the reporter
/// labelled `project`, which records each start in `extension-ids` in the
/// folder it runs in.
fn project_extension() -> String {
    format!(
        "#!/bin/sh\nprintf '%s\\n' \"$$\" >> extension-ids\nQUIP_LABEL=project\n{}",
        super::extensions::REPORTER
    )
}

/// Writes the folder's extension as an editor saving it would, so a
/// running copy keeps the file it started from.
fn write_extension(folder: &Path, script: &str) {
    let directory = folder.join(".quip/extensions");
    fs::create_dir_all(&directory).unwrap();
    // A hidden file is no extension.
    let staged = directory.join(".reporter.saving");
    write_executable(&staged, script);
    fs::rename(staged, directory.join("reporter")).unwrap();
}

fn offers_report(request: &Value) -> bool {
    request["tools"]
        .as_array()
        .unwrap()
        .iter()
        .any(|tool| tool["function"]["name"] == super::extensions::REPORT)
}

/// Serves one turn in which the model calls the reporter and then
/// finishes, and returns what the model saw after the call.
async fn call_report(listener: &TcpListener, client: &mut Client, session: &Session) -> Value {
    let run = turn(client, session).await;
    let (mut stream, first) = request(listener).await;
    assert!(offers_report(&first));
    reply(
        &mut stream,
        &tool("report", super::extensions::REPORT, json!({})),
    )
    .await;
    let (mut stream, second) = request(listener).await;
    reply(&mut stream, &done()).await;
    completed(client, &run).await;
    second
}

async fn extension_commands(client: &mut Client, session: &Session) -> ExtensionCommandList {
    let listing = ClientAction::ListExtensionCommands {
        session_id: session.id,
        reload: false,
    };
    match ask(client, listing).await {
        ServerResult::ExtensionCommands(list) => list,
        other => panic!("expected extension commands, got {other:?}"),
    }
}

async fn run_report(client: &mut Client, session: &Session) -> ExtensionCommandOutcome {
    match ask(client, super::extensions::report_command(session)).await {
        ServerResult::ExtensionCommand(outcome) => *outcome,
        other => panic!("expected an extension command outcome, got {other:?}"),
    }
}

async fn extension_statuses(client: &mut Client) -> Vec<ExtensionStatus> {
    match ask(client, ClientAction::GetExtensionStatus).await {
        ServerResult::ExtensionStatuses(statuses) => statuses,
        other => panic!("expected extension status, got {other:?}"),
    }
}

async fn inventory_extensions(client: &mut Client, session: &Session) -> Vec<ExtensionInfo> {
    let session_id = session.id;
    match ask(client, ClientAction::GetSessionResources { session_id }).await {
        ServerResult::SessionResources(inventory) => inventory.extensions,
        other => panic!("expected the chat's resources, got {other:?}"),
    }
}

fn project_extension_info(folder: &Path) -> ExtensionInfo {
    ExtensionInfo {
        name: "reporter".into(),
        path: folder
            .join(".quip/extensions/reporter")
            .to_str()
            .unwrap()
            .into(),
        scope: ResourceScope::Project,
    }
}

async fn extension_client(fixture: &Fixture, no_extensions: bool, path: PathBuf) -> Client {
    let mut paths = fixture.paths.clone();
    paths.launch = LaunchResources {
        extensions: LaunchExtensions {
            no_extensions,
            paths: vec![path],
        },
        ..Default::default()
    }
    .into();
    bounded(Client::connect(&paths)).await.unwrap()
}

#[tokio::test]
async fn explicit_extension_paths_stay_out_of_trust_inventory_and_saved_summaries() {
    let fixture = Fixture::new();
    let private = fixture.cwd.join("private-launch-directory");
    let target = fixture.cwd.join("private-executable-target");
    fs::create_dir(&private).unwrap();
    write_executable(&target, &project_extension());
    let path = private.join("reporter");
    std::os::unix::fs::symlink(&target, &path).unwrap();
    let (_listener, endpoint) = listener().await;
    let (daemon, _ordinary) = fixture.start(&endpoint).await;
    let mut client = extension_client(&fixture, true, path.clone()).await;
    let session = project_chat(&fixture, &mut client, &fixture.cwd).await;
    let pending = trust_view(&mut client, session.id).await;
    let reporter = resource(&pending, "reporter");
    assert_eq!(reporter.source, "--extension reporter");
    assert!(reporter.summary.contains("sha256:"));
    assert!(!reporter.admitted);
    let approved = choose(&mut client, &pending, ProjectTrustChoice::Trust).await;
    assert!(resource(&approved, "reporter").admitted);
    let inventory = inventory_extensions(&mut client, &session).await;
    assert_eq!(
        inventory,
        [ExtensionInfo {
            name: "reporter".into(),
            path: "--extension reporter".into(),
            scope: ResourceScope::Path,
        }]
    );
    let snapshot = TrustStore::new(&fixture.paths.state).snapshot();
    let saved = snapshot.file.records[&approved.root]
        .approved
        .as_ref()
        .unwrap();

    // A missing file must not put a private path into an invalid reason.
    fs::remove_file(&path).unwrap();
    let invalid = trust_view(&mut client, session.id).await;
    assert!(matches!(
        resource(&invalid, "reporter").state,
        ResourceTrustState::Invalid { .. }
    ));
    let public =
        serde_json::to_string(&(&pending, &approved, &inventory, saved, &invalid)).unwrap();
    for sentinel in ["private-launch-directory", "private-executable-target"] {
        assert!(!public.contains(sentinel));
    }

    // Repointing the alias to identical bytes changes its trusted identity.
    let replacement = fixture.cwd.join("different-target");
    write_executable(&replacement, &project_extension());
    std::os::unix::fs::symlink(&replacement, &path).unwrap();
    let changed = trust_view(&mut client, session.id).await;
    assert_ne!(changed.manifest_digest, approved.manifest_digest);
    assert!(!resource(&changed, "reporter").admitted);
    assert!(!fixture.cwd.join("extension-ids").exists());
    daemon.stop().await;
}

#[tokio::test]
async fn a_trusted_parent_cannot_approve_hidden_or_explicit_extensions() {
    let fixture = Fixture::new();
    let first = fixture.cwd.join("first");
    write_project(&first);
    let (_listener, endpoint) = listener().await;
    let (daemon, mut ordinary) = fixture.start(&endpoint).await;
    let session = project_chat(&fixture, &mut ordinary, &first).await;
    let pending = trust_view(&mut ordinary, session.id).await;
    choose(&mut ordinary, &pending, ProjectTrustChoice::TrustParent).await;

    for ephemeral in [false, true] {
        for suppress in [false, true] {
            let folder = fixture.cwd.join(format!("child-{ephemeral}-{suppress}"));
            write_project(&folder);
            write_extension(&folder, &project_extension());
            let explicit = if suppress { "extra" } else { "reporter" };
            let path = folder.join(explicit);
            write_executable(&path, &project_extension());
            let mut owner = extension_client(&fixture, suppress, path).await;
            let id = if ephemeral {
                let id = SessionId::new();
                let _ = command(ask(&mut owner, open_ephemeral(&folder, id)).await);
                id
            } else {
                project_chat(&fixture, &mut owner, &folder).await.id
            };
            let view = trust_view(&mut owner, id).await;
            assert!(notes(&view).admitted);
            assert!(!resource(&view, explicit).admitted);
            let snapshot = TrustStore::new(&fixture.paths.state).snapshot();
            let saved = snapshot.file.records[&view.root].approved.as_ref().unwrap();
            assert_eq!(saved.entries.len(), 1);
            assert!(saved.entries.contains_key("mcp/notes"));
            if !ephemeral {
                let other = trust_view(&mut ordinary, id).await;
                assert!(!resource(&other, "reporter").admitted);
            }
            assert!(!folder.join("extension-ids").exists());
        }
    }
    daemon.stop().await;
}

#[tokio::test]
async fn a_project_extension_waits_for_trust_and_stops_once_its_file_changes() {
    let fixture = Fixture::new();
    write_extension(&fixture.cwd, &project_extension());
    let (listener, endpoint) = listener().await;
    let (daemon, mut client) = fixture.start(&endpoint).await;
    let session = project_chat(&fixture, &mut client, &fixture.cwd).await;
    let ids = fixture.cwd.join("extension-ids");

    // Pending, it lists no command, refuses a typed one, is not offered or
    // listed, and never starts.
    let view = trust_view(&mut client, session.id).await;
    let reporter = resource(&view, "reporter");
    assert_eq!(reporter.kind, ProjectResourceKind::Extension);
    assert_eq!(reporter.state, ResourceTrustState::New);
    assert!(!reporter.admitted);
    assert!(
        extension_commands(&mut client, &session)
            .await
            .commands
            .is_empty()
    );
    let refused = run_report(&mut client, &session).await;
    assert_eq!(
        refused.failure.as_deref(),
        Some("project extension is ignored until trusted (/trust)")
    );
    assert!(!offers_report(
        &quiet_turn(&listener, &mut client, &session).await
    ));
    assert!(inventory_extensions(&mut client, &session).await.is_empty());
    assert!(extension_statuses(&mut client).await.is_empty());
    assert!(!ids.exists());

    // Trusted, its tool and its command reach one process in the folder.
    choose(&mut client, &view, ProjectTrustChoice::Trust).await;
    let after = call_report(&listener, &mut client, &session).await;
    let cwd = format!("cwd={}", fixture.cwd.display());
    assert!(
        model_saw_wrapped(&after, REPORT_SOURCE, "label=project"),
        "{after}"
    );
    assert!(model_saw(&after, &cwd));
    let [pid] = lines(&ids).try_into().unwrap();
    let listed = extension_commands(&mut client, &session).await;
    assert_eq!(
        listed
            .commands
            .iter()
            .map(|command| (command.extension.as_str(), command.name.as_str()))
            .collect::<Vec<_>>(),
        [("reporter", "report")]
    );
    let answered = run_report(&mut client, &session).await;
    assert_eq!(answered.failure, None, "{answered:?}");
    assert_eq!(super::extensions::reported_pid(&answered.output), pid);
    let [status] = extension_statuses(&mut client).await.try_into().unwrap();
    assert_eq!(status.name, "reporter");
    assert_eq!(status.source, ResourceSource::Project);
    assert_eq!(status.project_root.as_deref(), fixture.cwd.to_str());
    assert!(status.enabled);
    assert_eq!(status.running_sessions, 1);
    assert_eq!(
        inventory_extensions(&mut client, &session).await,
        [project_extension_info(&fixture.cwd)]
    );

    // Edited, it leaves the next request, its process stops, and nothing
    // starts the new file until it is trusted.
    write_extension(&fixture.cwd, &format!("{}# edited\n", project_extension()));
    assert!(!offers_report(
        &quiet_turn(&listener, &mut client, &session).await
    ));
    super::mcp::exited(&pid).await;
    let changed = trust_view(&mut client, session.id).await;
    assert_eq!(changed.prompt, Some(TrustPromptReason::Changed));
    assert_eq!(
        resource(&changed, "reporter").state,
        ResourceTrustState::Changed {
            parts: vec![ChangedPart::Executable]
        }
    );
    let refused = run_report(&mut client, &session).await;
    assert_eq!(
        refused.failure.as_deref(),
        Some("project extension is ignored until trusted (/trust)")
    );
    assert!(
        extension_commands(&mut client, &session)
            .await
            .commands
            .is_empty()
    );
    assert!(inventory_extensions(&mut client, &session).await.is_empty());
    assert_eq!(lines(&ids), [pid]);
    daemon.stop().await;
}

#[tokio::test]
async fn an_admitted_project_extension_replaces_the_global_one() {
    let fixture = Fixture::new();
    super::extensions::configure_reporter(&fixture);
    write_extension(&fixture.cwd, &project_extension());
    let (listener, endpoint) = listener().await;
    let (daemon, mut client) = fixture.start(&endpoint).await;
    let session = fixture
        .session_with_environment(&mut client, super::extensions::labelled("global"))
        .await;

    // Pending, the project extension leaves the global one in place.
    assert!(model_saw(
        &call_report(&listener, &mut client, &session).await,
        "label=global"
    ));
    let global = run_report(&mut client, &session).await;
    assert!(global.output.starts_with("label=global"), "{global:?}");
    let global = super::extensions::reported_pid(&global.output).to_owned();
    assert_eq!(
        inventory_extensions(&mut client, &session).await,
        [ExtensionInfo {
            name: "reporter".into(),
            path: "/bin/sh".into(),
            scope: ResourceScope::User,
        }]
    );
    assert!(!fixture.cwd.join("extension-ids").exists());

    // Admitted, it takes the name in this chat, and the global process
    // stops.
    let view = trust_view(&mut client, session.id).await;
    choose(&mut client, &view, ProjectTrustChoice::Trust).await;
    assert!(model_saw(
        &call_report(&listener, &mut client, &session).await,
        "label=project"
    ));
    let command = run_report(&mut client, &session).await;
    assert!(command.output.starts_with("label=project"), "{command:?}");
    assert_eq!(
        inventory_extensions(&mut client, &session).await,
        [project_extension_info(&fixture.cwd)]
    );
    super::mcp::exited(&global).await;
    let statuses = extension_statuses(&mut client).await;
    let [global_row, project_row] = statuses.as_slice() else {
        panic!("{statuses:?}");
    };
    assert_eq!(global_row.source, ResourceSource::Global);
    assert_eq!(global_row.running_sessions, 0);
    assert_eq!(project_row.source, ResourceSource::Project);
    assert_eq!(project_row.running_sessions, 1);
    daemon.stop().await;
}

/// The text of each tool result in a Messages API request.
fn claude_tool_results(request: &Value) -> Vec<String> {
    request["messages"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|message| message["content"].as_array())
        .flatten()
        .filter(|block| block["type"] == "tool_result")
        .filter_map(|block| block["content"].as_array())
        .flatten()
        .filter_map(|part| part["text"].as_str())
        .map(str::to_owned)
        .collect()
}

/// On a Claude model, an admitted project server's and project extension's
/// results reach the model as data, wrapped as on the local route.
#[tokio::test]
async fn admitted_project_results_reach_a_claude_model_wrapped() {
    use super::claude::fake_providers::{FakeAnthropic, anthropic};
    const MODEL: &str = "claude-opus-5-5";
    let (_listener, endpoint) = listener().await;
    let claude = FakeAnthropic::start().await;
    let fixture = Fixture::new();
    write_project(&fixture.cwd);
    write_extension(&fixture.cwd, &project_extension());
    let mut config = super::claude::local_config(&endpoint);
    config.providers.claude.enabled = quip_runtime::settings::ProviderEnabled::On;
    // The fixture serves the Messages API directly.
    config.providers.claude.transport = quip_runtime::settings::ClaudeTransportSetting::Direct;
    let (daemon, mut client) = fixture.start_config(Some(config)).await;
    let home = fixture._directory.path().join("claude home");
    fs::create_dir_all(home.join(".claude")).unwrap();
    let session = fixture
        .session_with_environment(
            &mut client,
            super::claude::environment(
                &home,
                &[
                    ("ANTHROPIC_BASE_URL", &claude.base_url()),
                    ("ANTHROPIC_AUTH_TOKEN", "quip-sentinel-project-token-0001"),
                ],
            ),
        )
        .await;
    let view = trust_view(&mut client, session.id).await;
    let trusted = choose(&mut client, &view, ProjectTrustChoice::Trust).await;
    assert!(notes(&trusted).admitted);
    assert!(resource(&trusted, "reporter").admitted);
    let models = super::claude::state(&mut client, session.id).await;
    super::claude::change(
        &mut client,
        &models,
        ChatModelChange::Model(format!("claude/{MODEL}")),
    )
    .await
    .unwrap();

    claude.push(anthropic::text_then_tool_use(
        MODEL,
        "toolu_note",
        NOTE_TOOL,
        json!({}),
    ));
    claude.push(anthropic::tool_use(
        MODEL,
        "toolu_report",
        super::extensions::REPORT,
        json!({}),
    ));
    claude.push(anthropic::text(MODEL, "Done."));
    let run = super::claude::turn(&mut client, &session, "save a note, then report").await;
    completed(&mut client, &run).await;
    let last = claude
        .requests()
        .into_iter()
        .rfind(|request| request.path() == "/v1/messages")
        .expect("a Messages API request")
        .json();
    let results = claude_tool_results(&last);
    assert!(
        results
            .iter()
            .any(|text| wrapped(text, NOTE_SOURCE, PROJECT)),
        "{results:#?}"
    );
    assert!(
        results
            .iter()
            .any(|text| wrapped(text, REPORT_SOURCE, "label=project")),
        "{results:#?}"
    );
    assert_eq!(lines(&fixture.cwd.join("project-calls")), ["write_note"]);
    daemon.stop().await;
}

#[tokio::test]
async fn only_command_discovery_starts_an_approved_explicit_extension() {
    let fixture = Fixture::new();
    let file = fixture.cwd.join("reporter");
    write_executable(&file, &project_extension());
    let (_listener, endpoint) = listener().await;
    let (daemon, mut ordinary) = fixture.start(&endpoint).await;
    let mut selected = extension_client(&fixture, true, file).await;
    let session = project_chat(&fixture, &mut selected, &fixture.cwd).await;
    let starts = fixture.cwd.join("extension-ids");
    let pending = trust_view(&mut selected, session.id).await;
    assert!(
        extension_commands(&mut selected, &session)
            .await
            .commands
            .is_empty()
    );
    let trusted = choose(&mut selected, &pending, ProjectTrustChoice::TrustSession).await;
    let inventory = inventory_extensions(&mut selected, &session).await;
    assert_eq!(inventory.len(), 1);
    assert!(
        inventory_extensions(&mut ordinary, &session)
            .await
            .is_empty()
    );
    assert!(!starts.exists());

    let commands = extension_commands(&mut selected, &session).await;
    assert_eq!(commands.commands.len(), 1);
    assert_eq!(lines(&starts).len(), 1);
    assert!(
        extension_commands(&mut ordinary, &session)
            .await
            .commands
            .is_empty()
    );
    choose(&mut selected, &trusted, ProjectTrustChoice::Untrust).await;
    assert!(run_report(&mut selected, &session).await.failure.is_some());
    assert_eq!(lines(&starts).len(), 1);
    daemon.stop().await;
}
