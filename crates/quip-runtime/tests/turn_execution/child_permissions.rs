//! A child stores the cap its spawner gave it, never the settings of the
//! moment it started, so a request above the settings is kept for them to
//! reach later, and a request that names only some permissions keeps the
//! spawner's for the rest. The model reads what a child can use now, and
//! when its own request made the cap narrower than the spawner's.
use super::permissions_live::{NO_SHELL, advertised, begin, saved, say, set_permissions, start};
use super::*;
use quip_runtime::SettingsStore;

const NO_SPAWN_RESEARCH: AgentPermissions = AgentPermissions {
    spawn: false,
    ..AgentPermissions::RESEARCH
};

/// The task a child's request was delegated, from its system prompt, or
/// `None` for a root chat's request.
fn delegated(request: &Value) -> Option<String> {
    let system = request["messages"][0]["content"].as_str()?;
    let (_, task) = system.split_once("Delegated task (JSON string): ")?;
    serde_json::Deserializer::from_str(task)
        .into_iter::<String>()
        .next()?
        .ok()
}

/// The text of the last tool result a request carries.
fn last_result(request: &Value) -> String {
    let result = request["messages"]
        .as_array()
        .unwrap()
        .iter()
        .rev()
        .find(|message| message["role"] == "tool")
        .unwrap_or_else(|| panic!("expected a tool result: {request}"));
    match &result["content"] {
        Value::String(text) => text.clone(),
        Value::Array(parts) => parts
            .iter()
            .filter_map(|part| part["text"].as_str())
            .collect::<Vec<_>>()
            .join("\n"),
        other => panic!("unexpected tool result content: {other}"),
    }
}

/// The JSON a coordination call answered with, which starts its result.
fn receipt(result: &str) -> Value {
    serde_json::Deserializer::from_str(result)
        .into_iter::<Value>()
        .next()
        .unwrap()
        .unwrap()
}

/// The line a spawn result ends with when the request was narrower than the
/// spawner's cap.
fn narrower(stored: &str) -> String {
    format!(
        "Stored permissions: {stored}. This is narrower than yours, so a settings change will \
         not widen this child. Omit permissions to follow the settings."
    )
}

fn writes(request: &Value) -> bool {
    advertised(request, "write")
}

fn shell(request: &Value) -> bool {
    advertised(request, "bash")
}

