use super::*;
use crate::secrets::active::Vault;
use quip_types::{CommandId, TextBlobKind};
use serde_json::json;
use std::num::NonZeroU64;

fn key() -> Reference {
    Reference::new(CommandId::new(), NonZeroU64::MIN)
}

#[test]
fn current_chat_values_are_revocable_and_separate_from_provider_credentials() {
    let vault = Vault::default();
    let filter = SecretRedactor::new(
        [("API_TOKEN", "fixture-provider-value")],
        &Credentials::new(),
    )
    .with_active(vault.filter());
    let id = key();
    let mut text = "ok /p".to_owned();
    assert!(!filter.has_active());
    assert!(!filter.scrub_active(&mut text));
    vault.insert_bytes(id.clone(), b"/p").unwrap();
    assert!(filter.has_active());
    assert!(filter.scrub_active(&mut text));
    assert_eq!(text, "ok <redacted>");
    assert_eq!(filter.names(), ["API_TOKEN"]);
    assert_eq!(
        filter.redact("/p fixture-provider-value"),
        "<redacted> <redacted:API_TOKEN>"
    );
    assert!(vault.clear(&id));
    assert!(!filter.has_active());
    assert_eq!(
        filter.redact("/p fixture-provider-value"),
        "/p <redacted:API_TOKEN>"
    );
    vault.insert_bytes(key(), b"provider-value").unwrap();
    assert_eq!(filter.redact("fixture-provider-value"), "<redacted>");
}

#[test]
fn active_json_keys_never_overwrite_an_existing_field_or_each_other() {
    let vault = Vault::default();
    let filter = SecretRedactor::default().with_active(vault.filter());
    vault.insert_bytes(key(), b"xy").unwrap();
    vault.insert_bytes(key(), b"/z").unwrap();
    let mut value =
        json!({"outer":[{"<redacted>":0,"<redacted>#1":1,"xy":2,"/z":3,"info":"xy /z"}]});
    filter.redact_json(&mut value);
    let fields = value["outer"][0].as_object().unwrap();
    assert_eq!(fields.len(), 5);
    assert_eq!(fields["<redacted>"], 0);
    assert_eq!(fields["<redacted>#1"], 1);
    assert!(!fields.contains_key("xy") && !fields.contains_key("/z"));
    assert_eq!(fields["info"], "<redacted> <redacted>");
    assert!(fields.values().any(|v| v == 2));
    assert!(fields.values().any(|v| v == 3));
}

#[test]
fn active_multiline_values_are_filtered_at_preview_edges_and_before_replay() {
    let vault = Vault::default();
    let filter = SecretRedactor::default().with_active(vault.filter());
    let id = key();
    let secret = "top-line\nbottom-line";
    let blobs = quip_store::BlobStore::in_memory();
    let mut outcome = ToolOutcome {
        content: vec![
            ContentBlock::text("bottom-line ok top-line"),
            ContentBlock::thinking(secret),
            ContentBlock::TextBlob {
                source: blobs.put(secret.as_bytes(), "text/plain", 100).unwrap(),
                preview: secret.into(),
                kind: TextBlobKind::Text,
                item: None,
                seal: None,
            },
        ],
        is_error: false,
        structured_content: json!({
            "exit_code": 0,
            "captured_bytes": 2048,
            "display_truncated": true,
            "output_complete": false
        }),
    };
    vault.insert_bytes(id.clone(), secret.as_bytes()).unwrap();
    assert!(!filter.redact_line("top-line").contains("top-line"));
    assert!(
        !filter
            .redact_excerpt("bottom-line", true, false)
            .contains("bottom-line")
    );
    filter.redact_outcome(&mut outcome);
    let ContentBlock::Text { text, .. } = &outcome.content[0] else {
        panic!("expected a text preview");
    };
    assert!(!text.contains("top-line") && !text.contains("bottom-line"));
    assert_eq!(outcome.content[1], ContentBlock::thinking("<redacted>"));
    assert!(
        matches!(&outcome.content[2],ContentBlock::TextBlob {preview,..} if preview=="<redacted>")
    );
    // Even with a clean preview the full body would enter model context.
    assert!(!filter.can_republish(&outcome, &blobs, 100).unwrap());
    assert!(vault.clear(&id));
    assert!(filter.can_republish(&outcome, &blobs, 100).unwrap());
}

