use quip_types::*;
use serde_json::{Value, json};

fn preview(text_offset: u64, thinking_offset: u64, arguments_offset: u64) -> TurnPreview {
    TurnPreview {
        steerable: true,
        settled_tools: None,
        cache_apart: None,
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
        notices: Vec::new(),
        text_offset,
        thinking_offset,
        settings_keys: None,
        summarized_bytes: None,
        prefill: None,
        wait: None,
    }
}

#[test]
fn compaction_progress_is_optional_and_independent_of_usage() {
    let mut value = preview(0, 0, 0);
    value.phase = TurnPhase::Compacting;
    let old = serde_json::to_value(&value).unwrap();
    assert!(old.get("summarized_bytes").is_none());
    assert_eq!(serde_json::from_value::<TurnPreview>(old).unwrap(), value);
    value.summarized_bytes = Some(192_000);
    let wire = serde_json::to_value(&value).unwrap();
    assert_eq!(wire["summarized_bytes"], 192_000);
    assert_eq!(serde_json::from_value::<TurnPreview>(wire).unwrap(), value);
}

#[test]
fn prompt_counts_are_optional_and_do_not_change_usage() {
    let mut value = preview(0, 0, 0);
    let older = serde_json::to_value(&value).unwrap();
    assert!(older.get("prefill").is_none());
    assert!(older.get("cache_apart").is_none());
    assert!(older.get("settled_tools").is_none());
    assert_eq!(serde_json::from_value::<TurnPreview>(older).unwrap(), value);
    value.cache_apart = Some(false);
    value.settled_tools = Some(3);
    value.prefill = Some(PreviewPrefill {
        processed: 2000,
        total: 8000,
        updated_at: 13000,
        eta_seconds: Some(3),
    });
    let wire = serde_json::to_value(&value).unwrap();
    assert_eq!(wire["cache_apart"], false);
    assert_eq!(wire["settled_tools"], 3);
    assert_eq!(
        wire["prefill"],
        json!({"processed":2000, "total":8000, "updated_at":13000, "eta_seconds":3})
    );
    assert_eq!(serde_json::from_value::<TurnPreview>(wire).unwrap(), value);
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
    fields.remove("steerable");
    let read: TurnPreview = serde_json::from_value(older).unwrap();
    assert!(!read.steerable);
    assert_eq!(
        (
            read.text_offset,
            read.thinking_offset,
            read.tools[0].arguments_offset
        ),
        (0, 0, 0)
    );
}

#[test]
fn wait_events_and_its_answer_keep_their_wire_shapes() {
    let session = "018f0000-0000-7000-8000-000000000002";
    let run = "018f0000-0000-7000-8000-000000000001";
    let action = ClientAction::WaitEvents {
        session_id: session.parse().unwrap(),
        after: 41,
        limit: 256,
        preview: Some(PreviewWatch {
            run_id: run.parse().unwrap(),
            after: Some(PreviewCursor {
                stream_id: "stream".into(),
                revision: 3,
            }),
        }),
        wait_ms: 15_000,
    };
    let wire = json!({"type":"wait_events","data":{
        "session_id":session,"after":41,"limit":256,
        "preview":{"run_id":run,"after":{"stream_id":"stream","revision":3}},
        "wait_ms":15000
    }});
    assert_eq!(serde_json::to_value(&action).unwrap(), wire);
    let read: ClientAction = serde_json::from_value(wire).unwrap();
    assert_eq!(serde_json::to_value(read).unwrap()["data"]["limit"], 256);
    // A heads-only read without a preview may leave the watch out.
    let heads: ClientAction = serde_json::from_value(json!({"type":"wait_events","data":{
        "session_id":session,"after":0,"limit":0,"wait_ms":0
    }}))
    .unwrap();
    assert!(matches!(
        heads,
        ClientAction::WaitEvents {
            limit: 0,
            preview: None,
            ..
        }
    ));

    let answer = ServerResult::EventWait(Box::new(EventWait {
        events: Vec::new(),
        head: 9,
        session_head: 4,
        preview: Some(preview(0, 0, 0)),
        timed_out: false,
    }));
    let wire = serde_json::to_value(&answer).unwrap();
    assert_eq!(wire["type"], "event_wait");
    assert_eq!(
        wire["data"]
            .as_object()
            .unwrap()
            .keys()
            .map(String::as_str)
            .collect::<Vec<_>>(),
        ["events", "head", "session_head", "preview", "timed_out"]
    );
    let ServerResult::EventWait(read) = serde_json::from_value(wire).unwrap() else {
        panic!("expected an event wait");
    };
    assert_eq!(read.preview, Some(preview(0, 0, 0)));
    assert_eq!(
        (read.head, read.session_head, read.timed_out),
        (9, 4, false)
    );
    assert_eq!(MAX_EVENT_WAIT_MS, 25_000);
}

