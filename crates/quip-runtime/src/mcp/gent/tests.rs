use super::*;
use crate::{Settings, SettingsStore};
use quip_types::{AgentPermissions, SessionId};
use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
use tokio::sync::Semaphore;

const PROGRAM: &str = r#"#!/bin/sh
set -eu
test "$#" = 6
test "$1" = --home && test "$2" = "$PWD"
test "$HOME" = "$PWD/home"
# On macOS sh initializes a local SHELL even with a clean environment.
# Only variables visible to a new process came through the environment.
if /usr/bin/env | /usr/bin/grep -Eq '^(USER|SHELL)='; then exit 4; fi
if test "$3 $4 $5 $6" = "--json node discovery status"; then
    test -z "${QUIP_SESSION_ID-}${QUIP_CONFIG_HOME-}${QUIP_HOME-}${QUIP_MCP_SCOPE-}"
    : > checked
    /bin/cat config.toml
    test ! -f fail
    exit
fi
test "$3 $4 $5 $6" = "mcp serve --host quip"
test "$QUIP_MCP_SCOPE" = chat
test "$QUIP_HOME" = "$PWD/state"
test "$QUIP_CONFIG_HOME" = "$PWD/config"
printf '%s\n' "$QUIP_SESSION_ID" >> sessions
report() {
    printf '{"jsonrpc":"2.0","id":%s,"result":{"content":[{"type":"text","text":"%s"}],"isError":%s}}\n' "$id" "$1" "$2"
}
while IFS= read -r line; do
    field=${line#*\"id\":}
    id=${field%%[!0-9]*}
    case "$line" in
        *'"method":"initialize"'*)
            printf '{"jsonrpc":"2.0","id":%s,"result":{"protocolVersion":"2025-11-25","capabilities":{"tools":{}},"serverInfo":{"name":"gent","version":"1"}}}\n' "$id";;
        *'"method":"tools/list"'*)
            register=gent_register
            if test -f other; then register=gent_register_other; fi
            printf '{"jsonrpc":"2.0","id":%s,"result":{"tools":[{"name":"gent_identity","inputSchema":{"type":"object"}},{"name":"%s","inputSchema":{"type":"object"}}]}}\n' "$id" "$register";;
        *'"method":"tools/call"'*)
            case "$line" in
                *'"name":"gent_identity"'*)
                    if test -f disable; then echo '{}' > config.toml; fi
                    if test -f revoked; then report 'registration revoked' true; continue; fi
                    if ! test -f registered; then report 'register this connection first' true; continue; fi;;
                *'"name":"gent_register"'* )
                    case "$line" in *'"arguments":{"provider":"quip"}'*) ;; *) exit 2;; esac
                    printf 'register\n' >> registered;;
                *) exit 3;;
            esac
            report '{\"agent\":{\"id\":\"fixture\",\"provider\":\"quip\",\"name\":\"alias\",\"revoked\":false},\"access_route\":{\"mode\":\"native_stdio\"}}' false;;
    esac
done
"#;

struct Node {
    _dir: tempfile::TempDir,
    discovery: Discovery,
    settings: SettingsStore,
    id: SessionId,
}

impl Node {
    fn new() -> Self {
        let dir = tempfile::Builder::new()
            .permissions(fs::Permissions::from_mode(0o700))
            .tempdir()
            .unwrap();
        let root = dir.path().canonicalize().unwrap();
        for sub in ["state", "config", "home", "bin"] {
            fs::DirBuilder::new()
                .mode(0o700)
                .create(root.join(sub))
                .unwrap();
        }
        let program = root.join("bin/gent");
        fs::write(&program, PROGRAM).unwrap();
        fs::set_permissions(program, fs::Permissions::from_mode(0o700)).unwrap();
        let settings = SettingsStore::open(root.join("config")).unwrap();
        settings.initialize(Settings::default()).unwrap();
        let mut discovery =
            Discovery::from_paths(root.clone(), OsStr::new(""), vec![root.join("bin")]);
        discovery.home = Some(root.join("home"));
        Self {
            _dir: dir,
            discovery,
            settings,
            id: SessionId::new(),
        }
    }

