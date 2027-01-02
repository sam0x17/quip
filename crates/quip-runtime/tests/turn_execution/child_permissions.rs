//! A child stores the cap its spawner gave it, never the settings of the
//! moment it started: one started without permissions, or with a request
//! that only repeats the settings, widens with them; one restricted below
//! the settings or by a research workspace does not; a request above the
//! settings is kept for them to reach later; and a request that names only
//! some permissions keeps the spawner's for the rest. The model reads what
//! a child can use now, and when its cap keeps from it something the
//! settings also do. A child that may write the shared directory counts as
//! its writer whatever the settings allow.
use super::permissions_live::{NO_SHELL, advertised, begin, saved, say, set_permissions, start};
use super::*;
use quip_runtime::SettingsStore;

const NO_SPAWN_RESEARCH: AgentPermissions = AgentPermissions {
    spawn: false,
    ..AgentPermissions::RESEARCH
};

const NO_SPAWN: AgentPermissions = AgentPermissions {
    spawn: false,
    ..AgentPermissions::FULL
};

/// Settings without file access, below which a read-only request is a
/// restriction of its own.
const NO_FILES: AgentPermissions = AgentPermissions {
    files: AgentFileAccess::None,
    shell: false,
    ..AgentPermissions::FULL
};

/// The task a child's request was delegated, from its system prompt, or
/// `None` for a root chat's request.
pub(super) fn delegated(request: &Value) -> Option<String> {
    let system = request["messages"][0]["content"].as_str()?;
    let (_, task) = system.split_once("Delegated task (JSON string): ")?;
    serde_json::Deserializer::from_str(task)
        .into_iter::<String>()
        .next()?
        .ok()
}

/// The text of the last tool result a request carries.
pub(super) fn last_result(request: &Value) -> String {
    let result = request["messages"]
        .as_array()
        .unwrap()
        .iter()
        .rev()
        .find(|message| message["role"] == "tool")
        .unwrap_or_else(|| panic!("expected a tool result: {request}"));
    super::without_delimiters(&content_text(&result["content"]))
}

/// The texts of the results a request carries for the calls its model
/// made, oldest first. The agent mail Quip delivers among them, which can
/// follow the newest, is left out.
pub(super) fn call_results(request: &Value) -> Vec<String> {
    let messages = request["messages"].as_array().unwrap();
    let mail: Vec<&Value> = messages
        .iter()
        .filter_map(|message| message["tool_calls"].as_array())
        .flatten()
        .filter(|call| call["function"]["name"] == "quip_agent_mail")
        .map(|call| &call["id"])
        .collect();
    messages
        .iter()
        .filter(|message| message["role"] == "tool" && !mail.contains(&&message["tool_call_id"]))
        .map(|message| super::without_delimiters(&content_text(&message["content"])))
        .collect()
}

fn content_text(content: &Value) -> String {
    match content {
        Value::String(text) => text.clone(),
        Value::Array(parts) => parts
            .iter()
            .filter_map(|part| part["text"].as_str())
            .collect::<Vec<_>>()
            .join("\n"),
        other => panic!("unexpected tool result content: {other}"),
    }
}

/// Answers a turn that a child's status mail started or continued.
async fn acknowledge_status(call: &mut TcpStream, request: &Value) {
    let text = request["messages"].to_string();
    assert!(text.contains("completed its assignment"), "{request}");
    say(call, "Noted.").await;
}

/// The JSON a coordination call answered with, which starts its result.
fn receipt(result: &str) -> Value {
    serde_json::Deserializer::from_str(result)
        .into_iter::<Value>()
        .next()
        .and_then(Result::ok)
        .unwrap_or_else(|| panic!("expected a JSON receipt: {result}"))
}

/// The line a spawn result ends with when the child's cap keeps from it
/// something the settings also do.
fn kept(stored: &str) -> String {
    format!("Stored permissions: {stored}. These stay in force when the user widens the settings.")
}

fn writes(request: &Value) -> bool {
    advertised(request, "write")
}

fn shell(request: &Value) -> bool {
    advertised(request, "bash")
}

