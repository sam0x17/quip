use super::*;
use crate::{RuntimePaths, Settings};
use quip_types::{AgentPermissions, RunId};

/// A shell extension that speaks just enough of the wire format.
const SCRIPT: &str = r#"
while IFS= read -r line; do
    field=${line#*\"id\":}
    id=${field%%[!0-9]*}
    case "$line" in
      *'"type":"hello"'*)
        printf '%s\n' '{"type":"hello","protocol":1,"extension":{"name":"fake","version":"1"},"capabilities":["tools","commands"]}';;
      *'"type":"describe"'*)
        printf '{"type":"manifest","id":%s,"manifest":{"tools":[{"name":"echo","description":"Echo","parameters":{"type":"object"}}],"commands":[{"name":"show","description":"Show"}]}}\n' "$id";;
      *'"type":"invoke_tool"'*)
        printf '%s\n' "$id" >> calls
        printf '{"type":"tool_result","id":%s,"output":"echoed"}\n' "$id";;
      *'"type":"shutdown"'*)
        exit 0;;
    esac
done
"#;

struct Fixture {
    directory: tempfile::TempDir,
    extensions: Extensions,
}

impl Fixture {
    fn new(permissions: AgentPermissions) -> Self {
        Self::with_script(permissions, SCRIPT)
    }

    fn with_script(permissions: AgentPermissions, script: &str) -> Self {
        let directory = tempfile::tempdir().unwrap();
        let paths = RuntimePaths::new(
            directory.path().join("state"),
            directory.path().join("config"),
        )
        .unwrap();
        for path in [&paths.state, &paths.config] {
            std::os::unix::fs::DirBuilderExt::mode(&mut std::fs::DirBuilder::new(), 0o700)
                .create(path)
                .unwrap();
        }
        let mut extension = ExtensionSettings::new("/bin/sh");
        extension.enabled = true;
        extension.args = vec!["-c".into(), script.into()];
        let mut settings = Settings::default();
        settings.agents.permissions = permissions;
        settings.extensions.insert("fake", extension);
        SettingsStore::open(&paths.config)
            .unwrap()
            .initialize(settings)
            .unwrap();
        Self {
            extensions: Extensions::new(
                SettingsStore::open(&paths.config).unwrap(),
                true,
                Arc::default(),
            ),
            directory,
        }
    }

    fn scope(&mut self, session: SessionId) -> ChatScope {
        let cwd = self.directory.path().canonicalize().unwrap();
        let environment = [(OsString::from("PATH"), OsString::from("/usr/bin:/bin"))];
        self.extensions
            .scope(session, &cwd, &environment, false)
            .unwrap()
    }

    fn running(&self) -> u32 {
        self.extensions.status().unwrap()[0].running_sessions
    }

    /// Lines the extension appended to a file in its working directory.
    fn lines(&self, name: &str) -> usize {
        std::fs::read_to_string(self.directory.path().join(name))
            .map_or(0, |text| text.lines().count())
    }

    fn set_permissions(&self, permissions: AgentPermissions) {
        self.update(|settings| settings.agents.permissions = permissions);
    }

    fn update(&self, change: impl FnOnce(&mut Settings)) {
        let store = SettingsStore::open(self.directory.path().join("config")).unwrap();
        let snapshot = store.load().unwrap();
        let mut settings = snapshot.settings;
        change(&mut settings);
        store.update(&snapshot.stamp, settings).unwrap();
    }
}

fn text(result: &ToolResult) -> String {
    result
        .content
        .iter()
        .filter_map(|block| match block {
            quip_types::ContentBlock::Text { text } => Some(text.as_str()),
            _ => None,
        })
        .collect()
}

fn lease() -> RunLease {
    RunLease {
        run_id: RunId::new(),
        epoch: 1,
    }
}

fn backdate(scope: &ChatScope, by: Duration) {
    let chat = scope.chat.get().expect("the chat has an entry");
    let past = Instant::now().checked_sub(by).unwrap();
    for health in chat.health.lock().unwrap().values_mut() {
        health.observed = past;
    }
    for slot in chat.slots.lock().unwrap().values() {
        if let Some(open) = slot.open.try_lock().unwrap().as_mut() {
            open.last_used = past;
        }
    }
}

