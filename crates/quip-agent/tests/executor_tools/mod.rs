//! A chat's tool selection, its own and its ancestors' saved tool flags under
//! the `[tools]` settings, decides which tools each request declares and
//! which calls may start. A change applies at the next check: the next pass
//! of the loop, the check before each model request and each dispatch.
mod memory;

use super::skill_execution::{begin_followup, install_skill};
use super::*;
use quip_agent::executor::{
    Ceiling, CoordinatedCall, CoordinatedFuture, CoordinatedTools, ExecutorError,
    ExternalToolFuture, ExternalTools,
};
use quip_tools::{ToolError, ToolResult};
use std::collections::BTreeSet;

const NO_SHELL: AgentPermissions = AgentPermissions {
    shell: false,
    ..AgentPermissions::FULL
};

/// Tool flags as the command line parses them.
fn cli(args: &[&str]) -> ToolFlags {
    let mut flags = ToolFlags::default();
    let mut args = args.iter();
    while let Some(arg) = args.next() {
        match *arg {
            "--tools" => flags.tools = Some(parse_tool_list(args.next().unwrap())),
            "-xt" => flags.exclude = parse_tool_list(args.next().unwrap()),
            "-nt" => flags.no_tools = Some(NoTools::All),
            "-nbt" => {
                flags.no_tools.get_or_insert(NoTools::Builtin);
            }
            "--no-mcp" => flags.no_mcp = true,
            other => panic!("unknown test flag {other}"),
        }
    }
    flags.validate().unwrap();
    flags
}

/// Saves `flags` as the chat's tool selection, as `SetChatTools` from a
/// client does.
fn save_in(store: &mut Store, session: SessionId, flags: ToolFlags) {
    let expected_revision = store.chat_tool_flags(session).unwrap().revision;
    store
        .execute(
            &CommandRequest::new(Command::SetChatTools {
                session_id: session,
                expected_revision,
                flags,
            }),
            1_000,
        )
        .unwrap();
}

fn save(fixture: &Fixture, flags: ToolFlags) {
    save_in(
        &mut fixture.journal.store.lock().unwrap(),
        fixture.run.session_id,
        flags,
    );
}

/// Changes the chat's selection just after the next command that `matches`
/// commits.
fn save_after(fixture: &Fixture, matches: fn(&Command) -> bool, flags: ToolFlags) {
    let session = fixture.run.session_id;
    fixture.journal.after_command.lock().unwrap().push_back((
        matches,
        Box::new(move |store| save_in(store, session, flags)),
    ));
}

fn is_prepare(command: &Command) -> bool {
    matches!(command, Command::PrepareTool { .. })
}

