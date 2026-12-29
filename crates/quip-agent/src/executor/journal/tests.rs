use super::*;
use crate::context::project_native;
use quip_store::{ContextRead, ContextReader, ContextRequest};

struct History {
    branch: Branch,
    nodes: Vec<ConversationNode>,
    cache: Option<LoadedContext>,
}

impl History {
    fn new() -> Self {
        Self {
            branch: Branch {
                id: BranchId::new(),
                session_id: SessionId::new(),
                head: None,
                context_revision: 0,
            },
            nodes: Vec::new(),
            cache: None,
        }
    }

    fn append(&mut self, payload: NodePayload) -> NodeId {
        let id = NodeId::new();
        self.nodes.push(ConversationNode {
            step_ms: None,
            id,
            parent: self.branch.head,
            session_id: self.branch.session_id,
            branch_id: self.branch.id,
            created_at: self.branch.context_revision,
            payload,
        });
        self.branch.context_revision += 1;
        self.branch.head = Some(id);
        id
    }

    // Every incremental projection must exactly match projecting the
    // immutable path, including runtime-only trust and mail information.
    fn load(&mut self, delta: Option<usize>) -> &LoadedContext {
        let after = self
            .cache
            .as_ref()
            .filter(|context| context.projection.can_extend())
            .map(|context| context.cursor.clone());
        let mut reader = ContextReader::new(
            ContextRequest {
                branch_id: self.branch.id,
                max_text_bytes: usize::MAX,
                max_messages: usize::MAX,
                after,
            },
            self.branch.clone(),
        )
        .unwrap();
        let mut path = self.nodes.iter().rev();
        while reader.next_id().is_some() {
            reader.push(path.next().unwrap().clone()).unwrap();
        }
        let ContextRead::Complete(pages) = reader.finish().unwrap() else {
            panic!()
        };
        assert_eq!(pages.appended.then_some(pages.nodes.len()), delta);
        let loaded = project_pages(pages, self.cache.as_mut()).unwrap();
        assert_eq!(loaded.branch, self.branch);
        let mut expected = project_native(&self.nodes).unwrap();
        expected.system.use_request_defaults();
        assert_eq!(loaded.projection, expected);
        self.cache.insert(loaded)
    }
}

fn message(role: Role, text: &str) -> NodePayload {
    NodePayload::Message(Message::text(role, text))
}

fn tool_result(id: &str) -> NodePayload {
    let mut message = Message::text(Role::Tool, "ok");
    message.tool_call_id = Some(id.into());
    NodePayload::Message(message)
}

#[test]
fn multi_call_results_revalidate_only_the_open_group_and_preserve_the_prefix() {
    let mut history = History::new();
    history.append(message(Role::User, "start"));
    let first = history.load(None).projection.messages[0].content.as_ptr();
    history.load(Some(0));
    let mut calls = Message::text(Role::Assistant, "");
    calls.content = ["one", "two"]
        .into_iter()
        .map(|id| ContentBlock::ToolCall {
            call_id: id.into(),
            name: "read".into(),
            arguments: serde_json::json!({}),
            item: None,
        })
        .collect();
    history.append(NodePayload::Message(calls));
    history.load(Some(1));
    history.append(tool_result("one"));
    // A successful tool write updates the branch before the next reload.
    history.cache.as_mut().unwrap().branch = history.branch.clone();
    history.load(Some(1));
    history.append(tool_result("two"));
    history.append(message(Role::Assistant, "complete"));
    let loaded = history.load(Some(2));
    assert!(loaded.projection.issues.is_empty());
    assert_eq!(first, loaded.projection.messages[0].content.as_ptr());

    history.append(tool_result("orphan"));
    assert!(!history.load(Some(1)).projection.can_extend());
    history.append(message(Role::User, "new"));
    history.load(None);
}

#[test]
fn open_import_system_changes_and_edit_provenance_agree_with_full_history() {
    let mut history = History::new();
    history.append(message(Role::System, "base"));
    history.append(NodePayload::SystemPatch(SystemPatch {
        sections: vec![
            ("first".into(), Some("A".into())),
            ("second".into(), Some("B".into())),
        ],
        ..Default::default()
    }));
    assert!(history.load(None).initialized);
    let boundary = |text: String| NodePayload::CustomMessage {
        kind: IMPORT_BOUNDARY_KIND.into(),
        content: vec![ContentBlock::text(text)],
        display: true,
    };
    history.append(boundary(import_start_notice(
        ExternalAgent::Codex,
        "session",
        "unknown",
        "undated",
    )));
    assert!(history.load(Some(1)).importing);
    let imported = history.append(message(Role::User, "outside text"));
    history.load(Some(1));
    history.append(message(Role::Assistant, "foreign reply"));
    let queries = crate::executor::memory::recall_queries;
    assert!(queries(&history.load(Some(1)).projection).is_empty());
    history.append(boundary(IMPORT_END_NOTICE.into()));
    assert!(queries(&history.load(Some(1)).projection).is_empty());
    history.append(message(Role::User, "inside text"));
    let loaded = history.load(Some(1));
    assert!(!loaded.importing);
    assert_eq!(queries(&loaded.projection), ["inside text"]);
    for section in [None, Some("new".into())] {
        history.append(NodePayload::SystemPatch(SystemPatch {
            sections: vec![("first".into(), section)],
            ..Default::default()
        }));
        history.load(Some(1));
    }
    for replacement in [Some(vec![ContentBlock::text("edited")]), None] {
        history.append(NodePayload::ContextEdit {
            target: imported,
            replacement,
        });
        history.load(None);
        history.append(message(Role::User, "after edit"));
        history.load(Some(1));
    }
}

