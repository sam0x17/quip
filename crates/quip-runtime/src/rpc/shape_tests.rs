use super::*;
use quip_types::{
    AttemptFailure, BranchId, ContentBlock, ConversationNode, ImportedMetadata, Message, NodeId,
    NodePayload, ReasoningLevel, Role, RunId, SessionId, SystemPatch, TextBlobKind, TokenUsage,
    ToolDefinition, UserShellResult,
};
use serde_json::json;

fn blob(sha: &str, bytes: u64, media_type: &str) -> BlobRef {
    BlobRef {
        sha256: sha.into(),
        byte_length: bytes,
        media_type: media_type.into(),
    }
}

fn models() -> Vec<ChatModel> {
    vec![ChatModel {
        id: "qwen".into(),
        name: "Qwen".into(),
        provider: "oMLX".into(),
        thinking_levels: vec![
            ReasoningLevel::Off,
            ReasoningLevel::Low,
            ReasoningLevel::High,
        ],
        context_tokens: 65_536,
        output_tokens: 4096,
        images: true,
        context: None,
        display_id: None,
        external: None,
        local: None,
    }]
}

fn node(payload: NodePayload) -> ConversationNode {
    ConversationNode {
        step_ms: None,
        id: "11111111-1111-4111-8111-111111111111".parse().unwrap(),
        session_id: SessionId::new(),
        branch_id: BranchId::new(),
        parent: Some("22222222-2222-4222-8222-222222222222".parse().unwrap()),
        payload,
        created_at: 1_733_234_400_000,
    }
}

fn base(kind: &str) -> serde_json::Map<String, Value> {
    let Value::Object(map) = json!({
        "type": kind,
        "id": "11111111-1111-4111-8111-111111111111",
        "parentId": "22222222-2222-4222-8222-222222222222",
        "timestamp": "2024-12-03T14:00:00.000Z",
    }) else {
        unreachable!()
    };
    map
}

fn with(kind: &str, fields: Value) -> Value {
    let mut entry = base(kind);
    entry.extend(fields.as_object().unwrap().clone());
    entry.into()
}

fn zero_cost() -> Value {
    json!({"input": 0, "output": 0, "cacheRead": 0, "cacheWrite": 0, "total": 0})
}

#[test]
fn models_have_zero_costs_and_no_endpoint() {
    let models = models();
    assert_eq!(
        model(&models[0]),
        json!({
            "id": "qwen", "name": "Qwen", "api": "openai-completions", "provider": "oMLX",
            "reasoning": true, "input": ["text", "image"], "contextWindow": 65_536,
            "maxTokens": 4096, "cost": {"input": 0, "output": 0, "cacheRead": 0, "cacheWrite": 0},
        })
    );
    let plain = ChatModel {
        thinking_levels: vec![ReasoningLevel::Off],
        images: false,
        ..models[0].clone()
    };
    assert_eq!(model(&plain)["reasoning"], false);
    assert_eq!(model(&plain)["input"], json!(["text"]));
    assert_eq!(thinking_levels(Some(&models[0])), ["off", "low", "high"]);
    assert_eq!(thinking_levels(Some(&ChatModel::default())), ["off"]);
    assert_eq!(thinking_levels(None), ["off"]);
}

#[test]
fn usage_splits_the_prompt_count_into_uncached_and_cached_buckets() {
    let tokens = TokenUsage {
        input: 1000,
        output: 50,
        cache_read: 600,
        cache_write: 100,
        generation: None,
    };
    assert_eq!(
        usage(&tokens, false),
        json!({"input": 300, "output": 50, "cacheRead": 600, "cacheWrite": 100,
               "totalTokens": 1050, "cost": zero_cost()})
    );
    assert_eq!(
        self::tokens(&tokens),
        json!({"input": 300, "output": 50, "cacheRead": 600, "cacheWrite": 100, "total": 1050})
    );
    let external = TokenUsage {
        input: 14,
        output: 41,
        cache_read: 4096,
        cache_write: 322,
        generation: None,
    };
    let reply = usage(&external, true);
    assert_eq!(reply["input"], 14);
    assert_eq!(reply["totalTokens"], 4473);
    assert_eq!(
        self::tokens(&TokenUsage {
            input: 4432,
            ..external.clone()
        })["input"],
        14
    );
    assert_eq!(
        usage(
            &TokenUsage {
                input: u64::MAX,
                ..external
            },
            true
        )["totalTokens"],
        u64::MAX
    );
    // A stream cut short may report its cache before its prompt total.
    let early = TokenUsage {
        input: 0,
        output: 0,
        cache_read: 40,
        cache_write: 0,
        generation: None,
    };
    assert_eq!(usage(&early, false)["input"], 0);
    assert_eq!(usage(&early, false)["totalTokens"], 40);
}

