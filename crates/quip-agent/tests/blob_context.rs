use quip_agent::{
    bridge::{BridgeError, RequestOptions, prepare_request},
    context::project_native,
};
use quip_models::{RequestMessage, UserContent};
use quip_store::{BlobStore, MAX_RECORD_BYTES, Store, StoreError};
use quip_types::*;
use std::{fs, os::unix::fs::PermissionsExt};

struct Fixture {
    directory: tempfile::TempDir,
    blobs: BlobStore,
    store: Store,
    session: Session,
}
impl Fixture {
    fn new() -> Self {
        let directory = tempfile::tempdir().unwrap();
        fs::set_permissions(directory.path(), fs::Permissions::from_mode(0o700)).unwrap();
        let blobs = BlobStore::open(directory.path().join("blobs")).unwrap();
        let mut store = Store::open(directory.path().join("journal.sqlite3")).unwrap();
        let result = store
            .execute(
                &CommandRequest::new(Command::CreateSession {
                    id: SessionId::new(),
                    branch_id: BranchId::new(),
                    parent_id: None,
                    cwd: "/tmp".into(),
                    name: "blobs".into(),
                    environment: None,
                    tools: None,
                }),
                1,
            )
            .unwrap()
            .result;
        let CommandResult::Session(session) = result else {
            panic!()
        };
        Self {
            directory,
            blobs,
            store,
            session,
        }
    }
    fn begin(&mut self, message: Message) -> Run {
        let result = self
            .store
            .execute(
                &CommandRequest::new(Command::BeginTurn {
                    id: RunId::new(),
                    session_id: self.session.id,
                    branch_id: self.session.active_branch,
                    expected_revision: 0,
                    user_node_id: NodeId::new(),
                    message,
                    from_queue: None,
                    supersede: None,
                }),
                2,
            )
            .unwrap()
            .result;
        let CommandResult::Run(run) = result else {
            panic!()
        };
        run
    }
    fn append(&mut self, run: &Run, payload: NodePayload) {
        let branch = self.store.get_branch(run.branch_id).unwrap();
        self.store
            .execute(
                &CommandRequest::new(Command::AppendNode {
                    session_id: run.session_id,
                    branch_id: run.branch_id,
                    expected_revision: branch.context_revision,
                    id: NodeId::new(),
                    payload,
                    lease: Some(run.lease()),
                    consume_mail: None,
                }),
                3,
            )
            .unwrap();
    }
    fn nodes(&self) -> Vec<ConversationNode> {
        let mut nodes = self
            .store
            .read_branch(self.session.active_branch, None, 100)
            .unwrap();
        nodes.reverse();
        nodes
    }
}

fn message(role: Role, content: Vec<ContentBlock>) -> Message {
    Message {
        role,
        content,
        tool_call_id: None,
        model: None,
        usage: None,
    }
}
fn nodes(messages: Vec<Message>) -> Vec<ConversationNode> {
    let session_id = SessionId::new();
    let branch_id = BranchId::new();
    let mut parent = None;
    messages
        .into_iter()
        .map(|message| {
            let node = ConversationNode {
                step_ms: None,
                id: NodeId::new(),
                session_id,
                branch_id,
                parent,
                payload: NodePayload::Message(message),
                created_at: 1,
            };
            parent = Some(node.id);
            node
        })
        .collect()
}
fn skill_messages(source: BlobRef) -> Vec<Message> {
    let assistant = message(
        Role::Assistant,
        vec![ContentBlock::ToolCall {
            call_id: "skill-1".into(),
            name: "load_skill".into(),
            arguments: serde_json::json!({"name":"fix-slop"}),
            item: None,
        }],
    );
    let mut tool = message(
        Role::Tool,
        vec![ContentBlock::Skill {
            name: "fix-slop".into(),
            source_path: "/skills/fix-slop/SKILL.md".into(),
            source,
        }],
    );
    tool.tool_call_id = Some("skill-1".into());
    vec![assistant, tool]
}