#[test]
fn checkpoints_reset_state_and_mail_is_read_only_by_a_response() {
    let mut history = History::new();
    history.append(message(Role::System, "earlier prompt"));
    assert!(history.load(None).initialized);
    let id = MailId::new();
    let mail = AgentMail {
        from: SessionId::new(),
        to: history.branch.session_id,
        id,
        kind: MailKind::Question,
        reply_to: None,
        body: "Question ".repeat(500),
        attachments: Vec::new(),
    };
    let mail_id = history.append(NodePayload::AgentMail {
        items: vec![AgentInboxItem::new(MailItem { sequence: 1, mail }, None)],
        framing: None,
        envelope: None,
    });
    assert!(history.load(Some(1)).projection.unread_mail.is_some());
    history.append(NodePayload::Compaction {
        first_kept: Some(mail_id),
        source_revision: history.branch.context_revision,
        summary: "summary".into(),
        system_checkpoint: SystemPatch::default(),
        controller_notes: Some(CheckpointNotes {
            excerpted_mail: Some(mail_id),
            ..Default::default()
        }),
    });
    assert!(!history.load(None).initialized);
    history.append(message(Role::User, "more"));
    assert!(history.load(Some(1)).projection.unread_mail.is_some());
    history.append(message(Role::Assistant, "answer"));
    assert!(history.load(Some(1)).projection.unread_mail.is_none());
    history.append(NodePayload::Compaction {
        first_kept: None,
        source_revision: history.branch.context_revision,
        summary: "new summary".into(),
        system_checkpoint: SystemPatch {
            text: Some("new prompt".into()),
            ..Default::default()
        },
        controller_notes: None,
    });
    let loaded = history.load(None);
    assert!(loaded.initialized);
    assert_eq!(loaded.projection.messages.len(), 1);
    assert!(loaded.projection.excerpted_mail.is_none());
    history.append(message(Role::User, "after checkpoint"));
    history.load(Some(1));
}

#[test]
fn branch_switch_rewind_and_fork_rebuild_the_projected_path() {
    let mut history = History::new();
    let root = history.append(message(Role::User, "shared"));
    history.append(message(Role::Assistant, "first response"));
    history.load(None);
    let original = (history.branch.clone(), history.nodes.clone());

    // Another branch may have the same revision and the same prefix.
    history.nodes.truncate(1);
    history.branch.id = BranchId::new();
    history.branch.head = Some(root);
    history.branch.context_revision = 1;
    history.append(message(Role::Assistant, "second response"));
    history.load(None);
    history.append(message(Role::User, "follow up"));
    history.load(Some(1));
    (history.branch, history.nodes) = original;
    history.load(None);

    // The projected head is no longer reachable, even though the
    // revision increased.
    history.nodes.truncate(1);
    history.branch.head = Some(root);
    history.branch.context_revision += 1;
    history.load(None);
    history.append(message(Role::Assistant, "third response"));
    history.load(Some(1));

    // A session copy gets a new identity and rechained records.
    let mut fork = History::new();
    fork.cache = history.cache.take();
    for node in history.nodes {
        fork.append(node.payload);
    }
    fork.load(None);
    fork.append(message(Role::User, "on the copy"));
    fork.load(Some(1));
}