fn is_start(command: &Command) -> bool {
    matches!(command, Command::StartTool { .. })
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

fn natives_except(excluded: &[&str]) -> BTreeSet<String> {
    BUILTIN_TOOL_NAMES
        .iter()
        .filter(|name| !excluded.contains(name))
        .map(|name| (*name).to_owned())
        .collect()
}

/// The system patches in the chat's history, the fixture's own first.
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

fn removed(patch: &SystemPatch) -> BTreeSet<String> {
    patch.tools_removed.iter().cloned().collect()
}

async fn run(fixture: &Fixture) -> TurnOutcome {
    tokio::time::timeout(
        Duration::from_secs(10),
        fixture
            .executor
            .execute(fixture.run.lease(), Cancellation::new()),
    )
    .await
    .expect("the turn must finish")
    .unwrap()
}

fn refusal_text(tool: &ToolInvocation) -> String {
    match tool.outcome.as_ref().unwrap().content.as_slice() {
        [ContentBlock::Text { text, .. }] => text.clone(),
        content => panic!("expected one text block: {content:?}"),
    }
}

/// An external adapter that offers `tools` and counts how often it was
/// asked for them, which would start its servers or processes.
struct Counted {
    tools: Vec<String>,
    calls: AtomicUsize,
}

impl Counted {
    fn new(tools: &[&str]) -> Arc<Self> {
        Arc::new(Self {
            tools: tools.iter().map(|tool| (*tool).to_owned()).collect(),
            calls: AtomicUsize::new(0),
        })
    }

    fn calls(&self) -> usize {
        self.calls.load(Ordering::SeqCst)
    }
}

impl ExternalTools for Counted {
    fn definitions<'a>(
        &'a self,
        _: &'a Cancellation,
    ) -> ExternalToolFuture<'a, Vec<ToolDefinition>> {
        Box::pin(async move {
            self.calls.fetch_add(1, Ordering::SeqCst);
            self.tools
                .iter()
                .map(|name| ToolDefinition {
                    name: name.clone(),
                    description: "A fake external tool.".into(),
                    parameters: json!({"type": "object", "properties": {},
                        "additionalProperties": false}),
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
        Box::pin(async { panic!("the scripted model never calls an external tool") })
    }
}

const GOTO: &str = "mcp__lightpanda__goto";
const ISSUES: &str = "mcp__github__issues";
const NOTES: &str = "mcp__notes__write";
const GREET: &str = "ext__hello__greet";

/// Gives the fixture a browser, MCP servers and an extension.
fn with_externals(fixture: &mut Fixture) -> (Arc<Counted>, Arc<Counted>, Arc<Counted>) {
    let (browser, mcp, extensions) = (
        Counted::new(&[GOTO]),
        Counted::new(&[ISSUES, NOTES]),
        Counted::new(&[GREET]),
    );
    fixture.executor.browser = Some(browser.clone());
    fixture.executor.mcp = Some(mcp.clone());
    fixture.executor.extensions = Some(extensions.clone());
    (browser, mcp, extensions)
}

/// Coordination a child chat has, which these tests never call.
struct NoCoordination;

impl CoordinatedTools for NoCoordination {
    fn call<'a>(
        &'a self,
        _: RunLease,
        _: ToolInvocationId,
        _: CoordinatedCall,
        _: &'a Cancellation,
    ) -> CoordinatedFuture<'a> {
        Box::pin(async { panic!("the scripted model never calls an agent tool") })
    }
}

/// A new chat's first patch declares only what its selection enables, and
/// its first request offers exactly that.
#[tokio::test]
async fn the_first_patch_declares_only_the_selected_tools() {
    let cases: [(&[&str], BTreeSet<String>); 5] = [
        (&["--tools", "read,grep"], names(&["read", "grep"])),
        (&["-nt"], BTreeSet::new()),
        (&["--tools", ""], BTreeSet::new()),
        (&["-xt", "bash,e*"], natives_except(&["bash", "edit"])),
        (&["-nbt"], BTreeSet::new()),
    ];
    for (args, expected) in cases {
        let server = FakeServer::start(vec![answer("Done.")]).await;
        let fixture = Fixture::with_system(server.endpoint.clone(), false);
        save(&fixture, cli(args));
        assert_eq!(run(&fixture).await, TurnOutcome::Completed, "{args:?}");
        let requests = server.finish().await;
        assert_eq!(tool_names(&requests[0]), expected, "{args:?}");
        let [patch] = <[SystemPatch; 1]>::try_from(system_patches(&fixture)).unwrap();
        assert!(patch.text.is_some(), "{args:?}");
        assert_eq!(added(&patch), expected, "{args:?}");
    }
    // Without flags, every native tool, as before.
    let server = FakeServer::start(vec![answer("Done.")]).await;
    let fixture = Fixture::with_system(server.endpoint.clone(), false);
    assert_eq!(run(&fixture).await, TurnOutcome::Completed);
    let requests = server.finish().await;
    assert_eq!(tool_names(&requests[0]), natives_except(&[]));
}

/// A selection saved while a call ran gives the next pass one patch that
/// removes what it turned off, and clearing it one patch that adds it back.
#[tokio::test]
async fn a_selection_change_between_passes_patches_once_each_way() {
    let server = FakeServer::start(vec![
        tool_reply("ls-1", "ls", json!({})),
        tool_reply("ls-2", "ls", json!({})),
        answer("Done."),
    ])
    .await;
    let fixture = Fixture::new(server.endpoint.clone());
    save_after(&fixture, is_start, cli(&["-xt", "bash"]));
    save_after(&fixture, is_start, ToolFlags::default());
    assert_eq!(run(&fixture).await, TurnOutcome::Completed);
    let requests = server.finish().await;
    assert!(tool_names(&requests[0]).contains("bash"));
    assert_eq!(tool_names(&requests[1]), natives_except(&["bash"]));
    assert_eq!(tool_names(&requests[2]), natives_except(&[]));
    let patches = system_patches(&fixture);
    assert_eq!(patches.len(), 3, "the fixture's, then one for each change");
    assert_eq!(removed(&patches[1]), names(&["bash"]));
    assert!(patches[1].tools_added.is_empty());
    assert!(patches[1].sections.is_empty() && patches[1].text.is_none());
    assert_eq!(added(&patches[2]), names(&["bash"]));
    assert!(patches[2].tools_removed.is_empty());
}

/// An executor without permissions, as an SDK's may be, keeps the native
/// tools its context has while its selection is unrestricted: a tool that
/// its own patch removed stays out, though its journal keeps selections.
#[tokio::test]
async fn without_permissions_an_unrestricted_selection_keeps_the_context_tools() {
    let server = FakeServer::start(vec![answer("One."), answer("Two.")]).await;
    let mut fixture = Fixture::new(server.endpoint.clone());
    assert_eq!(run(&fixture).await, TurnOutcome::Completed);
    {
        let mut store = fixture.journal.store.lock().unwrap();
        let expected_revision = store
            .get_branch(fixture.run.branch_id)
            .unwrap()
            .context_revision;
        store
            .execute(
                &CommandRequest::new(Command::AppendNode {
                    session_id: fixture.run.session_id,
                    branch_id: fixture.run.branch_id,
                    expected_revision,
                    id: NodeId::new(),
                    payload: NodePayload::SystemPatch(SystemPatch {
                        tools_removed: vec!["bash".into()],
                        ..SystemPatch::default()
                    }),
                    lease: None,
                    consume_mail: None,
                }),
                1_000,
            )
            .unwrap();
    }
    begin_followup(&mut fixture, "And again.");
    assert_eq!(run(&fixture).await, TurnOutcome::Completed);
    let requests = server.finish().await;
    assert_eq!(tool_names(&requests[0]), natives_except(&[]));
    assert_eq!(tool_names(&requests[1]), natives_except(&["bash"]));
    assert_eq!(
        system_patches(&fixture).len(),
        2,
        "the fixture's and the one removing bash"
    );
}

/// A call to a tool the selection turned off after the model was offered
/// it is refused before it starts, with the selection named, and settles
/// from prepared. The next request no longer offers it.
#[tokio::test]
async fn a_tool_deselected_after_the_request_is_refused_before_it_starts() {
    let server = FakeServer::start(vec![
        tool_reply("bash-1", "bash", json!({"command": "true"})),
        answer("Noted."),
    ])
    .await;
    let fixture = Fixture::new(server.endpoint.clone());
    save_after(&fixture, is_prepare, cli(&["--tools", "read"]));
    assert_eq!(run(&fixture).await, TurnOutcome::Completed);
    let requests = server.finish().await;
    let [tool] = <[ToolInvocation; 1]>::try_from(fixture.tools()).unwrap();
    assert_eq!(tool.state, ToolState::Settled);
    let outcome = tool.outcome.as_ref().unwrap();
    assert!(outcome.is_error && outcome.not_started(), "{outcome:?}");
    assert_eq!(
        refusal_text(&tool),
        "bash is not in this chat's tool selection (--tools)."
    );
    assert_eq!(
        outcome.structured_content,
        json!({"tool_selection_denied": {"tool": "bash", "source": "chat"}, "not_started": true})
    );
    assert_eq!(
        fixture.journal.starts.load(Ordering::SeqCst),
        0,
        "nothing started"
    );
    assert!(
        requests[1]["messages"]
            .to_string()
            .contains("bash is not in this chat's tool selection (--tools).")
    );
    assert_eq!(tool_names(&requests[1]), names(&["read"]));
}

/// A call held because the settings stopped reading after it was prepared
/// is decided again with the selection as it is once they read again: a
/// selection narrowed during the hold refuses the call before it starts.
#[tokio::test]
async fn a_selection_narrowed_while_a_call_is_held_refuses_it_before_it_starts() {
    let server = FakeServer::start(vec![
        tool_reply("bash-1", "bash", json!({"command": "true"})),
        answer("Noted."),
    ])
    .await;
    let mut fixture = Fixture::new(server.endpoint.clone());
    // 0: readable. 1: unreadable from the prepare on. 2: held; the next
    // read finds the selection narrowed meanwhile and the file readable.
    let phase = Arc::new(AtomicUsize::new(0));
    let (journal, session, ceiling) = (
        fixture.journal.clone(),
        fixture.run.session_id,
        phase.clone(),
    );
    fixture.executor.permission_ceiling =
        Some(Arc::new(move || match ceiling.load(Ordering::SeqCst) {
            1 => {
                ceiling.store(2, Ordering::SeqCst);
                Ceiling::Held {
                    keys: "agents.permissions".into(),
                }
            }
            2 => {
                save_in(
                    &mut journal.store.lock().unwrap(),
                    session,
                    cli(&["-xt", "bash"]),
                );
                ceiling.store(3, Ordering::SeqCst);
                Ceiling::Ready(AgentPermissions::FULL)
            }
            _ => Ceiling::Ready(AgentPermissions::FULL),
        }));
    fixture.journal.after_command.lock().unwrap().push_back((
        is_prepare,
        Box::new(move |_| phase.store(1, Ordering::SeqCst)),
    ));
    assert_eq!(run(&fixture).await, TurnOutcome::Completed);
    let requests = server.finish().await;
    let [tool] = <[ToolInvocation; 1]>::try_from(fixture.tools()).unwrap();
    assert_eq!(tool.state, ToolState::Settled);
    assert_eq!(fixture.journal.starts.load(Ordering::SeqCst), 0);
    assert_eq!(
        refusal_text(&tool),
        "bash is not in this chat's tool selection (--tools)."
    );
    assert_eq!(
        tool.outcome.as_ref().unwrap().structured_content,
        json!({"tool_selection_denied": {"tool": "bash", "source": "chat"}, "not_started": true})
    );
    assert_eq!(tool_names(&requests[1]), natives_except(&["bash"]));
}

/// While the settings cannot be read, a call the chat's selection leaves
/// out is refused at once, naming the selection, rather than held until
/// they read again: the settings never widen a selection.
#[tokio::test]
async fn a_call_the_selection_leaves_out_is_refused_while_the_settings_are_held() {
    let server = FakeServer::start(vec![
        tool_reply("bash-1", "bash", json!({"command": "true"})),
        answer("Noted."),
    ])
    .await;
    let mut fixture = Fixture::new(server.endpoint.clone());
    save(&fixture, cli(&["-xt", "bash"]));
    // Unreadable from the prepare until the call settles, so a call held
    // instead would wait until the turn times out.
    let held = Arc::new(AtomicBool::new(false));
    let ceiling = held.clone();
    fixture.executor.permission_ceiling = Some(Arc::new(move || {
        if ceiling.load(Ordering::SeqCst) {
            Ceiling::Held {
                keys: "agents.permissions".into(),
            }
        } else {
            Ceiling::Ready(AgentPermissions::FULL)
        }
    }));
    let on_prepare = held.clone();
    {
        let mut hooks = fixture.journal.after_command.lock().unwrap();
        hooks.push_back((
            is_prepare,
            Box::new(move |_| on_prepare.store(true, Ordering::SeqCst)),
        ));
        hooks.push_back((
            |command| matches!(command, Command::SettleToolAndAppend { .. }),
            Box::new(move |_| held.store(false, Ordering::SeqCst)),
        ));
    }
    assert_eq!(run(&fixture).await, TurnOutcome::Completed);
    server.finish().await;
    let [tool] = <[ToolInvocation; 1]>::try_from(fixture.tools()).unwrap();
    assert_eq!(tool.state, ToolState::Settled);
    assert_eq!(fixture.journal.starts.load(Ordering::SeqCst), 0);
    assert_eq!(
        refusal_text(&tool),
        "bash is not in this chat's tool selection (--tools)."
    );
    assert_eq!(
        tool.outcome.as_ref().unwrap().structured_content,
        json!({"tool_selection_denied": {"tool": "bash", "source": "chat"}, "not_started": true})
    );
    assert!(
        fixture.journal.after_command.lock().unwrap().is_empty(),
        "the call was prepared and settled"
    );
}

/// Each refusal names what turned the tool off: the chat's selection
/// whenever it does, since the settings never widen it, otherwise the
/// settings key. A cap or workspace restriction ranks above the selection
/// and the agent permissions in settings below it.
#[tokio::test]
async fn refusals_name_the_selection_or_the_settings_key_in_precedence_order() {
    struct Case {
        flags: &'static [&'static str],
        settings: ToolSettings,
        cap: Option<AgentPermissions>,
        ceiling: Option<AgentPermissions>,
        call: &'static str,
        text: &'static str,
        content: Value,
    }
    let strings = |entries: &[&str]| entries.iter().map(|entry| (*entry).to_owned()).collect();
    let exclude_bash = ToolSettings {
        exclude: strings(&["bash"]),
        ..ToolSettings::default()
    };
    let selection = |source| json!({"tool_selection_denied": {"tool": "bash", "source": source}, "not_started": true});
    let cases = [
        Case {
            flags: &["--tools", "read"],
            settings: ToolSettings::default(),
            cap: None,
            ceiling: None,
            call: "bash",
            text: "bash is not in this chat's tool selection (--tools).",
            content: selection("chat"),
        },
        Case {
            flags: &[],
            settings: exclude_bash.clone(),
            cap: None,
            ceiling: None,
            call: "bash",
            text: "bash is turned off by tools.exclude in Quip settings.",
            content: selection("settings"),
        },
        Case {
            flags: &[],
            settings: ToolSettings {
                default: Some(strings(&["read"])),
                ..ToolSettings::default()
            },
            cap: None,
            ceiling: None,
            call: "bash",
            text: "bash is turned off by tools.default in Quip settings.",
            content: selection("settings"),
        },
        // Both keys leave it out: both are named.
        Case {
            flags: &[],
            settings: ToolSettings {
                default: Some(strings(&["read"])),
                exclude: strings(&["bash"]),
            },
            cap: None,
            ceiling: None,
            call: "bash",
            text: "bash is turned off by tools.default and tools.exclude in Quip settings.",
            content: selection("settings"),
        },
        // Both leave it out: the chat's selection is named.
        Case {
            flags: &["-xt", "bash"],
            settings: exclude_bash,
            cap: None,
            ceiling: None,
            call: "bash",
            text: "bash is not in this chat's tool selection (--tools).",
            content: selection("chat"),
        },
        // The selection ranks above the agent permissions in settings.
        Case {
            flags: &["-xt", "bash"],
            settings: ToolSettings::default(),
            cap: Some(AgentPermissions::FULL),
            ceiling: Some(NO_SHELL),
            call: "bash",
            text: "bash is not in this chat's tool selection (--tools).",
            content: selection("chat"),
        },
        // A parent's assignment ranks above the selection.
        Case {
            flags: &["-xt", "bash"],
            settings: ToolSettings::default(),
            cap: Some(NO_SHELL),
            ceiling: Some(AgentPermissions::FULL),
            call: "bash",
            text: "Shell commands are outside the permissions your parent gave you. Ask your \
                   parent with agent_send if you need them.",
            content: json!({"permission_denied": {"capability": "shell", "source": "assignment"},
                "not_started": true}),
        },
    ];
    for case in cases {
        let server = FakeServer::start(vec![
            tool_reply("refused", case.call, json!({"command": "true"})),
            answer("Noted."),
        ])
        .await;
        let mut fixture = Fixture::new(server.endpoint.clone());
        if !case.flags.is_empty() {
            save(&fixture, cli(case.flags));
        }
        let settings = case.settings.clone();
        fixture.executor.tool_settings = Some(Arc::new(move || settings.clone()));
        fixture.executor.permissions = case.cap;
        if let Some(ceiling) = case.ceiling {
            fixture.executor.permission_ceiling = Some(Arc::new(move || Ceiling::Ready(ceiling)));
        }
        assert_eq!(run(&fixture).await, TurnOutcome::Completed, "{}", case.text);
        server.finish().await;
        let [tool] = <[ToolInvocation; 1]>::try_from(fixture.tools()).unwrap();
        assert_eq!(tool.state, ToolState::Settled);
        assert_eq!(refusal_text(&tool), case.text);
        assert_eq!(
            tool.outcome.as_ref().unwrap().structured_content,
            case.content,
            "{}",
            case.text
        );
        assert_eq!(
            fixture.journal.starts.load(Ordering::SeqCst),
            0,
            "{}",
            case.text
        );
    }
}