#[test]
fn entry_times_are_utc_with_milliseconds() {
    for (ms, text) in [
        (0, "1970-01-01T00:00:00.000Z"),
        (1_733_234_400_000, "2024-12-03T14:00:00.000Z"),
        (1_709_208_000_123, "2024-02-29T12:00:00.123Z"),
        (951_782_400_999, "2000-02-29T00:00:00.999Z"),
        (4_102_444_800_000, "2100-01-01T00:00:00.000Z"),
    ] {
        assert_eq!(iso_time(ms), text);
    }
}

#[test]
fn user_messages_show_images_inline_or_as_references() {
    let image = blob("aa", 3, "image/png");
    let message = Message {
        role: Role::User,
        content: vec![
            ContentBlock::text("Look"),
            ContentBlock::Image {
                source: image.clone(),
            },
        ],
        tool_call_id: None,
        model: None,
        usage: None,
    };
    let models = models();
    let references = Bodies::references();
    assert_eq!(
        Shaper::new(&models, &references).message(&message, 7),
        json!({"role": "user", "timestamp": 7, "content": [
            {"type": "text", "text": "Look"},
            {"type": "image", "mimeType": "image/png",
             "blob": {"sha256": "aa", "bytes": 3, "mimeType": "image/png"}},
        ]})
    );
    let inline = Bodies::inline([("aa".to_owned(), vec![1, 2, 3])].into());
    assert_eq!(
        Shaper::new(&models, &inline).message(&message, 7)["content"][1],
        json!({"type": "image", "data": "AQID", "mimeType": "image/png"})
    );
}

#[test]
fn stored_text_is_inline_or_a_preview_with_its_reference() {
    let text = blob("bb", 5, "text/plain");
    let thinking = blob("cc", 6, "text/plain");
    let message = Message {
        role: Role::Assistant,
        content: vec![
            ContentBlock::TextBlob {
                source: thinking.clone(),
                preview: "deep…".into(),
                kind: TextBlobKind::Thinking,
                item: None,
                seal: None,
            },
            ContentBlock::TextBlob {
                source: text.clone(),
                preview: "hel…".into(),
                kind: TextBlobKind::Text,
                item: None,
                seal: None,
            },
        ],
        tool_call_id: None,
        model: Some("qwen".into()),
        usage: None,
    };
    let models = models();
    let references = Bodies::references();
    let shaped = Shaper::new(&models, &references).message(&message, 1);
    assert_eq!(
        shaped["content"],
        json!([
            {"type": "thinking", "thinking": "deep…",
             "blob": {"sha256": "cc", "bytes": 6, "mimeType": "text/plain"}},
            {"type": "text", "text": "hel…",
             "blob": {"sha256": "bb", "bytes": 5, "mimeType": "text/plain"}},
        ])
    );
    let inline = Bodies::inline(
        [
            ("bb".to_owned(), b"hello".to_vec()),
            ("cc".to_owned(), b"deeply".to_vec()),
        ]
        .into(),
    );
    let shaped = Shaper::new(&models, &inline).message(&message, 1);
    assert_eq!(
        shaped["content"],
        json!([{"type": "thinking", "thinking": "deeply"}, {"type": "text", "text": "hello"}])
    );
}