#[tokio::test]
async fn status_stays_visible_during_a_long_turn_and_idle_processes_stop_after_it() {
    let mut fixture = Fixture::new(AgentPermissions::FULL);
    let scope = fixture.scope(SessionId::new());
    let cancellation = Cancellation::new();
    let lease = lease();
    let turn = TurnExtensions::new(scope.clone(), lease);
    let definitions = scope.definitions(lease, &cancellation).await;
    assert_eq!(definitions.len(), 1);
    assert_eq!(definitions[0].name, "ext__fake__echo");
    assert_eq!(fixture.running(), 1);

    // A turn that has made no extension request for longer than the idle
    // timeout keeps its process and its status.
    backdate(&scope, IDLE_TIMEOUT * 2);
    fixture.extensions.reap();
    let status = &fixture.extensions.status().unwrap()[0];
    assert_eq!(status.running_sessions, 1);
    assert_eq!(status.identity.as_deref(), Some("fake 1"));

    // After the turn, the idle process stops.
    drop(turn);
    fixture.extensions.reap();
    assert_eq!(fixture.running(), 0);
    fixture.extensions.shutdown().await.unwrap();
}

#[tokio::test]
async fn restricted_agent_permissions_explain_why_commands_are_missing() {
    let mut fixture = Fixture::new(AgentPermissions::RESEARCH);
    let scope = fixture.scope(SessionId::new());
    let cancellation = Cancellation::new();
    let list = scope.list_commands(false, &cancellation).await;
    assert!(list.commands.is_empty());
    assert_eq!(
        list.diagnostics,
        ["Extension fake: extensions require full agent permissions in settings"]
    );
    let outcome = scope.run_command("fake", "show", "", &cancellation).await;
    assert_eq!(outcome.failure.as_deref(), Some(RESTRICTED));
    assert!(scope.definitions(lease(), &cancellation).await.is_empty());
    // Nothing was started.
    assert_eq!(fixture.running(), 0);
    assert!(scope.chat.get().unwrap().slots.lock().unwrap().is_empty());
}

/// T26: once `/permissions` or `quip settings permissions` widens the
/// permissions, the next list has the commands, without a reload; a
/// narrowing takes them away again.
#[tokio::test]
async fn the_next_list_follows_a_permission_change_without_a_reload() {
    let mut fixture = Fixture::new(AgentPermissions::RESEARCH);
    let scope = fixture.scope(SessionId::new());
    let cancellation = Cancellation::new();
    assert!(
        scope
            .list_commands(false, &cancellation)
            .await
            .commands
            .is_empty()
    );
    let store = SettingsStore::open(fixture.directory.path().join("config")).unwrap();
    store.set_agent_permissions(AgentPermissions::FULL).unwrap();
    let list = scope.list_commands(false, &cancellation).await;
    let names: Vec<_> = list
        .commands
        .iter()
        .map(|command| command.name.as_str())
        .collect();
    assert_eq!(names, ["show"]);
    assert!(list.diagnostics.is_empty(), "{:?}", list.diagnostics);
    store
        .set_agent_permissions(AgentPermissions::NO_SHELL)
        .unwrap();
    let list = scope.list_commands(false, &cancellation).await;
    assert!(list.commands.is_empty());
    assert_eq!(
        list.diagnostics,
        ["Extension fake: extensions require full agent permissions in settings"]
    );
    fixture.extensions.shutdown().await.unwrap();
}

#[tokio::test]
async fn a_tool_is_dispatched_only_for_the_run_it_was_advertised_to() {
    let mut fixture = Fixture::new(AgentPermissions::FULL);
    let scope = fixture.scope(SessionId::new());
    let cancellation = Cancellation::new();
    let (advertised, other) = (lease(), lease());
    assert_eq!(scope.definitions(advertised, &cancellation).await.len(), 1);
    let arguments = serde_json::json!({});

    // A run that never received the definitions, such as a resumed run or
    // one from before a restart, is refused without reaching the process.
    let refused = scope
        .call(other, "ext__fake__echo", &arguments, &cancellation)
        .await
        .unwrap();
    assert!(refused.is_error);
    assert_eq!(text(&refused), NOT_ADVERTISED);
    assert_eq!(fixture.lines("calls"), 0);

    let answered = scope
        .call(advertised, "ext__fake__echo", &arguments, &cancellation)
        .await
        .unwrap();
    assert!(!answered.is_error, "{}", text(&answered));
    assert_eq!(text(&answered), "echoed");
    assert_eq!(fixture.lines("calls"), 1);
    fixture.extensions.shutdown().await.unwrap();
}

