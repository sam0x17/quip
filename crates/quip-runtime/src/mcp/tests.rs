use super::*;
use crate::{AuthReference, Settings};
use quip_agent::bridge::StoredArtifacts;
use quip_store::BlobStore;
use quip_tools::native::{ObserverFuture, ProcessObserver, ToolLimits};
use quip_types::{AgentPermissions, ContentBlock, ProcessIdentity, RunId};
use serde_json::json;
use std::{
    fs,
    os::unix::fs::{DirBuilderExt, PermissionsExt},
    path::{Path, PathBuf},
};

/// A server with one tool. It exits at once unless `ready` exists in its
/// working directory, and appends its process ID to `starts` when it runs.
const NOTES: &str = r#"
test -f ready || exit 3
printf '%s\n' "$$" >> starts
while IFS= read -r line; do
    field=${line#*\"id\":}
    id=${field%%[!0-9]*}
    case "$line" in
      *'"method":"initialize"'*)
        printf '{"jsonrpc":"2.0","id":%s,"result":{"protocolVersion":"2025-11-25","capabilities":{"tools":{}},"serverInfo":{"name":"notes","version":"1"}}}\n' "$id";;
      *'"method":"tools/list"'*)
        printf '{"jsonrpc":"2.0","id":%s,"result":{"tools":[{"name":"write_note","inputSchema":{"type":"object"}}]}}\n' "$id";;
      *'"method":"tools/call"'*)
        printf '{"jsonrpc":"2.0","id":%s,"result":{"content":[{"type":"text","text":"saved"}]}}\n' "$id";;
    esac
done
"#;

/// A server whose one tool answers only after `release` exists. It creates
/// `slow-started` when a call arrives.
const SLOW: &str = r#"
while IFS= read -r line; do
    field=${line#*\"id\":}
    id=${field%%[!0-9]*}
    case "$line" in
      *'"method":"initialize"'*)
        printf '{"jsonrpc":"2.0","id":%s,"result":{"protocolVersion":"2025-11-25","capabilities":{"tools":{}},"serverInfo":{"name":"slow","version":"1"}}}\n' "$id";;
      *'"method":"tools/list"'*)
        printf '{"jsonrpc":"2.0","id":%s,"result":{"tools":[{"name":"wait","inputSchema":{"type":"object"}}]}}\n' "$id";;
      *'"method":"tools/call"'*)
        : > slow-started
        while ! test -f release; do /bin/sleep 0.02; done
        printf '{"jsonrpc":"2.0","id":%s,"result":{"content":[{"type":"text","text":"released"}]}}\n' "$id";;
    esac
done
"#;

/// A server that never answers `initialize`. It writes `hung` when it starts.
const HUNG: &str = r#"
: > hung
while IFS= read -r line; do :; done
"#;

/// A server with one tool that exits once `stop` exists in its working
/// directory.
const DROPS: &str = r#"
( while ! test -f stop; do /bin/sleep 0.02; done; kill $$ ) &
while IFS= read -r line; do
    field=${line#*\"id\":}
    id=${field%%[!0-9]*}
    case "$line" in
      *'"method":"initialize"'*)
        printf '{"jsonrpc":"2.0","id":%s,"result":{"protocolVersion":"2025-11-25","capabilities":{"tools":{}},"serverInfo":{"name":"drops","version":"1"}}}\n' "$id";;
      *'"method":"tools/list"'*)
        printf '{"jsonrpc":"2.0","id":%s,"result":{"tools":[{"name":"ping","inputSchema":{"type":"object"}}]}}\n' "$id";;
    esac
done
"#;

struct Processes;

impl ProcessObserver for Processes {
    fn spawned(&self, _: ProcessIdentity) -> ObserverFuture<'_> {
        Box::pin(async { Ok(()) })
    }
}

struct Fixture {
    root: tempfile::TempDir,
    store: SettingsStore,
    servers: McpServers,
    /// How far the fake clock has moved since the fixture started.
    elapsed: Arc<SyncMutex<Duration>>,
}