#[test]
fn assistant_messages_name_the_models_provider_and_their_stop_reason() {
    let models = models();
    let bodies = Bodies::references();
    let mut shaper = Shaper::new(&models, &bodies);
    let calls = Message {
        role: Role::Assistant,
        content: vec![
            ContentBlock::Thinking {
                text: "plan".into(),
                seal: None,
            },
            ContentBlock::ToolCall {
                call_id: "call-1".into(),
                name: "read".into(),
                arguments: json!({"path": "a.txt"}),
                item: None,
            },
        ],
        tool_call_id: None,
        model: Some("qwen".into()),
        usage: Some(TokenUsage {
            input: 10,
            output: 2,
            cache_read: 0,
            cache_write: 0,
            generation: None,
        }),
    };
    assert_eq!(
        shaper.message(&calls, 5),
        json!({
            "role": "assistant",
            "content": [
                {"type": "thinking", "thinking": "plan"},
                {"type": "toolCall", "id": "call-1", "name": "read", "arguments": {"path": "a.txt"}},
            ],
            "api": "openai-completions", "provider": "oMLX", "model": "qwen",
            "usage": {"input": 10, "output": 2, "cacheRead": 0, "cacheWrite": 0,
                      "totalTokens": 12, "cost": zero_cost()},
            "stopReason": "toolUse", "timestamp": 5,
        })
    );
    // Tool results take the name of the call they answer, and drop Quip's
    // error line in favor of the upstream flag, in either of its forms.
    for marker in ["Tool reported an error:\n", "Tool reported an error:"] {
        let result = Message {
            role: Role::Tool,
            content: vec![ContentBlock::text(marker), ContentBlock::text("missing")],
            tool_call_id: Some("call-1".into()),
            model: None,
            usage: None,
        };
        assert_eq!(
            shaper.message(&result, 6),
            json!({"role": "toolResult", "toolCallId": "call-1", "toolName": "read",
                   "content": [{"type": "text", "text": "missing"}], "isError": true,
                   "timestamp": 6})
        );
    }
    // A chat imported from Claude Code starts the result's text with the
    // marker.
    let imported = Message {
        role: Role::Tool,
        content: vec![
            ContentBlock::text("Tool reported an error:\nNo such file\n"),
            ContentBlock::text("more"),
        ],
        tool_call_id: Some("call-1".into()),
        model: None,
        usage: None,
    };
    let shaped = shaper.message(&imported, 6);
    assert_eq!(shaped["isError"], true);
    assert_eq!(
        shaped["content"],
        json!([{"type": "text", "text": "No such file\n"}, {"type": "text", "text": "more"}])
    );
    let success = Message {
        role: Role::Tool,
        content: vec![ContentBlock::text("fine")],
        tool_call_id: Some("call-2".into()),
        model: None,
        usage: None,
    };
    let shaped = shaper.message(&success, 6);
    assert_eq!(shaped["isError"], false);
    assert_eq!(shaped["toolName"], "", "a call this page did not show");
    assert_eq!(shaped["content"], json!([{"type": "text", "text": "fine"}]));
    let reply = Message {
        model: Some("retired".into()),
        ..Message::text(Role::Assistant, "Done.")
    };
    let shaped = shaper.message(&reply, 8);
    assert_eq!(shaped["stopReason"], "stop");
    assert_eq!(shaped["provider"], "quip");
    assert_eq!(shaped["usage"]["totalTokens"], 0);
}

#[test]
fn resources_and_skills_show_their_text_and_reference() {
    let models = models();
    let source = blob("dd", 4, "text/markdown");
    let blocks = [
        ContentBlock::Resource {
            source: blob("ee", 9, "text/plain"),
            description: "Full tool output".into(),
        },
        ContentBlock::Skill {
            name: "review".into(),
            source_path: "/skills/review/SKILL.md".into(),
            source: source.clone(),
        },
    ];
    let message = Message {
        role: Role::Tool,
        content: blocks.to_vec(),
        tool_call_id: Some("c".into()),
        model: None,
        usage: None,
    };
    let references = Bodies::references();
    let shaped = Shaper::new(&models, &references).message(&message, 0);
    assert_eq!(
        shaped["content"],
        json!([
            {"type": "text", "text": "Full tool output",
             "blob": {"sha256": "ee", "bytes": 9, "mimeType": "text/plain"}},
            {"type": "text", "text": "Loaded skill: review\nSource: /skills/review/SKILL.md\nRevision: dd\n\n",
             "blob": {"sha256": "dd", "bytes": 4, "mimeType": "text/markdown"}},
        ])
    );
    let inline = Bodies::inline([("dd".to_owned(), b"Body".to_vec())].into());
    let shaped = Shaper::new(&models, &inline).message(&message, 0);
    assert_eq!(
        shaped["content"][1],
        json!({"type": "text", "text": "Loaded skill: review\nSource: /skills/review/SKILL.md\nRevision: dd\n\nBody"})
    );
    assert_eq!(inline_blobs(&blocks[0]), None);
    assert_eq!(inline_blobs(&blocks[1]), Some(&source));
}

