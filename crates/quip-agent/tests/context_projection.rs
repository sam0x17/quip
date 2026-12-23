use quip_agent::context::{
    IssueKind, ProjectionBuilder, ProjectionError, SYSTEM_OVERRIDE_SECTION, SystemState,
    legacy::{LegacyImportLimits, LegacyLeaf, LegacySession},
    project_native,
};
use quip_types::*;
use serde_json::{Value, json};
use std::collections::BTreeMap;

const FIXTURES: &[(&str, &str, &str)] = &[
    (
        "branches-v3",
        include_str!("../../../fixtures/baseline/branches-v3.input.jsonl"),
        include_str!("../../../fixtures/baseline/branches-v3.expected.json"),
    ),
    (
        "compactions-v3",
        include_str!("../../../fixtures/baseline/compactions-v3.input.jsonl"),
        include_str!("../../../fixtures/baseline/compactions-v3.expected.json"),
    ),
    (
        "unknown-and-null-v3",
        include_str!("../../../fixtures/baseline/unknown-and-null-v3.input.jsonl"),
        include_str!("../../../fixtures/baseline/unknown-and-null-v3.expected.json"),
    ),
    (
        "fork-source-v3",
        include_str!("../../../fixtures/baseline/fork-source-v3.input.jsonl"),
        include_str!("../../../fixtures/baseline/fork-source-v3.expected.json"),
    ),
    (
        "fork-extracted-v3",
        include_str!("../../../fixtures/baseline/fork-extracted-v3.input.jsonl"),
        include_str!("../../../fixtures/baseline/fork-extracted-v3.expected.json"),
    ),
];

#[test]
fn all_sixteen_captured_projections_match_without_changing_imported_records() {
    let mut case_count = 0;
    for (name, input, oracle) in FIXTURES {
        let expected: Value = serde_json::from_str(oracle).unwrap();
        let source_records: Vec<Value> = input
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        let imported = LegacySession::parse(*name, input).unwrap();
        assert_global_metadata(&imported, &expected["global_metadata"]);
        for case in expected["cases"].as_array().unwrap() {
            let leaf = match case["leaf"]["mode"].as_str().unwrap() {
                "last_serialized_entry" => LegacyLeaf::Last,
                "explicit" => case["leaf"]["entry_id"]
                    .as_str()
                    .map_or(LegacyLeaf::Empty, LegacyLeaf::Entry),
                other => panic!("unknown fixture leaf mode: {other}"),
            };
            let projected = imported.project(leaf).unwrap();
            assert_eq!(
                serde_json::to_value(&projected.context).unwrap(),
                case["expected"],
                "{name}: {}",
                case["name"]
            );
            assert_eq!(
                projected
                    .context
                    .source_message_counts
                    .iter()
                    .map(|source| source.entry_id.clone())
                    .collect::<Vec<_>>(),
                projected.context.selected_entry_ids
            );
            assert_eq!(
                projected
                    .context
                    .source_message_counts
                    .iter()
                    .map(|source| source.count)
                    .sum::<usize>(),
                projected.context.runtime_messages.len()
            );
            if *name == "unknown-and-null-v3" {
                assert!(projected.is_read_only());
                assert!(
                    projected
                        .issues
                        .iter()
                        .any(|issue| issue.kind == IssueKind::UnknownEntry)
                );
                assert!(
                    projected
                        .issues
                        .iter()
                        .any(|issue| issue.kind == IssueKind::UnmatchedToolResult)
                );
            } else {
                assert!(
                    !projected.is_read_only(),
                    "{name}: {}: {:?}",
                    case["name"],
                    projected.issues
                );
            }
            case_count += 1;
        }
        assert_eq!(imported.original_text(), *input);
        assert_eq!(imported.header(), &source_records[0]);
        assert_eq!(
            imported
                .entries()
                .iter()
                .map(|entry| entry.raw.clone())
                .collect::<Vec<_>>(),
            source_records[1..]
        );
        assert_eq!(imported.provenance().source_identity, *name);
        assert_eq!(imported.provenance().source_bytes, input.len());
        assert_eq!(imported.provenance().format_version, 3);
        for (index, entry) in imported.entries().iter().enumerate() {
            assert_eq!(entry.source_line, index + 2);
            assert_eq!(entry.raw["id"], entry.id);
            assert_eq!(
                entry.raw["parentId"],
                serde_json::to_value(&entry.parent_id).unwrap()
            );
        }
    }
    assert_eq!(case_count, 16);
}