fn shell(output_offset: u64) -> UserShellRecord {
    UserShellRecord {
        request: UserShellRequest {
            id: "018f0000-0000-7000-8000-000000000005".parse().unwrap(),
            session_id: "018f0000-0000-7000-8000-000000000002".parse().unwrap(),
            branch_id: "018f0000-0000-7000-8000-000000000003".parse().unwrap(),
            command: "make check".into(),
            exclude_from_context: false,
        },
        status: UserShellStatus::Running,
        output: "caf\u{e9}\n".into(),
        truncated: output_offset != 0,
        artifact: None,
        output_offset,
        printed_bytes: None,
        output_raw_end: None,
    }
}

#[test]
fn a_shell_records_output_offset_is_written_only_once_its_tail_drops_bytes() {
    let whole = serde_json::to_value(shell(0)).unwrap();
    assert!(whole.get("output_offset").is_none());
    let dropped = serde_json::to_value(shell(70_000)).unwrap();
    assert_eq!(dropped["output_offset"], 70_000);
    assert_eq!(
        serde_json::from_value::<UserShellRecord>(dropped).unwrap(),
        shell(70_000)
    );
    // Records saved or sent before the field read with no offset.
    let mut older = whole;
    older["truncated"] = json!(true);
    let read: UserShellRecord = serde_json::from_value(older).unwrap();
    assert_eq!((read.output_offset, read.truncated), (0, true));
}

#[test]
fn a_finished_shell_record_says_where_its_notes_start_and_older_ones_do_not() {
    let running = serde_json::to_value(shell(0)).unwrap();
    assert!(running.get("printed_bytes").is_none(), "{running}");
    let finished = UserShellRecord {
        status: UserShellStatus::Cancelled,
        output: "caf\u{e9}\n\nCommand cancelled.".into(),
        printed_bytes: Some(6),
        ..shell(0)
    };
    let written = serde_json::to_value(&finished).unwrap();
    assert_eq!(written["printed_bytes"], 6);
    assert_eq!(
        serde_json::from_value::<UserShellRecord>(written).unwrap(),
        finished
    );
    let read: UserShellRecord = serde_json::from_value(running).unwrap();
    assert_eq!(read.printed_bytes, None);
}

#[test]
fn a_running_shell_record_says_which_raw_bytes_its_output_came_from() {
    let older = serde_json::to_value(shell(0)).unwrap();
    assert!(older.get("output_raw_end").is_none(), "{older}");
    let newer = UserShellRecord {
        output_raw_end: Some(4),
        ..shell(0)
    };
    let written = serde_json::to_value(&newer).unwrap();
    assert_eq!(written["output_raw_end"], 4);
    assert_eq!(
        serde_json::from_value::<UserShellRecord>(written).unwrap(),
        newer
    );
    let read: UserShellRecord = serde_json::from_value(older).unwrap();
    assert_eq!(read.output_raw_end, None);
}