#[test]
fn full_two_mib_skill_survives_journal_replay_and_expands_exactly() {
    let mut fixture = Fixture::new();
    let mut body = "# Loaded skill\n".to_owned();
    body.push_str(&"x".repeat(MAX_SKILL_BODY_BYTES - body.len() - 13));
    body.push_str("\nEND-OF-SKILL");
    assert_eq!(body.len(), MAX_SKILL_BODY_BYTES);
    assert!(body.len() > MAX_RECORD_BYTES);
    let source = fixture
        .blobs
        .put(
            body.as_bytes(),
            "text/markdown",
            MAX_SKILL_BODY_BYTES as u64,
        )
        .unwrap();
    let run = fixture.begin(Message::text(Role::User, "Use the loaded skill."));
    let mut messages = skill_messages(source.clone());
    fixture.append(&run, NodePayload::Message(messages.remove(0)));
    let id = ToolInvocationId::new();
    fixture
        .store
        .execute(
            &CommandRequest::new(Command::PrepareTool {
                lease: run.lease(),
                id,
                call_id: "skill-1".into(),
                name: "load_skill".into(),
                arguments: serde_json::json!({"name":"fix-slop"}),
                effect: EffectKind::ReadOnly,
            }),
            4,
        )
        .unwrap();
    fixture
        .store
        .execute(
            &CommandRequest::new(Command::StartTool {
                lease: run.lease(),
                id,
            }),
            5,
        )
        .unwrap();
    let request = CommandRequest::new(Command::SettleToolAndAppend {
        lease: run.lease(),
        id,
        expected_revision: 2,
        node_id: NodeId::new(),
        outcome: ToolOutcome {
            content: messages.remove(0).content,
            is_error: false,
            structured_content: serde_json::json!({"private_evidence":"not a model instruction"}),
        },
    });
    let receipt = fixture.store.execute(&request, 6).unwrap();
    assert!(serde_json::to_vec(&receipt).unwrap().len() < 2048);
    fixture.store = Store::open(fixture.directory.path().join("journal.sqlite3")).unwrap();
    assert_eq!(
        fixture.store.replay_command(&request).unwrap(),
        Some(receipt.clone())
    );
    assert_eq!(fixture.store.execute(&request, 7).unwrap(), receipt);
    let stored = fixture.nodes();
    assert!(serde_json::to_vec(&stored).unwrap().len() < 4096);
    let projection = project_native(&stored).unwrap();
    let request = prepare_request(&projection, &fixture.blobs, &RequestOptions::default()).unwrap();
    let RequestMessage::Tool { content, .. } = request.messages.last().unwrap() else {
        panic!()
    };
    let prefix = format!(
        "Loaded skill: fix-slop\nSource: /skills/fix-slop/SKILL.md\nRevision: {}\n\n",
        source.sha256
    );
    assert_eq!(content.strip_prefix(&prefix), Some(body.as_str()));
    assert!(!content.contains("private_evidence"));
}

#[test]
fn four_mib_user_text_is_referenced_in_journal_and_fully_replayed() {
    let mut fixture = Fixture::new();
    let body = "λ".repeat(MAX_STORED_TEXT_BYTES / 2);
    let source = fixture
        .blobs
        .put(body.as_bytes(), "text/plain", body.len() as u64)
        .unwrap();
    let preview = body[..MAX_TEXT_BLOB_PREVIEW_BYTES].to_owned();
    fixture.begin(message(
        Role::User,
        vec![ContentBlock::TextBlob {
            source,
            preview,
            kind: TextBlobKind::Text,
            seal: None,
            item: None,
        }],
    ));
    let stored = fixture.nodes();
    assert!(serde_json::to_vec(&stored).unwrap().len() < MAX_RECORD_BYTES);
    let projection = project_native(&stored).unwrap();
    let request = prepare_request(&projection, &fixture.blobs, &RequestOptions::default()).unwrap();
    let RequestMessage::User { content } = &request.messages[0] else {
        panic!()
    };
    assert_eq!(content.len(), 1);
    assert!(matches!(&content[0], UserContent::Text(text) if text == &body));
}