pub(super) async fn user_spawn(
    client: &mut Client,
    parent: SessionId,
    objective: &str,
    workspace: AgentWorkspaceChoice,
    permissions: Option<AgentPermissions>,
) -> AgentRecord {
    let spawn = AgentControlRequest {
        id: CommandId::new(),
        session_id: parent,
        command: AgentUserCommand::Spawn(Box::new(AgentSpawnArgs {
            inherit_memory: false,
            context: None,
            effort: None,
            reason: None,
            objective: objective.into(),
            model: None,
            name: None,
            permissions: permissions.map(Into::into),
            workspace: Some(workspace),
        })),
    };
    let ServerResult::AgentCommand(receipt) =
        ask(client, ClientAction::AgentCommand(Box::new(spawn))).await
    else {
        panic!("expected a spawn receipt");
    };
    let AgentCommandResult::Agent(child) = receipt.result else {
        panic!("expected a child");
    };
    *child
}

/// A parent's children, oldest first.
pub(super) async fn children(client: &mut Client, parent: SessionId) -> Vec<AgentRecord> {
    let ServerResult::Agents(children) = ask(
        client,
        ClientAction::ListAgents {
            parent_id: parent,
            after: None,
            limit: 10,
            visible_only: false,
            include_capacity: false,
        },
    )
    .await
    else {
        panic!("expected the children");
    };
    children
}

fn child<'a>(children: &'a [AgentRecord], objective: &str) -> &'a AgentRecord {
    children
        .iter()
        .find(|child| child.objective == objective)
        .unwrap_or_else(|| panic!("expected a child for {objective:?}: {children:?}"))
}

fn set_default_workspace(store: &SettingsStore, workspace: AgentWorkspaceChoice) {
    let snapshot = store.load().unwrap();
    let mut settings = snapshot.settings;
    settings.agents.default_workspace = workspace;
    store.update(&snapshot.stamp, settings).unwrap();
}

/// Under settings without file access, a child started without permissions
/// stores full access, a sibling given read-only permissions on purpose
/// and one in a research workspace store read-only. The user's widening
/// reaches the first child's running turn and the child it starts then,
/// and not the siblings.
#[tokio::test]
async fn a_widening_reaches_a_child_that_left_its_permissions_out_and_not_restricted_siblings() {
    const OMITTED: &str = "Fix the fixture.";
    const EXPLICIT: &str = "Read the fixture as asked.";
    const RESEARCH: &str = "Research the fixture.";
    const GRANDCHILD: &str = "Fix the fixture's checks.";
    let fixture = Fixture::new();
    let (listener, endpoint) = listener().await;
    let store = saved(&fixture, endpoint, NO_FILES);
    let (daemon, mut client) = start(&fixture, &store).await;
    let parent = fixture.session(&mut client).await;
    let omitted = user_spawn(
        &mut client,
        parent.id,
        OMITTED,
        AgentWorkspaceChoice::Shared,
        None,
    )
    .await;
    assert_eq!(omitted.permissions, AgentPermissions::FULL);
    // It writes the shared directory, so the siblings start after it.
    let (mut call, first) = request(&listener).await;
    assert_eq!(delegated(&first).as_deref(), Some(OMITTED));
    assert!(!writes(&first) && !shell(&first));
    let explicit = user_spawn(
        &mut client,
        parent.id,
        EXPLICIT,
        AgentWorkspaceChoice::Shared,
        Some(AgentPermissions::RESEARCH),
    )
    .await;
    assert_eq!(explicit.permissions, AgentPermissions::RESEARCH);
    let research = user_spawn(
        &mut client,
        parent.id,
        RESEARCH,
        AgentWorkspaceChoice::Research,
        None,
    )
    .await;
    assert_eq!(research.permissions, AgentPermissions::RESEARCH);

    set_permissions(&store, AgentPermissions::FULL);
    reply(&mut call, &silent_tool("look", "ls", json!({}))).await;
    let (mut call, second) = request(&listener).await;
    assert_eq!(delegated(&second).as_deref(), Some(OMITTED));
    assert!(
        writes(&second) && shell(&second),
        "the child's running turn"
    );
    let spawn = json!({"objective": GRANDCHILD, "workspace": "shared"});
    reply(&mut call, &silent_tool("grandchild", "agent_spawn", spawn)).await;

    let mut pending = vec![EXPLICIT, RESEARCH, GRANDCHILD];
    while !pending.is_empty() {
        let (mut call, next) = request(&listener).await;
        let task = delegated(&next);
        match task.as_deref() {
            Some(OMITTED | GRANDCHILD) => assert!(writes(&next) && shell(&next), "{task:?}"),
            Some(EXPLICIT | RESEARCH) => {
                assert!(advertised(&next, "read"));
                assert!(!writes(&next) && !shell(&next), "{task:?}");
            }
            // A child's completion wakes the chat with its status mail.
            None => {
                acknowledge_status(&mut call, &next).await;
                continue;
            }
            _ => panic!("unexpected request: {next}"),
        }
        pending.retain(|done| Some(*done) != task.as_deref());
        say(&mut call, "Done.").await;
    }
    let [grandchild] = children(&mut client, omitted.id).await.try_into().unwrap();
    assert_eq!(grandchild.objective, GRANDCHILD);
    assert_eq!(grandchild.permissions, AgentPermissions::FULL);
    daemon.stop().await;
}