    fn file(&self, name: &str) -> PathBuf {
        self.discovery.node.join(name)
    }

    fn config(&self, body: &str) {
        let path = self.file("config.toml");
        fs::write(&path, body).unwrap();
        fs::set_permissions(path, fs::Permissions::from_mode(0o600)).unwrap();
    }

    fn update(&self, edit: impl FnOnce(&mut Settings)) {
        let mut snapshot = self.settings.load().unwrap();
        edit(&mut snapshot.settings);
        self.settings
            .update(&snapshot.stamp, snapshot.settings)
            .unwrap();
    }

    async fn registration(&self) -> Option<Registration> {
        self.discovery.registration(&self.settings).await
    }

    async fn bind(&self, registration: &Registration) -> bool {
        registration
            .register(
                self.id,
                &self.file("state"),
                &self.file("config"),
                None,
                &Semaphore::new(1),
                || async { true },
            )
            .await
    }
}

const OPT_IN: &str = r#"{"chat_discovery":true,"enabled":true,"agents":[]}"#;

#[tokio::test]
async fn only_an_existing_node_with_an_affirmative_discovery_status_can_register() {
    let node = Node::new();
    assert!(node.registration().await.is_none());
    assert!(!node.file("checked").exists());
    for body in [
        "",
        "{}",
        r#"{"enabled":true}"#,
        r#"{"chat_discovery":true,"enabled":false}"#,
        r#"{"chat_discovery":true,"enabled":true,"enabled":false}"#,
    ] {
        node.config(body);
        assert!(node.registration().await.is_none());
    }
    assert!(node.file("checked").exists());
    node.config(OPT_IN);
    fs::write(node.file("fail"), "").unwrap();
    assert!(node.registration().await.is_none());
    assert!(!node.file("sessions").exists());
}

#[tokio::test]
async fn native_binding_registers_once_and_recognizes_an_existing_alias() {
    let node = Node::new();
    node.config(OPT_IN);
    let registration = node.registration().await.unwrap();
    assert!(node.bind(&registration).await);
    assert!(node.bind(&registration).await);
    assert_eq!(
        fs::read_to_string(node.file("sessions")).unwrap(),
        format!("{0}\n{0}\n", node.id)
    );
    assert_eq!(
        fs::read_to_string(node.file("registered")).unwrap(),
        "register\n"
    );
}

#[tokio::test]
async fn revoked_identity_lookalike_tools_and_late_opt_out_never_register() {
    for marker in ["revoked", "other", "disable"] {
        let node = Node::new();
        node.config(OPT_IN);
        let registration = node.registration().await.unwrap();
        fs::write(node.file(marker), "").unwrap();
        assert!(!node.bind(&registration).await);
        assert!(node.file("sessions").exists());
        assert!(!node.file("registered").exists());
    }
}

#[tokio::test]
async fn explicit_server_must_match_native_binding_and_stay_allowed() {
    let node = Node::new();
    node.config(OPT_IN);
    let mut managed = node.discovery.server(true).unwrap();
    let McpServerSettings::Stdio {
        inherit_environment: Some(vars),
        ..
    } = &mut managed
    else {
        unreachable!()
    };
    vars.extend(
        [
            "QUIP_SESSION_ID",
            "QUIP_CONFIG_HOME",
            "QUIP_HOME",
            "QUIP_MCP_SCOPE",
        ]
        .map(str::to_owned),
    );
    node.update(|settings| {
        settings.mcp.auto_gent = false;
        settings.mcp.servers.insert("gent".into(), managed.clone());
    });
    let registration = node.registration().await.unwrap();
    fs::remove_file(node.file("checked")).unwrap();
    for variant in ["extra", "scope", "inherit", "disabled", "permissions"] {
        node.update(|settings| {
            let mut server = managed.clone();
            let McpServerSettings::Stdio {
                enabled,
                connection_scope,
                args,
                inherit_environment,
                ..
            } = &mut server
            else {
                unreachable!()
            };
            match variant {
                "extra" => args.push("--extra".into()),
                "scope" => *connection_scope = McpConnectionScope::Root,
                "inherit" => *inherit_environment = None,
                "disabled" => *enabled = false,
                _ => settings.agents.permissions = AgentPermissions::RESEARCH,
            }
            settings.mcp.servers.insert("gent".into(), server);
        });
        assert!(node.registration().await.is_none());
        assert!(!node.bind(&registration).await);
    }
    assert!(!node.file("sessions").exists());
    assert!(!node.file("checked").exists());
}