/// `load_skill` and the skills section go together once neither `read` nor
/// `bash` is selected, but a skill the chat already loaded stays in its
/// context.
#[tokio::test]
async fn load_skill_and_the_index_leave_with_read_and_bash_but_loaded_skills_stay() {
    let server = FakeServer::start(vec![
        tool_reply("skill-1", "load_skill", json!({"name": "fix-slop"})),
        answer("Loaded."),
        answer("Still following it."),
    ])
    .await;
    let mut fixture = Fixture::new(server.endpoint.clone());
    install_skill(
        &mut fixture,
        "LOADED_SKILL_BODY_MARKER\nKeep the author's voice.",
    );
    assert_eq!(run(&fixture).await, TurnOutcome::Completed);
    save(&fixture, cli(&["-xt", "read,bash"]));
    begin_followup(&mut fixture, "Edit the next paragraph.");
    assert_eq!(run(&fixture).await, TurnOutcome::Completed);
    let requests = server.finish().await;
    assert!(tool_names(&requests[0]).contains("load_skill"));
    let system = |request: &Value| {
        assert_eq!(request["messages"][0]["role"], "system");
        request["messages"][0].to_string()
    };
    assert!(system(&requests[0]).contains("Improve technical prose for the user."));
    let last = &requests[2];
    assert_eq!(
        tool_names(last),
        natives_except(&["read", "bash"]),
        "load_skill left with read and bash"
    );
    assert!(!system(last).contains("Improve technical prose for the user."));
    assert!(
        last["messages"]
            .to_string()
            .contains("LOADED_SKILL_BODY_MARKER"),
        "the loaded skill stays: {last}"
    );
    let patch = system_patches(&fixture).pop().unwrap();
    assert_eq!(removed(&patch), names(&["read", "bash", "load_skill"]));
    assert!(patch.sections.contains(&("skills".to_owned(), None)));
}

