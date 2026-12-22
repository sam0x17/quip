use super::*;
use quip_external_session::acp_options::{Category, ConfigError};
use quip_secrets::KnownSecrets;
use serde_json::Value;
use tokio::io::{
    AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader, DuplexStream, ReadHalf, WriteHalf,
    duplex, split,
};

mod prompts;

type Peer = BufReader<DuplexStream>;
type Session<'a> = Setup<'a, BufReader<ReadHalf<DuplexStream>>, WriteHalf<DuplexStream>>;
const SECRET: &str = "a-test-only-private-value";

fn workspace() -> (tempfile::TempDir, Workspace) {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("approved");
    std::fs::create_dir(&root).unwrap();
    let known = KnownSecrets::from_vars([("TEST_TOKEN", SECRET)]);
    let workspace = Workspace::checked(&root, known).unwrap();
    (dir, workspace)
}

fn models(selected: &str) -> Value {
    json!({
        "id":"engine", "category":"model", "type":"select", "name":"Model",
        "currentValue":selected, "options":[
            {"name":"First", "value":"first-id"},
            {"name":"Second", "value":"second-id"}
        ]
    })
}

fn result(id: u64, data: Value) -> Value {
    json!({"jsonrpc":"2.0","id":id,"result":data})
}

fn ready() -> Value {
    result(1, json!({"protocolVersion":1,"agentCapabilities":{}}))
}

fn update(session: &str, current: &str) -> Value {
    json!({"jsonrpc":"2.0","method":"session/update","params":{
        "sessionId":session, "update":{
            "sessionUpdate":"config_option_update", "configOptions":[models(current)]
        }
    }})
}

async fn send(peer: &mut Peer, value: Value) {
    let line = format!("{value}\n");
    peer.get_mut().write_all(line.as_bytes()).await.unwrap();
}

async fn request(peer: &mut Peer, id: u64, method: &str) -> Value {
    let mut line = String::new();
    timeout(Duration::from_secs(5), peer.read_line(&mut line))
        .await
        .unwrap()
        .unwrap();
    let message: Value = serde_json::from_str(&line).unwrap();
    assert_eq!(message["jsonrpc"], "2.0");
    assert_eq!(message["method"], method);
    assert_eq!(message["id"], id);
    message["params"].clone()
}

async fn start(workspace: &Workspace) -> (Session<'_>, Peer) {
    let (client, server) = duplex(4096);
    let (read, write) = split(client);
    let mut peer = BufReader::new(server);
    let (opened, ()) = tokio::join!(
        Setup::start(workspace, BufReader::new(read), write),
        async {
            let init = request(&mut peer, 1, "initialize").await;
            assert_eq!(init["protocolVersion"], 1);
            assert_eq!(init["clientCapabilities"], json!({}));
            send(&mut peer, ready()).await;
            assert_eq!(
                request(&mut peer, 2, "session/new").await,
                json!({"cwd":workspace.path(),"mcpServers":[]})
            );
            let mut hidden = models("first-id");
            hidden["id"] = json!("other");
            hidden["name"] = json!(SECRET);
            send(
                &mut peer,
                result(
                    2,
                    json!({
                        "sessionId":"session", "configOptions":[models("first-id"), hidden]
                    }),
                ),
            )
            .await;
        }
    );
    let setup = opened.unwrap();
    assert_eq!(setup.session_id(), "session");
    let (controls, hidden) = setup.screen().unwrap();
    assert_eq!((controls.len(), hidden), (1, 1));
    assert_eq!(controls[0].category, Category::Model);
    (setup, peer)
}

fn second(session: &Session<'_>) -> Selection {
    session.screen().unwrap().0[0].groups[0].choices[1]
        .selection
        .clone()
}

async fn no_more(setup: Session<'_>, mut peer: Peer) {
    drop(setup);
    let mut remaining = Vec::new();
    peer.read_to_end(&mut remaining).await.unwrap();
    assert!(remaining.is_empty());
}