fn assert_global_metadata(imported: &LegacySession, expected: &Value) {
    let metadata = imported.metadata();
    assert_eq!(metadata.header, expected["header"]);
    assert_eq!(
        serde_json::to_value(metadata.reopened_leaf_id).unwrap(),
        expected["reopened_leaf_id"]
    );
    assert_eq!(
        serde_json::to_value(metadata.session_name).unwrap(),
        expected["session_name"]
    );
    let mut parents = BTreeMap::new();
    let mut labels = BTreeMap::new();
    let mut children = BTreeMap::new();
    let mut pending = vec![(None::<String>, &expected["tree"])];
    while let Some((parent, nodes)) = pending.pop() {
        let nodes = nodes.as_array().unwrap();
        children.insert(
            parent.clone(),
            nodes
                .iter()
                .map(|node| node["entry_id"].as_str().unwrap().to_owned())
                .collect::<Vec<_>>(),
        );
        for node in nodes {
            let id = node["entry_id"].as_str().unwrap().to_owned();
            parents.insert(id.clone(), parent.clone());
            if let Some(label) = node["label"].as_str() {
                labels.insert(
                    id.clone(),
                    (
                        label.to_owned(),
                        node["label_timestamp"].as_str().unwrap().to_owned(),
                    ),
                );
            }
            pending.push((Some(id), &node["children"]));
        }
    }
    assert_eq!(parents.len(), imported.entries().len());
    for entry in imported.entries() {
        assert_eq!(parents[&entry.id], entry.parent_id);
    }
    assert_eq!(
        metadata
            .labels
            .into_iter()
            .map(|label| (label.target_id, (label.label, label.timestamp)))
            .collect::<BTreeMap<_, _>>(),
        labels
    );
    for (parent, expected_children) in children {
        let mut actual: Vec<_> = imported
            .entries()
            .iter()
            .filter(|entry| entry.parent_id == parent)
            .collect();
        if parent.is_some() {
            actual.sort_by_key(|entry| entry.timestamp_ms);
        }
        assert_eq!(
            actual
                .into_iter()
                .map(|entry| entry.id.clone())
                .collect::<Vec<_>>(),
            expected_children
        );
    }
}

#[test]
fn native_fork_fixture_preserves_rechaining_retention_remapping_and_parent_provenance() {
    let source = LegacySession::parse("source", FIXTURES[3].1).unwrap();
    let extracted = LegacySession::parse("extracted", FIXTURES[4].1).unwrap();
    let entry = |id: &str| {
        extracted
            .entries()
            .iter()
            .find(|entry| entry.id == id)
            .unwrap()
    };
    assert!(
        !extracted
            .entries()
            .iter()
            .any(|entry| entry.id == "00000002")
    );
    assert_eq!(entry("00000003").parent_id.as_deref(), Some("00000001"));
    assert_eq!(entry("00000004").raw["firstKeptEntryId"], "00000003");
    assert_eq!(entry("f0000001").parent_id.as_deref(), Some("00000005"));
    assert!(entry("f0000001").timestamp_ms < entry("00000005").timestamp_ms);
    assert_eq!(
        extracted.header()["parentSession"],
        "/synthetic/sessions/fork-source-v3.input.jsonl"
    );
    assert_eq!(
        source
            .project(LegacyLeaf::Last)
            .unwrap()
            .context
            .runtime_messages,
        extracted
            .project(LegacyLeaf::Last)
            .unwrap()
            .context
            .runtime_messages
    );
    assert_eq!(
        source
            .entries()
            .iter()
            .find(|entry| entry.id == "00000004")
            .unwrap()
            .raw["firstKeptEntryId"],
        "00000002"
    );
}