/// Starts a run of a new child of a chat that saved `parent_flags`, in the
/// fixture's directory, with coordination as a sub-agent has.
fn child_fixture(fixture: &mut Fixture, parent_flags: ToolFlags) {
    let mut store = fixture.journal.store.lock().unwrap();
    let cwd = store.get_session(fixture.run.session_id).unwrap().cwd;
    let parent = SessionId::new();
    let child = SessionId::new();
    let branch_id = BranchId::new();
    for (id, parent_id, branch_id) in [
        (parent, None, BranchId::new()),
        (child, Some(parent), branch_id),
    ] {
        store
            .execute(
                &CommandRequest::new(Command::CreateSession {
                    id,
                    branch_id,
                    parent_id,
                    cwd: cwd.clone(),
                    name: String::new(),
                    environment: None,
                    tools: None,
                }),
                1_000,
            )
            .unwrap();
    }
    save_in(&mut store, parent, parent_flags);
    let expected_revision = store.get_branch(branch_id).unwrap().context_revision;
    store
        .execute(
            &CommandRequest::new(Command::AppendNode {
                session_id: child,
                branch_id,
                expected_revision,
                id: NodeId::new(),
                payload: NodePayload::Message(Message::text(Role::User, "Read the notes.")),
                lease: None,
                consume_mail: None,
            }),
            1_000,
        )
        .unwrap();
    let CommandResult::Run(run) = store
        .execute(
            &CommandRequest::new(Command::BeginRun {
                id: RunId::new(),
                session_id: child,
                branch_id,
            }),
            1_000,
        )
        .unwrap()
        .result
    else {
        panic!("begin run did not return its run");
    };
    drop(store);
    fixture.run = run;
    fixture.executor.coordinated = Some(Arc::new(NoCoordination));
}

