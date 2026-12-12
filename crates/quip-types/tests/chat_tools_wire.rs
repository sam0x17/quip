use quip_types::*;
use serde_json::{Value, json};

fn round_trip<T>(value: &T, expected: Value)
where
    T: serde::Serialize + serde::de::DeserializeOwned + PartialEq + std::fmt::Debug,
{
    assert_eq!(serde_json::to_value(value).unwrap(), expected);
    assert_eq!(&serde_json::from_value::<T>(expected).unwrap(), value);
}

fn create(tools: Option<ToolFlags>) -> (Command, Value) {
    let id = SessionId::new();
    let branch_id = BranchId::new();
    let command = Command::CreateSession {
        id,
        branch_id,
        parent_id: None,
        cwd: "/project".into(),
        name: "Chat".into(),
        environment: None,
        tools,
    };
    let value = json!({
        "type": "create_session",
        "data": {
            "id": id,
            "branch_id": branch_id,
            "parent_id": null,
            "cwd": "/project",
            "name": "Chat",
            "environment": null,
        }
    });
    (command, value)
}

/// A chat created without tool flags keeps the earlier request shape, so
/// its command hash, and so its idempotency, is unchanged.
#[test]
fn a_new_chat_without_tool_flags_keeps_the_earlier_shape() {
    let (command, earlier) = create(None);
    round_trip(&command, earlier);
}

#[test]
fn a_new_chat_carries_its_tool_flags() {
    let flags = ToolFlags {
        tools: Some(vec!["read".into(), "mcp__github__*".into()]),
        no_tools: None,
        exclude: vec!["bash".into()],
        no_mcp: true,
    };
    let (command, mut value) = create(Some(flags));
    value["data"]["tools"] = json!({
        "tools": ["read", "mcp__github__*"],
        "exclude": ["bash"],
        "no_mcp": true,
    });
    round_trip(&command, value);
    // Default flags still name the field: only absent flags are left out.
    let (command, mut value) = create(Some(ToolFlags::default()));
    value["data"]["tools"] = json!({});
    round_trip(&command, value);
}

#[test]
fn setting_a_chats_tool_flags_names_the_record_revision() {
    let session_id = SessionId::new();
    round_trip(
        &Command::SetChatTools {
            session_id,
            expected_revision: 3,
            flags: ToolFlags {
                tools: None,
                no_tools: Some(NoTools::Builtin),
                exclude: Vec::new(),
                no_mcp: false,
            },
        },
        json!({
            "type": "set_chat_tools",
            "data": {
                "session_id": session_id,
                "expected_revision": 3,
                "flags": {"no_tools": "builtin"},
            }
        }),
    );
}

#[test]
fn the_receipt_and_the_event_carry_the_saved_record() {
    let record = ToolFlagRecord {
        revision: 4,
        flags: ToolFlags {
            no_tools: Some(NoTools::All),
            ..ToolFlags::default()
        },
    };
    round_trip(
        &CommandResult::ChatTools(record.clone()),
        json!({
            "type": "chat_tools",
            "data": {"revision": 4, "flags": {"no_tools": "all"}},
        }),
    );
    round_trip(
        &Event::ChatToolsChanged {
            record: record.clone(),
        },
        json!({
            "type": "chat_tools_changed",
            "data": {"record": {"revision": 4, "flags": {"no_tools": "all"}}},
        }),
    );
    round_trip(
        &Event::ChatToolsChanged {
            record: ToolFlagRecord {
                revision: 5,
                flags: ToolFlags::default(),
            },
        },
        json!({
            "type": "chat_tools_changed",
            "data": {"record": {"revision": 5, "flags": {}}},
        }),
    );
}

/// A peer that does not know a field of the saved flags refuses them rather
/// than dropping a restriction.
#[test]
fn flags_with_an_unknown_field_are_refused() {
    let error = serde_json::from_value::<ToolFlags>(json!({"tools": [], "allow_net": false}))
        .unwrap_err()
        .to_string();
    assert!(error.contains("unknown field `allow_net`"), "{error}");
}

/// Reading a chat's selection is a request with a result of its own. The
/// ancestors keep their order, the parent first, and a `null` for each one
/// without a selection.
#[test]
fn a_chats_tool_state_names_its_record_and_each_ancestor() {
    let session_id = SessionId::new();
    let action = serde_json::to_value(ClientAction::GetChatTools { session_id }).unwrap();
    assert_eq!(
        action,
        json!({"type": "get_chat_tools", "data": {"session_id": session_id}})
    );
    assert!(matches!(
        serde_json::from_value::<ClientAction>(action).unwrap(),
        ClientAction::GetChatTools { session_id: id } if id == session_id
    ));

    let state = ChatToolsState {
        session_id,
        record: ToolFlagRecord {
            revision: 2,
            flags: ToolFlags {
                exclude: vec!["bash".into()],
                ..ToolFlags::default()
            },
        },
        ancestors: vec![
            None,
            Some(ToolFlags {
                tools: Some(vec!["read".into()]),
                ..ToolFlags::default()
            }),
        ],
    };
    round_trip(
        &state,
        json!({
            "session_id": session_id,
            "record": {"revision": 2, "flags": {"exclude": ["bash"]}},
            "ancestors": [null, {"tools": ["read"]}],
        }),
    );
    let result = serde_json::to_value(ServerResult::ChatTools(state.clone())).unwrap();
    assert_eq!(result["type"], "chat_tools");
    assert!(matches!(
        serde_json::from_value::<ServerResult>(result).unwrap(),
        ServerResult::ChatTools(read) if read == state
    ));
}

/// A command line's chat reference is a request with a result of its own:
/// the chat it names, or `null` when it names none.
#[test]
fn a_chat_reference_resolves_to_a_chat_or_none() {
    let action = serde_json::to_value(ClientAction::ResolveSession {
        reference: "3f2a".into(),
        cwd: "/project".into(),
    })
    .unwrap();
    assert_eq!(
        action,
        json!({"type": "resolve_session", "data": {"reference": "3f2a", "cwd": "/project"}})
    );
    assert!(matches!(
        serde_json::from_value::<ClientAction>(action).unwrap(),
        ClientAction::ResolveSession { reference, cwd } if reference == "3f2a" && cwd == "/project"
    ));
    let none = serde_json::to_value(ServerResult::SessionMatch(None)).unwrap();
    assert_eq!(none, json!({"type": "session_match", "data": null}));
    assert!(matches!(
        serde_json::from_value::<ServerResult>(none).unwrap(),
        ServerResult::SessionMatch(None)
    ));
}
