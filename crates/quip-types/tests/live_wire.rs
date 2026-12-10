use quip_types::*;
use serde_json::{Value, json};

fn preview(text_offset: u64, thinking_offset: u64, arguments_offset: u64) -> TurnPreview {
    TurnPreview {
        lease: RunLease {
            run_id: "018f0000-0000-7000-8000-000000000001".parse().unwrap(),
            epoch: 2,
        },
        stream_id: "stream".into(),
        revision: 7,
        phase: TurnPhase::Generating,
        text: "tail".into(),
        thinking: "think".into(),
        tools: vec![PreviewToolCall {
            index: 0,
            call_id: "call".into(),
            name: "write".into(),
            arguments: "{\"path\"".into(),
            arguments_offset,
        }],
        usage: TokenUsage::default(),
        truncated: text_offset + thinking_offset + arguments_offset != 0,
        text_offset,
        thinking_offset,
    }
}

#[test]
fn preview_offsets_are_written_only_once_a_tail_drops_bytes() {
    let whole = serde_json::to_value(preview(0, 0, 0)).unwrap();
    assert!(whole.get("text_offset").is_none());
    assert!(whole.get("thinking_offset").is_none());
    assert!(whole["tools"][0].get("arguments_offset").is_none());

    let dropped = serde_json::to_value(preview(16, 3, 2048)).unwrap();
    assert_eq!(dropped["text_offset"], 16);
    assert_eq!(dropped["thinking_offset"], 3);
    assert_eq!(dropped["tools"][0]["arguments_offset"], 2048);
    assert_eq!(
        serde_json::from_value::<TurnPreview>(dropped).unwrap(),
        preview(16, 3, 2048)
    );
}

#[test]
fn a_preview_from_an_older_daemon_reads_with_zero_offsets() {
    let mut older = serde_json::to_value(preview(0, 0, 0)).unwrap();
    let Value::Object(fields) = &mut older else {
        panic!("a preview is an object");
    };
    assert!(fields.keys().all(|key| !key.ends_with("_offset")));
    fields.insert("truncated".into(), json!(true));
    let read: TurnPreview = serde_json::from_value(older).unwrap();
    assert_eq!(
        (
            read.text_offset,
            read.thinking_offset,
            read.tools[0].arguments_offset
        ),
        (0, 0, 0)
    );
}
