use crate::{Store, request_hash};
use quip_types::*;
use serde_json::json;

/// The intent hash a build before bindings stored for this command JSON.
fn previous_hash(command: &serde_json::Value) -> String {
    crate::intent_hash(command).unwrap()
}

/// Commands journaled before the new optional fields existed decode with
/// those fields absent and hash as they did, so a retry after an upgrade
/// returns the original receipt instead of a "command ID was already used"
/// conflict.
#[test]
fn commands_saved_before_bindings_keep_their_receipts() {
    let mut store = Store::in_memory().unwrap();
    let (session, branch) = (SessionId::new(), BranchId::new());
    store
        .execute(
            &CommandRequest::new(Command::CreateSession {
                id: session,
                branch_id: branch,
                parent_id: None,
                cwd: "/project".into(),
                name: "Chat".into(),
                environment: Some(EnvironmentId::new()),
                tools: None,
            }),
            1,
        )
        .unwrap();
    store
        .execute(
            &CommandRequest::new(Command::AppendNode {
                session_id: session,
                branch_id: branch,
                expected_revision: 0,
                id: NodeId::new(),
                payload: NodePayload::Message(Message::text(Role::User, "copy me")),
                lease: None,
                consume_mail: None,
            }),
            2,
        )
        .unwrap();
    let saved = json!({
        "id": CommandId::new(),
        "command": {
            "type": "fork_session",
            "data": {
                "source_session_id": session,
                "expected_revision": 0,
                "expected_context_revision": 1,
                "target": {"type": "active_leaf"},
                "id": SessionId::new(),
                "branch_id": BranchId::new(),
            },
        },
    });
    let request: CommandRequest = serde_json::from_value(saved.clone()).unwrap();
    assert!(matches!(
        &request.command,
        Command::ForkSession {
            cwd: None,
            environment: None,
            ..
        }
    ));
    assert_eq!(
        request_hash(&request).unwrap(),
        previous_hash(&saved["command"])
    );
    assert_eq!(serde_json::to_value(&request).unwrap(), saved);
    let receipt = store.execute(&request, 3).unwrap();
    let again: CommandRequest = serde_json::from_value(saved).unwrap();
    assert_eq!(store.replay_command(&again).unwrap(), Some(receipt));

    let saved = json!({
        "id": CommandId::new(),
        "command": {
            "type": "begin_turn",
            "data": {
                "id": RunId::new(),
                "session_id": session,
                "branch_id": branch,
                "expected_revision": 1,
                "user_node_id": NodeId::new(),
                "message": Message::text(Role::User, "next"),
            },
        },
    });
    let request: CommandRequest = serde_json::from_value(saved.clone()).unwrap();
    assert!(matches!(
        &request.command,
        Command::BeginTurn {
            supersede: None,
            ..
        }
    ));
    assert_eq!(
        request_hash(&request).unwrap(),
        previous_hash(&saved["command"])
    );
    assert_eq!(serde_json::to_value(&request).unwrap(), saved);
    let receipt = store.execute(&request, 4).unwrap();
    let again: CommandRequest = serde_json::from_value(saved).unwrap();
    assert_eq!(store.replay_command(&again).unwrap(), Some(receipt));
}