/// A parent's children, oldest first.
async fn children(client: &mut Client, parent: SessionId) -> Vec<AgentRecord> {
    let ServerResult::Agents(children) = ask(
        client,
        ClientAction::ListAgents {
            parent_id: parent,
            after: None,
            limit: 10,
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

/// A model under read-only settings that passes its own effective
/// permissions keeps them as the child's cap, a deliberate one, and is told
/// so. The child's list entry shows nothing more, since the settings leave
/// it all of its cap.
#[tokio::test]
async fn a_spawn_that_repeats_the_settings_keeps_them_and_says_it_is_narrower() {
    const CHILD: &str = "Summarize the fixture.";
    let fixture = Fixture::new();
    let (listener, endpoint) = listener().await;
    let store = saved(&fixture, endpoint, AgentPermissions::RESEARCH);
    let (daemon, mut client) = start(&fixture, &store).await;
    let parent = fixture.session(&mut client).await;
    let run = begin(&mut client, &parent).await;
    let (mut call, first) = request(&listener).await;
    assert!(advertised(&first, "agent_spawn") && !writes(&first));
    let spawn = json!({
        "objective": CHILD,
        "workspace": "shared",
        "permissions": AgentPermissions::RESEARCH,
    });
    reply(&mut call, &tool("spawn", "agent_spawn", spawn)).await;

    // The chat's next two requests and the child's first, in any order.
    let (mut turns, mut child_done) = (0, false);
    while turns < 2 || !child_done {
        let (mut call, next) = request(&listener).await;
        match delegated(&next).as_deref() {
            Some(CHILD) => {
                assert!(!writes(&next) && !shell(&next));
                say(&mut call, "Summarized.").await;
                child_done = true;
            }
            None if turns == 0 => {
                turns += 1;
                let result = last_result(&next);
                assert!(
                    result.ends_with(&narrower("read files, no shell commands")),
                    "{result}"
                );
                assert!(receipt(&result).get("effective_permissions").is_none());
                reply(&mut call, &tool("list", "agent_list", json!({}))).await;
            }
            None => {
                turns += 1;
                let list = receipt(&last_result(&next));
                let [entry] = list.as_array().unwrap().as_slice() else {
                    panic!("expected one entry: {list}");
                };
                assert_eq!(entry["objective"], CHILD);
                assert!(entry.get("effective_permissions").is_none(), "{entry}");
                say(&mut call, "Started.").await;
            }
            other => panic!("unexpected request for {other:?}"),
        }
    }
    assert_eq!(
        finished_run(&mut client, run.id).await.state,
        RunState::Completed
    );
    let [child] = children(&mut client, parent.id).await.try_into().unwrap();
    assert_eq!(child.permissions, AgentPermissions::RESEARCH);
    daemon.stop().await;
}

/// Under read-only settings, a request that names only the shell keeps
/// file writes from the spawner's cap, which the settings deny until the
/// user widens them; the shell stays off. A request that names only
/// sub-agents in a research workspace, named or the configured default, is
/// accepted with the workspace's read-only access.
#[tokio::test]
async fn a_partial_spawn_request_keeps_the_spawners_cap_for_the_fields_it_leaves_out() {
    const SHELL_OFF: &str = "Edit the fixture without a shell.";
    const NAMED: &str = "Read the fixture in research.";
    const DEFAULT: &str = "Read the fixture in the default workspace.";
    let fixture = Fixture::new();
    let (listener, endpoint) = listener().await;
    let store = saved(&fixture, endpoint, AgentPermissions::RESEARCH);
    let (daemon, mut client) = start(&fixture, &store).await;
    let parent = fixture.session(&mut client).await;
    let run = begin(&mut client, &parent).await;
    let (mut call, _) = request(&listener).await;
    let spawn = json!({"objective": SHELL_OFF, "workspace": "shared",
        "permissions": {"shell": false}});
    reply(&mut call, &tool("shell-off", "agent_spawn", spawn)).await;

    let (mut turns, mut widened) = (0, false);
    let mut pending = vec![SHELL_OFF, NAMED, DEFAULT];
    while turns < 3 || !pending.is_empty() {
        let (mut call, next) = request(&listener).await;
        let task = delegated(&next);
        match task.as_deref() {
            None => {
                turns += 1;
                let result = last_result(&next);
                if turns == 1 {
                    assert!(result.ends_with(&narrower("no shell commands")), "{result}");
                    assert_eq!(
                        receipt(&result)["effective_permissions"],
                        json!(AgentPermissions::RESEARCH)
                    );
                    let spawn = json!({"objective": NAMED, "workspace": "research",
                        "permissions": {"spawn": false}});
                    reply(&mut call, &tool("named", "agent_spawn", spawn)).await;
                    continue;
                }
                let stored = "read files, no shell commands, no sub-agents";
                assert!(result.ends_with(&narrower(stored)), "{result}");
                assert!(receipt(&result).get("effective_permissions").is_none());
                if turns == 2 {
                    set_default_workspace(&store, AgentWorkspaceChoice::Research);
                    let spawn = json!({"objective": DEFAULT, "permissions": {"spawn": false}});
                    reply(&mut call, &tool("default", "agent_spawn", spawn)).await;
                } else {
                    say(&mut call, "Started.").await;
                }
            }
            Some(SHELL_OFF) if !widened => {
                assert!(!writes(&next) && !shell(&next));
                set_permissions(&store, AgentPermissions::FULL);
                widened = true;
                reply(&mut call, &tool("look", "ls", json!({}))).await;
            }
            Some(SHELL_OFF) => {
                assert!(
                    writes(&next) && !shell(&next),
                    "the widening reaches file writes"
                );
                say(&mut call, "Edited.").await;
                pending.retain(|done| *done != SHELL_OFF);
            }
            Some(objective @ (NAMED | DEFAULT)) => {
                assert!(advertised(&next, "read"));
                assert!(!writes(&next) && !shell(&next) && !advertised(&next, "agent_spawn"));
                say(&mut call, "Read.").await;
                pending.retain(|done| *done != objective);
            }
            Some(other) => panic!("unexpected request for {other:?}"),
        }
    }
    assert_eq!(
        finished_run(&mut client, run.id).await.state,
        RunState::Completed
    );
    let children = children(&mut client, parent.id).await;
    assert_eq!(child(&children, SHELL_OFF).permissions, NO_SHELL);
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
    reply(&mut call, &tool("list", "agent_list", json!({}))).await;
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
    reply(&mut call, &tool("look", "ls", json!({}))).await;
    let (mut call, next) = request(&listener).await;
    assert_eq!(delegated(&next).as_deref(), Some(CHILD));
    assert!(writes(&next) && shell(&next));
    say(&mut call, "Repaired.").await;
    let [child] = children(&mut client, parent.id).await.try_into().unwrap();
    assert_eq!(child.permissions, AgentPermissions::FULL);
    daemon.stop().await;
}