struct NativePath {
    nodes: Vec<ConversationNode>,
    session: SessionId,
    branch: BranchId,
}

impl NativePath {
    fn new() -> Self {
        Self {
            nodes: Vec::new(),
            session: SessionId::new(),
            branch: BranchId::new(),
        }
    }
    fn push(&mut self, payload: NodePayload) -> NodeId {
        let id = NodeId::new();
        self.nodes.push(ConversationNode {
            step_ms: None,
            id,
            session_id: self.session,
            branch_id: self.branch,
            parent: self.nodes.last().map(|node| node.id),
            payload,
            created_at: self.nodes.len() as u64,
        });
        id
    }
}

fn tool(name: &str) -> ToolDefinition {
    ToolDefinition {
        name: name.into(),
        description: format!("Synthetic {name}"),
        parameters: json!({"type":"object"}),
    }
}

fn call(ids: &[&str]) -> NodePayload {
    let mut message = Message::text(Role::Assistant, "");
    message.content = ids
        .iter()
        .map(|id| ContentBlock::ToolCall {
            call_id: (*id).into(),
            name: "read".into(),
            arguments: json!({}),
            item: None,
        })
        .collect();
    NodePayload::Message(message)
}

fn result(id: &str, text: &str) -> NodePayload {
    let mut message = Message::text(Role::Tool, text);
    message.tool_call_id = Some(id.into());
    NodePayload::Message(message)
}

#[test]
fn native_context_replays_ordered_system_state_edits_and_hidden_messages() {
    let mut path = NativePath::new();
    path.push(NodePayload::SystemPatch(SystemPatch {
        text: Some("base".into()),
        sections: vec![
            ("a".into(), Some("A".into())),
            ("b".into(), Some("B".into())),
        ],
        tools_added: vec![tool("read"), tool("write")],
        tools_removed: vec![],
    }));
    let user = path.push(NodePayload::Message(Message::text(
        Role::User,
        "omit this old message",
    )));
    let assistant = path.push(call(&["call-1"]));
    let tool_result = path.push(result("call-1", "old result"));
    path.push(NodePayload::ContextEdit {
        target: tool_result,
        replacement: Some(vec![ContentBlock::text("revised result")]),
    });
    path.push(NodePayload::ContextEdit {
        target: user,
        replacement: None,
    });
    path.push(NodePayload::SystemPatch(SystemPatch {
        text: Some("later".into()),
        sections: vec![
            ("a".into(), None),
            ("b".into(), Some("B2".into())),
            ("c".into(), Some("C".into())),
        ],
        tools_added: vec![tool("read")],
        tools_removed: vec!["read".into()],
    }));
    path.push(NodePayload::SystemPatch(SystemPatch {
        sections: vec![("a".into(), Some("A2".into()))],
        ..SystemPatch::default()
    }));
    let hidden = path.push(NodePayload::CustomMessage {
        kind: "continuation".into(),
        content: vec![ContentBlock::text("continue silently")],
        display: false,
    });
    let original = path.nodes.clone();
    let projected = project_native(&path.nodes).unwrap();
    assert!(projected.issues.is_empty());
    assert_eq!(
        projected.system.prompt_text().unwrap(),
        "base\n\nlater\n\nB2\n\nC\n\nA2"
    );
    assert_eq!(
        projected
            .system
            .tools
            .iter()
            .map(|tool| tool.name.as_str())
            .collect::<Vec<_>>(),
        ["write", "read"]
    );
    assert_eq!(
        projected.messages[1].content,
        [ContentBlock::text("revised result")]
    );
    assert_eq!(
        projected.messages[2],
        Message::text(Role::User, "continue silently")
    );
    assert_eq!(
        projected.message_source_ids().collect::<Vec<_>>(),
        [assistant, tool_result, hidden]
    );
    assert_eq!(
        (
            projected.tool_groups[0].start,
            projected.tool_groups[0].end_exclusive,
            projected.tool_groups[0].complete
        ),
        (0, 2, true)
    );
    assert_eq!(path.nodes, original);
}

