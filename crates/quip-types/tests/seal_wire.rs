use quip_types::*;
use serde::Deserialize;
use serde_json::{Value, json};

fn anthropic_seal() -> ReasoningSeal {
    ReasoningSeal {
        family: SealFamily::Anthropic,
        model: "claude-opus-5-5".into(),
        endpoint: "3f9c0a61d2b84e07".into(),
        kind: SealKind::Signature,
        payload: "SIG-SYNTHETIC-2".into(),
        item_id: None,
        summary: Vec::new(),
    }
}

fn openai_seal() -> ReasoningSeal {
    ReasoningSeal {
        family: SealFamily::OpenAiResponses,
        model: "gpt-5.5".into(),
        endpoint: "0d1e2f3a4b5c6d7e".into(),
        kind: SealKind::Encrypted,
        payload: "gAAAA-SYNTHETIC".into(),
        item_id: Some("rs_synthetic".into()),
        summary: vec!["First part.".into(), "Second part.".into()],
    }
}

fn blob() -> BlobRef {
    BlobRef {
        sha256: "a".repeat(64),
        byte_length: 20_000,
        media_type: "text/plain".into(),
    }
}

/// Messages as an earlier build stored them, before seals existed.
const STORED: &[&str] = &[
    r#"{"role":"assistant","content":[{"type":"thinking","text":"plan"},{"type":"text","text":"answer"}],"model":"local-qwen4","usage":{"input":1,"output":2,"cache_read":0,"cache_write":0}}"#,
    r#"{"role":"assistant","content":[{"type":"text_blob","source":{"sha256":"aa","byte_length":20000,"media_type":"text/plain"},"preview":"long","kind":"thinking"}]}"#,
];

#[test]
fn an_absent_seal_leaves_stored_json_unchanged() {
    for stored in STORED {
        let message: Message = serde_json::from_str(stored).unwrap();
        assert!(message.content.iter().all(|block| block.seal().is_none()));
        assert_eq!(&serde_json::to_string(&message).unwrap(), stored);
    }
    assert_eq!(
        serde_json::to_value(ContentBlock::thinking("plan")).unwrap(),
        json!({"type": "thinking", "text": "plan"})
    );
}

#[test]
fn sealed_blocks_round_trip_in_the_documented_shape() {
    let thinking = ContentBlock::Thinking {
        text: "The parser module is re-exported.".into(),
        seal: Some(Box::new(anthropic_seal())),
    };
    let encoded = serde_json::to_value(&thinking).unwrap();
    assert_eq!(
        encoded,
        json!({
            "type": "thinking",
            "text": "The parser module is re-exported.",
            "seal": {
                "family": "anthropic",
                "model": "claude-opus-5-5",
                "endpoint": "3f9c0a61d2b84e07",
                "kind": "signature",
                "payload": "SIG-SYNTHETIC-2",
            },
        })
    );
    assert_eq!(
        serde_json::from_value::<ContentBlock>(encoded).unwrap(),
        thinking
    );

    let blob = ContentBlock::TextBlob {
        source: blob(),
        preview: "First part.".into(),
        kind: TextBlobKind::Thinking,
        seal: Some(Box::new(openai_seal())),
        item: None,
    };
    let encoded = serde_json::to_value(&blob).unwrap();
    assert_eq!(
        encoded["seal"],
        json!({
            "family": "openai_responses",
            "model": "gpt-5.5",
            "endpoint": "0d1e2f3a4b5c6d7e",
            "kind": "encrypted",
            "payload": "gAAAA-SYNTHETIC",
            "item_id": "rs_synthetic",
            "summary": ["First part.", "Second part."],
        })
    );
    assert_eq!(
        serde_json::from_value::<ContentBlock>(encoded).unwrap(),
        blob
    );

    let redacted = ContentBlock::Thinking {
        text: String::new(),
        seal: Some(Box::new(ReasoningSeal {
            kind: SealKind::Redacted,
            ..anthropic_seal()
        })),
    };
    let encoded = serde_json::to_value(&redacted).unwrap();
    assert_eq!(encoded["seal"]["kind"], "redacted");
    assert_eq!(
        serde_json::from_value::<ContentBlock>(encoded).unwrap(),
        redacted
    );
}

