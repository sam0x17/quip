//! While the effective permissions are narrower than full access, `write`
//! and `edit` refuse to change Quip's settings, state or browser program,
//! however the path names them and whether or not they exist yet, except
//! the sub-agents' worktrees in the state. Under full access they write
//! there as anywhere.
use super::*;
use quip_agent::executor::{QUIP_PATHS_REFUSAL, QuipPaths};
use std::{
    fs,
    os::unix::fs::{PermissionsExt, symlink},
    path::{Path, PathBuf},
};

const SETTINGS: &str = "schema_version = 1\n";
const PROGRAM: &str = "#!/bin/sh\nexit 0\n";

/// Quip's directories and a Lightpanda program for a fixture, outside its
/// working directory and named through the temporary directory's own path,
/// which on macOS leads through a symlink, as the runtime's absolute paths
/// may.
struct Quip {
    _root: tempfile::TempDir,
    home: PathBuf,
    paths: QuipPaths,
}

impl Quip {
    fn new() -> Self {
        let quip = Self::missing();
        let paths = &quip.paths;
        fs::create_dir_all(paths.worktrees.join("child")).unwrap();
        fs::create_dir(&paths.config).unwrap();
        fs::write(paths.config.join("settings.toml"), SETTINGS).unwrap();
        fs::create_dir(paths.programs[0].parent().unwrap()).unwrap();
        fs::write(quip.program(), PROGRAM).unwrap();
        fs::set_permissions(quip.program(), fs::Permissions::from_mode(0o755)).unwrap();
        quip
    }

    /// Quip's paths before the settings, the state and the program exist.
    fn missing() -> Self {
        let root = tempfile::tempdir().unwrap();
        let home = root.path().to_owned();
        let paths = QuipPaths {
            config: home.join("config"),
            state: home.join("state"),
            worktrees: home.join("state/agent-workspaces/worktrees"),
            programs: vec![home.join("bin/lightpanda")],
        };
        Self {
            _root: root,
            home,
            paths,
        }
    }

    fn settings(&self) -> PathBuf {
        self.paths.config.join("settings.toml")
    }

    fn program(&self) -> &Path {
        &self.paths.programs[0]
    }

    /// A chat under `ceiling` and `cap` whose home holds Quip's
    /// directories, and whose working directory links to them.
    fn fixture(
        &self,
        model: &ScriptedModel,
        cap: Option<AgentPermissions>,
        ceiling: AgentPermissions,
    ) -> (Fixture, Ceiling) {
        let mut fixture = Fixture::new(model.endpoint.clone());
        fixture.executor.permissions = cap;
        fixture.executor.quip_paths = Some(self.paths.clone());
        fixture
            .executor
            .tool_context
            .environment
            .push(("HOME".into(), self.home.clone().into_os_string()));
        let cwd = &fixture.executor.tool_context.cwd;
        symlink(&self.paths.config, cwd.join("quip-config")).unwrap();
        symlink(self.settings(), cwd.join("settings-link.toml")).unwrap();
        symlink(self.program(), cwd.join("browser-link")).unwrap();
        let ceiling = Ceiling::install(&mut fixture, ceiling);
        (fixture, ceiling)
    }
}

fn display(path: &Path) -> String {
    path.to_str().unwrap().to_owned()
}