/// A goal attempt under read-only settings starts a child without
/// permissions and waits for it. The child stores full access and belongs
/// to the goal, and the user's widening during the child's turn reaches
/// its next request while the goal waits.
#[tokio::test]
async fn a_widening_during_a_goal_reaches_the_child_its_attempt_started() {
    const OBJECTIVE: &str = "Have the fixture checks fixed.";
    const CHILD: &str = "Fix the fixture checks.";
    let fixture = Fixture::new();
    let (listener, endpoint) = listener().await;
    let store = saved(&fixture, endpoint, AgentPermissions::RESEARCH);
    let (daemon, mut client) = start(&fixture, &store).await;
    let session = fixture.session(&mut client).await;
    let create = GoalRequest {
        id: CommandId::new(),
        session_id: session.id,
        command: GoalUserCommand::Create {
            spec: GoalSpec {
                objective: OBJECTIVE.into(),
                criteria: vec!["The fixture checks pass.".into()],
            },
        },
    };
    let goal = GoalId(create.id.0);
    let ServerResult::GoalCommand(_) =
        ask(&mut client, ClientAction::GoalCommand(Box::new(create))).await
    else {
        panic!("expected a goal receipt");
    };
    let (mut call, first) = request(&listener).await;
    assert!(first.to_string().contains(OBJECTIVE) && delegated(&first).is_none());
    assert!(!writes(&first) && !shell(&first));
    let spawn = json!({"objective": CHILD, "workspace": "shared"});
    reply(&mut call, &silent_tool("spawn", "agent_spawn", spawn)).await;
    let (mut call, second) = request(&listener).await;
    assert_eq!(delegated(&second), None);
    let spawned = receipt(&last_result(&second));
    let child: AgentId = serde_json::from_value(spawned["result"]["data"]["id"].clone()).unwrap();
    let wait = json!({"kind": "child", "agent_id": child});
    reply(&mut call, &silent_tool("wait", "agent_wait", wait)).await;

    let (mut call, started) = request(&listener).await;
    assert_eq!(delegated(&started).as_deref(), Some(CHILD));
    assert!(!writes(&started) && !shell(&started));
    let ServerResult::Agent(record) =
        ask(&mut client, ClientAction::GetAgent { agent_id: child }).await
    else {
        panic!("expected the child");
    };
    assert_eq!(record.permissions, AgentPermissions::FULL);
    assert_eq!(record.parent_goal, Some(goal));
    set_permissions(&store, AgentPermissions::FULL);
    reply(&mut call, &silent_tool("look", "ls", json!({}))).await;
    let (mut call, next) = request(&listener).await;
    assert_eq!(delegated(&next).as_deref(), Some(CHILD));
    assert!(writes(&next) && shell(&next), "the child's running turn");
    say(&mut call, "Fixed.").await;
    daemon.stop().await;
}