#[test]
fn a_saved_update_receipt_costs_no_prompt_bytes() {
    let mut path = NativePath::new();
    path.push(NodePayload::SystemPatch(SystemPatch {
        text: Some("base".into()),
        sections: vec![(HANDOFF_UPDATE_RECEIPT.into(), Some("".into()))],
        ..SystemPatch::default()
    }));
    let system = project_native(&path.nodes).unwrap().system;
    assert_eq!(system.prompt_bytes(), 4);
    assert_eq!(system.prompt_text().as_deref(), Some("base"));
    assert_eq!(system.prompt_sections().count(), 0);
    assert_eq!(
        system.checkpoint().sections,
        [(HANDOFF_UPDATE_RECEIPT.into(), Some("".into()))]
    );
}

#[test]
fn system_override_section_replaces_the_base_text_through_compaction_until_removed() {
    let mut path = NativePath::new();
    path.push(NodePayload::SystemPatch(SystemPatch {
        text: Some("product policy".into()),
        sections: vec![("custom_prompt".into(), Some("custom".into()))],
        ..SystemPatch::default()
    }));
    path.push(NodePayload::Message(Message::text(Role::User, "first")));
    path.push(NodePayload::SystemPatch(SystemPatch {
        sections: vec![
            (SYSTEM_OVERRIDE_SECTION.into(), Some("user system".into())),
            ("skills".into(), Some("index".into())),
        ],
        ..SystemPatch::default()
    }));
    let projected = project_native(&path.nodes).unwrap();
    assert_eq!(SYSTEM_OVERRIDE_SECTION, "quip:system");
    assert_eq!(projected.system.content, "product policy");
    assert_eq!(projected.system.base_text(), Some("user system"));
    assert_eq!(
        projected
            .system
            .prompt_sections()
            .map(|(_, value)| value.as_inline().unwrap())
            .collect::<Vec<_>>(),
        ["custom", "index"]
    );
    assert_eq!(
        projected.system.prompt_text().unwrap(),
        "user system\n\ncustom\n\nindex"
    );

    // A compaction checkpoint carries the section, so the override survives it.
    let checkpoint = projected.system.checkpoint();
    let mut restored = SystemState::default();
    restored.apply(&checkpoint);
    assert_eq!(restored, projected.system);
    let kept = path.push(NodePayload::Message(Message::text(Role::User, "kept")));
    path.push(NodePayload::Compaction {
        summary: "summary".into(),
        first_kept: Some(kept),
        source_revision: 3,
        system_checkpoint: checkpoint,
        controller_notes: None,
    });
    let compacted = project_native(&path.nodes).unwrap();
    assert!(compacted.issues.is_empty());
    assert_eq!(compacted.system, projected.system);
    assert_eq!(
        compacted.system.prompt_text().unwrap(),
        "user system\n\ncustom\n\nindex"
    );

    // Removing the section restores the chat's own base text.
    path.push(NodePayload::SystemPatch(SystemPatch {
        sections: vec![(SYSTEM_OVERRIDE_SECTION.into(), None)],
        ..SystemPatch::default()
    }));
    let removed = project_native(&path.nodes).unwrap();
    assert_eq!(removed.system.base_text(), Some("product policy"));
    assert_eq!(
        removed.system.prompt_text().unwrap(),
        "product policy\n\ncustom\n\nindex"
    );
}

