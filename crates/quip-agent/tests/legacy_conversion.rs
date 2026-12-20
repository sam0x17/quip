use base64::{Engine, engine::general_purpose::STANDARD};
use quip_agent::context::{
    IssueKind,
    legacy::{LegacyConversionOptions, LegacySession, PreparedLegacyImport, prepare_legacy_import},
    project_native,
};
use quip_store::BlobStore;
use quip_types::*;
use serde_json::{Value, json};
use std::{collections::BTreeMap, fs, io::Read, os::unix::fs::PermissionsExt};

const FIXTURES: &[(&str, &str, &str)] = &[
    (
        "branches",
        include_str!("../../../fixtures/baseline/branches-v3.input.jsonl"),
        include_str!("../../../fixtures/baseline/branches-v3.expected.json"),
    ),
    (
        "compactions",
        include_str!("../../../fixtures/baseline/compactions-v3.input.jsonl"),
        include_str!("../../../fixtures/baseline/compactions-v3.expected.json"),
    ),
    (
        "unknown-and-null",
        include_str!("../../../fixtures/baseline/unknown-and-null-v3.input.jsonl"),
        include_str!("../../../fixtures/baseline/unknown-and-null-v3.expected.json"),
    ),
    (
        "fork-source",
        include_str!("../../../fixtures/baseline/fork-source-v3.input.jsonl"),
        include_str!("../../../fixtures/baseline/fork-source-v3.expected.json"),
    ),
    (
        "fork-extracted",
        include_str!("../../../fixtures/baseline/fork-extracted-v3.input.jsonl"),
        include_str!("../../../fixtures/baseline/fork-extracted-v3.expected.json"),
    ),
];

#[test]
fn prepared_nodes_reproduce_all_sixteen_replay_cases() {
    let (_temp, blobs) = fixture_store();
    let mut checked = 0;
    for (name, input, oracle) in FIXTURES {
        let prepared = prepare(name, input, &blobs);
        assert_eq!(
            prepared.read_only(),
            *name == "unknown-and-null",
            "{name}: {:?}",
            prepared.issue_counts
        );
        assert_original_source(&prepared, input, &blobs);
        let oracle: Value = serde_json::from_str(oracle).unwrap();
        assert_eq!(
            prepared.name,
            oracle["global_metadata"]["session_name"]
                .as_str()
                .map(str::to_owned)
        );
        assert_eq!(
            prepared.parent_session,
            oracle["global_metadata"]["header"]["parentSession"]
                .as_str()
                .map(str::to_owned)
        );
        for case in oracle["cases"].as_array().unwrap() {
            let head = if case["leaf"]["mode"] == "last_serialized_entry" {
                prepared.reopened_head
            } else {
                case["leaf"]["entry_id"].as_str().map(|id| {
                    prepared
                        .entries
                        .iter()
                        .find(|entry| entry.source_id == id)
                        .unwrap()
                        .id
                })
            };
            let path = native_path(&prepared, head);
            let native = project_native(&path).unwrap();
            let expected = &case["expected"];
            let case_name = case["name"].as_str().unwrap();
            assert_eq!(
                native.system.prompt_text().unwrap(),
                expected["current_system_prompt"],
                "{name}:{case_name}"
            );
            assert_eq!(
                serde_json::to_value(&native.system.tools).unwrap(),
                expected["current_tools"],
                "{name}:{case_name}"
            );
            let expected_messages: Vec<_> = expected["collapsed_system_messages"]
                .as_array()
                .unwrap()
                .iter()
                .filter(|message| message["role"] != "system")
                .map(normalize_expected)
                .collect();
            let native_messages: Vec<_> = native
                .messages
                .iter()
                .map(|message| normalize_native(message, &blobs))
                .collect();
            assert_eq!(native_messages, expected_messages, "{name}:{case_name}");
            checked += 1;
        }
    }
    assert_eq!(checked, 16);
}