/// The names besides the canonical one that macOS gives `path` and that
/// lead to the same directory on this system: `/System/Volumes/Data/...`
/// on every supported version, and `/.nofollow/...` and `/.resolve/1/...`
/// where the system has them.
#[cfg(target_os = "macos")]
fn other_names(path: &Path) -> Vec<String> {
    use std::os::unix::fs::MetadataExt;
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

/// Runs a turn whose model calls `name` once and then ends. Returns the
/// settled call and the request after it.
async fn call(
    fixture: &Fixture,
    model: &mut ScriptedModel,
    (name, arguments): (&str, Value),
) -> (ToolInvocation, Value) {
    let script = async {
        let (stream, _) = model.next().await;
        respond(
            stream,
            "text/event-stream",
            &tool_reply("call", name, arguments).bytes,
        )
        .await;
        let (stream, next) = model.next().await;
        say(stream, "Noted.").await;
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
    let [tool] = <[ToolInvocation; 1]>::try_from(fixture.tools()).unwrap();
    assert_eq!(tool.state, ToolState::Settled);
    (tool, next)
}

fn write(path: &str) -> (&'static str, Value) {
    ("write", json!({"path": path, "content": "[agents]\n"}))
}

fn edit(path: &str) -> (&'static str, Value) {
    (
        "edit",
        json!({"path": path, "edits": [{"oldText": "schema_version = 1", "newText": "[agents]"}]}),
    )
}

/// Asserts the call was refused before it started, for Quip's paths, and
/// that the model read why.
fn assert_refused(tool: &ToolInvocation, next: &Value) {
    let outcome = tool.outcome.as_ref().unwrap();
    assert!(outcome.is_error && outcome.not_started(), "{outcome:?}");
    assert_eq!(
        outcome.content,
        [ContentBlock::Text {
            text: QUIP_PATHS_REFUSAL.into(),
            item: None,
        }]
    );
    assert_eq!(outcome.structured_content, json!({"not_started": true}));
    assert!(
        next["messages"].to_string().contains(QUIP_PATHS_REFUSAL),
        "{next}"
    );
}

fn assert_ran(tool: &ToolInvocation) {
    let outcome = tool.outcome.as_ref().unwrap();
    assert!(!outcome.is_error, "{outcome:?}");
}

/// Under settings without shell commands, each way of naming the settings
/// file, a file the write would create there, the state and the Lightpanda
/// program are refused, and nothing changes.
#[tokio::test]
async fn a_restricted_agent_cannot_change_quip_settings_or_state() {
    let mut model = ScriptedModel::start(false).await;
    let quip = Quip::new();
    let config = &quip.paths.config;
    let state = &quip.paths.state;
    let calls = [
        write(&display(&quip.settings())),
        edit(&display(&quip.settings())),
        write("quip-config/settings.toml"),
        write("settings-link.toml"),
        edit("settings-link.toml"),
        write("~/config/settings.toml"),
        write("@~/config/../config/settings.toml"),
        write(&display(&config.join("new/dir/settings.toml"))),
        write(&display(&state.join("sessions.sqlite3"))),
        write(&display(&quip.paths.worktrees.join("../receipt.json"))),
        write(&display(
            &quip.paths.worktrees.join("child/../../binding.json"),
        )),
        write(&display(&quip.paths.worktrees.join("loose.txt"))),
        write(&display(&quip.paths.worktrees)),
        write(&display(quip.program())),
        write("browser-link"),
    ];
    for (name, arguments) in calls {
        let (fixture, _ceiling) = quip.fixture(&model, None, NO_SHELL);
        let (tool, next) = call(&fixture, &mut model, (name, arguments.clone())).await;
        assert_refused(&tool, &next);
        assert_eq!(
            fs::read_to_string(quip.settings()).unwrap(),
            SETTINGS,
            "{arguments}"
        );
        assert_eq!(fs::read_to_string(quip.program()).unwrap(), PROGRAM);
    }
    assert!(!config.join("new").exists());
    assert!(!state.join("sessions.sqlite3").exists());
    assert!(!state.join("agent-workspaces/receipt.json").exists());
    assert!(!state.join("agent-workspaces/binding.json").exists());
    assert!(!quip.paths.worktrees.join("loose.txt").exists());
    assert!(quip.paths.worktrees.is_dir());
}

/// A cap narrower than full access guards as the settings do, and so does
/// a narrowing made while the model wrote the call.
#[tokio::test]
async fn a_cap_or_a_narrowing_guards_quip_settings_under_full_settings() {
    let mut model = ScriptedModel::start(false).await;
    let quip = Quip::new();
    let (fixture, _ceiling) = quip.fixture(&model, Some(NO_SHELL), AgentPermissions::FULL);
    let (tool, next) = call(&fixture, &mut model, write("settings-link.toml")).await;
    assert_refused(&tool, &next);

    let (fixture, ceiling) = quip.fixture(&model, None, AgentPermissions::FULL);
    let script = async {
        let (stream, _) = model.next().await;
        ceiling.set(NO_BROWSER);
        let (name, arguments) = write("quip-config/settings.toml");
        respond(
            stream,
            "text/event-stream",
            &tool_reply("call", name, arguments).bytes,
        )
        .await;
        let (stream, next) = model.next().await;
        say(stream, "Noted.").await;
        next
    };
    let (outcome, next) = tokio::join!(
        fixture
            .executor
            .execute(fixture.run.lease(), Cancellation::new()),
        script
    );
    assert_eq!(outcome.unwrap(), TurnOutcome::Completed);
    let [tool] = <[ToolInvocation; 1]>::try_from(fixture.tools()).unwrap();
    assert_refused(&tool, &next);
    assert_eq!(fs::read_to_string(quip.settings()).unwrap(), SETTINGS);
}

/// A restricted agent still writes the sub-agents' worktrees in the state
/// and its own files. Under full access, or with no Quip paths given, it
/// writes the settings too.
#[tokio::test]
async fn worktrees_and_full_access_are_written() {
    let mut model = ScriptedModel::start(false).await;
    let quip = Quip::new();
    let worktree = quip.paths.worktrees.join("child/new/output.txt");
    let own = [
        write(&display(&worktree)),
        write("output.txt"),
        write("~/notes.txt"),
        write("~/bin/notes.txt"),
    ];
    for arguments in own {
        let (fixture, _ceiling) = quip.fixture(&model, None, NO_SHELL);
        let (tool, _) = call(&fixture, &mut model, arguments).await;
        assert_ran(&tool);
    }
    assert_eq!(fs::read_to_string(worktree).unwrap(), "[agents]\n");
    assert!(quip.home.join("notes.txt").is_file());
    assert!(quip.home.join("bin/notes.txt").is_file());

    let (fixture, _ceiling) = quip.fixture(&model, None, AgentPermissions::FULL);
    let (tool, _) = call(&fixture, &mut model, edit("settings-link.toml")).await;
    assert_ran(&tool);
    assert_eq!(fs::read_to_string(quip.settings()).unwrap(), "[agents]\n");

    let (mut fixture, _ceiling) = quip.fixture(&model, None, NO_SHELL);
    fixture.executor.quip_paths = None;
    let (tool, _) = call(&fixture, &mut model, write(&display(&quip.settings()))).await;
    assert_ran(&tool);
}

/// Before the settings, the state and the program exist, a write that
/// would create them is refused, whatever the case of the names still to be
/// created, and a write beside them runs.
#[tokio::test]
async fn quip_paths_that_do_not_exist_yet_are_guarded() {
    let mut model = ScriptedModel::start(false).await;
    let quip = Quip::missing();
    let refused = [
        write(&display(&quip.settings())),
        write("~/config/settings.toml"),
        write("~/CONFIG/Settings.toml"),
        write("~/config"),
        write("~/State/sessions.sqlite3"),
        write("~/state/agent-workspaces/worktrees/child/output.txt"),
        write(&display(quip.program())),
        write("~/BIN/LightPanda"),
    ];
    for (name, arguments) in refused {
        let (fixture, _ceiling) = quip.fixture(&model, None, NO_SHELL);
        let (tool, next) = call(&fixture, &mut model, (name, arguments.clone())).await;
        assert_refused(&tool, &next);
        for created in ["config", "CONFIG", "state", "State", "bin", "BIN"] {
            assert!(!quip.home.join(created).exists(), "{arguments}");
        }
    }
    for arguments in [write("~/config-notes.txt"), write("~/bin/notes.txt")] {
        let (fixture, _ceiling) = quip.fixture(&model, None, NO_SHELL);
        let (tool, _) = call(&fixture, &mut model, arguments).await;
        assert_ran(&tool);
    }
    assert!(quip.home.join("config-notes.txt").is_file());
    assert!(quip.home.join("bin/notes.txt").is_file());
    assert!(!quip.program().exists());
}

/// macOS also names a directory `/System/Volumes/Data/...`, and on recent
/// versions `/.nofollow/...` and `/.resolve/1/...`, which canonicalizing
/// keeps; a case-insensitive volume names it in any case. A write through
/// each is refused for Quip's paths and runs in a checkout.
#[cfg(target_os = "macos")]
#[tokio::test]
async fn other_names_macos_gives_quip_paths_are_refused() {
    let mut model = ScriptedModel::start(false).await;
    let quip = Quip::new();
    let guarded = [
        quip.settings(),
        quip.paths.config.join("new.toml"),
        quip.paths.state.join("sessions.sqlite3"),
        quip.program().to_owned(),
    ];
    let mut refused: Vec<_> = guarded
        .iter()
        .flat_map(|path| other_names(path))
        .map(|name| write(&name))
        .collect();
    refused.extend(other_names(&quip.settings()).iter().map(|name| edit(name)));
    // A case-insensitive volume, as macOS's is by default.
    if quip.home.join("CONFIG").exists() {
        refused.extend([write("~/CONFIG/SETTINGS.TOML"), write("~/BIN/LightPanda")]);
    }
    for (name, arguments) in refused {
        let (fixture, _ceiling) = quip.fixture(&model, None, NO_SHELL);
        let (tool, next) = call(&fixture, &mut model, (name, arguments.clone())).await;
        assert_refused(&tool, &next);
        assert_eq!(
            fs::read_to_string(quip.settings()).unwrap(),
            SETTINGS,
            "{arguments}"
        );
        assert_eq!(fs::read_to_string(quip.program()).unwrap(), PROGRAM);
    }
    assert!(!guarded[1].exists() && !guarded[2].exists());

    let checkout = quip.paths.worktrees.join("child/output.txt");
    for name in other_names(&checkout) {
        let (fixture, _ceiling) = quip.fixture(&model, None, NO_SHELL);
        let (tool, _) = call(&fixture, &mut model, write(&name)).await;
        assert_ran(&tool);
    }
    assert_eq!(fs::read_to_string(checkout).unwrap(), "[agents]\n");
}

/// Checking a write against Quip's paths reads the file system, which can
/// stall on a mount that stopped responding. The check runs off the async
/// runtime, so a cancellation while it stalls pauses the turn, and the
/// call, which never started, stays prepared to be decided again.
#[tokio::test]
async fn a_cancellation_while_the_write_check_stalls_pauses_the_turn() {
    let mut model = ScriptedModel::start(false).await;
    let quip = Quip::new();
    let (mut fixture, _ceiling) = quip.fixture(&model, None, NO_SHELL);
    // Stands in for the stalled file system: a check made off the runtime's
    // thread waits until it is released.
    let runtime = std::thread::current().id();
    let stalled = Arc::new(tokio::sync::Notify::new());
    let (release, released) = std::sync::mpsc::channel::<()>();
    let released = Mutex::new(released);
    let stall = stalled.clone();
    fixture.executor.permission_ceiling = Some(Arc::new(move || {
        if std::thread::current().id() != runtime {
            stall.notify_one();
            let _ = released.lock().unwrap().recv();
        }
        executor::Ceiling::Ready(NO_SHELL)
    }));
    let cancellation = Cancellation::new();
    let script = async {
        let (stream, _) = model.next().await;
        let (name, arguments) = write(&display(&quip.settings()));
        respond(
            stream,
            "text/event-stream",
            &tool_reply("call", name, arguments).bytes,
        )
        .await;
        stalled.notified().await;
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
    assert_eq!(
        outcome.unwrap(),
        TurnOutcome::Paused {
            reason: "turn cancelled before tool dispatch".into()
        }
    );
    let [tool] = <[ToolInvocation; 1]>::try_from(fixture.tools()).unwrap();
    assert_eq!(tool.state, ToolState::Prepared);
    drop(release);
    assert_eq!(fs::read_to_string(quip.settings()).unwrap(), SETTINGS);
}