/// `ContentBlock` and `Message` exactly as `b011c61` defined them, before
/// seals. An older Quip reads a newer journal with these types.
#[derive(Debug, PartialEq, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum OlderContentBlock {
    Text {
        text: String,
    },
    TextBlob {
        source: BlobRef,
        preview: String,
        kind: TextBlobKind,
    },
    Thinking {
        text: String,
    },
    Image {
        source: BlobRef,
    },
    ToolCall {
        call_id: String,
        name: String,
        arguments: Value,
    },
    Resource {
        source: BlobRef,
        description: String,
    },
    Skill {
        name: String,
        source_path: String,
        source: BlobRef,
    },
}

#[derive(Debug, Deserialize)]
struct OlderMessage {
    content: Vec<OlderContentBlock>,
    #[serde(default)]
    model: Option<String>,
}

#[test]
fn an_older_reader_loads_sealed_messages_without_their_seals() {
    let message = Message {
        role: Role::Assistant,
        content: vec![
            ContentBlock::Thinking {
                text: "plan".into(),
                seal: Some(Box::new(anthropic_seal())),
            },
            ContentBlock::TextBlob {
                source: blob(),
                preview: "First part.".into(),
                kind: TextBlobKind::Thinking,
                seal: Some(Box::new(openai_seal())),
                item: None,
            },
            ContentBlock::text("answer"),
        ],
        tool_call_id: None,
        model: Some("claude/claude-opus-5-5".into()),
        usage: None,
    };
    let stored = serde_json::to_string(&NodePayload::Message(message)).unwrap();
    #[derive(Deserialize)]
    #[serde(tag = "type", content = "data", rename_all = "snake_case")]
    enum OlderPayload {
        Message(OlderMessage),
    }
    let OlderPayload::Message(older) = serde_json::from_str(&stored).unwrap();
    assert_eq!(older.model.as_deref(), Some("claude/claude-opus-5-5"));
    assert_eq!(
        older.content,
        [
            OlderContentBlock::Thinking {
                text: "plan".into()
            },
            OlderContentBlock::TextBlob {
                source: blob(),
                preview: "First part.".into(),
                kind: TextBlobKind::Thinking,
            },
            OlderContentBlock::Text {
                text: "answer".into()
            },
        ]
    );
}

#[test]
fn a_seal_this_build_cannot_read_loads_as_an_unreadable_seal() {
    let seal = serde_json::to_value(anthropic_seal()).unwrap();
    let mut unknown_family = seal.clone();
    unknown_family["family"] = json!("gemini");
    let mut unknown_kind = seal.clone();
    unknown_kind["kind"] = json!("hologram");
    let mut missing_payload = seal.clone();
    missing_payload.as_object_mut().unwrap().remove("payload");
    let mut marked_unknown = seal.clone();
    marked_unknown["kind"] = json!("unknown");
    let mut newer_field = seal;
    newer_field["binding"] = json!({"prefix": "sha256"});
    let unreadable = Some(ReasoningSeal::unreadable());
    for (seal, expected) in [
        (unknown_family, unreadable.clone()),
        (unknown_kind, unreadable.clone()),
        (missing_payload, unreadable.clone()),
        (marked_unknown, unreadable.clone()),
        (json!("SIG"), unreadable.clone()),
        (json!(null), None),
        (newer_field, Some(anthropic_seal())),
    ] {
        for block in [
            json!({"type": "thinking", "text": "kept", "seal": seal.clone()}),
            json!({"type": "text_blob", "source": blob(), "preview": "kept",
                   "kind": "thinking", "seal": seal.clone()}),
        ] {
            let block: ContentBlock = serde_json::from_value(block).unwrap();
            assert_eq!(block.seal().cloned(), expected, "{seal}");
            match block {
                ContentBlock::Thinking { text, .. } => assert_eq!(text, "kept"),
                ContentBlock::TextBlob { preview, .. } => assert_eq!(preview, "kept"),
                other => panic!("unexpected block {other:?}"),
            }
        }
    }
    let marker = ReasoningSeal::unreadable();
    assert!(!marker.is_readable() && anthropic_seal().is_readable());
    // The marker keeps nothing of the seal it replaced, and reads back as
    // itself, so a rewritten record stays sealed and unreadable.
    let block = ContentBlock::Thinking {
        text: "kept".into(),
        seal: Some(Box::new(marker)),
    };
    let encoded = serde_json::to_value(&block).unwrap();
    assert_eq!(
        encoded["seal"],
        json!({"family": "unknown", "model": "", "endpoint": "", "kind": "unknown", "payload": ""})
    );
    assert_eq!(
        serde_json::from_value::<ContentBlock>(encoded).unwrap(),
        block
    );
}