/// A model under read-only settings that passes its own effective
/// permissions only repeats the settings, so its child stores full access,
/// is told what it can use now and widens with the settings, as in its
/// list entry. A request below the settings stays, and the spawn result
/// says so.
#[tokio::test]
async fn a_spawn_that_repeats_the_settings_follows_them_and_one_below_them_stays() {
    const COPY: &str = "Summarize the fixture.";
    const STRICT: &str = "Plan the fixture without reading it.";
    let fixture = Fixture::new();
    let (listener, endpoint) = listener().await;
    let store = saved(&fixture, endpoint, AgentPermissions::RESEARCH);
    let (daemon, mut client) = start(&fixture, &store).await;
    let parent = fixture.session(&mut client).await;
    let run = begin(&mut client, &parent).await;
    let (mut call, first) = request(&listener).await;
    assert!(advertised(&first, "agent_spawn") && !writes(&first));
    let spawn = json!({
        "objective": COPY,
        "workspace": "shared",
        "permissions": AgentPermissions::RESEARCH,
    });
    reply(&mut call, &tool("copy", "agent_spawn", spawn)).await;

    // The chat's next three requests, the copy's two after them, since it
    // may write the shared directory, and the strict child's, in any order.
    // The children's status mail reaches the chat in its turn or after it.
    let (mut turns, mut copied, mut strict) = (0, 0, false);
    while turns < 3 || copied < 2 || !strict {
        let (mut call, next) = request(&listener).await;
        let turn = call_results(&next).into_iter().nth(turns);
        match (delegated(&next).as_deref(), turn) {
            (None, Some(result)) if turns == 0 => {
                turns += 1;
                assert!(!result.contains("Stored permissions"), "{result}");
                let spawned = receipt(&result);
                assert_eq!(
                    spawned["result"]["data"]["permissions"],
                    json!(AgentPermissions::FULL)
                );
                assert_eq!(
                    spawned["effective_permissions"],
                    json!(AgentPermissions::RESEARCH)
                );
                let spawn = json!({"objective": STRICT, "workspace": "shared",
                    "permissions": {"files": "none"}});
                reply(&mut call, &silent_tool("strict", "agent_spawn", spawn)).await;
            }
            (None, Some(result)) if turns == 1 => {
                turns += 1;
                assert!(
                    result.ends_with(&kept("no file access, no shell commands")),
                    "{result}"
                );
                assert!(receipt(&result).get("effective_permissions").is_none());
                reply(&mut call, &silent_tool("list", "agent_list", json!({}))).await;
            }
            (None, Some(result)) => {
                turns += 1;
                let list = receipt(&result);
                let entries = list.as_array().unwrap();
                assert_eq!(entries.len(), 2, "{list}");
                for entry in entries {
                    match entry["objective"].as_str() {
                        Some(COPY) => assert_eq!(
                            entry["effective_permissions"],
                            json!(AgentPermissions::RESEARCH)
                        ),
                        Some(STRICT) => {
                            assert_eq!(entry["permissions"], json!(NO_FILES));
                            assert!(entry.get("effective_permissions").is_none());
                        }
                        _ => panic!("unexpected entry: {entry}"),
                    }
                }
                say(&mut call, "Started.").await;
            }
            (None, None) => {
                assert_eq!(turns, 3, "{next}");
                acknowledge_status(&mut call, &next).await;
            }
            (Some(COPY), _) if copied == 0 => {
                copied += 1;
                assert!(!writes(&next) && !shell(&next));
                set_permissions(&store, AgentPermissions::FULL);
                reply(&mut call, &silent_tool("look", "ls", json!({}))).await;
            }
            (Some(COPY), _) => {
                copied += 1;
                assert!(writes(&next) && shell(&next), "the widening reaches it");
                say(&mut call, "Summarized.").await;
            }
            (Some(STRICT), _) => {
                assert!(!advertised(&next, "read") && !writes(&next) && !shell(&next));
                say(&mut call, "Planned.").await;
                strict = true;
            }
            (other, _) => panic!("unexpected request for {other:?}"),
        }
    }
    assert_eq!(
        finished_run(&mut client, run.id).await.state,
        RunState::Completed
    );
    let children = children(&mut client, parent.id).await;
    assert_eq!(child(&children, COPY).permissions, AgentPermissions::FULL);
    assert_eq!(child(&children, STRICT).permissions, NO_FILES);
    daemon.stop().await;
}

