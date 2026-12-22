#![cfg(feature = "native")]

mod common;

use common::{Fixture, text};
use quip_tools::Cancellation;
use serde_json::json;
use std::{
    fs,
    os::unix::{
        fs::{DirBuilderExt, PermissionsExt, symlink},
        net::UnixListener,
    },
    path::{Path, PathBuf},
};

const OLD: &str = "s.AbcDef0123.agent.9999999999";
const NEW: &str = "s.AbcDef0123.agent.1111111111";
const PROBE: &str = r#"printf '%s %s' "${SSH_AUTH_SOCK-unset}" "${SSH_AGENT_PID-unset}""#;

struct Home {
    root: tempfile::TempDir,
    directory: PathBuf,
}

impl Home {
    fn new() -> Self {
        // Keep socket paths short enough for macOS.
        let root = tempfile::tempdir_in("/tmp").unwrap();
        let directory = root.path().join(".ssh/agent");
        fs::set_permissions(root.path(), fs::Permissions::from_mode(0o700)).unwrap();
        fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(&directory)
            .unwrap();
        Self { root, directory }
    }

    fn fixture(&self, saved: Option<&Path>) -> Fixture {
        let mut fixture = Fixture::new();
        let env = &mut fixture.context.environment;
        env.retain(|(name, _)| name != "HOME");
        env.push(("HOME".into(), self.root.path().into()));
        if let Some(path) = saved {
            env.push(("SSH_AUTH_SOCK".into(), path.into()));
            env.push(("SSH_AGENT_PID".into(), "4321".into()));
        }
        fixture
    }

    fn socket(&self, name: &str) -> UnixListener {
        let path = self.directory.join(name);
        let listener = UnixListener::bind(&path).unwrap();
        fs::set_permissions(path, fs::Permissions::from_mode(0o600)).unwrap();
        listener
    }
}

async fn probe(fixture: &Fixture) -> String {
    let result = fixture
        .call("bash", json!({"command": PROBE}))
        .await
        .unwrap();
    assert!(!result.is_error);
    text(&result)
}

#[tokio::test]
async fn commands_recover_a_restarted_local_agent_without_rewriting_the_snapshot() {
    let home = Home::new();
    let old = home.directory.join(OLD);
    let fixture = home.fixture(Some(&old));
    let original = format!("{} 4321", old.display());
    let other_host = home.socket("s.0000000000.agent.2222222222");
    assert_eq!(probe(&fixture).await, original);
    let new = home.socket(NEW);
    let expected = format!("{} unset", home.directory.join(NEW).display());
    assert_eq!(probe(&fixture).await, expected);
    let user = fixture
        .tools
        .user_shell(PROBE.into(), &fixture.context, Cancellation::new())
        .await
        .unwrap();
    assert_eq!(text(&user), expected);
    // No probe traffic, not even a connection to enumerate keys.
    for listener in [other_host, new] {
        listener.set_nonblocking(true).unwrap();
        assert_eq!(
            listener.accept().unwrap_err().kind(),
            std::io::ErrorKind::WouldBlock
        );
    }
    let _restored = home.socket(OLD);
    assert_eq!(probe(&fixture).await, original);
}

#[tokio::test]
async fn forwarded_custom_unset_and_ambiguous_agents_are_never_replaced() {
    let home = Home::new();
    let _new = home.socket(NEW);
    let forwarded = home.root.path().join("ssh-remote/agent.123");
    let custom = home.directory.join("s.custom");
    for saved in [forwarded, custom] {
        let fixture = home.fixture(Some(&saved));
        assert_eq!(probe(&fixture).await, format!("{} 4321", saved.display()));
    }
    assert_eq!(probe(&home.fixture(None)).await, "unset unset");
    let _another = home.socket("s.AbcDef0123.agent.3333333333");
    let old = home.directory.join(OLD);
    assert_eq!(
        probe(&home.fixture(Some(&old))).await,
        format!("{} 4321", old.display())
    );
}

#[tokio::test]
async fn socket_recovery_rejects_links_public_directories_and_non_sockets() {
    let home = Home::new();
    let old = home.directory.join(OLD);
    let fixture = home.fixture(Some(&old));
    let original = format!("{} 4321", old.display());
    let target = home.directory.join(NEW);
    let _listener = home.socket("other");
    symlink("other", &target).unwrap();
    assert_eq!(probe(&fixture).await, original);
    fs::remove_file(&target).unwrap();
    fs::write(&target, b"").unwrap();
    assert_eq!(probe(&fixture).await, original);
    fs::remove_file(&target).unwrap();
    let _listener = home.socket(NEW);
    fs::set_permissions(&target, fs::Permissions::from_mode(0o666)).unwrap();
    assert_eq!(probe(&fixture).await, original);
    fs::set_permissions(&target, fs::Permissions::from_mode(0o600)).unwrap();
    fs::set_permissions(&home.directory, fs::Permissions::from_mode(0o755)).unwrap();
    assert_eq!(probe(&fixture).await, original);
}

#[tokio::test]
async fn failed_authentication_names_the_refresh_command_without_repeating_a_command() {
    let home = Home::new();
    let mut fixture = home.fixture(Some(&home.directory.join(OLD)));
    let session = quip_types::SessionId::new();
    fixture.context.set_session_id(&session.to_string());
    let command = "echo once >> calls; echo 'Permission denied (publickey).' >&2; exit 255";
    let result = fixture
        .call("bash", json!({"command":command}))
        .await
        .unwrap();
    assert_eq!(result.structured_content["exit_code"], 255);
    assert!(text(&result).contains(&format!("quip session refresh-env {session}")));
    assert!(!text(&result).contains(OLD));
    assert_eq!(
        fs::read_to_string(fixture.root.path().join("calls")).unwrap(),
        "once\n"
    );
    let success = fixture
        .call(
            "bash",
            json!({"command": "echo 'Permission denied (publickey).'"}),
        )
        .await
        .unwrap();
    assert!(!text(&success).contains("refresh-env"));
}