#[test]
fn debug_output_shows_only_the_start_of_a_payload() {
    let seal = ReasoningSeal {
        payload: format!("PAYLOAD-START-{}", "secret-tail-".repeat(8)),
        ..anthropic_seal()
    };
    let shown = format!("{seal:?}");
    assert!(shown.contains("PAYLOAD-START-se…"), "{shown}");
    assert!(!shown.contains("secret-tail-secret"));
    let short = format!("{:?}", anthropic_seal());
    assert!(short.contains("\"SIG-SYNTHETIC-2\""), "{short}");
    let block = format!(
        "{:?}",
        ContentBlock::Thinking {
            text: "plan".into(),
            seal: Some(Box::new(seal)),
        }
    );
    assert!(!block.contains("secret-tail-secret"));
}

fn tag(id: &str, phase: Option<&str>) -> Option<Box<ItemTag>> {
    ItemTag {
        id: Some(id.into()),
        phase: phase.map(str::to_owned),
        replay: None,
    }
    .boxed()
}

#[test]
fn item_tags_round_trip_in_the_documented_shape_and_stay_out_when_absent() {
    let blocks = vec![
        ContentBlock::Text {
            text: "I'll read it.".into(),
            item: tag("msg_1", Some("commentary")),
        },
        ContentBlock::ToolCall {
            call_id: "call_1".into(),
            name: "read".into(),
            arguments: json!({"path": "src/lib.rs"}),
            item: tag("fc_1", None),
        },
        ContentBlock::TextBlob {
            source: blob(),
            preview: "It exports".into(),
            kind: TextBlobKind::Text,
            seal: None,
            item: tag("msg_2", Some("final_answer")),
        },
    ];
    let encoded = serde_json::to_value(&blocks).unwrap();
    assert_eq!(
        encoded,
        json!([
            {"type": "text", "text": "I'll read it.",
             "item": {"id": "msg_1", "phase": "commentary"}},
            {"type": "tool_call", "call_id": "call_1", "name": "read",
             "arguments": {"path": "src/lib.rs"}, "item": {"id": "fc_1"}},
            {"type": "text_blob", "source": blob(), "preview": "It exports", "kind": "text",
             "item": {"id": "msg_2", "phase": "final_answer"}},
        ])
    );
    assert_eq!(
        serde_json::from_value::<Vec<ContentBlock>>(encoded).unwrap(),
        blocks
    );
    assert_eq!(
        blocks[0].item().and_then(|item| item.phase.as_deref()),
        Some("commentary")
    );
    // Untagged blocks serialize as before.
    assert_eq!(
        serde_json::to_value(ContentBlock::tool_call("call_1", "read", json!({}))).unwrap(),
        json!({"type": "tool_call", "call_id": "call_1", "name": "read", "arguments": {}})
    );
    assert_eq!(ItemTag::default().boxed(), None);
}

