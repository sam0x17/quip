use super::*;
use crate::{RuntimePaths, Settings};
use quip_agent::bridge::StoredArtifacts;
use quip_store::BlobStore;
use quip_tools::native::{ObserverFuture, ProcessObserver, ToolLimits, browser::LIGHTPANDA_TOOLS};
use quip_types::{ContentBlock, McpConnectionState, McpServerRef, ProcessIdentity};
use serde_json::json;
use std::{fs, os::unix::fs::PermissionsExt, path::Path};

struct NoProcesses;
impl ProcessObserver for NoProcesses {
    fn spawned(&self, _: ProcessIdentity) -> ObserverFuture<'_> {
        panic!("Lightpanda owns one process per chat, independent of tool invocations")
    }
}

struct Fixture {
    root: tempfile::TempDir,
    executable: PathBuf,
    settings: SettingsStore,
    context: ToolContext,
    pool: Browsers,
}

impl Fixture {
    fn new() -> Self {
        let root = tempfile::Builder::new()
            .permissions(fs::Permissions::from_mode(0o700))
            .tempdir()
            .unwrap();
        let paths =
            RuntimePaths::new(root.path().join("state"), root.path().join("config")).unwrap();
        let settings = SettingsStore::open(&paths.config).unwrap();
        let executable = root.path().join("lightpanda");
        let config = LightpandaConfig {
            executable: executable.clone(),
            idle_timeout: Duration::from_millis(40),
        };
        settings
            .initialize(Settings {
                lightpanda_executable: Some(executable.clone()),
                ..Settings::default()
            })
            .unwrap();
        let list = json!({"jsonrpc":"2.0","id":2,"result":{"tools": LIGHTPANDA_TOOLS.iter()
            .map(|name| json!({"name":name,"description":"fixture","inputSchema":{"type":"object"}}))
            .collect::<Vec<_>>()}});
        assert!(!root.path().to_str().unwrap().contains('\''));
        crate::test_support::write_executable(
            &executable,
            &format!(
                r#"#!/bin/sh
set -eu
root='{}'
[ ! -e "$root/broken" ] || exit 1
read -r initialize
printf '%s\n' "$HOME" > "$root/profile"
while [ ! -e "$root/ready" ]; do /bin/sleep 0.02; done
printf '%s\n' '{{"jsonrpc":"2.0","id":1,"result":{{"protocolVersion":"2024-11-05","serverInfo":{{"name":"lightpanda"}},"capabilities":{{"tools":{{}}}}}}}}'
read -r initialized
read -r list
printf '%s\n' '{}'
while IFS= read -r request; do
    printf '%s\n' "$request" >> "$root/received"
    if [ -e "$root/fail" ]; then exit 1; fi
    id=${{request#*'"id":'}}
    id=${{id%%,*}}
    printf '{{"jsonrpc":"2.0","id":%s,"result":{{"content":[{{"type":"text","text":"fixture result"}}]}}}}\n' "$id"
done
"#,
                root.path().display(),
                list
            ),
        );
        let context = ToolContext {
            cwd: root.path().to_owned(),
            shell: "/bin/sh".into(),
            exec_helper: "/bin/false".into(),
            environment: Vec::new(),
            limits: ToolLimits::default(),
            artifacts: Arc::new(StoredArtifacts(Arc::new(
                BlobStore::open(root.path().join("blobs")).unwrap(),
            ))),
            process_observer: Arc::new(NoProcesses),
            jobs: None,
        };
        let pool =
            Browsers::new(config, SettingsStore::open(&paths.config).unwrap(), true).unwrap();
        Self {
            root,
            executable,
            settings,
            context,
            pool,
        }
    }

    fn marker(&self, name: &str) -> PathBuf {
        self.root.path().join(name)
    }

    fn update_settings(&self, edit: impl FnOnce(&mut Settings)) {
        let original = self.settings.load().unwrap();
        let mut settings = original.settings;
        edit(&mut settings);
        self.settings.update(&original.stamp, settings).unwrap();
    }
}

async fn wait_for_path(path: &Path) {
    timeout(Duration::from_secs(3), async {
        while !path.exists() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn disabling_during_startup_refuses_before_browser_dispatch() {
    let result = check_startup_refusal(|settings| settings.lightpanda = false).await;
    assert_eq!(
        result.content,
        [ContentBlock::text(
            "Lightpanda is disabled in global settings."
        )]
    );
}

/// The refusal says the agent permissions turned browser tools off and
/// how the user turns them on, and records that cause.
#[tokio::test]
async fn revoking_browser_permission_during_startup_refuses_before_browser_dispatch() {
    let result =
        check_startup_refusal(|settings| settings.agents.permissions.browser = false).await;
    assert_eq!(
        result.content,
        [ContentBlock::text(
            "Browser tools are turned off in Quip's agent permissions. The user can turn them on \
             at any time with /permissions or in /settings, under Agent permissions and \
             coordination; mcp__lightpanda__search then appears in your tool list."
        )]
    );
    assert_eq!(
        result.structured_content,
        json!({
            "permission_denied": {"capability": "browser", "source": "settings"},
            "not_started": true
        })
    );
}

async fn check_startup_refusal(edit: impl FnOnce(&mut Settings)) -> ToolResult {
    let mut fixture = Fixture::new();
    let browser = fixture.pool.session(SessionId::new());
    let cancellation = Cancellation::new();
    let args = json!({"query":"fixture"});
    let (result, ()) = tokio::join!(
        browser.call(
            "mcp__lightpanda__search",
            &args,
            &fixture.context,
            &cancellation
        ),
        async {
            wait_for_path(&fixture.marker("profile")).await;
            fixture.update_settings(edit);
            fs::write(fixture.marker("ready"), []).unwrap();
        },
    );
    let result = result.unwrap();
    assert!(result.is_error);
    assert!(!fixture.marker("received").exists());
    assert!(browser.definitions(&cancellation).await.is_empty());
    result
}

#[tokio::test]
async fn remote_loss_after_dispatch_is_uncertain_and_never_replayed() {
    let mut fixture = Fixture::new();
    let browser = fixture.pool.session(SessionId::new());
    fs::write(fixture.marker("ready"), []).unwrap();
    fs::write(fixture.marker("fail"), []).unwrap();
    let result = browser
        .call(
            "mcp__lightpanda__search",
            &json!({"query":"fixture"}),
            &fixture.context,
            &Cancellation::new(),
        )
        .await;
    assert!(matches!(result, Err(ToolError::Uncertain(_))));
    assert_eq!(
        fs::read_to_string(fixture.marker("received"))
            .unwrap()
            .lines()
            .count(),
        1
    );
}

#[tokio::test]
async fn idle_reap_closes_the_owned_child_and_keeps_the_chat_handle_usable() {
    let mut fixture = Fixture::new();
    let browser = fixture.pool.session(SessionId::new());
    let cancellation = Cancellation::new();
    let args = json!({"query":"fixture"});
    fs::write(fixture.marker("ready"), []).unwrap();
    let result = browser
        .call(
            "mcp__lightpanda__search",
            &args,
            &fixture.context,
            &cancellation,
        )
        .await
        .unwrap();
    assert!(!result.is_error);
    let profile = fs::read_to_string(fixture.marker("profile")).unwrap();
    let old_profile = Path::new(profile.trim());
    assert!(old_profile.exists());
    assert_eq!(
        fs::metadata(old_profile).unwrap().permissions().mode() & 0o777,
        0o700
    );
    tokio::time::sleep(Duration::from_millis(60)).await;
    fixture.pool.reap_idle();
    fixture.pool.cleanup.take().unwrap().await.unwrap();
    assert!(!old_profile.exists());
    assert!(
        !browser
            .call(
                "mcp__lightpanda__search",
                &args,
                &fixture.context,
                &cancellation
            )
            .await
            .unwrap()
            .is_error
    );
    assert_ne!(
        fs::read_to_string(fixture.marker("profile"))
            .unwrap()
            .trim(),
        old_profile.to_str().unwrap()
    );
    drop(browser);
    fixture.pool.shutdown().await.unwrap();
}

#[tokio::test]
async fn missing_browser_install_keeps_the_model_tool_catalog_available() {
    let mut fixture = Fixture::new();
    let browser = fixture.pool.session(SessionId::new());
    fs::remove_file(&fixture.executable).unwrap();
    assert!(browser.definitions(&Cancellation::new()).await.is_empty());
}

const CONNECT: McpSessionAction = McpSessionAction::View {
    connect: true,
    keepalive: true,
};

fn reconnect(expected_attempt: Option<u64>) -> McpSessionAction {
    McpSessionAction::Reconnect {
        server: McpServerRef::Lightpanda,
        expected_attempt,
    }
}

impl Fixture {
    fn row(&self, session: SessionId) -> McpServerView {
        self.pool.row(session, "/config/settings.toml", None)
    }

    /// Polls the row until no catalog check runs.
    async fn checked(&self, session: SessionId) -> McpServerView {
        timeout(Duration::from_secs(5), async {
            loop {
                let row = self.row(session);
                if row.state != McpConnectionState::Connecting {
                    break row;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("the catalog check finished")
    }
}

#[tokio::test]
async fn the_mcp_row_follows_the_catalog_check() {
    let mut fixture = Fixture::new();
    let session = SessionId::new();
    let row = fixture.row(session);
    assert_eq!(row.server, McpServerRef::Lightpanda);
    assert_eq!(row.name, "lightpanda");
    assert_eq!(row.transport, None);
    assert_eq!(
        row.target,
        format!("{} mcp", fixture.pool.shared.config.executable.display())
    );
    assert_eq!(row.source, "/config/settings.toml");
    assert_eq!(
        (row.enabled, row.state, row.attempt),
        (true, McpConnectionState::Starting, 0)
    );

    // A view's connect checks the catalog once and starts no browser for
    // the chat.
    fixture.pool.act(session, &CONNECT);
    fixture.pool.act(session, &CONNECT);
    let row = fixture.row(session);
    assert_eq!(
        (row.state, row.attempt),
        (McpConnectionState::Connecting, 1)
    );
    fs::write(fixture.marker("ready"), []).unwrap();
    let row = fixture.checked(session).await;
    assert_eq!(row.state, McpConnectionState::Connected);
    assert_eq!(row.attempt, 1);
    assert_eq!(row.tools.len(), LIGHTPANDA_TOOLS.len());
    assert_eq!(row.tools[0].name, LIGHTPANDA_TOOLS[0]);
    assert_eq!(row.tools[0].description, "fixture");
    assert!(!fixture.pool.has_sessions());

    // A turn uses the checked catalog.
    let browser = fixture.pool.session(session);
    assert_eq!(
        browser.definitions(&Cancellation::new()).await.len(),
        LIGHTPANDA_TOOLS.len()
    );
    fixture.pool.act(session, &CONNECT);
    assert_eq!(fixture.row(session).attempt, 1);

    fixture.update_settings(|settings| settings.lightpanda = false);
    let row = fixture.row(session);
    assert_eq!(
        (row.enabled, row.state),
        (false, McpConnectionState::Disabled)
    );
    assert!(row.tools.is_empty());
    let row = fixture
        .pool
        .row(session, "/config/settings.toml", Some("why"));
    assert_eq!(row.state, McpConnectionState::Disabled);
    fixture.update_settings(|settings| settings.lightpanda = true);
    assert_eq!(
        fixture
            .pool
            .row(session, "/config/settings.toml", Some("why"))
            .state,
        McpConnectionState::Unavailable {
            reason: "why".into()
        }
    );
    drop(browser);
    fixture.pool.shutdown().await.unwrap();
}

#[tokio::test]
async fn a_failed_check_stays_until_cleared_and_reconnect_closes_the_chats_browser() {
    let mut fixture = Fixture::new();
    let session = SessionId::new();
    fs::write(fixture.marker("broken"), []).unwrap();
    fixture.pool.act(session, &CONNECT);
    let row = fixture.checked(session).await;
    assert!(
        matches!(&row.state, McpConnectionState::Failed { error } if error.contains("Lightpanda")),
        "{row:?}"
    );
    // A view does not retry it; applying the enabled flag does.
    fixture.pool.act(session, &CONNECT);
    assert_eq!(fixture.row(session).attempt, row.attempt);
    let sync = McpSessionAction::Sync {
        server: McpServerRef::Lightpanda,
    };
    fixture.pool.act(session, &sync);
    let row = fixture.checked(session).await;
    assert!(matches!(row.state, McpConnectionState::Failed { .. }));
    assert_eq!(row.attempt, 2);

    // The chat starts its own browser for a call.
    fs::remove_file(fixture.marker("broken")).unwrap();
    fs::write(fixture.marker("ready"), []).unwrap();
    let browser = fixture.pool.session(session);
    let result = browser
        .call(
            "mcp__lightpanda__search",
            &json!({"query":"fixture"}),
            &fixture.context,
            &Cancellation::new(),
        )
        .await
        .unwrap();
    assert!(!result.is_error);
    let profile = fs::read_to_string(fixture.marker("profile")).unwrap();
    let chat_profile = PathBuf::from(profile.trim());
    assert!(chat_profile.exists());

    // Reconnect closes it and checks the catalog again, which changes the
    // revision a waiting request compares.
    let revision = browser.revision();
    assert!(revision.is_some());
    fixture.pool.act(session, &reconnect(Some(row.attempt)));
    let row = fixture.checked(session).await;
    assert_eq!((row.state, row.attempt), (McpConnectionState::Connected, 3));
    assert_ne!(browser.revision(), revision);
    assert!(browser.revision().is_some());
    timeout(Duration::from_secs(5), async {
        while chat_profile.exists() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("the chat's browser closed");

    // A retried request names the check it already replaced.
    fixture.pool.act(session, &reconnect(Some(2)));
    let row = fixture.row(session);
    assert_eq!((row.state, row.attempt), (McpConnectionState::Connected, 3));
    drop(browser);
    fixture.pool.shutdown().await.unwrap();
}

#[tokio::test]
async fn each_chat_numbers_its_own_catalog_checks() {
    let mut fixture = Fixture::new();
    fs::write(fixture.marker("ready"), []).unwrap();
    let (first, second) = (SessionId::new(), SessionId::new());
    fixture.pool.act(first, &CONNECT);
    let row = fixture.checked(first).await;
    assert_eq!((row.state, row.attempt), (McpConnectionState::Connected, 1));
    assert_eq!(fixture.row(second).attempt, 0);

    // Another chat's check leaves this chat's attempt current, so its
    // reconnect still runs.
    fixture.pool.act(second, &reconnect(Some(0)));
    assert_eq!(fixture.checked(second).await.attempt, 2);
    assert_eq!(fixture.row(first).attempt, 1);
    fixture.pool.act(first, &reconnect(Some(1)));
    let row = fixture.checked(first).await;
    assert_eq!((row.state, row.attempt), (McpConnectionState::Connected, 3));
    assert_eq!(fixture.row(second).attempt, 2);

    // Its retry names a check it already replaced.
    fixture.pool.act(first, &reconnect(Some(1)));
    assert_eq!(fixture.row(first).attempt, 3);
    fixture.pool.shutdown().await.unwrap();
}

#[test]
fn past_the_limit_the_chat_with_the_oldest_check_is_forgotten() {
    let mut attempts = Attempts::default();
    let chats: Vec<_> = (0..MAX_TRACKED_ATTEMPTS)
        .map(|_| SessionId::new())
        .collect();
    for chat in &chats {
        attempts.start(*chat);
    }
    // The first chat checks again, so the second has the oldest check.
    let again = attempts.start(chats[0]);
    let newest = attempts.start(SessionId::new());
    assert_eq!(newest, again + 1);
    assert_eq!(attempts.chats.len(), MAX_TRACKED_ATTEMPTS);
    assert_eq!(attempts.get(chats[1]), 0);
    assert_eq!(attempts.get(chats[0]), again);
    assert_eq!(attempts.get(chats[2]), 3);
}