#[test]
fn native_compaction_replaces_system_state_preserves_groups_and_can_retain_nothing() {
    let mut path = NativePath::new();
    path.push(NodePayload::Message(Message::text(
        Role::System,
        "discarded instructions",
    )));
    path.push(NodePayload::Message(Message::text(Role::User, "old work")));
    let assistant = path.push(call(&["first", "second"]));
    path.push(result("second", "two"));
    path.push(result("first", "one"));
    let checkpoint = SystemPatch {
        text: Some("checkpoint instructions".into()),
        tools_added: vec![tool("read")],
        ..SystemPatch::default()
    };
    let old = path.push(NodePayload::Compaction {
        summary: "old summary".into(),
        first_kept: Some(assistant),
        source_revision: 5,
        system_checkpoint: checkpoint.clone(),
        controller_notes: None,
    });
    path.push(NodePayload::Message(Message::text(Role::User, "tail")));
    let latest = path.push(NodePayload::Compaction {
        summary: "latest summary".into(),
        first_kept: Some(assistant),
        source_revision: 7,
        system_checkpoint: checkpoint.clone(),
        controller_notes: None,
    });
    let projected = project_native(&path.nodes).unwrap();
    assert!(projected.issues.is_empty());
    assert_eq!(projected.selected_node_ids[0], latest);
    assert_eq!(
        projected
            .sources
            .iter()
            .find(|source| source.node_id == old)
            .unwrap()
            .message_count,
        0
    );
    assert_eq!(
        projected.checkpoint_summary.as_deref(),
        Some("latest summary")
    );
    assert_eq!(
        projected.system.prompt_text().unwrap(),
        "checkpoint instructions"
    );
    assert_eq!(projected.system.checkpoint(), checkpoint);
    assert_eq!(
        projected.messages[0],
        Message::text(
            Role::User,
            "The conversation history before this point was compacted into the following summary:\n\n<summary>\nlatest summary\n</summary>"
        )
    );
    assert_eq!(
        (
            projected.tool_groups[1].start,
            projected.tool_groups[1].end_exclusive,
            projected.tool_groups[1].complete
        ),
        (1, 4, true)
    );
    let mut builder = ProjectionBuilder::new();
    for id in &projected.selected_node_ids {
        builder.push_selected(path.nodes.iter().find(|node| &node.id == id).unwrap());
    }
    assert_eq!(builder.finish_unchecked().unwrap(), projected);

    let retain_none = path.push(NodePayload::Compaction {
        summary: "complete handoff".into(),
        first_kept: None,
        source_revision: 8,
        system_checkpoint: checkpoint,
        controller_notes: None,
    });
    let tail = path.push(NodePayload::Message(Message::text(Role::User, "new work")));
    let projected = project_native(&path.nodes).unwrap();
    assert_eq!(projected.selected_node_ids, [retain_none, tail]);
    assert_eq!(projected.messages.len(), 2);
    assert!(projected.issues.is_empty());
}

#[test]
fn broken_tool_groups_and_opaque_native_nodes_are_never_silently_repaired() {
    let mut path = NativePath::new();
    path.push(call(&["missing"]));
    path.push(NodePayload::Message(Message::text(
        Role::User,
        "interruption",
    )));
    path.push(result("unmatched", "orphan"));
    path.push(NodePayload::ImportedOpaque {
        source_format: "future".into(),
        original: json!({"keep":"all fields"}),
    });
    let projected = project_native(&path.nodes).unwrap();
    for kind in [
        IssueKind::IncompleteToolGroup,
        IssueKind::UnmatchedToolResult,
        IssueKind::UnsupportedImportedNode,
    ] {
        assert!(projected.issues.iter().any(|issue| issue.kind == kind));
    }
    assert_eq!(projected.messages.len(), 3);
    assert!(!projected.tool_groups[0].complete);
    assert!(!projected.tool_groups[2].complete);
    let mut broken = path.nodes.clone();
    broken[1].parent = None;
    assert!(matches!(
        project_native(&broken),
        Err(ProjectionError::InvalidPath(_))
    ));
}