/// Under full settings, which nearly everyone runs with, a restriction is
/// stored as asked, and its spawn result is the receipt alone, exactly as a
/// restart recovers it: the settings hold nothing back, so there is
/// neither `effective_permissions` nor a note.
#[tokio::test]
async fn a_restricted_spawn_under_full_settings_reads_as_its_receipt() {
    const CHILD: &str = "Edit the fixture without a shell.";
    let fixture = Fixture::new();
    let (listener, endpoint) = listener().await;
    let store = saved(&fixture, endpoint, AgentPermissions::FULL);
    let (daemon, mut client) = start(&fixture, &store).await;
    let parent = fixture.session(&mut client).await;
    let run = begin(&mut client, &parent).await;
    let (mut call, _) = request(&listener).await;
    let spawn = json!({"objective": CHILD, "workspace": "shared",
        "permissions": {"shell": false}});
    reply(&mut call, &tool("spawn", "agent_spawn", spawn)).await;
    let (mut call, second) = request(&listener).await;
    assert_eq!(delegated(&second), None);
    let result = last_result(&second);
    let spawned = receipt(&result);
    assert_eq!(result, spawned.to_string());
    assert_eq!(spawned["result"]["data"]["permissions"], json!(NO_SHELL));
    assert!(spawned.get("effective_permissions").is_none());
    // A later assignment to the same child still needs to respect its cap.
    reply(&mut call, &silent_tool("list", "agent_list", json!({}))).await;
    let (mut call, third) = request(&listener).await;
    let list = receipt(&last_result(&third));
    assert_eq!(list[0]["permissions"], json!(NO_SHELL));
    assert!(list[0].get("effective_permissions").is_none());
    say(&mut call, "Started.").await;
    assert_eq!(
        finished_run(&mut client, run.id).await.state,
        RunState::Completed
    );
    let (mut call, first) = request(&listener).await;
    assert_eq!(delegated(&first).as_deref(), Some(CHILD));
    assert!(writes(&first) && !shell(&first));
    say(&mut call, "Edited.").await;
    daemon.stop().await;
}

/// A user's spawn retried after a settings change finds the child its
/// first attempt stored, though the same request would store another cap
/// under the new settings.
#[tokio::test]
async fn a_retried_spawn_finds_the_cap_its_first_attempt_stored() {
    const CHILD: &str = "Read the fixture.";
    let fixture = Fixture::new();
    let (listener, endpoint) = listener().await;
    let store = saved(&fixture, endpoint, AgentPermissions::RESEARCH);
    let (daemon, mut client) = start(&fixture, &store).await;
    let parent = fixture.session(&mut client).await;
    let spawn = ClientAction::AgentCommand(Box::new(AgentControlRequest {
        id: CommandId::new(),
        session_id: parent.id,
        command: AgentUserCommand::Spawn(Box::new(AgentSpawnArgs {
            inherit_memory: false,
            context: None,
            effort: None,
            reason: None,
            objective: CHILD.into(),
            model: None,
            name: None,
            permissions: Some(AgentPermissions::RESEARCH.into()),
            workspace: Some(AgentWorkspaceChoice::Shared),
        })),
    }));
    let ServerResult::AgentCommand(first) = ask(&mut client, spawn.clone()).await else {
        panic!("expected a spawn receipt");
    };
    set_permissions(&store, AgentPermissions::FULL);
    let ServerResult::AgentCommand(retried) = ask(&mut client, spawn).await else {
        panic!("expected the same receipt");
    };
    assert_eq!(retried, first);
    let AgentCommandResult::Agent(child) = retried.result else {
        panic!("expected a child");
    };
    assert_eq!(child.permissions, AgentPermissions::FULL);
    let (mut call, started) = request(&listener).await;
    assert_eq!(delegated(&started).as_deref(), Some(CHILD));
    say(&mut call, "Read.").await;
    daemon.stop().await;
}