#[test]
fn message_nodes_are_message_entries_with_ids_parents_and_iso_times() {
    let models = models();
    let bodies = Bodies::references();
    let mut shaper = Shaper::new(&models, &bodies);
    let entry = shaper.entry(&node(NodePayload::Message(Message::text(Role::User, "Hi"))));
    assert_eq!(
        entry,
        with(
            "message",
            json!({"message": {
                "role": "user", "content": [{"type": "text", "text": "Hi"}],
                "timestamp": 1_733_234_400_000_u64,
            }})
        )
    );
    let root = ConversationNode {
        step_ms: None,
        parent: None,
        ..node(NodePayload::Message(Message::text(Role::User, "Hi")))
    };
    assert_eq!(shaper.entry(&root)["parentId"], Value::Null);
}

#[test]
fn interrupted_replies_are_aborted_or_failed_assistant_messages() {
    let models = models();
    let bodies = Bodies::references();
    let mut shaper = Shaper::new(&models, &bodies);
    let interrupted = |failure| {
        node(NodePayload::InterruptedAssistant {
            run_id: RunId::new(),
            content: vec![ContentBlock::text("Partial")],
            model: Some("qwen".into()),
            usage: None,
            reason: "paused by the user".into(),
            partial_response: Value::Null,
            failure,
        })
    };
    let aborted = shaper.entry(&interrupted(None));
    assert_eq!(aborted["type"], "message");
    assert_eq!(aborted["message"]["role"], "assistant");
    assert_eq!(aborted["message"]["stopReason"], "aborted");
    assert_eq!(aborted["message"]["errorMessage"], "paused by the user");
    assert_eq!(
        aborted["message"]["content"],
        json!([{"type": "text", "text": "Partial"}])
    );
    let failed = shaper.entry(&interrupted(Some(AttemptFailure {
        message: "HTTP 500".into(),
        cause: None,
        retry_attempt: None,
        provider_code: None,
        status: None,
    })));
    assert_eq!(failed["message"]["stopReason"], "error");
    assert_eq!(failed["message"]["errorMessage"], "HTTP 500");
}

