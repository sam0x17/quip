use super::*;
use crate::{AuthReference, RuntimePaths, Settings};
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
                    connection_scope: Default::default(),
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
            servers: McpServers::with_clock(
                store.clone(),
                view::settings_path(&paths),
                true,
                Arc::new(Notify::new()),
                clock,
                IDLE_TIMEOUT,
            ),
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
        self.servers.turn(session, lease, &environment, false, None)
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
            jobs: None,
        }
    }
}

fn text(result: &ToolResult) -> String {
    result
        .content
        .iter()
        .filter_map(|block| match block {
            ContentBlock::Text { text, .. } => Some(text.as_str()),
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
        second.server_definitions(second.chat().unwrap(), "notes", &notes, &cancellation),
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
    assert!(turn.chat.get().unwrap().health.lock().unwrap().is_empty());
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
            connection_scope: Default::default(),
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
    // It names the variable the snapshot lacks and the recovery.
    let credential = fixture.status("remote").last_error;
    assert_eq!(
        credential.as_deref(),
        Some(
            "MCP server remote: QUIP_TEST_MISSING_TOKEN is not set in this chat's environment \
             snapshot. Run /env refresh from a terminal that sets it."
        )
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
    assert!(
        turn.chat
            .get()
            .unwrap()
            .existing_slot("drops")
            .is_some_and(|slot| {
                slot.open.try_lock().is_ok_and(|open| {
                    open.as_ref()
                        .is_some_and(|entry| !entry.session.is_connected())
                })
            })
    );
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

/// A server whose tool list grows once `change` exists in its working
/// directory. It tells the client so and appends its process ID to `starts`.
const CHANGING: &str = r#"
printf '%s\n' "$$" >> starts
( while ! test -f change; do /bin/sleep 0.02; done
  : > changed
  printf '{"jsonrpc":"2.0","method":"notifications/tools/list_changed"}\n' ) &
while IFS= read -r line; do
    field=${line#*\"id\":}
    id=${field%%[!0-9]*}
    case "$line" in
      *'"method":"initialize"'*)
        printf '{"jsonrpc":"2.0","id":%s,"result":{"protocolVersion":"2025-11-25","capabilities":{"tools":{"listChanged":true}},"serverInfo":{"name":"changing","version":"1"}}}\n' "$id";;
      *'"method":"tools/list"'*)
        tools='{"name":"write_note","inputSchema":{"type":"object"}}'
        if test -f changed; then
            tools="$tools"',{"name":"read.note","description":"Reads a note.\nSecond line.","inputSchema":{"type":"object"}}'
        fi
        printf '{"jsonrpc":"2.0","id":%s,"result":{"tools":[%s]}}\n' "$id" "$tools";;
    esac
done
"#;

const VIEW: McpSessionAction = McpSessionAction::View {
    connect: false,
    keepalive: false,
};
const CONNECT: McpSessionAction = McpSessionAction::View {
    connect: true,
    keepalive: true,
};
const KEEPALIVE: McpSessionAction = McpSessionAction::View {
    connect: false,
    keepalive: true,
};

fn reconnect(name: &str, expected_attempt: Option<u64>) -> McpSessionAction {
    McpSessionAction::Reconnect {
        server: McpServerRef::Configured(name.into()),
        expected_attempt,
    }
}

fn sync(name: &str) -> McpSessionAction {
    McpSessionAction::Sync {
        server: McpServerRef::Configured(name.into()),
    }
}

fn row<'a>(view: &'a McpSessionView, name: &str) -> &'a McpServerView {
    view.servers
        .iter()
        .find(|row| row.name == name)
        .expect("a row for the server")
}

fn failed(row: &McpServerView) -> bool {
    matches!(row.state, McpConnectionState::Failed { .. })
}

/// Whether a process with this ID still runs.
fn alive(pid: &str) -> bool {
    std::process::Command::new("/bin/sh")
        .args(["-c", &format!("kill -0 {pid} 2>/dev/null")])
        .status()
        .unwrap()
        .success()
}

impl Fixture {
    fn access(&self, ephemeral: bool) -> Access {
        Access::Full {
            selected: true,
            environment: vec![(OsString::from("PATH"), OsString::from("/usr/bin:/bin"))],
            ephemeral,
            child: false,
        }
    }

    fn control(&mut self, session: SessionId, action: McpSessionAction) -> McpSessionView {
        let access = self.access(false);
        self.servers.control(session, &action, &access, None, None)
    }

    /// Polls the view until no row is connecting.
    async fn settled(&mut self, session: SessionId) -> McpSessionView {
        timeout(Duration::from_secs(5), async {
            loop {
                let view = self.control(session, VIEW);
                if !view
                    .servers
                    .iter()
                    .any(|row| row.state == McpConnectionState::Connecting)
                {
                    break view;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("connects settled")
    }

    fn enable(&self, name: &str, enabled: bool) {
        let snapshot = self.store.load().unwrap();
        let mut settings = snapshot.settings;
        settings
            .mcp
            .servers
            .get_mut(name)
            .unwrap()
            .set_enabled(enabled);
        self.store.update(&snapshot.stamp, settings).unwrap();
    }

    /// The process IDs the notes server wrote, oldest first.
    fn pids(&self) -> Vec<String> {
        fs::read_to_string(self.marker("starts"))
            .unwrap_or_default()
            .lines()
            .map(str::to_owned)
            .collect()
    }

    /// Waits until the server has started `count` times and returns the
    /// process IDs. The shell creates `starts` before it writes an ID to it,
    /// so the file can exist while still empty.
    async fn started(&self, count: usize) -> Vec<String> {
        timeout(Duration::from_secs(5), async {
            loop {
                let pids = self.pids();
                if pids.len() >= count {
                    break pids;
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("the server started")
    }
}

#[test]
fn an_unchanged_rediscovery_keeps_the_tools_a_run_received() {
    let slot = Slot::<McpServerSettings>::default();
    let lease = RunLease {
        run_id: RunId::new(),
        epoch: 1,
    };
    let definitions = vec![ToolDefinition {
        name: "mcp__notes__write_note".into(),
        description: "Writes a note.".into(),
        parameters: json!({"type": "object"}),
    }];
    slot.advertise(lease, &definitions, Vec::new(), None);
    slot.install(
        definitions.clone(),
        vec![view::tool("write_note", "Writes a note.")],
        Some("Keep notes short."),
    );
    assert_eq!(slot.advertised(lease), Some(definitions));
    assert_eq!(slot.shared().tools[0].name, "write_note");
    // The instructions follow the session's latest discovery, for the run
    // that holds its tools.
    assert_eq!(
        slot.instructions(lease).as_deref(),
        Some("Keep notes short.")
    );
    slot.install(Vec::new(), Vec::new(), None);
    assert_eq!(slot.advertised(lease), None);
    assert_eq!(slot.instructions(lease), None);
}

#[tokio::test]
async fn a_view_connects_enabled_servers_once_and_lists_their_tools() {
    let mut fixture = Fixture::new(&[("notes", NOTES)]);
    fixture.ready();
    let session = SessionId::new();

    // A view that does not connect starts nothing and tracks no chat.
    let view = fixture.control(session, VIEW);
    let notes = row(&view, "notes");
    assert_eq!(notes.state, McpConnectionState::Starting);
    assert_eq!(notes.attempt, 0);
    assert!(notes.target.starts_with("/bin/sh -c "));
    assert_eq!(notes.source, view.settings_path);
    assert!(view.settings_path.ends_with("settings.toml"));
    assert!(!fixture.servers.has_chats());

    // Two connects in a row start one attempt.
    let first = fixture.control(session, CONNECT);
    let second = fixture.control(session, CONNECT);
    assert_eq!(row(&first, "notes").state, McpConnectionState::Connecting);
    let attempt = row(&first, "notes").attempt;
    assert!(attempt > 0);
    assert_eq!(row(&second, "notes").attempt, attempt);

    let view = fixture.settled(session).await;
    let notes = row(&view, "notes");
    assert_eq!(notes.state, McpConnectionState::Connected);
    assert_eq!(notes.attempt, attempt);
    assert_eq!(
        notes.tools,
        [McpToolView {
            name: "write_note".into(),
            description: "write_note".into(),
        }]
    );
    assert_eq!(fixture.status("notes").connected_sessions, 1);

    // A connected server is not connected again, and a turn uses the
    // session the view opened.
    let view = fixture.control(session, CONNECT);
    assert_eq!(row(&view, "notes").attempt, attempt);
    let turn = fixture.turn(session);
    assert_eq!(turn.definitions(&Cancellation::new()).await.len(), 1);
    assert_eq!(fixture.starts(), 1);
    drop(turn);
    fixture.servers.shutdown().await.unwrap();
}

#[tokio::test]
async fn a_failed_connect_stays_while_a_client_keeps_the_chat_until_something_clears_it() {
    let mut fixture = Fixture::new(&[("notes", NOTES)]);
    let session = SessionId::new();
    fixture.control(session, CONNECT);
    let view = fixture.settled(session).await;
    assert!(failed(row(&view, "notes")), "{view:?}");
    let attempt = row(&view, "notes").attempt;

    // The client's keepalive keeps the failure past the idle timeout, and
    // its connects do not retry the server.
    fixture.ready();
    for _ in 0..3 {
        fixture.advance(IDLE_TIMEOUT / 2);
        fixture.control(session, CONNECT);
        fixture.servers.reap();
    }
    let view = fixture.control(session, VIEW);
    assert!(failed(row(&view, "notes")), "{view:?}");
    assert_eq!(row(&view, "notes").attempt, attempt);
    assert_eq!(fixture.starts(), 0);
    assert!(fixture.status("notes").last_error.is_some());

    // Reconnect clears it.
    let view = fixture.control(session, reconnect("notes", Some(attempt)));
    assert_eq!(row(&view, "notes").state, McpConnectionState::Connecting);
    let view = fixture.settled(session).await;
    assert_eq!(row(&view, "notes").state, McpConnectionState::Connected);

    // So does applying the enabled flag.
    fs::remove_file(fixture.marker("ready")).unwrap();
    let attempt = row(&view, "notes").attempt;
    fixture.control(session, reconnect("notes", Some(attempt)));
    let view = fixture.settled(session).await;
    assert!(failed(row(&view, "notes")), "{view:?}");
    fixture.ready();
    fixture.control(session, sync("notes"));
    let view = fixture.settled(session).await;
    assert_eq!(row(&view, "notes").state, McpConnectionState::Connected);

    // And so does a settings change.
    fs::remove_file(fixture.marker("ready")).unwrap();
    let attempt = row(&view, "notes").attempt;
    fixture.control(session, reconnect("notes", Some(attempt)));
    assert!(failed(row(&fixture.settled(session).await, "notes")));
    fixture.change("notes");
    let view = fixture.control(session, VIEW);
    assert_eq!(row(&view, "notes").state, McpConnectionState::Starting);

    // Without a client, a failure is forgotten the idle timeout after it
    // was last observed, and the next connect tries again.
    fixture.control(session, CONNECT);
    assert!(failed(row(&fixture.settled(session).await, "notes")));
    fixture.advance(IDLE_TIMEOUT);
    fixture.servers.reap();
    assert_eq!(
        row(&fixture.control(session, VIEW), "notes").state,
        McpConnectionState::Starting
    );
    assert!(!fixture.servers.has_chats());
    fixture.servers.shutdown().await.unwrap();
}

#[tokio::test]
async fn a_keepalive_keeps_a_session_past_the_idle_timeout() {
    let mut fixture = Fixture::new(&[("notes", NOTES)]);
    fixture.ready();
    let session = SessionId::new();
    fixture.control(session, CONNECT);
    fixture.settled(session).await;
    for _ in 0..4 {
        fixture.advance(IDLE_TIMEOUT / 2);
        fixture.control(session, KEEPALIVE);
        fixture.servers.reap();
    }
    assert_eq!(fixture.status("notes").connected_sessions, 1);
    assert_eq!(
        row(&fixture.control(session, VIEW), "notes").state,
        McpConnectionState::Connected
    );

    // Without one, the session closes once it is idle.
    fixture.advance(IDLE_TIMEOUT);
    fixture.servers.reap();
    assert_eq!(fixture.status("notes").connected_sessions, 0);
    assert!(!fixture.servers.has_chats());
    fixture.servers.shutdown().await.unwrap();
}

#[tokio::test]
async fn a_session_whose_server_exited_closes_when_no_turn_holds_the_chat() {
    let mut fixture = Fixture::new(&[("drops", DROPS)]);
    let session = SessionId::new();
    fixture.control(session, CONNECT);
    let view = fixture.settled(session).await;
    assert_eq!(row(&view, "drops").state, McpConnectionState::Connected);
    fs::write(fixture.marker("stop"), "").unwrap();
    let view = timeout(Duration::from_secs(5), async {
        loop {
            let view = fixture.control(session, KEEPALIVE);
            if row(&view, "drops").state != McpConnectionState::Connected {
                break view;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    assert_eq!(row(&view, "drops").state, McpConnectionState::Disconnected);

    // The closed session gives its connection permit back, and the row stays
    // disconnected without counting as a failure.
    fixture.servers.reap();
    fixture.servers.cleanup.take().unwrap().await.unwrap();
    assert_eq!(
        fixture.servers.server_admission.available_permits(),
        MAX_OPEN_SERVERS
    );
    let view = fixture.control(session, VIEW);
    assert_eq!(row(&view, "drops").state, McpConnectionState::Disconnected);
    assert_eq!(fixture.status("drops").last_error, None);
    fixture.servers.shutdown().await.unwrap();
}

#[tokio::test]
async fn reconnect_replaces_the_session_unless_the_request_is_stale() {
    let mut fixture = Fixture::new(&[("notes", NOTES)]);
    fixture.ready();
    let session = SessionId::new();
    fixture.control(session, CONNECT);
    let first = row(&fixture.settled(session).await, "notes").attempt;
    let [old] = &fixture.pids()[..] else {
        panic!("one server started");
    };

    let view = fixture.control(session, reconnect("notes", Some(first)));
    let second = row(&view, "notes").attempt;
    assert!(second > first);
    let view = fixture.settled(session).await;
    assert_eq!(row(&view, "notes").state, McpConnectionState::Connected);
    let pids = fixture.pids();
    assert_eq!(pids.len(), 2);
    assert_ne!(pids[1], *old);
    assert!(!alive(old));

    // A retried request names the attempt it already replaced.
    let view = fixture.control(session, reconnect("notes", Some(first)));
    assert_eq!(row(&view, "notes").attempt, second);
    assert_eq!(row(&view, "notes").state, McpConnectionState::Connected);
    assert_eq!(fixture.pids().len(), 2);

    // A request without an attempt always reconnects.
    fixture.control(session, reconnect("notes", None));
    fixture.settled(session).await;
    assert_eq!(fixture.pids().len(), 3);
    fixture.servers.shutdown().await.unwrap();
}

#[tokio::test]
async fn sync_closes_a_disabled_server_and_connects_an_enabled_one() {
    let mut fixture = Fixture::new(&[("notes", NOTES)]);
    fixture.ready();
    let session = SessionId::new();
    fixture.control(session, CONNECT);
    fixture.settled(session).await;
    let pid = fixture.pids().remove(0);

    fixture.enable("notes", false);
    let view = fixture.control(session, sync("notes"));
    let notes = row(&view, "notes");
    assert_eq!(
        (notes.enabled, &notes.state),
        (false, &McpConnectionState::Disabled)
    );
    timeout(Duration::from_secs(5), async {
        while alive(&pid) {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("the disabled server's process exits");
    assert_eq!(fixture.status("notes").connected_sessions, 0);

    fixture.enable("notes", true);
    let view = fixture.control(session, sync("notes"));
    assert_eq!(row(&view, "notes").state, McpConnectionState::Connecting);
    let view = fixture.settled(session).await;
    assert_eq!(row(&view, "notes").state, McpConnectionState::Connected);
    assert_eq!(fixture.pids().len(), 2);
    fixture.servers.shutdown().await.unwrap();
}

#[tokio::test]
async fn a_turn_skips_a_server_still_connecting_after_the_discovery_timeout() {
    let mut fixture = Fixture::new(&[("hung", HUNG), ("notes", NOTES)]);
    fixture.ready();
    let session = SessionId::new();
    fixture.control(session, CONNECT);
    timeout(Duration::from_secs(5), async {
        while row(&fixture.control(session, VIEW), "notes").state != McpConnectionState::Connected {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    wait_for(&fixture.marker("hung")).await;

    let turn = fixture.turn(session);
    let started = Instant::now();
    let names: Vec<_> = turn
        .definitions(&Cancellation::new())
        .await
        .into_iter()
        .map(|tool| tool.name)
        .collect();
    let waited = started.elapsed();
    assert_eq!(names, ["mcp__notes__write_note"]);
    assert!(
        waited >= DISCOVERY_TIMEOUT - Duration::from_millis(50),
        "{waited:?}"
    );
    assert!(
        waited < DISCOVERY_TIMEOUT + Duration::from_secs(2),
        "{waited:?}"
    );
    // The run waits once for each connect.
    let started = Instant::now();
    assert_eq!(turn.definitions(&Cancellation::new()).await.len(), 1);
    assert!(started.elapsed() < Duration::from_secs(1));
    // Skipping it is no failure; the connect goes on.
    let view = fixture.control(session, VIEW);
    assert_eq!(row(&view, "hung").state, McpConnectionState::Connecting);
    assert_eq!(fixture.status("hung").last_error, None);
    drop(turn);

    // A stop does not wait for the server that never answers.
    let stopping = Instant::now();
    fixture.servers.shutdown().await.unwrap();
    assert!(stopping.elapsed() < Duration::from_secs(2));
}

#[tokio::test]
async fn a_failed_turn_discovery_gives_back_its_connection_permit() {
    let mut fixture = Fixture::new(&[("notes", NOTES)]);
    let turn = fixture.turn(SessionId::new());
    assert!(turn.definitions(&Cancellation::new()).await.is_empty());
    assert!(fixture.status("notes").last_error.is_some());
    // The session is dropped on a blocking worker, which gives the permit
    // back shortly after.
    timeout(Duration::from_secs(5), async {
        while fixture.servers.server_admission.available_permits() != MAX_OPEN_SERVERS {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap();
    drop(turn);
    fixture.servers.shutdown().await.unwrap();
}

#[tokio::test]
async fn restricted_chats_connect_nothing_and_ephemeral_failures_keep_no_text() {
    let mut fixture = Fixture::new(&[("notes", NOTES)]);
    let session = SessionId::new();
    let view = fixture.servers.control(
        session,
        &CONNECT,
        &Access::Restricted(view::RESTRICTED.into()),
        None,
        None,
    );
    assert_eq!(view.restriction.as_deref(), Some(view::RESTRICTED));
    assert_eq!(
        row(&view, "notes").state,
        McpConnectionState::Unavailable {
            reason: view::RESTRICTED.into()
        }
    );
    assert!(!fixture.servers.has_chats());

    let access = fixture.access(true);
    fixture
        .servers
        .control(session, &CONNECT, &access, None, None);
    let view = fixture.settled(session).await;
    assert_eq!(
        row(&view, "notes").state,
        McpConnectionState::Failed {
            error: "ephemeral tool request failed".into()
        }
    );
    fixture.servers.shutdown().await.unwrap();
}

#[tokio::test]
async fn a_missing_project_review_cannot_start_a_global_server() {
    let mut fixture = Fixture::new(&[("notes", NOTES)]);
    fixture.ready();
    let paths = RuntimePaths::new(fixture.marker("state"), fixture.marker("config")).unwrap();
    fixture.servers.trust = Some(Arc::new(ProjectTrust::new(&paths)));
    let session = SessionId::new();
    for action in [CONNECT, reconnect("notes", None), sync("notes")] {
        let view = fixture.control(session, action);
        assert!(matches!(
            row(&view, "notes").state,
            McpConnectionState::Unavailable { .. }
        ));
        assert!(view.notices.iter().any(|text| text.contains("retry")));
    }
    assert!(!fixture.servers.has_chats());
    assert!(fixture.pids().is_empty());
    fixture.servers.shutdown().await.unwrap();
}

#[tokio::test]
async fn invalid_settings_show_a_config_notice_and_no_rows() {
    let mut fixture = Fixture::new(&[("notes", NOTES)]);
    fs::write(
        fixture.root.path().join("config/settings.toml"),
        "not = [valid",
    )
    .unwrap();
    let view = fixture.control(SessionId::new(), CONNECT);
    assert!(view.servers.is_empty());
    assert!(
        view.notices.len() == 1 && view.notices[0].starts_with("config: "),
        "{view:?}"
    );
    fixture.servers.shutdown().await.unwrap();
}

#[tokio::test]
async fn a_keepalive_lists_tools_again_after_the_server_changed_them() {
    let mut fixture = Fixture::new(&[("notes", CHANGING)]);
    let session = SessionId::new();
    fixture.control(session, CONNECT);
    let view = fixture.settled(session).await;
    assert_eq!(row(&view, "notes").tools.len(), 1);
    let attempt = row(&view, "notes").attempt;
    let turn = fixture.turn(session);
    let cancellation = Cancellation::new();
    assert_eq!(turn.definitions(&cancellation).await.len(), 1);

    fs::write(fixture.marker("change"), "").unwrap();
    let view = timeout(Duration::from_secs(5), async {
        loop {
            let view = fixture.control(session, KEEPALIVE);
            if row(&view, "notes").tools.len() == 2 {
                break view;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("the keepalive rediscovered the tools");
    let notes = row(&view, "notes");
    assert_eq!(notes.state, McpConnectionState::Connected);
    assert_eq!(
        notes.tools[1],
        McpToolView {
            name: "read.note".into(),
            description: "Reads a note.".into(),
        }
    );
    assert_eq!(fixture.starts(), 1);
    // Listing the tools again is no connect attempt.
    assert_eq!(notes.attempt, attempt);

    // The run's tools changed, so its next request lists them again.
    let refused = turn
        .call(
            "mcp__notes__write_note",
            &json!({}),
            &fixture.context(),
            &cancellation,
        )
        .await
        .unwrap();
    assert!(refused.is_error);
    assert_eq!(turn.definitions(&cancellation).await.len(), 2);
    drop(turn);

    // So a reconnect naming the attempt the client saw is not stale.
    fixture.control(session, reconnect("notes", Some(attempt)));
    let view = fixture.settled(session).await;
    assert_eq!(row(&view, "notes").state, McpConnectionState::Connected);
    assert!(row(&view, "notes").attempt > attempt);
    assert_eq!(fixture.starts(), 2);
    fixture.servers.shutdown().await.unwrap();
}

/// The notes server, which answers only once `go` exists in its working
/// directory. It appends its process ID to `starts` at once.
const LATE: &str = r#"
printf '%s\n' "$$" >> starts
while ! test -f go; do /bin/sleep 0.02; done
while IFS= read -r line; do
    field=${line#*\"id\":}
    id=${field%%[!0-9]*}
    case "$line" in
      *'"method":"initialize"'*)
        printf '{"jsonrpc":"2.0","id":%s,"result":{"protocolVersion":"2025-11-25","capabilities":{"tools":{}},"serverInfo":{"name":"late","version":"1"}}}\n' "$id";;
      *'"method":"tools/list"'*)
        printf '{"jsonrpc":"2.0","id":%s,"result":{"tools":[{"name":"write_note","inputSchema":{"type":"object"}}]}}\n' "$id";;
    esac
done
"#;

#[tokio::test]
async fn a_reload_restarts_a_chats_connections_unless_a_turn_holds_it() {
    let mut fixture = Fixture::new(&[("notes", NOTES)]);
    fixture.ready();
    fixture.configure(
        "remote",
        McpServerSettings::StreamableHttp {
            enabled: true,
            url: "http://127.0.0.1:9/mcp".into(),
            auth: Some(AuthReference::Environment {
                name: "QUIP_TEST_MISSING_TOKEN".into(),
            }),
            connection_scope: Default::default(),
        },
    );
    let session = SessionId::new();
    fixture.control(session, CONNECT);
    let view = fixture.settled(session).await;
    assert_eq!(row(&view, "notes").state, McpConnectionState::Connected);
    assert!(failed(row(&view, "remote")), "{view:?}");
    let [pid] = &fixture.pids()[..] else {
        panic!("one server started");
    };

    // A turn holding the chat keeps everything.
    let turn = fixture.turn(session);
    assert_eq!(
        fixture.servers.reload_chat(session),
        ChatReload::TurnRunning
    );
    let view = fixture.control(session, VIEW);
    assert_eq!(row(&view, "notes").state, McpConnectionState::Connected);
    assert!(failed(row(&view, "remote")));
    drop(turn);

    // Otherwise the sessions close and the chat forgets the failure.
    assert_eq!(fixture.servers.reload_chat(session), ChatReload::Restarted);
    let view = fixture.control(session, VIEW);
    assert_eq!(row(&view, "notes").state, McpConnectionState::Starting);
    assert_eq!(row(&view, "remote").state, McpConnectionState::Starting);
    timeout(Duration::from_secs(5), async {
        while alive(pid) {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("the reload closed the session");
    assert_eq!(fixture.status("notes").connected_sessions, 0);

    // The next connect starts fresh.
    fixture.control(session, CONNECT);
    let view = fixture.settled(session).await;
    assert_eq!(row(&view, "notes").state, McpConnectionState::Connected);
    assert!(failed(row(&view, "remote")));
    assert_eq!(fixture.pids().len(), 2);

    // A chat without MCP state has nothing to restart.
    assert_eq!(
        fixture.servers.reload_chat(SessionId::new()),
        ChatReload::Restarted
    );
    fixture.servers.shutdown().await.unwrap();
}

#[tokio::test]
async fn a_reload_stops_a_connect_still_running_and_closes_its_server() {
    let mut fixture = Fixture::new(&[("notes", LATE)]);
    let session = SessionId::new();
    fixture.control(session, CONNECT);
    let pid = fixture.started(1).await.remove(0);
    assert_eq!(fixture.servers.reload_chat(session), ChatReload::Restarted);
    // The connect stops at once rather than at its 30-second timeout, and
    // its server exits and gives its connection permit back.
    fixture.idle().await;
    assert!(!alive(&pid));
    assert_eq!(
        fixture.servers.server_admission.available_permits(),
        MAX_OPEN_SERVERS
    );
    let view = fixture.control(session, VIEW);
    assert_eq!(row(&view, "notes").state, McpConnectionState::Starting);
    assert_eq!(fixture.status("notes").connected_sessions, 0);

    // The next connect starts the only server that runs.
    fixture.control(session, CONNECT);
    fixture.started(2).await;
    fs::write(fixture.marker("go"), "").unwrap();
    let view = fixture.settled(session).await;
    assert_eq!(row(&view, "notes").state, McpConnectionState::Connected);
    assert_eq!(fixture.status("notes").connected_sessions, 1);
    let pids = fixture.pids();
    assert_eq!(pids.len(), 2);
    assert!(!alive(&pids[0]) && alive(&pids[1]));
    fixture.servers.shutdown().await.unwrap();
}

/// A server whose tools change: it says so after its first discovery, and
/// answers the next discovery only once `go` exists.
const REDISCOVERY_WAITS: &str = r#"
printf '%s\n' "$$" >> starts
lists=0
while IFS= read -r line; do
    field=${line#*\"id\":}
    id=${field%%[!0-9]*}
    case "$line" in
      *'"method":"initialize"'*)
        printf '{"jsonrpc":"2.0","id":%s,"result":{"protocolVersion":"2025-11-25","capabilities":{"tools":{"listChanged":true}},"serverInfo":{"name":"notes","version":"1"}}}\n' "$id";;
      *'"method":"tools/list"'*)
        lists=$((lists + 1))
        if test "$lists" -gt 1; then
            : > listing
            while ! test -f go; do /bin/sleep 0.02; done
        fi
        printf '{"jsonrpc":"2.0","id":%s,"result":{"tools":[{"name":"write_note","inputSchema":{"type":"object"}}]}}\n' "$id"
        test "$lists" -gt 1 || printf '{"jsonrpc":"2.0","method":"notifications/tools/list_changed"}\n';;
    esac
done
"#;

#[tokio::test]
async fn a_reload_stops_a_rediscovery_still_running_and_closes_its_server() {
    let mut fixture = Fixture::new(&[("notes", REDISCOVERY_WAITS)]);
    let session = SessionId::new();
    fixture.control(session, CONNECT);
    let view = fixture.settled(session).await;
    assert_eq!(row(&view, "notes").state, McpConnectionState::Connected);
    let pid = fixture.started(1).await.remove(0);
    // A keepalive lists the changed tools again, which waits for `go`.
    timeout(Duration::from_secs(5), async {
        while !fixture.marker("listing").exists() {
            fixture.control(session, KEEPALIVE);
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("the rediscovery started");
    let started = Instant::now();
    assert_eq!(fixture.servers.reload_chat(session), ChatReload::Restarted);
    fixture.idle().await;
    // The rediscovery stopped rather than waiting out its timeout.
    assert!(started.elapsed() < DISCOVERY_TIMEOUT);
    assert!(!alive(&pid));
    assert_eq!(
        fixture.servers.server_admission.available_permits(),
        MAX_OPEN_SERVERS
    );
    assert_eq!(fixture.status("notes").connected_sessions, 0);
    fixture.servers.shutdown().await.unwrap();
}

/// The notes server. Its first start waits for `go`, then answers if
/// `answer` exists and exits otherwise. Later starts exit at once while
/// `broken` exists. Each start appends its process ID to `starts` once it
/// knows whether it is the first.
const FIRST_WAITS: &str = r#"
if mkdir first 2>/dev/null; then role=first; else role=later; fi
printf '%s\n' "$$" >> starts
if test "$role" = first; then
    while ! test -f go; do /bin/sleep 0.02; done
    test -f answer || exit 3
elif test -f broken; then
    exit 3
fi
while IFS= read -r line; do
    field=${line#*\"id\":}
    id=${field%%[!0-9]*}
    case "$line" in
      *'"method":"initialize"'*)
        printf '{"jsonrpc":"2.0","id":%s,"result":{"protocolVersion":"2025-11-25","capabilities":{"tools":{}},"serverInfo":{"name":"notes","version":"1"}}}\n' "$id";;
      *'"method":"tools/list"'*)
        printf '{"jsonrpc":"2.0","id":%s,"result":{"tools":[{"name":"write_note","inputSchema":{"type":"object"}}]}}\n' "$id";;
    esac
done
"#;

impl Fixture {
    /// Waits for every connect and close that clients started.
    async fn idle(&mut self) {
        timeout(Duration::from_secs(5), async {
            while self.servers.tasks.join_next().await.is_some() {}
        })
        .await
        .expect("the clients' connects finished");
    }
}

#[tokio::test]
async fn a_connect_that_fails_after_a_newer_reconnect_records_nothing() {
    let mut fixture = Fixture::new(&[("notes", FIRST_WAITS)]);
    let session = SessionId::new();
    fixture.control(session, CONNECT);
    fixture.started(1).await;
    fixture.control(session, reconnect("notes", None));
    let view = fixture.settled(session).await;
    assert_eq!(row(&view, "notes").state, McpConnectionState::Connected);
    let attempt = row(&view, "notes").attempt;

    // The first connect fails once the reconnect has connected. The newest
    // attempt decides the state, so a view's connect has nothing to retry.
    fs::write(fixture.marker("go"), "").unwrap();
    fixture.idle().await;
    let view = fixture.control(session, CONNECT);
    let notes = row(&view, "notes");
    assert_eq!(
        (&notes.state, notes.attempt),
        (&McpConnectionState::Connected, attempt)
    );
    assert_eq!(fixture.status("notes").last_error, None);
    assert_eq!(fixture.status("notes").connected_sessions, 1);
    assert_eq!(fixture.pids().len(), 2);
    fixture.servers.shutdown().await.unwrap();
}

#[tokio::test]
async fn a_connect_that_succeeds_after_a_newer_reconnect_failed_closes_its_session() {
    let mut fixture = Fixture::new(&[("notes", FIRST_WAITS)]);
    for marker in ["answer", "broken"] {
        fs::write(fixture.marker(marker), "").unwrap();
    }
    let session = SessionId::new();
    fixture.control(session, CONNECT);
    let first = fixture.started(1).await.remove(0);
    fixture.control(session, reconnect("notes", None));
    let view = fixture.settled(session).await;
    assert!(failed(row(&view, "notes")), "{view:?}");
    let attempt = row(&view, "notes").attempt;

    // The first connect succeeds after the reconnect failed. It closes
    // what it opened, so no session outlives the failure the row shows.
    fs::write(fixture.marker("go"), "").unwrap();
    fixture.idle().await;
    timeout(Duration::from_secs(5), async {
        while alive(&first) {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("the first connect closed its session");
    let view = fixture.control(session, VIEW);
    assert!(failed(row(&view, "notes")), "{view:?}");
    assert_eq!(row(&view, "notes").attempt, attempt);
    assert_eq!(fixture.status("notes").connected_sessions, 0);
    fixture.servers.shutdown().await.unwrap();
}

/// No modification of the process environment or lookup on the host.
/// The first PATH entry is a project executable with the expected name.
fn fake_gent(fixture: &mut Fixture) -> PathBuf {
    let node = fixture.root.path().canonicalize().unwrap();
    let bin = node.join(".cargo/bin");
    let project = node.join("project");
    for dir in [&bin, &project] {
        fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(dir)
            .unwrap();
    }
    let executable = bin.join("gent");
    let shim = project.join("gent");
    fs::write(&shim, "#!/bin/sh\n: > shim-started\nexit 1\n").unwrap();
    fs::write(
        &executable,
        format!(
            r#"#!/bin/sh
test "$#" = 6 && test "$*" = "--home $PWD mcp serve --host quip" || exit 2
test "$QUIP_MCP_SCOPE" = chat && test -z "$EXTRA" || exit 2
printf '%s %s %s\n' "$QUIP_SESSION_ID" "$QUIP_HOME" "$QUIP_CONFIG_HOME" >> identities
{NOTES}"#
        ),
    )
    .unwrap();
    for file in [&executable, &shim] {
        fs::set_permissions(file, fs::Permissions::from_mode(0o700)).unwrap();
    }
    let path = std::env::join_paths([project, bin.clone()]).unwrap();
    fixture.servers.gent = gent::Discovery::from_paths(node, &path, vec![bin]);
    fixture.ready();
    executable
}

#[tokio::test]
async fn automatic_gent_is_chat_scoped_and_opt_out_stops_live_calls() {
    let mut fixture = Fixture::new(&[]);
    fake_gent(&mut fixture);
    let before = fixture.store.load().unwrap();
    assert!(fixture.servers.has_chat_scoped());
    assert!(fixture.status("gent").enabled);
    assert_eq!(fixture.starts(), 0);
    let root = SessionId::new();
    let child = SessionId::new();
    let environment = |id: SessionId| -> Vec<(OsString, OsString)> {
        vec![
            ("QUIP_SESSION_ID".into(), id.to_string().into()),
            ("QUIP_HOME".into(), "/state".into()),
            ("QUIP_CONFIG_HOME".into(), "/config".into()),
            ("QUIP_MCP_SCOPE".into(), "root".into()),
            ("EXTRA".into(), "omit".into()),
            ("PATH".into(), fixture.marker("project").into_os_string()),
        ]
    };
    let lease = || RunLease {
        run_id: RunId::new(),
        epoch: 1,
    };
    let cancellation = Cancellation::new();
    let turn = fixture
        .servers
        .turn(root, lease(), &environment(root), false, None);
    let agent = fixture
        .servers
        .for_child_turn(child, lease(), &environment(child));
    for tools in [
        turn.definitions(&cancellation).await,
        agent.definitions(&cancellation).await,
    ] {
        assert_eq!(tools.len(), 1);
        assert_eq!(tools[0].name, "mcp__gent__write_note");
    }
    assert_eq!(turn.definitions(&cancellation).await.len(), 1);
    assert_eq!(fixture.starts(), 2);
    assert_eq!(fixture.status("gent").connected_sessions, 2);
    assert!(!fixture.marker("shim-started").exists());
    assert_eq!(
        fs::read_to_string(fixture.marker("identities")).unwrap(),
        format!("{root} /state /config\n{child} /state /config\n")
    );
    assert_eq!(fixture.store.load().unwrap().stamp, before.stamp);
    let mut settings = before.settings;
    assert!(settings.mcp.servers.is_empty());
    settings.mcp.auto_gent = false;
    fixture.store.update(&before.stamp, settings).unwrap();
    assert!(!fixture.status("gent").enabled);
    let refused = turn
        .call(
            "mcp__gent__write_note",
            &json!({}),
            &fixture.context(),
            &cancellation,
        )
        .await
        .unwrap();
    assert!(refused.is_error);
    assert!(turn.definitions(&cancellation).await.is_empty());
    assert!(agent.definitions(&cancellation).await.is_empty());
    fixture.servers.reap();
    assert_eq!(fixture.status("gent").connected_sessions, 0);
}

#[tokio::test]
async fn automatic_gent_respects_private_chats_restrictions_and_explicit_settings() {
    let mut fixture = Fixture::new(&[]);
    fake_gent(&mut fixture);
    let session = SessionId::new();
    let private = fixture.access(true);
    assert!(
        fixture
            .servers
            .control(session, &CONNECT, &private, None, None)
            .servers
            .is_empty()
    );
    let mut turn = fixture.turn(session);
    turn.ephemeral = true;
    assert!(turn.definitions(&Cancellation::new()).await.is_empty());
    let restricted = Access::Restricted(view::RESTRICTED.into());
    let view = fixture
        .servers
        .control(session, &CONNECT, &restricted, None, None);
    assert!(matches!(
        row(&view, "gent").state,
        McpConnectionState::Unavailable { .. }
    ));
    assert_eq!(fixture.starts(), 0);
    let explicit = McpServerSettings::Stdio {
        enabled: false,
        executable: "/bin/sh".into(),
        cwd: fixture.root.path().to_owned(),
        args: vec!["-c".into(), NOTES.into()],
        inherit_environment: None,
        connection_scope: McpConnectionScope::Root,
    };
    fixture.configure("gent", explicit);
    assert!(!fixture.servers.has_chat_scoped());
    assert!(!fixture.status("gent").enabled);
    assert!(
        fixture
            .turn(SessionId::new())
            .definitions(&Cancellation::new())
            .await
            .is_empty()
    );
    fixture.enable("gent", true);
    assert!(turn.definitions(&Cancellation::new()).await.is_empty());
    assert_eq!(
        fixture
            .turn(SessionId::new())
            .definitions(&Cancellation::new())
            .await
            .len(),
        1
    );
    assert_eq!(fixture.starts(), 1);
    assert!(!fixture.marker("identities").exists());
}

#[test]
fn automatic_gent_ignores_missing_unsafe_and_redirected_programs() {
    let mut fixture = Fixture::new(&[]);
    assert!(fixture.servers.status().unwrap().is_empty());
    let program = fake_gent(&mut fixture);
    assert!(fixture.status("gent").enabled);
    for mode in [0o600, 0o777] {
        fs::set_permissions(&program, fs::Permissions::from_mode(mode)).unwrap();
        assert!(fixture.servers.status().unwrap().is_empty());
    }
    fs::remove_file(&program).unwrap();
    assert!(fixture.servers.status().unwrap().is_empty());
    std::os::unix::fs::symlink(fixture.marker("project/gent"), &program).unwrap();
    assert!(fixture.servers.status().unwrap().is_empty());
}

#[test]
fn automatic_gent_accepts_a_user_group_writable_cargo_directory() {
    let mut fixture = Fixture::new(&[]);
    let program = fake_gent(&mut fixture);
    let cargo = program.parent().unwrap().parent().unwrap();
    fs::set_permissions(cargo, fs::Permissions::from_mode(0o775)).unwrap();
    assert!(fixture.status("gent").enabled);
    fs::set_permissions(cargo, fs::Permissions::from_mode(0o777)).unwrap();
    assert!(fixture.servers.status().unwrap().is_empty());
}