impl Fixture {
    fn new(servers: &[(&str, &str)]) -> Self {
        let root = tempfile::Builder::new()
            .permissions(fs::Permissions::from_mode(0o700))
            .tempdir()
            .unwrap();
        let paths =
            RuntimePaths::new(root.path().join("state"), root.path().join("config")).unwrap();
        for path in [&paths.state, &paths.config] {
            fs::DirBuilder::new().mode(0o700).create(path).unwrap();
        }
        let mut settings = Settings::default();
        settings.agents.permissions = AgentPermissions::FULL;
        for (name, script) in servers {
            settings.mcp.servers.insert(
                (*name).to_owned(),
                McpServerSettings::Stdio {
                    enabled: true,
                    executable: "/bin/sh".into(),
                    cwd: root.path().to_owned(),
                    args: vec!["-c".into(), (*script).to_owned()],
                    inherit_environment: None,
                },
            );
        }
        let store = SettingsStore::open(&paths.config).unwrap();
        store.initialize(settings).unwrap();
        let elapsed = Arc::new(SyncMutex::new(Duration::ZERO));
        let start = Instant::now();
        let clock = {
            let elapsed = elapsed.clone();
            Clock(Arc::new(move || start + *elapsed.lock().unwrap()))
        };
        Self {
            servers: McpServers::with_clock(&paths, true, clock, IDLE_TIMEOUT).unwrap(),
            root,
            store,
            elapsed,
        }
    }

    fn advance(&self, by: Duration) {
        *self.elapsed.lock().unwrap() += by;
    }

    fn turn(&mut self, session: SessionId) -> TurnTools {
        let environment = [(OsString::from("PATH"), OsString::from("/usr/bin:/bin"))];
        let lease = RunLease {
            run_id: RunId::new(),
            epoch: 1,
        };
        self.servers
            .turn(session, lease, &environment, false)
            .unwrap()
    }

    fn status(&self, name: &str) -> McpServerStatus {
        self.servers
            .status()
            .unwrap()
            .into_iter()
            .find(|status| status.name == name)
            .unwrap()
    }

    fn settings(&self, name: &str) -> McpServerSettings {
        self.store.load().unwrap().settings.mcp.servers[name].clone()
    }

    /// Gives the server one more argument, so its settings differ.
    fn change(&self, name: &str) {
        let snapshot = self.store.load().unwrap();
        let mut settings = snapshot.settings;
        let McpServerSettings::Stdio { args, .. } = settings.mcp.servers.get_mut(name).unwrap()
        else {
            unreachable!("the fixture configures stdio servers");
        };
        args.push("changed".into());
        self.store.update(&snapshot.stamp, settings).unwrap();
    }

    /// Adds or replaces a server in the global settings.
    fn configure(&self, name: &str, server: McpServerSettings) {
        let snapshot = self.store.load().unwrap();
        let mut settings = snapshot.settings;
        settings.mcp.servers.insert(name.to_owned(), server);
        self.store.update(&snapshot.stamp, settings).unwrap();
    }

    fn marker(&self, name: &str) -> PathBuf {
        self.root.path().join(name)
    }

    fn ready(&self) {
        fs::write(self.marker("ready"), "").unwrap();
    }

    /// How many times the notes server has started.
    fn starts(&self) -> usize {
        fs::read_to_string(self.marker("starts")).map_or(0, |text| text.lines().count())
    }

    fn context(&self) -> ToolContext {
        ToolContext {
            cwd: self.root.path().to_owned(),
            shell: "/bin/sh".into(),
            exec_helper: "/bin/false".into(),
            environment: Vec::new(),
            limits: ToolLimits::default(),
            artifacts: Arc::new(StoredArtifacts(Arc::new(
                BlobStore::open(self.root.path().join("blobs")).unwrap(),
            ))),
            process_observer: Arc::new(Processes),
        }
    }
}

fn text(result: &ToolResult) -> String {
    result
        .content
        .iter()
        .filter_map(|block| match block {
            ContentBlock::Text { text } => Some(text.as_str()),
            _ => None,
        })
        .collect()
}