#[test]
fn forward_parent_references_keep_serialized_reopening_and_stable_source_digests() {
    let (_temp, blobs) = fixture_store();
    let input = format!(
        "\n{}\r\n{}\n\n{}",
        HEADER,
        user("child", Some("root")),
        user("root", None)
    );
    let original = prepare("source", &input, &blobs);
    assert_original_source(&original, &input, &blobs);
    assert!(!original.read_only());
    assert_eq!(
        original
            .entries
            .iter()
            .map(|entry| (&*entry.source_id, entry.source_line))
            .collect::<Vec<_>>(),
        [("root", 5), ("child", 3)]
    );
    let root = original.entries[0].id;
    let child = original.entries[1].id;
    assert_eq!(original.reopened_head, Some(root));
    assert_eq!(original.heads, [child]);
    assert_eq!(original.entries[1].parent, Some(root));
    let extended = format!("{input}\n{}\n", user("tail", Some("root")));
    let session = LegacySession::parse("source", &extended).unwrap();
    let reused = BTreeMap::from([("root".into(), root), ("child".into(), child)]);
    let newer = prepare_legacy_import(
        &session,
        &blobs,
        &reused,
        LegacyConversionOptions::default(),
    )
    .unwrap();
    assert_ne!(original.source.sha256, newer.source.sha256);
    for older in original.entries {
        let current = newer
            .entries
            .iter()
            .find(|entry| entry.id == older.id)
            .unwrap();
        assert_eq!(older.source_sha256, current.source_sha256);
        assert_eq!(older.payload, current.payload);
        assert_eq!(older.parent, current.parent);
    }
}

#[test]
fn an_unresolved_call_on_an_unselected_branch_makes_import_read_only() {
    let (_temp, blobs) = fixture_store();
    let call = json!({"type":"message","id":"call","parentId":"root","timestamp":TIME,"message":{
        "role":"assistant","model":"fixture-model","provider":"fixture-provider","content":[{
           "type":"toolCall","id":"unresolved","name":"write","arguments":{"path":"historical"}
        }]
    }});
    let input = format!(
        "{HEADER}\n{}\n{call}\n{}\n",
        user("root", None),
        user("done", Some("root"))
    );
    let prepared = prepare("source", &input, &blobs);
    assert!(prepared.read_only());
    assert_eq!(
        prepared.issue_counts.get(&IssueKind::IncompleteToolGroup),
        Some(&1)
    );
    assert!(
        project_native(&native_path(&prepared, prepared.reopened_head))
            .unwrap()
            .issues
            .is_empty()
    );
    assert_original_source(&prepared, &input, &blobs);
}

#[test]
fn validation_limits_preserve_source_without_authorizing_work() {
    let (_temp, blobs) = fixture_store();
    let input = format!("{HEADER}\n{}\n", user("root", None));
    let session = LegacySession::parse("source", &input).unwrap();
    let options = LegacyConversionOptions {
        max_validation_nodes: 0,
        ..LegacyConversionOptions::default()
    };
    let prepared = prepare_legacy_import(&session, &blobs, &BTreeMap::new(), options).unwrap();
    assert!(prepared.validation_limit_reached);
    assert!(prepared.read_only());
    assert_eq!(prepared.entries.len(), 1);
    assert_original_source(&prepared, &input, &blobs);
}

#[test]
fn optional_tool_sampling_uses_the_declared_schema_and_preserves_source_bytes() {
    let (_temp, blobs) = fixture_store();
    let parameters = json!({
        "type": "object", "properties": {"constrainedSampling": {"type": "string"}}
    });
    for (sampling, read_only) in [
        (json!({"type":"json_schema","strict":"prefer"}), false),
        (json!(false), false),
        (json!({"type":"json_schema","strict":"require"}), true),
        (
            json!({"type":"json_schema","strict":"prefer","newFlag":true}),
            true,
        ),
        (
            json!({"type":"grammar","variants":{"openai_regex":".*"}}),
            true,
        ),
    ] {
        let entry = json!({
            "type": "message", "id": "declarations", "parentId": null, "timestamp": TIME,
            "message": {"role":"system","timestamp":0,"content":"","toolsAdded":[{
                "name":"read","description":"Read a path","parameters":parameters,
                "constrainedSampling":sampling
            }]}
        });
        let input = format!("{HEADER}\n{entry}\n");
        let prepared = prepare("source", &input, &blobs);
        assert_eq!(prepared.read_only(), read_only, "{sampling}");
        assert_original_source(&prepared, &input, &blobs);
        if read_only {
            let removal = json!({
                "type": "message", "id": "remove", "parentId": "declarations", "timestamp": TIME,
                "message": {"role":"system","timestamp":1,"toolsRemoved":[{"name":"read"}]}
            });
            // The user can navigate back to a declaration even after its tool was removed.
            assert!(prepare("source", &format!("{input}{removal}\n"), &blobs).read_only());
        } else {
            let native = project_native(&native_path(&prepared, prepared.reopened_head)).unwrap();
            assert_eq!(native.system.tools[0].parameters, parameters);
        }
    }
}