#[test]
fn shell_system_and_context_records_have_their_entry_shapes() {
    let models = models();
    let bodies = Bodies::references();
    let mut shaper = Shaper::new(&models, &bodies);
    let shell = |exclude| {
        node(NodePayload::UserShell(UserShellResult {
            command: "ls".into(),
            output: "a\n".into(),
            exit_code: Some(0),
            cancelled: false,
            exclude_from_context: exclude,
            truncated: false,
        }))
    };
    assert_eq!(
        shaper.entry(&shell(false)),
        with(
            "message",
            json!({"message": {
                "role": "bashExecution", "command": "ls", "output": "a\n", "exitCode": 0,
                "cancelled": false, "truncated": false, "timestamp": 1_733_234_400_000_u64,
            }})
        )
    );
    assert_eq!(
        shaper.entry(&shell(true))["message"]["excludeFromContext"],
        true
    );

    let patch = SystemPatch {
        sections: vec![
            ("tools".into(), Some("<tools/>".into())),
            ("old".into(), None),
        ],
        text: None,
        tools_added: vec![ToolDefinition {
            name: "read".into(),
            description: "Read a file".into(),
            parameters: json!({"type": "object"}),
        }],
        tools_removed: vec!["write".into()],
    };
    assert_eq!(
        shaper.entry(&node(NodePayload::SystemPatch(patch.clone()))),
        with(
            "message",
            json!({"message": {
                "role": "system", "content": "",
                "sections": {"tools": "<tools/>", "old": null},
                "toolsAdded": [{"name": "read", "description": "Read a file",
                                "parameters": {"type": "object"}}],
                "toolsRemoved": [{"name": "write"}],
                "timestamp": 1_733_234_400_000_u64,
            }})
        )
    );

    let target: NodeId = "33333333-3333-4333-8333-333333333333".parse().unwrap();
    assert_eq!(
        shaper.entry(&node(NodePayload::ContextEdit {
            target,
            replacement: None
        })),
        with(
            "context_edit",
            json!({"targetId": target.to_string(), "replacement": null})
        )
    );
    assert_eq!(
        shaper.entry(&node(NodePayload::ContextEdit {
            target,
            replacement: Some(vec![ContentBlock::text("short")]),
        }))["replacement"],
        json!([{"type": "text", "text": "short"}])
    );

    let compaction = |first_kept| {
        node(NodePayload::Compaction {
            summary: "So far".into(),
            first_kept,
            source_revision: 4,
            system_checkpoint: SystemPatch {
                text: Some("You are Quip.".into()),
                ..SystemPatch::default()
            },
            controller_notes: Some(CheckpointNotes {
                observer_edit: None,
                user_turns: Vec::new(),
                recent_tools: None,
                pending_replies: String::new(),
                reply_due: None,
                text: "Owed: an answer".into(),
                excerpted_mail: None,
            }),
        })
    };
    assert_eq!(
        shaper.entry(&compaction(Some(target))),
        with(
            "compaction",
            json!({
                "summary": "So far", "firstKeptEntryId": target.to_string(), "tokensBefore": null,
                "systemMessage": {"role": "system", "content": "You are Quip.",
                                  "timestamp": 1_733_234_400_000_u64},
                "details": {"controllerNotes": "Owed: an answer"},
            })
        )
    );
    // A compaction that keeps nothing names itself, as the upstream does.
    assert_eq!(
        shaper.entry(&compaction(None))["firstKeptEntryId"],
        "11111111-1111-4111-8111-111111111111"
    );

    assert_eq!(
        shaper.entry(&node(NodePayload::BranchSummary {
            from: target,
            summary: "Tried A".into()
        })),
        with(
            "branch_summary",
            json!({"fromId": target.to_string(), "summary": "Tried A"})
        )
    );
    assert_eq!(
        shaper.entry(&node(NodePayload::CustomMessage {
            kind: "note".into(),
            content: vec![ContentBlock::text("Remember")],
            display: true,
        })),
        with(
            "custom_message",
            json!({"customType": "note",
            "content": [{"type": "text", "text": "Remember"}], "display": true})
        )
    );
}

#[test]
fn records_without_an_entry_type_are_quip_custom_entries() {
    let models = models();
    let bodies = Bodies::references();
    let mut shaper = Shaper::new(&models, &bodies);
    let mail = shaper.entry(&node(NodePayload::AgentMail {
        items: Vec::new(),
        framing: Some("Answer this".into()),
        envelope: None,
    }));
    assert_eq!(
        mail,
        with(
            "custom",
            json!({"customType": "quip.agent_mail",
                              "data": {"items": [], "framing": "Answer this"}})
        )
    );
    assert_eq!(
        shaper.entry(&node(NodePayload::ImportedOpaque {
            source_format: "legacy".into(),
            original: json!({"type": "mystery"}),
        })),
        with(
            "custom",
            json!({"customType": "quip.imported",
            "data": {"sourceFormat": "legacy", "original": {"type": "mystery"}}})
        )
    );
    let target: NodeId = "33333333-3333-4333-8333-333333333333".parse().unwrap();
    for (metadata, expected) in [
        (
            ImportedMetadata::Model {
                provider: "anthropic".into(),
                model: "claude".into(),
            },
            with(
                "model_change",
                json!({"provider": "anthropic", "modelId": "claude"}),
            ),
        ),
        (
            ImportedMetadata::Reasoning {
                level: "high".into(),
            },
            with("thinking_level_change", json!({"thinkingLevel": "high"})),
        ),
        (
            ImportedMetadata::Name {
                name: Some("Work".into()),
            },
            with("session_info", json!({"name": "Work"})),
        ),
        (
            ImportedMetadata::Label {
                target,
                label: Some("checkpoint".into()),
            },
            with(
                "label",
                json!({"targetId": target.to_string(), "label": "checkpoint"}),
            ),
        ),
        (
            ImportedMetadata::Usage(TokenUsage::default()),
            with(
                "usage",
                json!({"kind": "imported", "usage": usage(&TokenUsage::default(), true)}),
            ),
        ),
        (
            ImportedMetadata::Custom {
                kind: "example.virtual-model-state".into(),
            },
            with(
                "custom",
                json!({"customType": "example.virtual-model-state"}),
            ),
        ),
        (
            ImportedMetadata::ExcludedShell,
            with("custom", json!({"customType": "quip.excluded_shell"})),
        ),
        (
            ImportedMetadata::EmptyBranchSummary,
            with("custom", json!({"customType": "quip.empty_branch_summary"})),
        ),
    ] {
        assert_eq!(
            shaper.entry(&node(NodePayload::ImportedMetadata(metadata))),
            expected
        );
    }
}