#[test]
fn request_defaults_follow_checkpoint_tool_changes_on_incremental_and_fresh_loads() {
    use crate::{compaction::SystemKey, context::DEFAULT_SYSTEM_PROMPT};
    use quip_types::ToolDefinition;

    let mut history = History::new();
    history.append(message(Role::System, DEFAULT_SYSTEM_PROMPT));
    let checkpoint = history.load(None).projection.system.checkpoint();
    assert_eq!(checkpoint.text.as_deref(), Some(DEFAULT_SYSTEM_PROMPT));
    history.append(NodePayload::Compaction {
        first_kept: None,
        source_revision: history.branch.context_revision,
        summary: "retained state".into(),
        system_checkpoint: checkpoint.clone(),
        controller_notes: None,
    });
    let tool = ToolDefinition {
        name: "read".into(),
        description: "Read a file.".into(),
        parameters: serde_json::json!({"type": "object"}),
    };
    let mut keys = Vec::new();
    for stage in 0..3 {
        if stage == 1 {
            history.append(NodePayload::SystemPatch(SystemPatch {
                tools_added: vec![tool.clone()],
                ..SystemPatch::default()
            }));
        } else if stage == 2 {
            history.append(NodePayload::SystemPatch(SystemPatch {
                tools_removed: vec![tool.name.clone()],
                ..SystemPatch::default()
            }));
        }
        let current = &history.load((stage != 0).then_some(1)).projection.system;
        let prompt = current.prompt_text().unwrap();
        let key = SystemKey::new("fixture", current);
        let saved = current.checkpoint();
        let bytes = serde_json::to_vec(&saved).unwrap();
        if stage == 1 {
            assert_eq!(prompt, DEFAULT_SYSTEM_PROMPT);
            assert_eq!(saved.tools_added, std::slice::from_ref(&tool));
        } else {
            assert!(prompt.contains("No tools are available"));
            assert_eq!(saved, checkpoint);
        }
        history.cache = None;
        let fresh = &history.load(None).projection.system;
        assert_eq!(fresh.prompt_text().unwrap(), prompt);
        assert_eq!(SystemKey::new("fixture", fresh), key);
        assert_eq!(serde_json::to_vec(&fresh.checkpoint()).unwrap(), bytes);
        keys.push(key);
    }
    assert_ne!(keys[0], keys[1]);
    assert_eq!(keys[0], keys[2]);
}

#[test]
fn recovery_covers_only_new_results_until_the_next_user_or_final_answer() {
    for next in [Role::User, Role::Assistant] {
        let mut history = History::new();
        let retained = history.append(message(Role::User, "previous request"));
        history.append(message(Role::Assistant, "previous result"));
        history.append(NodePayload::Compaction {
            first_kept: Some(retained),
            source_revision: history.branch.context_revision,
            summary: "handoff".into(),
            system_checkpoint: SystemPatch::default(),
            controller_notes: None,
        });
        let resumed = history.load(None);
        assert_eq!(resumed.recovery_start, Some(3));
        history.append(NodePayload::SystemPatch(SystemPatch::default()));
        assert_eq!(history.load(Some(1)).recovery_start, Some(3));
        history.cache = None;
        assert_eq!(history.load(None).recovery_start, Some(3));
        history.append(message(next, "later"));
        assert_eq!(history.load(Some(1)).recovery_start, None);
        history.cache = None;
        assert_eq!(history.load(None).recovery_start, None);
    }
}

#[test]
fn a_second_checkpoint_keeps_the_write_result_but_resets_its_recovery_count() {
    fn hint(loaded: &LoadedContext, receipts: &recovery::Receipts) -> String {
        let start = loaded.recovery_start.unwrap();
        let mut text = String::new();
        receipts.append_hint(&mut text, &loaded.projection.selected_node_ids[start..]);
        text
    }

    let mut history = History::new();
    history.append(message(Role::User, "Write the plan and update the notes."));
    let run_id = RunId::new();
    let mut receipts = recovery::Receipts::default();
    let mut retained: Option<(NodeId, NodeId)> = None;
    for (id, path, expected) in [
        ("plan", "PLAN.md", "MEMORY.md=0, other files=1"),
        ("note", "MEMORY.md", "MEMORY.md=1, other files=0"),
    ] {
        history.append(NodePayload::Compaction {
            first_kept: retained.map(|(call, _)| call),
            source_revision: history.branch.context_revision,
            summary: "Continue the work.".into(),
            system_checkpoint: SystemPatch::default(),
            controller_notes: None,
        });
        let loaded = history.load(None);
        if let Some((_, result)) = retained {
            // The same run still has the receipt and the retained tool result.
            assert!(loaded.projection.selected_node_ids.contains(&result));
        }
        assert!(hint(loaded, &receipts).contains("MEMORY.md=0, other files=0"));

        let arguments = serde_json::json!({"path":path,"content":"done"});
        let mut call = Message::text(Role::Assistant, "");
        call.content = vec![ContentBlock::ToolCall {
            call_id: id.into(),
            name: "write".into(),
            arguments: arguments.clone(),
            item: None,
        }];
        let call = history.append(NodePayload::Message(call));
        let result = history.append(tool_result(id));
        retained = Some((call, result));
        receipts.observe(&ToolInvocation {
            id: ToolInvocationId::new(),
            run_id,
            session_id: history.branch.session_id,
            call_id: id.into(),
            name: "write".into(),
            arguments,
            effect: EffectKind::Mutating,
            state: ToolState::Settled,
            process: None,
            outcome: Some(ToolOutcome {
                content: vec![ContentBlock::text("ok")],
                is_error: false,
                structured_content: serde_json::json!({
                    "artifact_version": {"path": path, "content_changed": true}
                }),
            }),
            result_node_id: Some(result),
        });

        let incremental = hint(history.load(Some(2)), &receipts);
        assert!(incremental.contains(expected), "{incremental}");
        history.cache = None;
        assert_eq!(hint(history.load(None), &receipts), incremental);
    }
}