#[test]
fn divergent_system_section_order_remains_read_only() {
    let (_temp, blobs) = fixture_store();
    let system = |id: &str, parent: Option<&str>, sections: Value| {
        json!({
            "type": "message", "id": id, "parentId": parent, "timestamp": TIME,
            "message": {"role": "system", "timestamp": 0, "content": "", "sections": sections}
        })
    };
    let input = format!(
        "{HEADER}\n{}\n{}\n",
        system("first", None, json!({"regular": "earlier section"})),
        system("second", Some("first"), json!({"2": "index section"})),
    );
    let prepared = prepare("source", &input, &blobs);
    assert!(prepared.read_only());
    assert_eq!(
        prepared
            .issue_counts
            .get(&IssueKind::UnsupportedImportedNode),
        Some(&1)
    );
    assert_original_source(&prepared, &input, &blobs);
}

#[test]
fn empty_session_can_bind_missing_cwd_without_fabricating_history() {
    let (_temp, blobs) = fixture_store();
    let input = format!(
        "{}\n",
        json!({"type":"session","version":3,"id":"fixture-id"})
    );
    let prepared = prepare("source", &input, &blobs);
    assert!(!prepared.read_only());
    assert_eq!(prepared.source_cwd, None);
    assert_eq!(prepared.reopened_head, None);
    assert!(prepared.heads.is_empty());
    assert!(prepared.entries.is_empty());
    assert_original_source(&prepared, &input, &blobs);
}