#[test]
fn importer_rejects_ambiguous_graphs_and_limits_without_falling_back_to_another_leaf() {
    let header =
        json!({"type":"session","version":3,"id":"synthetic","cwd":"/synthetic"}).to_string();
    let make = |id: &str, parent: Value| {
        json!({"type":"custom","id":id,"parentId":parent,"timestamp":"2026-01-01T00:00:00Z","customType":"metadata","data":{"retained":true}}).to_string()
    };
    let first = make("a", Value::Null);
    for input in [
        format!("{header}\nnot json"),
        format!("{header}\n{first}\n{first}"),
        format!("{header}\n{}", make("a", json!("absent"))),
        format!(
            "{header}\n{}\n{}",
            make("a", json!("b")),
            make("b", json!("a"))
        ),
    ] {
        assert!(LegacySession::parse("bad", &input).is_err());
    }
    let input = format!("\n{header}\n\n{first}\n");
    let parsed = LegacySession::parse("explicit", &input).unwrap();
    assert_eq!(parsed.original_text(), input);
    assert_eq!(parsed.entries()[0].source_line, 4);
    assert!(parsed.project(LegacyLeaf::Entry("absent")).is_err());
    assert!(
        parsed
            .project(LegacyLeaf::Empty)
            .unwrap()
            .context
            .runtime_messages
            .is_empty()
    );
    assert!(matches!(
        LegacySession::parse_with_limits(
            "limited",
            &input,
            LegacyImportLimits {
                max_entries: 0,
                ..LegacyImportLimits::default()
            }
        ),
        Err(ProjectionError::LimitExceeded(_))
    ));
    let empty = LegacySession::parse("empty", &header).unwrap();
    assert!(empty.entries().is_empty());
    assert!(
        empty
            .project(LegacyLeaf::Last)
            .unwrap()
            .context
            .runtime_messages
            .is_empty()
    );
}

fn synthetic_legacy(entries: Vec<Value>) -> LegacySession {
    let mut lines = vec![
        json!({"type":"session", "version":3, "id":"semantic-check", "cwd":"/synthetic"})
            .to_string(),
    ];
    for (index, mut entry) in entries.into_iter().enumerate() {
        entry["id"] = json!(format!("{:08x}", index + 1));
        entry["parentId"] = if index == 0 {
            Value::Null
        } else {
            json!(format!("{index:08x}"))
        };
        entry["timestamp"] = json!("2026-01-01T00:00:00Z");
        lines.push(entry.to_string());
    }
    LegacySession::parse("synthetic-semantics", &lines.join("\n")).unwrap()
}

#[test]
fn unsupported_edited_content_is_preserved_and_blocks_the_import_even_before_its_branch() {
    let future = json!({"type":"future_instruction", "preserve":{"meaning":"unknown"}});
    let imported = synthetic_legacy(vec![
        json!({"type":"message", "message":{"role":"user", "content":"original", "timestamp":1}}),
        json!({"type":"context_edit", "targetId":"00000001", "replacement":{"content":[future.clone()]}}),
    ]);
    let projected = imported.project(LegacyLeaf::Last).unwrap();
    assert!(projected.is_read_only());
    assert!(
        projected
            .issues
            .iter()
            .any(|issue| issue.kind == IssueKind::UnknownContentBlock)
    );
    assert_eq!(projected.context.runtime_messages[0]["content"][0], future);
    assert_eq!(imported.entries()[0].raw["message"]["content"], "original");
    assert!(
        imported
            .project(LegacyLeaf::Entry("00000001"))
            .unwrap()
            .is_read_only()
    );

    let unknown_role = synthetic_legacy(vec![
        json!({"type":"message", "message":{"role":"user", "content":"known"}}),
        json!({"type":"message", "message":{"role":"future_role", "content":"preserve"}}),
    ]);
    assert!(
        unknown_role
            .project(LegacyLeaf::Entry("00000001"))
            .unwrap()
            .is_read_only()
    );
}