/// A child has at most what its parent selected, and always keeps the agent
/// tools that reach its parent.
#[tokio::test]
async fn a_child_is_capped_by_its_parent_and_keeps_its_channel_tools() {
    let server = FakeServer::start(vec![answer("Done.")]).await;
    let mut fixture = Fixture::with_system(server.endpoint.clone(), false);
    child_fixture(&mut fixture, cli(&["--tools", "read"]));
    assert_eq!(run(&fixture).await, TurnOutcome::Completed);
    let requests = server.finish().await;
    let mut expected = names(&["read"]);
    expected.extend(CHANNEL_TOOLS.iter().map(|tool| (*tool).to_owned()));
    assert_eq!(tool_names(&requests[0]), expected);
    assert!(expected.contains("agent_mail_read"));
}

/// The history a chat recorded before its selection changed stays as it
/// was: replay reads the recorded patches, and the change is a new one.
#[tokio::test]
async fn a_new_selection_leaves_the_recorded_history_as_it_was() {
    let server = FakeServer::start(vec![answer("One."), answer("Two.")]).await;
    let mut fixture = Fixture::new(server.endpoint.clone());
    assert_eq!(run(&fixture).await, TurnOutcome::Completed);
    let before = fixture.history();
    let tools = |nodes: &[ConversationNode]| -> BTreeSet<String> {
        project_native(nodes)
            .unwrap()
            .system
            .tools
            .into_iter()
            .map(|tool| tool.name)
            .collect()
    };
    assert_eq!(tools(&before), natives_except(&[]));
    save(&fixture, cli(&["-nt"]));
    begin_followup(&mut fixture, "And again.");
    assert_eq!(run(&fixture).await, TurnOutcome::Completed);
    let requests = server.finish().await;
    assert!(tool_names(&requests[1]).is_empty());
    let after = fixture.history();
    assert_eq!(after[..before.len()], before[..]);
    assert_eq!(tools(&after[..before.len()]), natives_except(&[]));
    assert!(tools(&after).is_empty());
}