/// Under read-only settings, a request that names only sub-agents keeps
/// file writes and the shell from the spawner's cap, which the settings
/// deny until the user widens them; sub-agents stay off. The same request
/// in a research workspace, named or the configured default, is accepted
/// with the workspace's read-only access. The settings take away none of
/// what these requests do, so no result has a note.
#[tokio::test]
async fn a_partial_spawn_request_keeps_the_spawners_cap_for_the_fields_it_leaves_out() {
    const NO_AGENTS: &str = "Edit the fixture without sub-agents.";
    const NAMED: &str = "Read the fixture in research.";
    const DEFAULT: &str = "Read the fixture in the default workspace.";
    let fixture = Fixture::new();
    let (listener, endpoint) = listener().await;
    let store = saved(&fixture, endpoint, AgentPermissions::RESEARCH);
    let (daemon, mut client) = start(&fixture, &store).await;
    let parent = fixture.session(&mut client).await;
    let run = begin(&mut client, &parent).await;
    let (mut call, _) = request(&listener).await;
    let spawn = json!({"objective": NO_AGENTS, "workspace": "shared",
        "permissions": {"spawn": false}});
    reply(&mut call, &tool("no-agents", "agent_spawn", spawn)).await;

    // The children's status mail reaches the chat in its turn or after it.
    let (mut turns, mut widened) = (0, false);
    let mut pending = vec![NO_AGENTS, NAMED, DEFAULT];
    while turns < 3 || !pending.is_empty() {
        let (mut call, next) = request(&listener).await;
        let task = delegated(&next);
        let turn = call_results(&next).into_iter().nth(turns);
        match (task.as_deref(), turn) {
            (None, Some(result)) => {
                turns += 1;
                assert!(!result.contains("Stored permissions"), "{result}");
                if turns == 1 {
                    assert_eq!(
                        receipt(&result)["effective_permissions"],
                        json!(NO_SPAWN_RESEARCH)
                    );
                    let spawn = json!({"objective": NAMED, "workspace": "research",
                        "permissions": {"spawn": false}});
                    reply(&mut call, &silent_tool("named", "agent_spawn", spawn)).await;
                    continue;
                }
                assert!(receipt(&result).get("effective_permissions").is_none());
                if turns == 2 {
                    set_default_workspace(&store, AgentWorkspaceChoice::Research);
                    let spawn = json!({"objective": DEFAULT, "permissions": {"spawn": false}});
                    reply(&mut call, &silent_tool("default", "agent_spawn", spawn)).await;
                } else {
                    say(&mut call, "Started.").await;
                }
            }
            (None, None) => {
                assert_eq!(turns, 3, "{next}");
                acknowledge_status(&mut call, &next).await;
            }
            (Some(NO_AGENTS), _) if !widened => {
                assert!(!writes(&next) && !shell(&next));
                set_permissions(&store, AgentPermissions::FULL);
                widened = true;
                reply(&mut call, &silent_tool("look", "ls", json!({}))).await;
            }
            (Some(NO_AGENTS), _) => {
                assert!(
                    writes(&next) && shell(&next) && !advertised(&next, "agent_spawn"),
                    "the widening reaches file writes and the shell"
                );
                say(&mut call, "Edited.").await;
                pending.retain(|done| *done != NO_AGENTS);
            }
            (Some(objective @ (NAMED | DEFAULT)), _) => {
                assert!(advertised(&next, "read"));
                assert!(!writes(&next) && !shell(&next) && !advertised(&next, "agent_spawn"));
                say(&mut call, "Read.").await;
                pending.retain(|done| *done != objective);
            }
            (Some(other), _) => panic!("unexpected request for {other:?}"),
        }
    }
    assert_eq!(
        finished_run(&mut client, run.id).await.state,
        RunState::Completed
    );
    let children = children(&mut client, parent.id).await;
    assert_eq!(child(&children, NO_AGENTS).permissions, NO_SPAWN);
    for objective in [NAMED, DEFAULT] {
        let child = child(&children, objective);
        assert_eq!(child.permissions, NO_SPAWN_RESEARCH);
        assert_eq!(child.workspace, AgentWorkspace::Research);
    }
    daemon.stop().await;
}