#[test]
fn malformed_session_content_and_summaries_never_look_ready_for_execution() {
    for entry in [
        json!({"type":"message", "message":{"role":"user", "content":[{"type":"text"}]}}),
        json!({"type":"message", "message":{"role":"system", "content":"instructions with no timestamp"}}),
        json!({"type":"message", "message":{"role":"system", "timestamp":1, "content":[{"type":"thinking", "thinking":"must not disappear"}]}}),
        json!({"type":"message", "message":{"role":"system", "timestamp":1, "content":"", "toolsAdded":[{"name":"read", "description":"fixture", "parameters":"bad schema"}]}}),
        json!({"type":"branch_summary", "fromId":"external", "summary":17}),
        json!({"type":"compaction", "firstKeptEntryId":"00000001", "summary":"  ", "tokensBefore":10}),
    ] {
        let imported = synthetic_legacy(vec![entry]);
        let projected = imported.project(LegacyLeaf::Last).unwrap();
        assert!(
            projected.is_read_only(),
            "malformed record looked runnable: {:?}",
            imported.entries()[0]
        );
        assert!(
            projected
                .issues
                .iter()
                .any(|issue| issue.kind == IssueKind::InvalidContent)
        );
    }
    let malformed_call = synthetic_legacy(vec![
        json!({"type":"message", "message":{"role":"assistant", "provider":"fixture", "model":"fake", "content":[{"type":"toolCall", "id":"call"}]}}),
        json!({"type":"message", "message":{"role":"toolResult", "toolCallId":"call", "content":[{"type":"text", "text":"result"}]}}),
    ]);
    let projected = malformed_call.project(LegacyLeaf::Last).unwrap();
    assert!(projected.is_read_only());
    assert!(
        projected
            .issues
            .iter()
            .any(|issue| issue.kind == IssueKind::InvalidContent)
    );
}

#[test]
fn invalid_native_effect_content_and_empty_checkpoints_are_reported() {
    let mut path = NativePath::new();
    let mut invalid_call = Message::text(Role::Assistant, "");
    invalid_call.content = vec![ContentBlock::ToolCall {
        call_id: "call".into(),
        name: String::new(),
        arguments: Value::Null,
        item: None,
    }];
    path.push(NodePayload::Message(invalid_call));
    path.push(result("call", "result"));
    let projected = project_native(&path.nodes).unwrap();
    assert!(
        projected
            .issues
            .iter()
            .any(|issue| issue.kind == IssueKind::InvalidContent)
    );

    path.push(NodePayload::Compaction {
        summary: String::new(),
        first_kept: None,
        source_revision: 2,
        system_checkpoint: SystemPatch::default(),
        controller_notes: None,
    });
    assert!(
        project_native(&path.nodes)
            .unwrap()
            .issues
            .iter()
            .any(|issue| issue.kind == IssueKind::InvalidContent)
    );
    let system = path.push(NodePayload::Message(Message::text(Role::System, "policy")));
    path.push(NodePayload::ContextEdit {
        target: system,
        replacement: None,
    });
    assert!(project_native(&path.nodes).is_err());
}

#[test]
fn orphan_results_and_duplicate_calls_do_not_create_false_complete_groups() {
    let mut path = NativePath::new();
    path.push(call(&["wanted"]));
    path.push(result("orphan", "unrelated"));
    path.push(result("wanted", "late matching result"));
    let projected = project_native(&path.nodes).unwrap();
    assert_eq!(projected.tool_groups.len(), 3);
    assert!(projected.tool_groups.iter().all(|group| !group.complete));
    assert_eq!(projected.tool_groups[0].end_exclusive, 1);
    assert_eq!(projected.tool_groups[1].end_exclusive, 2);

    let mut duplicate = NativePath::new();
    duplicate.push(call(&["same", "same"]));
    duplicate.push(result("same", "only one result"));
    let projected = project_native(&duplicate.nodes).unwrap();
    assert!(
        projected
            .issues
            .iter()
            .any(|issue| issue.kind == IssueKind::DuplicateToolCall)
    );
    assert!(!projected.tool_groups[0].complete);
}