#[test]
fn an_older_reader_loads_tagged_messages_without_their_tags() {
    let message = Message {
        role: Role::Assistant,
        content: vec![
            ContentBlock::Text {
                text: "I'll read it.".into(),
                item: tag("msg_1", Some("commentary")),
            },
            ContentBlock::ToolCall {
                call_id: "call_1".into(),
                name: "read".into(),
                arguments: json!({}),
                item: tag("fc_1", None),
            },
            ContentBlock::TextBlob {
                source: blob(),
                preview: "long".into(),
                kind: TextBlobKind::Text,
                seal: None,
                item: tag("msg_2", None),
            },
        ],
        tool_call_id: None,
        model: Some("codex/gpt-5.5".into()),
        usage: None,
    };
    let stored = serde_json::to_string(&message).unwrap();
    let older: OlderMessage = serde_json::from_str(&stored).unwrap();
    assert_eq!(
        older.content,
        [
            OlderContentBlock::Text {
                text: "I'll read it.".into()
            },
            OlderContentBlock::ToolCall {
                call_id: "call_1".into(),
                name: "read".into(),
                arguments: json!({}),
            },
            OlderContentBlock::TextBlob {
                source: blob(),
                preview: "long".into(),
                kind: TextBlobKind::Text,
            },
        ]
    );
}

#[test]
fn a_tag_this_build_cannot_read_loads_as_none() {
    for item in [
        json!(null),
        json!("msg_1"),
        json!({}),
        json!({"id": 7}),
        json!({"phase": ["commentary"]}),
    ] {
        let block: ContentBlock =
            serde_json::from_value(json!({"type": "text", "text": "kept", "item": item.clone()}))
                .unwrap();
        assert_eq!(block, ContentBlock::text("kept"), "{item}");
    }
    // A newer build's extra field is ignored; the rest is kept.
    let block: ContentBlock = serde_json::from_value(json!({
        "type": "tool_call", "call_id": "call_1", "name": "read", "arguments": {},
        "item": {"id": "fc_1", "status": "completed"}}))
    .unwrap();
    assert_eq!(block.item(), tag("fc_1", None).as_deref());
}

/// A Codex pipe's replay record (CP §6.3) round-trips inside the tag; one
/// this build can't read, or over the cap, loads as none and keeps the
/// tag's id and phase.
#[test]
fn replay_records_round_trip_and_load_leniently() {
    let replay = ItemReplay {
        endpoint: "0123456789abcdef".into(),
        model: "gpt-test".into(),
        raw: "\"{\\\"path\\\": \\\"a\\\"}\"".into(),
    };
    let block = ContentBlock::ToolCall {
        call_id: "call_1".into(),
        name: "read".into(),
        arguments: json!({"path": "a"}),
        item: ItemTag {
            id: Some("fc_1".into()),
            phase: None,
            replay: Some(Box::new(replay.clone())),
        }
        .boxed(),
    };
    let value = serde_json::to_value(&block).unwrap();
    assert_eq!(
        value["item"]["replay"],
        json!({"endpoint": "0123456789abcdef", "model": "gpt-test",
               "raw": "\"{\\\"path\\\": \\\"a\\\"}\""})
    );
    let back: ContentBlock = serde_json::from_value(value).unwrap();
    assert_eq!(back, block);
    assert_eq!(
        back.item().unwrap().byte_length(),
        "fc_1".len() + replay.byte_length()
    );
    for bad in [
        json!("raw"),
        json!({"endpoint": 1}),
        json!({"endpoint": "e", "model": "m", "raw": "x".repeat(MAX_ITEM_REPLAY_BYTES + 1)}),
    ] {
        let block: ContentBlock = serde_json::from_value(json!({
            "type": "text", "text": "kept",
            "item": {"id": "msg_1", "phase": "commentary", "replay": bad.clone()}}))
        .unwrap();
        assert_eq!(
            block.item(),
            tag("msg_1", Some("commentary")).as_deref(),
            "{bad}"
        );
    }
}