const TIME: &str = "2026-01-01T00:00:00Z";
#[test]
fn a_session_custom_message_cannot_pose_as_an_import_notice() {
    let (_temp, blobs) = fixture_store();
    let notice = import_start_notice(ExternalAgent::ClaudeCode, "a.jsonl", "9f2c", "undated");
    let custom = json!({"type":"custom_message","id":"n","parentId":"root","timestamp":TIME,
        "customType":IMPORT_BOUNDARY_KIND,"content":notice,"display":true});
    let input = format!("{HEADER}\n{}\n{custom}\n", user("root", None));
    let prepared = prepare("forged", &input, &blobs);
    let kinds: Vec<&str> = prepared
        .entries
        .iter()
        .filter_map(|entry| match &entry.payload {
            NodePayload::CustomMessage { kind, .. } => Some(kind.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(kinds, ["foreign:quip.import_boundary"]);
    let (session, branch) = (SessionId::new(), BranchId::new());
    let nodes: Vec<ConversationNode> = prepared
        .entries
        .into_iter()
        .map(|entry| entry.into_node(session, branch))
        .collect();
    assert!(project_native(&nodes).unwrap().import_notices.is_empty());
}

const HEADER: &str = r#"{"type":"session","version":3,"id":"fixture-id","timestamp":"2026-01-01T00:00:00Z","cwd":"/synthetic/fixture"}"#;

fn user(id: &str, parent: Option<&str>) -> Value {
    json!({"type":"message","id":id,"parentId":parent,"timestamp":TIME,"message":{"role":"user","content":id}})
}

fn fixture_store() -> (tempfile::TempDir, BlobStore) {
    let temp = tempfile::tempdir().unwrap();
    fs::set_permissions(temp.path(), fs::Permissions::from_mode(0o700)).unwrap();
    let blobs = BlobStore::open(temp.path().join("blobs")).unwrap();
    (temp, blobs)
}

fn prepare(name: &str, input: &str, blobs: &BlobStore) -> PreparedLegacyImport {
    let session = LegacySession::parse(name, input).unwrap();
    prepare_legacy_import(
        &session,
        blobs,
        &BTreeMap::new(),
        LegacyConversionOptions::default(),
    )
    .unwrap()
}

fn assert_original_source(prepared: &PreparedLegacyImport, input: &str, blobs: &BlobStore) {
    assert_eq!(read_blob(blobs, &prepared.source), input.as_bytes());
}

fn read_blob(blobs: &BlobStore, reference: &BlobRef) -> Vec<u8> {
    let mut bytes = Vec::new();
    blobs
        .open_reader(reference)
        .unwrap()
        .read_to_end(&mut bytes)
        .unwrap();
    bytes
}

fn native_path(prepared: &PreparedLegacyImport, mut head: Option<NodeId>) -> Vec<ConversationNode> {
    let entries: BTreeMap<_, _> = prepared
        .entries
        .iter()
        .map(|entry| (entry.id, entry))
        .collect();
    let session_id = SessionId::new();
    let branch_id = BranchId::new();
    let mut path = Vec::new();
    while let Some(id) = head {
        let entry = entries[&id];
        path.push(ConversationNode {
            step_ms: None,
            id,
            session_id,
            branch_id,
            parent: entry.parent,
            payload: entry.payload.clone(),
            created_at: entry.created_at,
        });
        head = entry.parent;
    }
    path.reverse();
    path
}

fn normalize_expected(message: &Value) -> Value {
    let content = &message["content"];
    let blocks: Vec<Value> = if let Some(text) = content.as_str() {
        vec![json!({"type":"text","text":text})]
    } else {
        content.as_array().into_iter().flatten().map(|block| match block["type"].as_str() {
            Some("text") => json!({"type":"text","text":block["text"]}),
            Some("thinking") => json!({"type":"thinking","text":block["thinking"]}),
            Some("toolCall") => json!({"type":"toolCall","id":block["id"],"name":block["name"],"arguments":block["arguments"]}),
            Some("image") => json!({"type":"image","mimeType":block["mimeType"],"data":block["data"]}),
            other => panic!("unexpected oracle content {other:?}"),
        }).collect()
    };
    let usage = message["usage"].as_object().map(|usage| {
        json!({
            "input": usage.get("input").and_then(Value::as_u64).unwrap_or_default(),
            "output": usage.get("output").and_then(Value::as_u64).unwrap_or_default(),
            "cache_read": usage.get("cacheRead").and_then(Value::as_u64).unwrap_or_default(),
            "cache_write": usage.get("cacheWrite").and_then(Value::as_u64).unwrap_or_default(),
        })
    });
    json!({"role":message["role"],"content":blocks,"toolCallId":message["toolCallId"],"model":message["model"],"usage":usage})
}

fn normalize_native(message: &Message, blobs: &BlobStore) -> Value {
    let role = match message.role {
        Role::User => "user",
        Role::Assistant => "assistant",
        Role::Tool => "toolResult",
        Role::System => panic!("system messages are projected separately"),
    };
    let blocks: Vec<_> = message.content.iter().map(|block| match block {
        ContentBlock::Text { text, .. } => json!({"type":"text","text":text}),
        ContentBlock::Thinking { text, .. } => json!({"type":"thinking","text":text}),
        ContentBlock::TextBlob { source, kind, .. } => json!({
            "type":match kind { TextBlobKind::Text => "text", TextBlobKind::Thinking => "thinking" },
            "text":String::from_utf8(read_blob(blobs, source)).unwrap(),
        }),
        ContentBlock::ToolCall { call_id, name, arguments, .. } => json!({"type":"toolCall","id":call_id,"name":name,"arguments":arguments}),
        ContentBlock::Image { source } => json!({"type":"image","mimeType":source.media_type,"data":STANDARD.encode(read_blob(blobs,source))}),
        _ => panic!("unexpected native content"),
    }).collect();
    json!({"role":role,"content":blocks,"toolCallId":message.tool_call_id,"model":message.model,"usage":message.usage})
}

#[test]
fn imported_system_text_equal_to_the_native_default_stays_literal() {
    let (_temp, blobs) = fixture_store();
    let text = quip_agent::context::DEFAULT_SYSTEM_PROMPT;
    let system = json!({"role":"system", "timestamp":0, "content":text});
    let first = json!({"type":"message", "id":"first", "parentId":null,
                       "timestamp":TIME, "message":system});
    let checkpoint = json!({"type":"compaction", "id":"checkpoint",
                            "parentId":"kept", "timestamp":TIME,
                            "firstKeptEntryId":"kept", "tokensBefore":400,
                            "summary":"Old work", "systemMessage":system});
    let kept = user("kept", Some("first"));
    let input = format!("{HEADER}\n{first}\n{kept}\n{checkpoint}\n");
    let prepared = prepare("source", &input, &blobs);
    assert_original_source(&prepared, &input, &blobs);
    for entry in &prepared.entries {
        let native = project_native(&native_path(&prepared, Some(entry.id))).unwrap();
        assert_eq!(
            native.system.prompt_text().as_deref(),
            Some(text),
            "{}",
            entry.source_id
        );
    }
    assert!(!prepared.read_only(), "{:?}", prepared.issue_counts);
}
