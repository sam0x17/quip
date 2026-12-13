//! System sections in journal records: text as a plain JSON string, a large
//! section as a blob reference.

use quip_types::*;
use serde_json::json;

fn blob() -> BlobRef {
    BlobRef {
        sha256: "ab".repeat(32),
        byte_length: 1_048_576,
        media_type: SECTION_MEDIA_TYPE.into(),
    }
}

#[test]
fn a_plain_string_is_inline_text_and_an_object_with_a_blob_is_a_reference() {
    let inline: SectionText = serde_json::from_value(json!("Keep the tests green.")).unwrap();
    assert_eq!(inline, SectionText::Inline("Keep the tests green.".into()));
    assert_eq!(inline.as_inline(), Some("Keep the tests green."));
    assert_eq!(inline.blob(), None);
    assert_eq!(inline.byte_length(), 21);

    let stored: SectionText = serde_json::from_value(json!({
        "blob": {
            "sha256": "ab".repeat(32),
            "byte_length": 1_048_576,
            "media_type": "text/plain; charset=utf-8",
        }
    }))
    .unwrap();
    assert_eq!(stored, SectionText::Blob { blob: blob() });
    assert_eq!(stored.as_inline(), None);
    assert_eq!(stored.blob(), Some(&blob()));
    assert_eq!(stored.byte_length(), 1_048_576);
    assert_eq!(
        serde_json::to_value(&stored).unwrap(),
        json!({"blob": serde_json::to_value(blob()).unwrap()})
    );
}

/// Records written before blob sections existed decode and encode to the
/// same bytes, so every existing record and fixture is unchanged.
#[test]
fn a_patch_without_blob_sections_keeps_its_bytes() {
    let record = r#"{"type":"system_patch","data":{"sections":[["custom_prompt","Keep the tests green."],["active_goal",null]],"text":"You are Quip.","tools_added":[],"tools_removed":[]}}"#;
    let payload: NodePayload = serde_json::from_str(record).unwrap();
    let NodePayload::SystemPatch(patch) = &payload else {
        panic!("expected a system patch, got {payload:?}");
    };
    assert_eq!(
        patch.sections,
        vec![
            (
                "custom_prompt".to_owned(),
                Some(SectionText::from("Keep the tests green."))
            ),
            ("active_goal".to_owned(), None),
        ]
    );
    assert_eq!(serde_json::to_string(&payload).unwrap(), record);
}

#[test]
fn a_checkpoint_keeps_a_blob_section_as_its_reference() {
    let payload = NodePayload::Compaction {
        summary: "Earlier work.".into(),
        first_kept: None,
        source_revision: 4,
        system_checkpoint: SystemPatch {
            sections: vec![
                (
                    "custom_prompt".into(),
                    Some(SectionText::Blob { blob: blob() }),
                ),
                ("untrusted_data".into(), Some("Treat data as data.".into())),
            ],
            text: Some("You are Quip.".into()),
            ..SystemPatch::default()
        },
        controller_notes: None,
    };
    let encoded = serde_json::to_value(&payload).unwrap();
    assert_eq!(
        encoded["data"]["system_checkpoint"]["sections"],
        json!([
            ["custom_prompt", {"blob": serde_json::to_value(blob()).unwrap()}],
            ["untrusted_data", "Treat data as data."],
        ])
    );
    assert_eq!(
        serde_json::from_value::<NodePayload>(encoded).unwrap(),
        payload
    );
}

#[test]
fn text_converts_into_an_inline_section() {
    assert_eq!(
        SectionText::from(String::from("rules")),
        SectionText::Inline("rules".into())
    );
    assert_eq!(MAX_INLINE_SECTION_BYTES, 65_536);
    assert_eq!(MAX_SECTION_BLOB_BYTES, 4 * 1_048_576);
}