/// External mail (gent-host) keeps its origin and sender in the
/// `quip.agent_mail` entry, so JSONL readers never take it for the user.
#[test]
fn external_mail_entries_name_their_sender() {
    use quip_types::{
        AgentInboxItem, AgentMail, AgentMailContext, AgentMailOrigin, ExternalMail, MailId,
        MailItem, MailKind,
    };
    let models = models();
    let bodies = Bodies::references();
    let mut shaper = Shaper::new(&models, &bodies);
    let chat: SessionId = "44444444-4444-4444-8444-444444444444".parse().unwrap();
    let id: MailId = "55555555-5555-4555-8555-555555555555".parse().unwrap();
    let message = "66666666-6666-4666-8666-666666666666";
    let mut context = AgentMailContext::new(id, id, AgentMailOrigin::External);
    context.external = Some(ExternalMail {
        label: "gent:alice".into(),
        message_id: message.parse().unwrap(),
        expects_reply: true,
    });
    let entry = shaper.entry(&node(NodePayload::AgentMail {
        items: vec![AgentInboxItem::new(
            MailItem {
                sequence: 1,
                mail: AgentMail {
                    id,
                    from: chat,
                    to: chat,
                    reply_to: None,
                    kind: MailKind::Update,
                    body: "Deployed.".into(),
                    attachments: Vec::new(),
                },
            },
            Some(context),
        )],
        framing: None,
        envelope: None,
    }));
    assert_eq!(entry["type"], "custom");
    assert_eq!(entry["customType"], "quip.agent_mail");
    let item = &entry["data"]["items"][0];
    assert_eq!(item["item"]["mail"]["body"], "Deployed.");
    assert_eq!(item["context"]["origin"], "external");
    assert_eq!(
        item["context"]["external"],
        json!({"label": "gent:alice", "message_id": message, "expects_reply": true})
    );
}

#[test]
fn a_blob_section_is_its_text_inline_or_its_reference() {
    let rules = blob("bb", 5, quip_types::SECTION_MEDIA_TYPE);
    let patch = SystemPatch {
        sections: vec![(
            "custom_prompt".into(),
            Some(SectionText::Blob {
                blob: rules.clone(),
            }),
        )],
        ..SystemPatch::default()
    };
    let checkpoint = NodePayload::Compaction {
        summary: "s".into(),
        first_kept: None,
        source_revision: 1,
        system_checkpoint: patch.clone(),
        controller_notes: None,
    };
    for payload in [NodePayload::SystemPatch(patch.clone()), checkpoint] {
        assert_eq!(section_blobs(&payload).collect::<Vec<_>>(), [&rules]);
    }
    let models = models();
    let references = Bodies::references();
    let mut shaper = Shaper::new(&models, &references);
    assert_eq!(
        shaper.entry(&node(NodePayload::SystemPatch(patch.clone())))["message"]["sections"],
        json!({"custom_prompt": {"blob": {
            "sha256": "bb", "bytes": 5, "mimeType": "text/plain; charset=utf-8"
        }}})
    );
    let inline = Bodies::inline([("bb".to_owned(), b"rules".to_vec())].into());
    let mut shaper = Shaper::new(&models, &inline);
    assert_eq!(
        shaper.entry(&node(NodePayload::SystemPatch(patch)))["message"]["sections"],
        json!({"custom_prompt": "rules"})
    );
}

#[test]
fn node_blocks_cover_every_payload_with_content() {
    let text = vec![ContentBlock::text("x")];
    assert_eq!(
        node_blocks(&NodePayload::Message(Message::text(Role::User, "x"))),
        &text[..]
    );
    assert_eq!(
        node_blocks(&NodePayload::CustomMessage {
            kind: "k".into(),
            content: text.clone(),
            display: false
        }),
        &text[..]
    );
    assert!(
        node_blocks(&NodePayload::BranchSummary {
            from: NodeId::new(),
            summary: "s".into()
        })
        .is_empty()
    );
}
