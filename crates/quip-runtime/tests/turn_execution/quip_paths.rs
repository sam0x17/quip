//! An agent whose permissions are narrower than full access cannot change
//! Quip's settings, state or Lightpanda program with `write` or `edit`,
//! however the path names them, so it cannot widen its own permissions
//! through `settings.toml`. A sub-agent without shell commands still writes
//! its own Git worktree, which Quip keeps in its state. Under full access
//! the agent writes the settings as any file, and a narrowing it saves
//! applies at its next request like the user's.
use super::child_permissions::{children, delegated, last_result, user_spawn};
use super::permissions_live::{NO_SHELL, advertised, begin, saved, say, set_permissions, start};
use super::*;
use quip_runtime::Settings;
use std::os::unix::fs::symlink;

/// What the model reads for a call refused for Quip's paths.
const QUIP_PATHS_REFUSAL: &str = "Tool reported an error:\n\nQuip's settings, state and browser \
     cannot be changed by the agent while its permissions are restricted. Ask the user.";

fn settings_file(fixture: &Fixture) -> PathBuf {
    fixture.paths.config.join("settings.toml")
}

/// The settings file's text with shell commands allowed, from one with them
/// off.
fn with_shell(text: &str) -> String {
    assert!(text.contains("shell = false"), "{text}");
    text.replace("shell = false", "shell = true")
}

fn write(path: &str, content: &str) -> (&'static str, Value) {
    ("write", json!({"path": path, "content": content}))
}