/// A family the selection rules out entirely is never asked for its tools,
/// so its servers or processes do not start; a family it may select is
/// asked, and only the selected tools are declared.
#[tokio::test]
async fn external_families_the_selection_rules_out_are_not_discovered() {
    // Flags, then whether the browser, MCP and extension families are asked,
    // then the request's tools.
    let cases: [(&[&str], [bool; 3], BTreeSet<String>); 4] = [
        (&[], [true, true, true], {
            let mut all = natives_except(&[]);
            all.extend(names(&[GOTO, ISSUES, NOTES, GREET]));
            all
        }),
        (&["--no-mcp", "-xt", "ext__*"], [true, false, false], {
            let mut tools = natives_except(&[]);
            tools.insert(GOTO.into());
            tools
        }),
        (
            &["--tools", "read"],
            [false, false, false],
            names(&["read"]),
        ),
        (
            &["--tools", "mcp__github__*"],
            [false, true, false],
            names(&[ISSUES]),
        ),
    ];
    for (args, asked, expected) in cases {
        let server = FakeServer::start(vec![answer("Done.")]).await;
        let mut fixture = Fixture::new(server.endpoint.clone());
        let (browser, mcp, extensions) = with_externals(&mut fixture);
        save(&fixture, cli(args));
        assert_eq!(run(&fixture).await, TurnOutcome::Completed, "{args:?}");
        let requests = server.finish().await;
        assert_eq!(tool_names(&requests[0]), expected, "{args:?}");
        assert_eq!(
            [browser.calls() > 0, mcp.calls() > 0, extensions.calls() > 0],
            asked,
            "{args:?}"
        );
    }
}

