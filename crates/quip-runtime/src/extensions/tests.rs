use super::*;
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
        extension.args = vec!["-c".into(), SCRIPT.into()];
        let mut settings = Settings::default();
        settings.agents.permissions = permissions;
        settings.extensions.insert("fake", extension);
        SettingsStore::open(&paths.config)
            .unwrap()
            .initialize(settings)
            .unwrap();
        Self {
            extensions: Extensions::new(&paths, true).unwrap(),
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
}

fn lease() -> RunLease {
    RunLease {
        run_id: RunId::new(),
        epoch: 1,
    }
}

fn backdate(chat: &Chat, by: Duration) {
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
    backdate(&scope.chat, IDLE_TIMEOUT * 2);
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
    assert!(scope.chat.slots.lock().unwrap().is_empty());
}