#[tokio::test]
async fn configures_only_an_offered_model_and_rereads_effort() {
    let (_dir, workspace) = workspace();
    let (mut session, mut peer) = start(&workspace).await;
    let choice = second(&session);
    let (changed, ()) = tokio::join!(session.choose(&choice), async {
        assert_eq!(
            request(&mut peer, 3, "session/set_config_option").await,
            json!({"sessionId":"session","configId":"engine","value":"second-id"})
        );
        send(&mut peer, update("session", "first-id")).await;
        let effort = json!({"id":"effort", "category":"thought_level", "type":"select",
            "name":"Effort", "currentValue":"low", "options":[{"name":"Low","value":"low"}]});
        send(
            &mut peer,
            result(3, json!({"configOptions":[models("second-id"),effort]})),
        )
        .await;
    });
    changed.unwrap();
    let (screen, hidden) = session.screen().unwrap();
    assert_eq!((screen.len(), hidden), (2, 0));
    assert!(screen[0].groups[0].choices[1].current);
    assert_eq!(screen[1].category, Category::ThoughtLevel);
    let err = session.choose(&choice).await.unwrap_err();
    assert_eq!(
        err.downcast_ref::<ConfigError>(),
        Some(&ConfigError::StaleSelection)
    );
    no_more(session, peer).await;
}

#[tokio::test]
async fn buffered_and_split_notifications_expire_choices_before_sending() {
    let (_dir, workspace) = workspace();
    let (mut session, mut peer) = start(&workspace).await;
    let old = second(&session);
    send(&mut peer, update("session", "second-id")).await;
    let err = session.choose(&old).await.unwrap_err();
    assert_eq!(
        err.downcast_ref::<ConfigError>(),
        Some(&ConfigError::StaleSelection)
    );
    assert!(session.screen().unwrap().0[0].groups[0].choices[1].current);

    let line = format!("{}\n", update("session", "first-id"));
    let (head, tail) = line.split_at(12);
    peer.get_mut().write_all(head.as_bytes()).await.unwrap();
    tokio::select! {
        biased;
        _ = session.update() => panic!("accepted a partial update"),
        _ = std::future::ready(()) => {}
    }
    let old = second(&session);
    let (changed, ()) = tokio::join!(session.choose(&old), async {
        tokio::task::yield_now().await;
        peer.get_mut().write_all(tail.as_bytes()).await.unwrap();
    });
    assert_eq!(
        changed.unwrap_err().downcast_ref::<ConfigError>(),
        Some(&ConfigError::StaleSelection)
    );
    assert!(session.screen().unwrap().0[0].groups[0].choices[0].current);
    send(&mut peer, update("session", "second-id")).await;
    assert!(session.update().await.unwrap());
    let old = second(&session);
    let mut mode = update("session", "first-id");
    mode["params"]["update"] =
        json!({"sessionUpdate":"current_mode_update","currentModeId":"other"});
    send(&mut peer, mode).await;
    let err = session.choose(&old).await.unwrap_err();
    assert_eq!(
        err.downcast_ref::<ConfigError>(),
        Some(&ConfigError::StaleSelection)
    );
    assert!(session.screen().unwrap().0.is_empty());
    no_more(session, peer).await;
}

#[tokio::test]
async fn cross_session_updates_requests_and_mismatched_replies_disable_writes() {
    let (_dir, workspace) = workspace();
    let mut nested = update("session", "second-id");
    nested["params"]["update"]["sessionId"] = json!("other");
    for response in [
        nested,
        result(3, json!({})),
        result(3, json!({"configOptions": "invalid"})),
        update("another", "second-id"),
        result(2, json!({"configOptions":[models("second-id")]})),
        result(
            3,
            json!({"sessionId":"another", "configOptions":[models("second-id")]}),
        ),
        json!({"jsonrpc":"2.0","id":"3","result":{}}),
        json!({"jsonrpc":"2.0","method":"session/request_permission","id":3,"params":{}}),
        json!({"jsonrpc":"2.0","id":3,"result":{},"error":{"code":-32000,"message":SECRET}}),
        json!({"jsonrpc":"2.0","id":3,"error":{"code":-32602,"message":SECRET}}),
    ] {
        let (mut session, mut peer) = start(&workspace).await;
        let choice = second(&session);
        let (changed, ()) = tokio::join!(session.choose(&choice), async {
            request(&mut peer, 3, "session/set_config_option").await;
            send(&mut peer, response).await;
        });
        let error = changed.unwrap_err().to_string();
        assert!(!error.contains(SECRET));
        assert!(session.screen().is_err());
        assert!(session.choose(&choice).await.is_err());
        let (_keep, cancelled) = tokio::sync::oneshot::channel();
        assert!(
            session
                .prompt("Uncertain", cancelled, |_| panic!())
                .await
                .is_err()
        );
        assert_eq!(session.session_id(), "session");
        no_more(session, peer).await;
    }
}