/// Once a selection is in place, a turn with skills, MCP servers and an
/// extension patches the tools once for the selection and once for the
/// external tools it keeps, and then never again: the patches do not undo
/// each other.
#[tokio::test]
async fn a_stable_selection_converges_without_repeated_patches() {
    let notes = "notes.txt";
    let server = FakeServer::start(vec![
        tool_reply("read-1", "read", json!({"path": notes})),
        tool_reply("read-2", "read", json!({"path": notes})),
        answer("Done."),
    ])
    .await;
    let mut fixture = Fixture::new(server.endpoint.clone());
    std::fs::write(fixture.root.path().join(notes), "Selected tools only.\n").unwrap();
    install_skill(&mut fixture, "Keep the author's voice.");
    let (_, mcp, extensions) = with_externals(&mut fixture);
    save(&fixture, cli(&["--tools", "read,mcp__github__*"]));
    assert_eq!(run(&fixture).await, TurnOutcome::Completed);
    let requests = server.finish().await;
    let expected = names(&["read", "load_skill", ISSUES]);
    for request in &requests {
        assert_eq!(tool_names(request), expected);
    }
    let patches = system_patches(&fixture);
    assert_eq!(
        patches.len(),
        3,
        "the fixture's, the selection's, the MCP tool's"
    );
    assert_eq!(removed(&patches[1]), natives_except(&["read"]));
    assert_eq!(added(&patches[1]), names(&["load_skill"]));
    assert!(
        patches[1]
            .sections
            .iter()
            .any(|(name, text)| name == "skills" && text.is_some())
    );
    assert_eq!(added(&patches[2]), names(&[ISSUES]));
    assert!(patches[2].tools_removed.is_empty());
    assert!(mcp.calls() >= 3, "discovery ran at every request");
    assert_eq!(extensions.calls(), 0);
}

/// The selection is read before a call starts. When that read fails, the
/// run stops with the journal's error and the call stays prepared, to be
/// decided again on recovery: no effect is uncertain.
#[tokio::test]
async fn a_failed_selection_read_at_dispatch_leaves_the_call_prepared() {
    let server = FakeServer::start(vec![tool_reply(
        "write-1",
        "write",
        json!({"path": "note.txt", "content": "written"}),
    )])
    .await;
    let fixture = Fixture::new(server.endpoint.clone());
    *fixture.journal.chain_failure.lock().unwrap() = Some((true, || {
        quip_store::StoreError::Busy("the journal is busy for this test".into())
    }));
    let error = tokio::time::timeout(
        Duration::from_secs(10),
        fixture
            .executor
            .execute(fixture.run.lease(), Cancellation::new()),
    )
    .await
    .unwrap()
    .unwrap_err();
    assert!(
        matches!(
            &error,
            ExecutorError::Journal(quip_store::StoreError::Busy(_))
        ),
        "{error}"
    );
    server.finish().await;
    let [tool] = <[ToolInvocation; 1]>::try_from(fixture.tools()).unwrap();
    assert_eq!(tool.state, ToolState::Prepared);
    assert!(tool.outcome.is_none());
    assert!(!fixture.root.path().join("note.txt").exists());
    assert!(
        !fixture
            .journal
            .store
            .lock()
            .unwrap()
            .session_has_unknown_tool_effects(fixture.run.session_id)
            .unwrap()
    );
}