#[test]
fn active_text_cannot_return_through_a_saved_wire_item_or_reasoning_summary() {
    let vault = Vault::default();
    vault.insert_bytes(key(), b"test-echo").unwrap();
    let filter = SecretRedactor::default().with_active(vault.filter());
    let mut seal = ReasoningSeal::unreadable();
    seal.summary.push("test-echo".into());
    let mut content = [
        ContentBlock::Text {
            text: "ok".into(),
            item: ItemTag {
                replay: Some(Box::new(quip_types::ItemReplay {
                    raw: r#"[{"text":"test-echo"}]"#.into(),
                    model: "local".into(),
                    endpoint: "fixture".into(),
                })),
                ..ItemTag::default()
            }
            .boxed(),
        },
        ContentBlock::Thinking {
            text: "ok".into(),
            seal: Some(Box::new(seal)),
        },
        ContentBlock::tool_call("call", "fixture", json!({"name":"test-echo"})),
    ];
    filter.redact_content(&mut content);
    assert!(content[0].item().is_none());
    assert_eq!(content[1].seal(), Some(&ReasoningSeal::unreadable()));
    assert!(
        !serde_json::to_string(&content)
            .unwrap()
            .contains("test-echo")
    );
}

#[test]
fn adjacent_blocks_hide_crossing_values_without_reordering_text_or_images() {
    let vault = Vault::default();
    let reference = key();
    let filter = SecretRedactor::default().with_active(vault.filter());
    let image = ContentBlock::Image {
        source: quip_types::BlobRef {
            sha256: "f".repeat(64),
            byte_length: 16,
            media_type: "image/png".into(),
        },
    };
    let text = "abc\néfg";
    let original = [
        ContentBlock::text("before ab"),
        ContentBlock::text("c\n"),
        ContentBlock::text("éfg after"),
        image.clone(),
        ContentBlock::text("ab"),
        image.clone(),
        ContentBlock::text("c\néfg"),
    ];
    let mut blocks = original.clone();
    filter.redact_content(&mut blocks);
    assert_eq!(blocks, original);
    vault
        .insert_bytes(reference.clone(), text.as_bytes())
        .unwrap();
    filter.redact_content(&mut blocks);
    assert_eq!(blocks[0], ContentBlock::text("before <redacted>"));
    assert_eq!(blocks[1], ContentBlock::text("<redacted>"));
    assert_eq!(blocks[2], ContentBlock::text("<redacted> after"));
    assert_eq!(blocks[3..], original[3..]);
    assert!(vault.clear(&reference));
    let mut again = original.clone();
    filter.redact_content(&mut again);
    assert_eq!(again, original);
}

#[test]
fn shell_first_block_can_share_a_value_and_reasoning_never_becomes_text() {
    let vault = Vault::default();
    vault.insert_bytes(key(), b"marker-split").unwrap();
    let filter = SecretRedactor::default().with_active(vault.filter());
    let mut seal = ReasoningSeal::unreadable();
    seal.payload = "opaque".into();
    let mut blocks = [
        ContentBlock::Text {
            text: "log marker-".into(),
            item: ItemTag {
                id: Some("source".into()),
                ..ItemTag::default()
            }
            .boxed(),
        },
        ContentBlock::text("split"),
        ContentBlock::Thinking {
            text: "marker-".into(),
            seal: Some(Box::new(seal)),
        },
        ContentBlock::thinking("split"),
    ];
    filter.redact_tool(&mut blocks, &mut json!({"exit_code":0,"captured_bytes":16}));
    assert_eq!(blocks[0], ContentBlock::text("log <redacted>"));
    assert_eq!(blocks[1], ContentBlock::text("<redacted>"));
    assert_eq!(blocks[2].seal(), Some(&ReasoningSeal::unreadable()));
    assert!(matches!(&blocks[2],ContentBlock::Thinking { text,.. } if text == "<redacted>"));
    assert_eq!(blocks[3], ContentBlock::thinking("<redacted>"));
}

#[test]
fn complete_match_does_not_hide_unrelated_prefixes() {
    let vault = Vault::default();
    vault.insert_bytes(key(), b"abcXYZ").unwrap();
    let filter = SecretRedactor::default().with_active(vault.filter());
    let mut blocks = [
        ContentBlock::text("abcXYZ"),
        ContentBlock::text("XYZ"),
        ContentBlock::text("abc"),
    ];
    filter.redact_content(&mut blocks);
    assert_eq!(
        blocks,
        [
            ContentBlock::text("<redacted>"),
            ContentBlock::text("XYZ"),
            ContentBlock::text("abc")
        ]
    );
}