#[tokio::test]
async fn broken_update_invalidates_the_current_menu() {
    let (_dir, workspace) = workspace();
    let (mut session, mut peer) = start(&workspace).await;
    let choice = second(&session);
    peer.get_mut().write_all(b"{").await.unwrap();
    peer.get_mut().shutdown().await.unwrap();
    assert!(session.update().await.is_err());
    assert!(session.choose(&choice).await.is_err());
    no_more(session, peer).await;
}

#[tokio::test]
async fn cancelled_set_with_an_unknown_outcome_is_never_replayed() {
    let (_dir, workspace) = workspace();
    let (mut session, mut peer) = start(&workspace).await;
    let choice = second(&session);
    tokio::select! {
        _ = session.choose(&choice) => panic!("no reply was sent"),
        _ = request(&mut peer, 3, "session/set_config_option") => {}
    }
    send(
        &mut peer,
        result(3, json!({"configOptions":[models("second-id")]})),
    )
    .await;
    assert!(session.choose(&choice).await.is_err());
    assert!(session.update().await.is_err());
    no_more(session, peer).await;
}

#[tokio::test]
async fn rechecks_workspace_identity_before_configuring_the_session() {
    let (dir, workspace) = workspace();
    let (mut session, peer) = start(&workspace).await;
    let choice = second(&session);
    std::fs::rename(workspace.path(), dir.path().join("old")).unwrap();
    std::fs::create_dir(workspace.path()).unwrap();
    let error = session.choose(&choice).await.unwrap_err();
    assert!(error.to_string().contains("workspace changed"));
    no_more(session, peer).await;
}

#[tokio::test]
async fn initialization_rejects_duplicates_oversized_frames_and_invalid_versions() {
    let (_dir, workspace) = workspace();
    for line in [
        r#"{"jsonrpc":"2.0","id":9,"\u0069d":1,"result":{"protocolVersion":1}}"#.to_owned(),
        r#"{"jsonrpc":"2.0","id":1,"result":{"protocolVersion":1,"nested":[{"n":1,"n":2}]}}"#
            .to_owned(),
        result(1, json!({"protocolVersion":2})).to_string(),
        json!({"jsonrpc":"2.0","id":1,"result":{"protocolVersion":1},"error":null}).to_string(),
        format!("{}{}", ready(), " ".repeat(1024 * 1024)),
    ] {
        let mut calls = Vec::new();
        let input = format!("{line}\n");
        let opened = Setup::start(&workspace, input.as_bytes(), &mut calls).await;
        assert!(opened.is_err());
        drop(opened);
        assert_eq!(calls.iter().filter(|&&byte| byte == b'\n').count(), 1);
    }
}

#[tokio::test]
async fn hides_error_text_and_sensitive_identifiers() {
    let (_dir, workspace) = workspace();
    for (reply, hint) in [
        (
            json!({"jsonrpc":"2.0","id":2,"error":{"code":-32000,"message":SECRET}}),
            "agy login",
        ),
        (
            json!({"jsonrpc":"2.0","id":2,"error":{"code":-32999,"message":SECRET}}),
            "agy usage",
        ),
        (result(2, json!({"sessionId":SECRET})), "sensitive"),
    ] {
        let input = format!("{}\n{reply}\n", ready());
        let mut calls = Vec::new();
        let error = Setup::start(&workspace, input.as_bytes(), &mut calls)
            .await
            .err()
            .unwrap();
        assert!(error.to_string().contains(hint));
        assert!(!error.to_string().contains(SECRET));
        assert_eq!(calls.iter().filter(|&&byte| byte == b'\n').count(), 2);
    }
}