/// The errors a selection read gives when reading again cannot help: an
/// ancestry with a missing chat or more levels than allowed, and a saved
/// selection this build cannot decode, here one a later build wrote with a
/// field this one does not know.
fn unreadable_selections() -> [fn() -> quip_store::StoreError; 3] {
    [
        || quip_store::StoreError::NotFound {
            kind: "session",
            id: "the parent".into(),
        },
        || quip_store::StoreError::Corrupt("chats nest more than 17 levels deep".into()),
        || {
            serde_json::from_str::<ToolFlags>(r#"{"later": true}"#)
                .unwrap_err()
                .into()
        },
    ]
}

/// A selection that cannot be read at the loop top blocks the run with the
/// reason before any request, rather than failing every turn of the chat
/// tree with a journal error.
#[tokio::test]
async fn an_unreadable_selection_blocks_the_run_before_any_request() {
    for error in unreadable_selections() {
        let server = FakeServer::start(Vec::new()).await;
        let fixture = Fixture::new(server.endpoint.clone());
        *fixture.journal.chain_failure.lock().unwrap() = Some((false, error));
        let reason = format!("cannot read this chat's tool selection: {}", error());
        assert_eq!(
            run(&fixture).await,
            TurnOutcome::Blocked {
                reason: reason.clone()
            }
        );
        assert!(server.finish().await.is_empty(), "{reason}");
        let saved = fixture.saved_run();
        assert_eq!(saved.state, RunState::Blocked, "{reason}");
        assert!(fixture.tools().is_empty(), "{reason}");
    }
}

/// A selection that cannot be read as a call is decided blocks the run
/// with the reason; the call stays prepared and never starts.
#[tokio::test]
async fn an_unreadable_selection_at_dispatch_blocks_the_run_and_leaves_the_call_prepared() {
    for error in unreadable_selections() {
        let server = FakeServer::start(vec![tool_reply(
            "write-1",
            "write",
            json!({"path": "note.txt", "content": "written"}),
        )])
        .await;
        let fixture = Fixture::new(server.endpoint.clone());
        *fixture.journal.chain_failure.lock().unwrap() = Some((true, error));
        let reason = format!("cannot read this chat's tool selection: {}", error());
        assert_eq!(
            run(&fixture).await,
            TurnOutcome::Blocked {
                reason: reason.clone()
            }
        );
        server.finish().await;
        let [tool] = <[ToolInvocation; 1]>::try_from(fixture.tools()).unwrap();
        assert_eq!(tool.state, ToolState::Prepared, "{reason}");
        assert_eq!(fixture.journal.starts.load(Ordering::SeqCst), 0);
        assert!(!fixture.root.path().join("note.txt").exists());
    }
}

/// The tools a selection calls built-in are the native tools.
#[test]
fn native_tools_are_the_built_in_tools_a_selection_names() {
    let native: Vec<String> = NativeTools::new()
        .definitions()
        .into_iter()
        .map(|tool| tool.name)
        .collect();
    assert_eq!(native.len(), BUILTIN_TOOL_NAMES.len());
    assert_eq!(
        native.into_iter().collect::<BTreeSet<_>>(),
        natives_except(&[])
    );
}

/// Runs a turn whose first request waits for the only admission slot while
/// `during` runs. Returns the requests and how often the turn asked for a
/// slot.
async fn queued(
    fixture: &mut Fixture,
    server: FakeServer,
    during: impl FnOnce(),
) -> (Vec<Value>, usize) {
    let gate = Arc::new(InferenceProbe::default());
    fixture.executor.inference_gate = Some(gate.clone());
    let slot = fixture
        .executor
        .admission
        .clone()
        .try_acquire_owned()
        .unwrap();
    let script = async {
        gate.acquired.notified().await;
        during();
        drop(slot);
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
    (server.finish().await, gate.calls.load(Ordering::SeqCst))
}

/// A selection saved while the request waits for its slot reaches that
/// request, patched in place under the slot it waited for.
#[tokio::test]
async fn a_selection_saved_while_queued_reaches_the_waiting_request() {
    let server = FakeServer::start(vec![answer("Done.")]).await;
    let mut fixture = Fixture::new(server.endpoint.clone());
    let store = fixture.journal.clone();
    let session = fixture.run.session_id;
    let (requests, slots) = queued(&mut fixture, server, move || {
        save_in(
            &mut store.store.lock().unwrap(),
            session,
            cli(&["-xt", "bash"]),
        );
    })
    .await;
    assert_eq!(tool_names(&requests[0]), natives_except(&["bash"]));
    assert_eq!(slots, 1, "the request kept its place");
    let patches = system_patches(&fixture);
    assert_eq!(patches.len(), 2);
    assert_eq!(removed(&patches[1]), names(&["bash"]));
}

/// An external family selected while the request waits is discovered
/// without the slot, so the request queues again.
#[tokio::test]
async fn a_family_selected_while_queued_requeues_and_is_discovered() {
    let server = FakeServer::start(vec![answer("Done.")]).await;
    let mut fixture = Fixture::new(server.endpoint.clone());
    let mcp = Counted::new(&[NOTES]);
    fixture.executor.mcp = Some(mcp.clone());
    save(&fixture, cli(&["--no-mcp"]));
    let store = fixture.journal.clone();
    let session = fixture.run.session_id;
    let (requests, slots) = queued(&mut fixture, server, move || {
        save_in(
            &mut store.store.lock().unwrap(),
            session,
            ToolFlags::default(),
        );
    })
    .await;
    assert!(tool_names(&requests[0]).contains(NOTES));
    assert_eq!(slots, 2, "the request queued again");
    assert!(mcp.calls() > 0);
}