/// Under read-only settings, a request for full access is accepted and
/// stored as asked. The spawn result and the child's list entry say what
/// it can use now, and the user's widening reaches it.
#[tokio::test]
async fn a_full_request_under_read_only_settings_is_stored_and_widens_with_them() {
    const CHILD: &str = "Repair the fixture.";
    let fixture = Fixture::new();
    let (listener, endpoint) = listener().await;
    let store = saved(&fixture, endpoint, AgentPermissions::RESEARCH);
    let (daemon, mut client) = start(&fixture, &store).await;
    let parent = fixture.session(&mut client).await;
    let run = begin(&mut client, &parent).await;
    let (mut call, _) = request(&listener).await;
    let spawn = json!({
        "objective": CHILD,
        "workspace": "shared",
        "permissions": AgentPermissions::FULL,
    });
    reply(&mut call, &tool("spawn", "agent_spawn", spawn)).await;
    // The child writes the shared directory, so it starts after this turn.
    let (mut call, second) = request(&listener).await;
    assert_eq!(delegated(&second), None);
    let result = last_result(&second);
    assert!(!result.contains("Stored permissions"), "{result}");
    let spawned = receipt(&result);
    assert_eq!(
        spawned["result"]["data"]["permissions"],
        json!(AgentPermissions::FULL)
    );
    assert_eq!(
        spawned["effective_permissions"],
        json!(AgentPermissions::RESEARCH)
    );
    reply(&mut call, &silent_tool("list", "agent_list", json!({}))).await;
    let (mut call, third) = request(&listener).await;
    assert_eq!(delegated(&third), None);
    let list = receipt(&last_result(&third));
    assert_eq!(
        list[0]["effective_permissions"],
        json!(AgentPermissions::RESEARCH)
    );
    say(&mut call, "Started.").await;
    assert_eq!(
        finished_run(&mut client, run.id).await.state,
        RunState::Completed
    );

    let (mut call, first) = request(&listener).await;
    assert_eq!(delegated(&first).as_deref(), Some(CHILD));
    assert!(!writes(&first) && !shell(&first));
    set_permissions(&store, AgentPermissions::FULL);
    reply(&mut call, &silent_tool("look", "ls", json!({}))).await;
    let (mut call, next) = request(&listener).await;
    assert_eq!(delegated(&next).as_deref(), Some(CHILD));
    assert!(writes(&next) && shell(&next));
    say(&mut call, "Repaired.").await;
    let [child] = children(&mut client, parent.id).await.try_into().unwrap();
    assert_eq!(child.permissions, AgentPermissions::FULL);
    daemon.stop().await;
}

/// A child in the shared directory whose cap allows writes counts as a
/// writer there while the settings deny writes, so a widening in the
/// middle of its turn cannot make a second writer the scheduler did not
/// count. A sibling that may only read, a restriction of its own above
/// settings without file access, waits for it.
#[tokio::test]
async fn a_shared_child_that_may_write_holds_the_directory_while_settings_deny_writes() {
    const WRITER: &str = "Rewrite the fixture.";
    const READER: &str = "Read the fixture after it.";
    let fixture = Fixture::new();
    let (listener, endpoint) = listener().await;
    let store = saved(&fixture, endpoint, NO_FILES);
    let (daemon, mut client) = start(&fixture, &store).await;
    let parent = fixture.session(&mut client).await;
    let writer = user_spawn(
        &mut client,
        parent.id,
        WRITER,
        AgentWorkspaceChoice::Shared,
        None,
    )
    .await;
    let (mut call, first) = request(&listener).await;
    assert_eq!(delegated(&first).as_deref(), Some(WRITER));
    assert!(!writes(&first));
    let reader = user_spawn(
        &mut client,
        parent.id,
        READER,
        AgentWorkspaceChoice::Shared,
        Some(AgentPermissions::RESEARCH),
    )
    .await;
    sleep(Duration::from_millis(300)).await;
    let ServerResult::Agent(waiting) = ask(
        &mut client,
        ClientAction::GetAgent {
            agent_id: reader.id,
        },
    )
    .await
    else {
        panic!("expected the reader");
    };
    assert_eq!(waiting.state, AgentState::Pending);
    // Had the reader started, its request would have the slot next.
    reply(&mut call, &silent_tool("look", "ls", json!({}))).await;
    let (mut call, second) = request(&listener).await;
    assert_eq!(delegated(&second).as_deref(), Some(WRITER));
    say(&mut call, "Rewritten.").await;
    // The writer's status mail can wake the chat before the reader starts.
    let (mut call, third) = loop {
        let (mut call, next) = request(&listener).await;
        if delegated(&next).is_some() {
            break (call, next);
        }
        acknowledge_status(&mut call, &next).await;
    };
    assert_eq!(delegated(&third).as_deref(), Some(READER));
    say(&mut call, "Read.").await;
    let ServerResult::Agent(record) = ask(
        &mut client,
        ClientAction::GetAgent {
            agent_id: writer.id,
        },
    )
    .await
    else {
        panic!("expected the writer");
    };
    assert_eq!(record.permissions, AgentPermissions::FULL);
    assert_eq!(reader.permissions, AgentPermissions::RESEARCH);
    daemon.stop().await;
}