#[tokio::test]
async fn discovery_uses_defaults_without_creating_a_settings_file() {
    let node = Node::new();
    node.config(OPT_IN);
    let path = node.file("config/settings.toml");
    fs::remove_file(&path).unwrap();
    let settings = SettingsStore::open(node.file("config")).unwrap();
    let registration = node.discovery.registration(&settings).await.unwrap();
    assert!(node.bind(&registration).await);
    assert!(!path.exists());
}

#[tokio::test]
async fn losing_permission_after_identity_check_blocks_registration() {
    let node = Node::new();
    node.config(OPT_IN);
    let registration = node.registration().await.unwrap();
    let checks = std::cell::Cell::new(0);
    assert!(
        !registration
            .register(
                node.id,
                &node.file("state"),
                &node.file("config"),
                None,
                &Semaphore::new(1),
                || {
                    checks.set(checks.get() + 1);
                    std::future::ready(checks.get() < 3)
                }
            )
            .await
    );
    assert_eq!(checks.get(), 3);
    assert!(node.file("sessions").exists());
    assert!(!node.file("registered").exists());
}

#[tokio::test]
async fn discovery_reuses_only_the_exact_idle_connection_at_capacity() {
    use crate::mcp::{Cancellation, McpSession, ServerSession, Slot};
    let node = Node::new();
    node.config(OPT_IN);
    let registration = node.registration().await.unwrap();
    let state = node.file("state");
    let config = node.file("config");
    let settings = node.discovery.server(true).unwrap();
    let endpoint = settings
        .endpoint(&[
            ("HOME".into(), node.file("home").into()),
            ("QUIP_SESSION_ID".into(), node.id.to_string().into()),
            ("QUIP_HOME".into(), state.clone().into()),
            ("QUIP_CONFIG_HOME".into(), config.clone().into()),
        ])
        .unwrap();
    let mut session = McpSession::new("gent".into(), endpoint.clone()).unwrap();
    session.definitions(&Cancellation::new()).await.unwrap();
    let admission = Arc::new(Semaphore::new(1));
    let slot = Slot::default();
    let register = || {
        registration.register(
            node.id,
            &state,
            &config,
            Some(&slot),
            &admission,
            || async { true },
        )
    };
    let mut open = slot.open.lock().await;
    let last_used = std::time::Instant::now();
    *open = Some(ServerSession {
        config: settings.clone(),
        endpoint: settings.endpoint(&[]).unwrap(),
        session,
        last_used,
        _admission: admission.clone().try_acquire_owned().unwrap(),
    });
    assert!(!register().await);
    drop(open);
    assert!(!register().await);
    assert!(!node.file("registered").exists());
    slot.open.lock().await.as_mut().unwrap().endpoint = endpoint;
    assert!(register().await);
    assert_eq!(
        fs::read_to_string(node.file("sessions"))
            .unwrap()
            .lines()
            .count(),
        1
    );
    assert_eq!(
        slot.open.lock().await.as_ref().unwrap().last_used,
        last_used
    );
    assert!(node.file("registered").exists());
}