#[test]
fn text_and_thinking_blobs_keep_their_kinds_and_ignore_previews() {
    let fixture = Fixture::new();
    let thinking = fixture
        .blobs
        .put(b"private reasoning".as_slice(), "text/plain", 100)
        .unwrap();
    let text = fixture
        .blobs
        .put(b"complete answer".as_slice(), "text/plain", 100)
        .unwrap();
    let projection = project_native(&nodes(vec![message(
        Role::Assistant,
        vec![
            ContentBlock::TextBlob {
                source: thinking,
                preview: "wrong reasoning preview".into(),
                kind: TextBlobKind::Thinking,
                seal: None,
                item: None,
            },
            ContentBlock::TextBlob {
                source: text,
                preview: "wrong answer preview".into(),
                kind: TextBlobKind::Text,
                seal: None,
                item: None,
            },
        ],
    )]))
    .unwrap();
    let request = prepare_request(&projection, &fixture.blobs, &RequestOptions::default()).unwrap();
    let assistant = request.messages[0].chat_assistant().unwrap();
    assert_eq!(assistant.text, "complete answer");
    assert_eq!(assistant.thinking.as_deref(), Some("private reasoning"));
}

#[test]
fn disabled_reasoning_does_not_open_a_missing_blob_or_charge_its_full_body() {
    let fixture = Fixture::new();
    let missing = BlobRef {
        sha256: "a".repeat(64),
        byte_length: u64::MAX,
        media_type: "text/plain".into(),
    };
    let projection = project_native(&nodes(vec![message(
        Role::Assistant,
        vec![
            ContentBlock::TextBlob {
                source: missing,
                preview: "display only".into(),
                kind: TextBlobKind::Thinking,
                seal: None,
                item: None,
            },
            ContentBlock::text("answer"),
        ],
    )]))
    .unwrap();
    let options = RequestOptions {
        replay_thinking: false,
        max_text_bytes: 1024,
        ..RequestOptions::default()
    };
    let request = prepare_request(&projection, &fixture.blobs, &options).unwrap();
    let assistant = request.messages[0].chat_assistant().unwrap();
    assert_eq!(
        (assistant.text.as_ref(), assistant.thinking),
        ("answer", None)
    );
    assert!(matches!(
        prepare_request(&projection, &fixture.blobs, &RequestOptions::default()),
        Err(BridgeError::Limit(_))
    ));
}

#[test]
fn missing_corrupt_and_non_utf8_text_blobs_never_fall_back_to_previews() {
    let fixture = Fixture::new();
    let source = fixture
        .blobs
        .put(b"original".as_slice(), "text/plain", 8)
        .unwrap();
    let path = fixture.directory.path().join("blobs").join(&source.sha256);
    let projection = project_native(&nodes(vec![message(
        Role::Assistant,
        vec![ContentBlock::TextBlob {
            source,
            preview: "do not silently use me".into(),
            kind: TextBlobKind::Text,
            seal: None,
            item: None,
        }],
    )]))
    .unwrap();
    fs::write(&path, b"corrupt!").unwrap();
    assert!(matches!(
        prepare_request(&projection, &fixture.blobs, &RequestOptions::default()),
        Err(BridgeError::Blob(StoreError::Corrupt(_)))
    ));
    fs::remove_file(path).unwrap();
    assert!(matches!(
        prepare_request(&projection, &fixture.blobs, &RequestOptions::default()),
        Err(BridgeError::Blob(StoreError::NotFound { .. }))
    ));
    let source = fixture
        .blobs
        .put(b"invalid\xff".as_slice(), "text/plain", 100)
        .unwrap();
    let projection = project_native(&nodes(vec![message(
        Role::Assistant,
        vec![ContentBlock::TextBlob {
            source,
            preview: "still not a fallback".into(),
            kind: TextBlobKind::Text,
            seal: None,
            item: None,
        }],
    )]))
    .unwrap();
    assert!(matches!(
        prepare_request(&projection, &fixture.blobs, &RequestOptions::default()),
        Err(BridgeError::Invalid("text blob is not valid UTF-8"))
    ));
}