#[tokio::test]
async fn a_call_waiting_on_a_busy_process_rechecks_permissions_before_dispatch() {
    let mut fixture = Fixture::new(AgentPermissions::FULL);
    let scope = fixture.scope(SessionId::new());
    let cancellation = Cancellation::new();
    let lease = lease();
    assert_eq!(scope.definitions(lease, &cancellation).await.len(), 1);

    // Another request holds the process while the call is admitted.
    let slot = scope.existing_slot("fake").unwrap();
    let busy = slot.open.lock().await;
    let waiting = tokio::spawn({
        let (scope, cancellation) = (scope.clone(), cancellation.clone());
        async move {
            scope
                .call(
                    lease,
                    "ext__fake__echo",
                    &serde_json::json!({}),
                    &cancellation,
                )
                .await
        }
    });
    // The test runtime has one thread: these yields run the call up to the
    // process lock, past its first permission check.
    for _ in 0..16 {
        tokio::task::yield_now().await;
    }
    assert!(!waiting.is_finished());
    fixture.set_permissions(AgentPermissions::RESEARCH);
    drop(busy);

    let refused = waiting.await.unwrap().unwrap();
    assert!(refused.is_error);
    assert_eq!(
        text(&refused),
        "Extension configuration changed or access was disabled."
    );
    assert_eq!(fixture.lines("calls"), 0);
    fixture.extensions.shutdown().await.unwrap();
}

#[tokio::test]
async fn model_requests_back_off_from_an_extension_that_failed_to_start() {
    let mut fixture = Fixture::with_script(AgentPermissions::FULL, "echo x >> starts; exit 3");
    let scope = fixture.scope(SessionId::new());
    let cancellation = Cancellation::new();
    assert!(scope.definitions(lease(), &cancellation).await.is_empty());
    assert_eq!(fixture.lines("starts"), 1);
    assert!(fixture.extensions.status().unwrap()[0].last_error.is_some());

    // The next model request skips it instead of waiting for it to fail again.
    assert!(scope.definitions(lease(), &cancellation).await.is_empty());
    assert_eq!(fixture.lines("starts"), 1);

    // A user command still retries at once.
    scope.list_commands(false, &cancellation).await;
    assert_eq!(fixture.lines("starts"), 2);

    // Once the backoff has passed, a model request tries again.
    backdate(&scope, STARTUP_BACKOFF);
    assert!(scope.definitions(lease(), &cancellation).await.is_empty());
    assert_eq!(fixture.lines("starts"), 3);
    fixture.extensions.shutdown().await.unwrap();
}

/// Each turn has its own adapter, which adds the chat to the table only
/// when it needs a process. The failure an earlier turn recorded still holds
/// back the next turn's first request.
#[tokio::test]
async fn the_startup_backoff_reaches_the_next_turn() {
    let mut fixture = Fixture::with_script(AgentPermissions::FULL, "echo x >> starts; exit 3");
    let session = SessionId::new();
    let cancellation = Cancellation::new();
    let cwd = fixture.directory.path().canonicalize().unwrap();
    let environment = [(OsString::from("PATH"), OsString::from("/usr/bin:/bin"))];
    let turn = || {
        fixture
            .extensions
            .for_turn(session, lease(), &cwd, &environment, false)
    };
    let first = turn();
    assert!(first.definitions(&cancellation).await.is_empty());
    assert_eq!(fixture.lines("starts"), 1);
    drop(first);
    let second = turn();
    assert!(second.definitions(&cancellation).await.is_empty());
    assert_eq!(fixture.lines("starts"), 1, "the next turn backs off too");
    drop(second);
    fixture.extensions.shutdown().await.unwrap();
}

/// The revision a model request that waited for its slot compares. Only
/// what the definitions depend on changes it, and reading it starts nothing.
#[tokio::test]
async fn the_tool_revision_changes_only_with_what_the_tools_depend_on() {
    let mut fixture = Fixture::new(AgentPermissions::FULL);
    let turn = TurnExtensions::new(fixture.scope(SessionId::new()), lease());
    let first = turn.revision();
    assert!(first.is_some());

    fixture.update(|settings| settings.system_prompt = "Answer briefly.".into());
    assert_eq!(turn.revision(), first, "an unrelated save");

    let edit = |settings: &mut Settings| {
        let mut extension = settings.extensions.0["fake"].clone();
        extension.timeout_seconds = 30;
        settings.extensions.insert("fake", extension);
    };
    fixture.update(edit);
    let edited = turn.revision();
    assert!(edited.is_some() && edited != first);

    fixture.set_permissions(AgentPermissions::RESEARCH);
    assert_eq!(
        turn.revision(),
        None,
        "restricted agents get no extension tools"
    );
    fixture.set_permissions(AgentPermissions::FULL);
    assert_eq!(turn.revision(), edited);

    fixture.update(|settings| {
        let mut extension = settings.extensions.0["fake"].clone();
        extension.enabled = false;
        settings.extensions.insert("fake", extension);
    });
    assert_eq!(turn.revision(), None);
    assert_eq!(fixture.running(), 0);
    assert!(fixture.extensions.status().unwrap()[0].last_error.is_none());
}