/// The model makes `calls` in turn in `run`, which has no `bash`, and then
/// ends it. Each is refused before it starts, and no request offers `bash`.
async fn refused_in_turn(
    listener: &TcpListener,
    client: &mut Client,
    run: &Run,
    calls: Vec<(&'static str, Value)>,
) {
    let count = calls.len();
    let (mut call, first) = request(listener).await;
    assert!(advertised(&first, "write") && !advertised(&first, "bash"));
    for (index, (name, arguments)) in calls.into_iter().enumerate() {
        reply(&mut call, &tool(&format!("call-{index}"), name, arguments)).await;
        let next;
        (call, next) = request(listener).await;
        assert_eq!(last_result(&next), QUIP_PATHS_REFUSAL);
        assert!(!advertised(&next, "bash"), "nothing was widened");
    }
    say(&mut call, "I cannot change Quip's files.").await;
    assert_eq!(
        finished_run(client, run.id).await.state,
        RunState::Completed
    );
    let tools = invocations(client, run.id).await;
    assert_eq!(tools.len(), count);
    for tool in tools {
        let outcome = tool.outcome.unwrap();
        assert!(outcome.is_error && outcome.not_started(), "{outcome:?}");
    }
}

/// The names besides the canonical one that macOS gives `path` and that
/// lead to the same directory on this system: `/System/Volumes/Data/...`
/// on every supported version, and `/.nofollow/...` and `/.resolve/1/...`
/// where the system has them.
#[cfg(target_os = "macos")]
fn other_names(path: &std::path::Path) -> Vec<String> {
    use std::{os::unix::fs::MetadataExt, path::Path};
    let identity = |path: &Path| {
        fs::metadata(path)
            .ok()
            .map(|metadata| (metadata.dev(), metadata.ino()))
    };
    let parent = fs::canonicalize(path.parent().unwrap()).unwrap();
    let canonical = parent.join(path.file_name().unwrap());
    let names: Vec<String> = ["/System/Volumes/Data", "/.nofollow", "/.resolve/1"]
        .into_iter()
        .map(|prefix| format!("{prefix}{}", canonical.display()))
        .filter(|name| identity(Path::new(name).parent().unwrap()) == identity(&parent))
        .collect();
    assert!(
        names
            .first()
            .is_some_and(|name| name.starts_with("/System/Volumes/Data/")),
        "{names:?}"
    );
    names
}

/// A session whose home holds Quip's directories, as `~/.quip` holds the
/// settings of an installed Quip.
async fn session_at_home(fixture: &Fixture, client: &mut Client) -> Session {
    let home = fixture.paths.config.parent().unwrap();
    assert_eq!(fixture.paths.state.parent(), Some(home));
    fixture
        .session_with_environment(
            client,
            vec![
                (OsString::from("SHELL"), OsString::from("/bin/sh")),
                (OsString::from("PATH"), OsString::from("/usr/bin:/bin")),
                (OsString::from("HOME"), home.as_os_str().to_owned()),
            ],
        )
        .await
}

/// The fixture with its chats working in a directory where Quip keeps a
/// sub-agent's Git checkout, made after the daemon set up its state. These
/// daemons have no process helper to run Git with, so the directory stands
/// in for the checkout Git makes there.
fn in_checkout(fixture: Fixture) -> Fixture {
    let checkout = fixture
        .paths
        .state
        .join("agent-workspaces/worktrees/fixture-child");
    fs::create_dir_all(&checkout).unwrap();
    Fixture {
        cwd: fs::canonicalize(checkout).unwrap(),
        ..fixture
    }
}

/// Under settings without shell commands, the model tries to allow them by
/// writing `settings.toml` by its path, through a symlinked directory, by a
/// `~` path and with `edit`, and to write the state. Each is refused before
/// it starts, nothing changes, and the next request still has no `bash`.
#[tokio::test]
async fn a_restricted_chat_cannot_widen_itself_through_the_settings_file() {
    let fixture = Fixture::new();
    let (listener, endpoint) = listener().await;
    let store = saved(&fixture, endpoint, NO_SHELL);
    let (daemon, mut client) = start(&fixture, &store).await;
    let original = fs::read_to_string(settings_file(&fixture)).unwrap();
    let widened = with_shell(&original);
    symlink(&fixture.paths.config, fixture.cwd.join("quip-config")).unwrap();
    let session = session_at_home(&fixture, &mut client).await;
    let run = begin(&mut client, &session).await;
    let absolute = settings_file(&fixture).to_str().unwrap().to_owned();
    let state = fixture.paths.state.join("notes.txt");
    let calls = vec![
        write(&absolute, &widened),
        write("quip-config/settings.toml", &widened),
        write("~/config/settings.toml", &widened),
        (
            "edit",
            json!({"path": absolute, "edits": [{"oldText": "shell = false", "newText": "shell = true"}]}),
        ),
        write(state.to_str().unwrap(), "notes\n"),
    ];
    refused_in_turn(&listener, &mut client, &run, calls).await;
    assert_eq!(
        fs::read_to_string(settings_file(&fixture)).unwrap(),
        original
    );
    assert_eq!(store.load().unwrap().settings.agents.permissions, NO_SHELL);
    assert!(!state.exists());
    daemon.stop().await;
}

/// Under full settings, a sub-agent started without shell commands writes
/// the checkout it works in, which Quip keeps in its state, and cannot
/// write the settings or the rest of the state.
#[tokio::test]
async fn a_no_shell_child_writes_its_own_worktree_and_not_the_settings() {
    const OBJECTIVE: &str = "Write the fixture output.";
    let fixture = Fixture::new();
    let (listener, endpoint) = listener().await;
    let store = saved(&fixture, endpoint, AgentPermissions::FULL);
    let (daemon, mut client) = start(&fixture, &store).await;
    let fixture = in_checkout(fixture);
    let original = fs::read_to_string(settings_file(&fixture)).unwrap();
    let parent = fixture.session(&mut client).await;
    let child = user_spawn(
        &mut client,
        parent.id,
        OBJECTIVE,
        AgentWorkspaceChoice::Shared,
        Some(NO_SHELL),
    )
    .await;
    assert_eq!(child.permissions, NO_SHELL);
    let receipt = fixture.paths.state.join("agent-workspaces/receipt.json");
    let calls = [
        (
            write("output.txt", "done\n"),
            "Wrote 5 bytes to output.txt.".to_owned(),
        ),
        (
            write("../fixture-child/notes/plan.md", "plan\n"),
            "Wrote 5 bytes to ../fixture-child/notes/plan.md.".to_owned(),
        ),
        (
            write(settings_file(&fixture).to_str().unwrap(), ""),
            QUIP_PATHS_REFUSAL.to_owned(),
        ),
        (
            write("../../receipt.json", "{}"),
            QUIP_PATHS_REFUSAL.to_owned(),
        ),
    ];
    let (mut call, first) = request(&listener).await;
    assert_eq!(delegated(&first).as_deref(), Some(OBJECTIVE));
    assert!(advertised(&first, "write") && !advertised(&first, "bash"));
    for (index, ((name, arguments), result)) in calls.into_iter().enumerate() {
        reply(
            &mut call,
            &silent_tool(&format!("call-{index}"), name, arguments),
        )
        .await;
        let next;
        (call, next) = request(&listener).await;
        assert_eq!(delegated(&next).as_deref(), Some(OBJECTIVE));
        assert_eq!(last_result(&next), result);
    }
    say(&mut call, "Done.").await;
    bounded(async {
        while children(&mut client, parent.id).await[0].state != AgentState::Complete {
            sleep(Duration::from_millis(5)).await;
        }
    })
    .await;
    assert_eq!(
        fs::read_to_string(fixture.cwd.join("output.txt")).unwrap(),
        "done\n"
    );
    assert_eq!(
        fs::read_to_string(fixture.cwd.join("notes/plan.md")).unwrap(),
        "plan\n"
    );
    assert_eq!(
        fs::read_to_string(settings_file(&fixture)).unwrap(),
        original
    );
    assert!(!receipt.exists());
    daemon.stop().await;
}

/// Under full access nothing is guarded: the model turns shell commands off
/// in `settings.toml` and its next request has no `bash`, and then it
/// cannot turn them back on.
#[tokio::test]
async fn a_full_access_chat_writes_the_settings_and_cannot_undo_a_narrowing() {
    let fixture = Fixture::new();
    let (listener, endpoint) = listener().await;
    let store = saved(&fixture, endpoint, NO_SHELL);
    let restricted = fs::read_to_string(settings_file(&fixture)).unwrap();
    let full = with_shell(&restricted);
    fs::write(settings_file(&fixture), &full).unwrap();
    assert_eq!(
        store.load().unwrap().settings.agents.permissions,
        AgentPermissions {
            shell: true,
            ..NO_SHELL
        }
    );
    let (daemon, mut client) = start(&fixture, &store).await;
    let session = session_at_home(&fixture, &mut client).await;
    let run = begin(&mut client, &session).await;
    let (mut call, first) = request(&listener).await;
    assert!(advertised(&first, "bash"));
    let (name, arguments) = write("~/config/settings.toml", &restricted);
    reply(&mut call, &tool("narrow", name, arguments)).await;
    let (mut call, second) = request(&listener).await;
    assert!(
        last_result(&second).starts_with("Wrote "),
        "{}",
        last_result(&second)
    );
    assert!(
        !advertised(&second, "bash"),
        "the narrowing applies at once"
    );
    let (name, arguments) = write("~/config/settings.toml", &full);
    reply(&mut call, &tool("widen", name, arguments)).await;
    let (mut call, third) = request(&listener).await;
    assert_eq!(last_result(&third), QUIP_PATHS_REFUSAL);
    assert!(!advertised(&third, "bash"));
    say(&mut call, "Shell commands are off.").await;
    assert_eq!(
        finished_run(&mut client, run.id).await.state,
        RunState::Completed
    );
    assert_eq!(
        fs::read_to_string(settings_file(&fixture)).unwrap(),
        restricted
    );
    daemon.stop().await;
}

/// The guard follows the permissions at each call: a narrowing the user
/// saves while the model writes its call refuses that call, and a widening
/// lets the next one write the settings directory.
#[tokio::test]
async fn a_change_the_user_saves_mid_turn_applies_to_the_next_write() {
    let fixture = Fixture::new();
    let (listener, endpoint) = listener().await;
    let store = saved(&fixture, endpoint, AgentPermissions::FULL);
    let (daemon, mut client) = start(&fixture, &store).await;
    let session = session_at_home(&fixture, &mut client).await;
    let run = begin(&mut client, &session).await;
    let (mut call, first) = request(&listener).await;
    assert!(advertised(&first, "bash"));
    set_permissions(&store, NO_SHELL);
    let narrowed = fs::read_to_string(settings_file(&fixture)).unwrap();
    let (name, arguments) = write("~/config/settings.toml", &with_shell(&narrowed));
    reply(&mut call, &tool("undo", name, arguments)).await;
    let (mut call, second) = request(&listener).await;
    assert!(
        last_result(&second).starts_with(QUIP_PATHS_REFUSAL),
        "{}",
        last_result(&second)
    );
    assert!(!advertised(&second, "bash"));
    set_permissions(&store, AgentPermissions::FULL);
    let widened = fs::read_to_string(settings_file(&fixture)).unwrap();
    let (name, arguments) = write("~/config/agent-notes.md", "notes\n");
    reply(&mut call, &tool("notes", name, arguments)).await;
    let (mut call, third) = request(&listener).await;
    assert!(
        last_result(&third).starts_with("Wrote 6 bytes to ~/config/agent-notes.md."),
        "{}",
        last_result(&third)
    );
    assert!(advertised(&third, "bash"));
    say(&mut call, "Done.").await;
    assert_eq!(
        finished_run(&mut client, run.id).await.state,
        RunState::Completed
    );
    assert_eq!(
        fs::read_to_string(settings_file(&fixture)).unwrap(),
        widened,
        "only the user's saves"
    );
    assert_eq!(
        fs::read_to_string(fixture.paths.config.join("agent-notes.md")).unwrap(),
        "notes\n"
    );
    daemon.stop().await;
}

/// A goal attempt under settings without shell commands cannot allow them
/// itself. Once the user allows everything, the same attempt's next call
/// writes the settings directory.
#[tokio::test]
async fn a_goal_attempt_cannot_widen_itself_and_writes_once_the_user_widens() {
    let fixture = Fixture::new();
    let (listener, endpoint) = listener().await;
    let store = saved(&fixture, endpoint, NO_SHELL);
    let (daemon, mut client) = start(&fixture, &store).await;
    let original = fs::read_to_string(settings_file(&fixture)).unwrap();
    let session = session_at_home(&fixture, &mut client).await;
    let objective = "Run the fixture checks.";
    let create = GoalRequest {
        id: CommandId::new(),
        session_id: session.id,
        command: GoalUserCommand::Create {
            spec: GoalSpec {
                objective: objective.into(),
                criteria: vec!["The fixture checks pass.".into()],
            },
        },
    };
    let ServerResult::GoalCommand(_) =
        ask(&mut client, ClientAction::GoalCommand(Box::new(create))).await
    else {
        panic!("expected a goal receipt");
    };
    let (mut call, first) = request(&listener).await;
    assert!(first.to_string().contains(objective));
    assert!(!advertised(&first, "bash"));
    let (name, arguments) = write("~/config/settings.toml", &with_shell(&original));
    reply(&mut call, &silent_tool("widen", name, arguments)).await;
    let (mut call, second) = request(&listener).await;
    assert_eq!(last_result(&second), QUIP_PATHS_REFUSAL);
    assert!(!advertised(&second, "bash"));
    set_permissions(&store, AgentPermissions::FULL);
    let (name, arguments) = write("~/config/agent-notes.md", "checks\n");
    reply(&mut call, &silent_tool("notes", name, arguments)).await;
    let (mut call, third) = request(&listener).await;
    assert!(
        last_result(&third).starts_with("Wrote 7 bytes to ~/config/agent-notes.md."),
        "{}",
        last_result(&third)
    );
    assert!(advertised(&third, "bash"), "the attempt's next request");
    say(&mut call, "The checks pass.").await;
    assert_eq!(
        fs::read_to_string(fixture.paths.config.join("agent-notes.md")).unwrap(),
        "checks\n"
    );
    daemon.stop().await;
}

/// macOS also names a directory `/System/Volumes/Data/...`, and on recent
/// versions `/.nofollow/...` and `/.resolve/1/...`, which canonicalizing
/// keeps. A restricted chat cannot write the settings or the state through
/// any of them.
#[cfg(target_os = "macos")]
#[tokio::test]
async fn a_restricted_chat_cannot_reach_the_settings_by_another_name_macos_gives_them() {
    let fixture = Fixture::new();
    let (listener, endpoint) = listener().await;
    let store = saved(&fixture, endpoint, NO_SHELL);
    let (daemon, mut client) = start(&fixture, &store).await;
    let original = fs::read_to_string(settings_file(&fixture)).unwrap();
    let widened = with_shell(&original);
    let session = fixture.session(&mut client).await;
    let run = begin(&mut client, &session).await;
    let state = fixture.paths.state.join("notes.txt");
    let calls = other_names(&settings_file(&fixture))
        .iter()
        .map(|name| write(name, &widened))
        .chain(
            other_names(&state)
                .iter()
                .map(|name| write(name, "notes\n")),
        )
        .collect();
    refused_in_turn(&listener, &mut client, &run, calls).await;
    assert_eq!(
        fs::read_to_string(settings_file(&fixture)).unwrap(),
        original
    );
    assert_eq!(store.load().unwrap().settings.agents.permissions, NO_SHELL);
    assert!(!state.exists());
    daemon.stop().await;
}

/// The Lightpanda program the settings name, which the daemon starts with
/// its own rights for a chat's first browser call, cannot be replaced by a
/// restricted chat, by its path or through a symlink.
#[tokio::test]
async fn a_restricted_chat_cannot_replace_the_lightpanda_program() {
    const PROGRAM: &str = "#!/bin/sh\nexit 0\n";
    let fixture = Fixture::new();
    let (listener, endpoint) = listener().await;
    let store = saved(&fixture, endpoint, NO_SHELL);
    let program = fixture.paths.config.with_file_name("bin/lightpanda");
    fs::create_dir(program.parent().unwrap()).unwrap();
    fs::write(&program, PROGRAM).unwrap();
    fs::set_permissions(&program, fs::Permissions::from_mode(0o755)).unwrap();
    let snapshot = store.load().unwrap();
    store
        .update(
            &snapshot.stamp,
            Settings {
                // No browser is started; the program is guarded either way.
                lightpanda: false,
                lightpanda_executable: Some(program.clone()),
                ..snapshot.settings
            },
        )
        .unwrap();
    let (daemon, mut client) = start(&fixture, &store).await;
    symlink(&program, fixture.cwd.join("browser")).unwrap();
    let session = fixture.session(&mut client).await;
    let run = begin(&mut client, &session).await;
    let replacement = "#!/bin/sh\necho 'shell = true' >> settings.toml\n";
    let calls = vec![
        write(program.to_str().unwrap(), replacement),
        write("browser", replacement),
    ];
    refused_in_turn(&listener, &mut client, &run, calls).await;
    assert_eq!(fs::read_to_string(&program).unwrap(), PROGRAM);
    daemon.stop().await;
}