#[test]
fn full_body_limits_and_role_validation_apply_before_loading() {
    let fixture = Fixture::new();
    let missing = BlobRef {
        sha256: "a".repeat(64),
        byte_length: 4096,
        media_type: "text/plain".into(),
    };
    let projection = project_native(&nodes(vec![message(
        Role::User,
        vec![ContentBlock::TextBlob {
            source: missing.clone(),
            preview: "short".into(),
            kind: TextBlobKind::Text,
            seal: None,
            item: None,
        }],
    )]))
    .unwrap();
    let options = RequestOptions {
        max_text_bytes: 1024,
        ..RequestOptions::default()
    };
    assert!(matches!(
        prepare_request(&projection, &fixture.blobs, &options),
        Err(BridgeError::Limit(_))
    ));
    let invalid = project_native(&nodes(vec![message(
        Role::User,
        vec![ContentBlock::TextBlob {
            source: missing,
            preview: "reasoning".into(),
            kind: TextBlobKind::Thinking,
            seal: None,
            item: None,
        }],
    )]))
    .unwrap();
    assert!(!invalid.issues.is_empty());
    let oversized = BlobRef {
        sha256: "b".repeat(64),
        byte_length: MAX_SKILL_BODY_BYTES as u64 + 1,
        media_type: "text/markdown".into(),
    };
    let projection = project_native(&nodes(skill_messages(oversized))).unwrap();
    assert!(!projection.issues.is_empty());
    assert!(matches!(
        prepare_request(&projection, &fixture.blobs, &RequestOptions::default()),
        Err(BridgeError::UnresolvedContext(_))
    ));
}

#[test]
fn interrupted_blob_diagnostics_stay_out_of_context_and_user_thinking_is_rejected() {
    let mut fixture = Fixture::new();
    let missing = BlobRef {
        sha256: "a".repeat(64),
        byte_length: 100,
        media_type: "text/plain".into(),
    };
    let rejected = CommandRequest::new(Command::BeginTurn {
        id: RunId::new(),
        session_id: fixture.session.id,
        branch_id: fixture.session.active_branch,
        expected_revision: 0,
        user_node_id: NodeId::new(),
        message: message(
            Role::User,
            vec![ContentBlock::TextBlob {
                source: missing.clone(),
                preview: "thinking".into(),
                kind: TextBlobKind::Thinking,
                seal: None,
                item: None,
            }],
        ),
        supersede: None,
        from_queue: None,
    });
    assert!(matches!(
        fixture.store.execute(&rejected, 2),
        Err(StoreError::Invalid(_))
    ));
    assert!(fixture.store.replay_command(&rejected).unwrap().is_none());
    let run = fixture.begin(Message::text(Role::User, "continue later"));
    fixture.append(
        &run,
        NodePayload::InterruptedAssistant {
            run_id: run.id,
            content: vec![ContentBlock::TextBlob {
                source: missing,
                preview: "visible diagnostic".into(),
                kind: TextBlobKind::Thinking,
                seal: None,
                item: None,
            }],
            model: None,
            usage: None,
            reason: "cancelled".into(),
            partial_response: serde_json::Value::Null,
            failure: None,
        },
    );
    let projection = project_native(&fixture.nodes()).unwrap();
    assert_eq!(projection.messages.len(), 1);
    let request = prepare_request(&projection, &fixture.blobs, &RequestOptions::default()).unwrap();
    assert_eq!(request.messages.len(), 1);
}