async fn wait_for(path: &Path) {
    timeout(Duration::from_secs(5), async {
        while !path.exists() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn a_slow_call_delays_neither_discovery_nor_calls_of_another_server() {
    let mut fixture = Fixture::new(&[("notes", NOTES), ("slow", SLOW)]);
    fixture.ready();
    let session = SessionId::new();
    let cancellation = Cancellation::new();
    let first = Arc::new(fixture.turn(session));
    let names: Vec<_> = first
        .definitions(&cancellation)
        .await
        .into_iter()
        .map(|tool| tool.name)
        .collect();
    assert_eq!(names, ["mcp__notes__write_note", "mcp__slow__wait"]);
    let call = tokio::spawn({
        let first = first.clone();
        let context = fixture.context();
        async move {
            first
                .call(
                    "mcp__slow__wait",
                    &json!({}),
                    &context,
                    &Cancellation::new(),
                )
                .await
        }
    });
    wait_for(&fixture.marker("slow-started")).await;

    // While the slow call holds its server, another run in the same chat
    // discovers and calls the other server without waiting for it.
    let second = fixture.turn(session);
    let notes = fixture.settings("notes");
    let tools = timeout(
        Duration::from_secs(2),
        second.server_definitions("notes", &notes, &cancellation),
    )
    .await
    .expect("discovery waited for another server's call")
    .unwrap();
    assert_eq!(tools.len(), 1);
    assert_eq!(tools[0].name, "mcp__notes__write_note");
    let saved = timeout(
        Duration::from_secs(2),
        second.call(
            "mcp__notes__write_note",
            &json!({}),
            &fixture.context(),
            &cancellation,
        ),
    )
    .await
    .expect("a call waited for another server's call")
    .unwrap();
    assert_eq!(text(&saved), "saved");
    assert!(!call.is_finished());

    fs::write(fixture.marker("release"), "").unwrap();
    let released = timeout(Duration::from_secs(5), call)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert_eq!(text(&released), "released");
    drop((first, second));
    fixture.servers.shutdown().await.unwrap();
}

#[tokio::test]
async fn sessions_and_their_status_outlive_the_idle_timeout_only_while_a_turn_holds_the_chat() {
    let mut fixture = Fixture::new(&[("notes", NOTES)]);
    fixture.ready();
    let cancellation = Cancellation::new();
    let turn = fixture.turn(SessionId::new());
    assert_eq!(turn.definitions(&cancellation).await.len(), 1);
    assert_eq!(fixture.status("notes").connected_sessions, 1);

    // A turn that has not used the server for twice the idle timeout keeps
    // the session and its status, and its next request reuses the session.
    fixture.advance(IDLE_TIMEOUT * 2);
    fixture.servers.reap();
    assert_eq!(fixture.status("notes").connected_sessions, 1);
    assert_eq!(turn.definitions(&cancellation).await.len(), 1);
    assert_eq!(fixture.starts(), 1);

    // After the turn, the session closes once it has been unused for the
    // idle timeout, and the chat is forgotten with it.
    drop(turn);
    fixture.advance(IDLE_TIMEOUT - Duration::from_secs(1));
    fixture.servers.reap();
    assert_eq!(fixture.status("notes").connected_sessions, 1);
    fixture.advance(Duration::from_secs(1));
    fixture.servers.reap();
    assert_eq!(fixture.status("notes").connected_sessions, 0);
    assert!(!fixture.servers.has_chats());
    fixture.servers.shutdown().await.unwrap();
}

#[tokio::test]
async fn a_failed_connect_stays_until_a_connect_succeeds_or_the_settings_change() {
    let mut fixture = Fixture::new(&[("notes", NOTES)]);
    let cancellation = Cancellation::new();
    let turn = fixture.turn(SessionId::new());
    assert!(turn.definitions(&cancellation).await.is_empty());
    let failure = fixture.status("notes").last_error.expect("connect failure");

    // Time does not clear it while the turn holds the chat.
    fixture.advance(IDLE_TIMEOUT * 2);
    fixture.servers.reap();
    let status = fixture.status("notes");
    assert_eq!(
        (status.connected_sessions, status.last_error),
        (0, Some(failure))
    );

    // A successful connect clears it.
    fixture.ready();
    assert_eq!(turn.definitions(&cancellation).await.len(), 1);
    let status = fixture.status("notes");
    assert_eq!((status.connected_sessions, status.last_error), (1, None));

    // A failure under earlier settings is forgotten when they change.
    fs::remove_file(fixture.marker("ready")).unwrap();
    fixture.change("notes");
    assert!(turn.definitions(&cancellation).await.is_empty());
    assert!(fixture.status("notes").last_error.is_some());
    fixture.change("notes");
    assert_eq!(fixture.status("notes").last_error, None);
    fixture.servers.reap();
    assert!(turn.chat.health.lock().unwrap().is_empty());
    drop(turn);
    fixture.servers.shutdown().await.unwrap();
}

#[tokio::test]
async fn a_connect_refused_before_a_session_opens_stays_while_a_turn_holds_the_chat() {
    let mut fixture = Fixture::new(&[("notes", NOTES)]);
    fixture.ready();
    // An HTTP server whose bearer token variable is not in the chat's
    // environment fails before it gets a slot.
    fixture.configure(
        "remote",
        McpServerSettings::StreamableHttp {
            enabled: true,
            url: "http://127.0.0.1:9/mcp".into(),
            auth: Some(AuthReference::Environment {
                name: "QUIP_TEST_MISSING_TOKEN".into(),
            }),
        },
    );
    // Every connection permit is taken, so the notes server gets an empty
    // slot.
    let permits = fixture
        .servers
        .server_admission
        .clone()
        .try_acquire_many_owned(u32::try_from(MAX_OPEN_SERVERS).unwrap())
        .unwrap();
    let cancellation = Cancellation::new();
    let turn = fixture.turn(SessionId::new());
    assert!(turn.definitions(&cancellation).await.is_empty());
    let limit = Some("MCP server connection limit reached".to_owned());
    assert_eq!(fixture.status("notes").last_error, limit);
    let credential = fixture.status("remote").last_error;
    assert!(
        credential
            .as_ref()
            .is_some_and(|error| error.contains("credential"))
    );

    // Time does not clear either failure while the turn holds the chat.
    fixture.advance(IDLE_TIMEOUT * 2);
    fixture.servers.reap();
    assert_eq!(fixture.status("notes").last_error, limit);
    assert_eq!(fixture.status("remote").last_error, credential);

    // A successful connect clears the limit failure.
    drop(permits);
    assert_eq!(turn.definitions(&cancellation).await.len(), 1);
    assert_eq!(fixture.status("notes").last_error, None);
    assert_eq!(fixture.status("remote").last_error, credential);

    // Once no turn holds the chat, the failure is forgotten the idle timeout
    // after it was last seen.
    fixture.advance(IDLE_TIMEOUT - Duration::from_secs(1));
    drop(turn);
    fixture.servers.reap();
    assert_eq!(fixture.status("remote").last_error, credential);
    fixture.advance(Duration::from_secs(1));
    fixture.servers.reap();
    assert_eq!(fixture.status("remote").last_error, None);
    fixture.servers.shutdown().await.unwrap();
}

#[tokio::test]
async fn a_session_that_drops_during_a_turn_stops_counting_as_connected() {
    let mut fixture = Fixture::new(&[("drops", DROPS)]);
    let cancellation = Cancellation::new();
    let turn = fixture.turn(SessionId::new());
    assert_eq!(turn.definitions(&cancellation).await.len(), 1);
    fixture.advance(IDLE_TIMEOUT * 2);
    fixture.servers.reap();
    assert_eq!(fixture.status("drops").connected_sessions, 1);

    fs::write(fixture.marker("stop"), "").unwrap();
    timeout(Duration::from_secs(5), async {
        loop {
            fixture.servers.reap();
            if fixture.status("drops").connected_sessions == 0 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("reap kept counting a closed session as connected");
    // The turn keeps the session, which is no failure until a request finds
    // it closed.
    assert!(turn.existing_slot("drops").is_some_and(|slot| {
        slot.open.try_lock().is_ok_and(|open| {
            open.as_ref()
                .is_some_and(|entry| !entry.session.is_connected())
        })
    }));
    assert_eq!(fixture.status("drops").last_error, None);
    drop(turn);
    fixture.servers.shutdown().await.unwrap();
}

#[tokio::test]
async fn without_a_turn_a_failed_server_is_forgotten_after_the_idle_timeout() {
    let mut fixture = Fixture::new(&[("notes", NOTES)]);
    let turn = fixture.turn(SessionId::new());
    assert!(turn.definitions(&Cancellation::new()).await.is_empty());
    drop(turn);
    fixture.advance(IDLE_TIMEOUT - Duration::from_secs(1));
    fixture.servers.reap();
    assert!(fixture.status("notes").last_error.is_some());
    fixture.advance(Duration::from_secs(1));
    fixture.servers.reap();
    assert_eq!(fixture.status("notes").last_error, None);
    assert!(!fixture.servers.has_chats());
    fixture.servers.shutdown().await.unwrap();
}

#[tokio::test]
async fn a_cancelled_discovery_records_no_failure() {
    let mut fixture = Fixture::new(&[("hung", HUNG)]);
    let cancellation = Cancellation::new();
    let turn = fixture.turn(SessionId::new());
    let (tools, ()) = tokio::join!(turn.definitions(&cancellation), async {
        wait_for(&fixture.marker("hung")).await;
        cancellation.cancel();
    });
    assert!(tools.is_empty());
    let status = fixture.status("hung");
    assert_eq!((status.connected_sessions, status.last_error), (0, None));
    drop(turn);
    fixture.servers.shutdown().await.unwrap();
}
