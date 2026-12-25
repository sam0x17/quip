use quip_types::rpc::*;
use quip_types::*;
use serde::{Serialize, de::DeserializeOwned};
use serde_json::{Value, json};
use std::str::FromStr;

fn id<T: FromStr>(text: &str) -> T
where
    T::Err: std::fmt::Debug,
{
    text.parse().unwrap()
}

/// The record serializes to exactly `golden`, key order included, and reads
/// back unchanged.
fn assert_golden<T>(record: &T, golden: &str)
where
    T: Serialize + DeserializeOwned + PartialEq + std::fmt::Debug,
{
    assert_eq!(serde_json::to_string(record).unwrap(), golden);
    assert_eq!(&serde_json::from_str::<T>(golden).unwrap(), record);
}

/// The record reads the same with a field it does not know.
fn assert_ignores_unknown_fields<T>(record: &T)
where
    T: Serialize + DeserializeOwned + PartialEq + std::fmt::Debug,
{
    let mut value = serde_json::to_value(record).unwrap();
    value
        .as_object_mut()
        .unwrap()
        .insert("addedLater".into(), json!({"nested": [1, 2]}));
    assert_eq!(&serde_json::from_value::<T>(value).unwrap(), record);
}

const COMMAND: &str = "01937b2e-0000-7000-8000-000000000001";
const RUN: &str = "01937b2e-0000-7000-8000-000000000002";
const SESSION: &str = "01937b2e-0000-7000-8000-000000000003";
const BRANCH: &str = "01937b2e-0000-7000-8000-000000000004";
const GOAL: &str = "01937b2e-0000-7000-8000-000000000005";

#[test]
fn responses_keep_the_upstream_keys_in_the_upstream_order_and_add_quips_after_them() {
    let started = RpcResponse::success(
        Some("r1".into()),
        "prompt",
        Some(json!({"disposition": "started", "runId": RUN})),
    )
    .with_receipt(id(COMMAND), 41, 43);
    assert_golden(
        &started,
        &format!(
            r#"{{"id":"r1","type":"response","command":"prompt","success":true,"data":{{"disposition":"started","runId":"{RUN}"}},"commandId":"{COMMAND}","events":{{"first":41,"last":43}}}}"#
        ),
    );

    let missing = RpcResponse::failure(
        Some("r2".into()),
        Some("set_model".into()),
        RpcError::new(RpcErrorCode::NotFound, "Model not found: local/nope"),
    );
    assert_golden(
        &missing,
        r#"{"id":"r2","type":"response","command":"set_model","success":false,"error":"Model not found: local/nope","code":"not_found","retryable":false}"#,
    );

    let mut late = RpcResponse::success(Some("r3".into()), "set_session_name", None).with_receipt(
        id(COMMAND),
        7,
        7,
    );
    late.events_pending = true;
    assert_golden(
        &late,
        &format!(
            r#"{{"id":"r3","type":"response","command":"set_session_name","success":true,"commandId":"{COMMAND}","events":{{"first":7,"last":7}},"eventsPending":true}}"#
        ),
    );

    // An abort cancelled after it asked the turn to pause says the pause
    // stays requested.
    let applied = RpcResponse::failure(
        Some("r4".into()),
        Some("abort".into()),
        RpcError::new(RpcErrorCode::Cancelled, "Request cancelled").applied(),
    );
    assert_golden(
        &applied,
        r#"{"id":"r4","type":"response","command":"abort","success":false,"error":"Request cancelled","code":"cancelled","retryable":false,"applied":true}"#,
    );
}

#[test]
fn responses_tell_absent_data_from_null_data() {
    // `abort` returns no `data`; `cycle_model` with one model returns
    // `data: null`.
    let aborted = RpcResponse::success(None, "abort", None);
    assert_golden(
        &aborted,
        r#"{"type":"response","command":"abort","success":true}"#,
    );
    let unchanged = RpcResponse::success(Some("c".into()), "cycle_model", Some(Value::Null));
    assert_golden(
        &unchanged,
        r#"{"id":"c","type":"response","command":"cycle_model","success":true,"data":null}"#,
    );
}

#[test]
fn upstream_responses_read_as_responses_without_quip_keys() {
    let state: RpcResponse = serde_json::from_value(json!({
        "id": "req_1",
        "type": "response",
        "command": "get_state",
        "success": true,
        "data": {"thinkingLevel": "high", "isStreaming": false}
    }))
    .unwrap();
    assert_eq!(state.id.as_deref(), Some("req_1"));
    assert_eq!(state.data.unwrap()["thinkingLevel"], "high");
    assert_eq!(
        (state.code, state.retryable, state.events),
        (None, None, None)
    );
    assert!(!state.events_pending);

    let parse: RpcResponse = serde_json::from_value(json!({
        "type": "response",
        "command": "parse",
        "success": false,
        "error": "Failed to parse command: Unexpected end of JSON input"
    }))
    .unwrap();
    assert_eq!(parse.id, None);
    assert!(!parse.success);
    assert_eq!(parse.code, None);

    // A session event is not a response.
    assert!(serde_json::from_value::<RpcResponse>(json!({"type": "agent_start"})).is_err());
    assert!(
        serde_json::from_value::<RpcResponse>(
            json!({"type": "agent_end", "command": "prompt", "success": true})
        )
        .is_err()
    );
}

#[test]
fn parse_failures_name_no_id_and_use_the_upstream_prefix() {
    let parse = RpcResponse::parse_failure(RpcErrorCode::ParseError, "expected value at line 1");
    assert_golden(
        &parse,
        r#"{"type":"response","command":"parse","success":false,"error":"Failed to parse command: expected value at line 1","code":"parse_error","retryable":false}"#,
    );
    let large = RpcResponse::parse_failure(RpcErrorCode::TooLarge, "the line is over 72 MiB");
    assert_eq!(large.code, Some(RpcErrorCode::TooLarge));
    assert_eq!(large.command.as_deref(), Some("parse"));
}

#[test]
fn error_codes_have_snake_case_names_and_three_are_retryable() {
    let codes = [
        (RpcErrorCode::ParseError, "parse_error", false),
        (RpcErrorCode::TooLarge, "too_large", false),
        (RpcErrorCode::InvalidRequest, "invalid_request", false),
        (RpcErrorCode::UnknownCommand, "unknown_command", false),
        (RpcErrorCode::DuplicateId, "duplicate_id", false),
        (RpcErrorCode::Busy, "busy", true),
        (RpcErrorCode::NotFound, "not_found", false),
        (RpcErrorCode::Conflict, "conflict", false),
        (RpcErrorCode::NotRunning, "not_running", false),
        (RpcErrorCode::Unsupported, "unsupported", false),
        (RpcErrorCode::Cancelled, "cancelled", false),
        (RpcErrorCode::VersionMismatch, "version_mismatch", false),
        (RpcErrorCode::DaemonUnavailable, "daemon_unavailable", true),
        (RpcErrorCode::DaemonTimeout, "daemon_timeout", true),
        (
            RpcErrorCode::DaemonIncompatible,
            "daemon_incompatible",
            false,
        ),
        (
            RpcErrorCode::SessionUnavailable,
            "session_unavailable",
            false,
        ),
        (RpcErrorCode::Internal, "internal", false),
    ];
    for (code, name, retryable) in codes {
        assert_golden(&code, &format!("\"{name}\""));
        assert_eq!(code.retryable(), retryable, "{name}");
        let response = RpcResponse::failure(None, Some("x".into()), RpcError::new(code, "e"));
        assert_eq!(response.retryable, Some(retryable), "{name}");
    }
}

#[test]
fn daemon_errors_keep_their_message_and_map_their_code() {
    let codes = [
        (ErrorCode::VersionMismatch, RpcErrorCode::DaemonIncompatible),
        (ErrorCode::InvalidRequest, RpcErrorCode::InvalidRequest),
        (ErrorCode::NotFound, RpcErrorCode::NotFound),
        (ErrorCode::Conflict, RpcErrorCode::Conflict),
        (ErrorCode::Busy, RpcErrorCode::Busy),
        (ErrorCode::Internal, RpcErrorCode::Internal),
    ];
    for (daemon, rpc) in codes {
        let error = RpcError::from(ProtocolError {
            code: daemon,
            message: "session is archived".into(),
            detail: None,
        });
        assert_eq!(error, RpcError::new(rpc, "session is archived"));
        assert_eq!(error.to_string(), "session is archived");
    }
    assert_eq!(
        RpcError::unknown_command("teleport"),
        RpcError::new(RpcErrorCode::UnknownCommand, "Unknown command: teleport")
    );
}

#[test]
fn command_headers_repeat_the_id_and_ignore_the_command_fields() {
    let header = RpcCommandHeader::read(&json!({
        "id": "r1",
        "type": "set_model",
        "provider": "local",
        "modelId": "qwen",
        "expectedRevision": 4
    }))
    .unwrap();
    assert_eq!(
        header,
        RpcCommandHeader {
            id: Some("r1".into()),
            command: "set_model".into()
        }
    );
    // Serde reads the same header from a whole command.
    let typed: RpcCommandHeader =
        serde_json::from_str(r#"{"type":"set_model","id":"r1","provider":"local"}"#).unwrap();
    assert_eq!(typed, header);
    assert_golden(&header, r#"{"id":"r1","type":"set_model"}"#);

    for absent in [json!({"type": "ping"}), json!({"type": "ping", "id": null})] {
        assert_eq!(RpcCommandHeader::read(&absent).unwrap().id, None);
    }
    // An unknown type is a header; the dispatcher answers `Unknown command`.
    assert_eq!(
        RpcCommandHeader::read(&json!({"type": "teleport"}))
            .unwrap()
            .command,
        "teleport"
    );
}

#[test]
fn command_headers_without_a_string_type_fail_with_the_id_repeated() {
    for record in [
        json!({"id": "r1"}),
        json!({"id": "r1", "type": 3}),
        json!({"id": "r1", "type": null}),
    ] {
        let error = RpcCommandHeader::read(&record).unwrap_err();
        assert_eq!(error.id.as_deref(), Some("r1"));
        assert_eq!(error.command, None);
        assert_golden(
            &error.into_response(),
            r#"{"id":"r1","type":"response","success":false,"error":"Command type is required","code":"invalid_request","retryable":false}"#,
        );
    }
    for record in [
        json!([{"type": "ping"}]),
        json!("ping"),
        json!(null),
        json!(7),
    ] {
        let error = RpcCommandHeader::read(&record).unwrap_err();
        assert_eq!((error.id, error.command), (None, None));
        assert_eq!(error.error.message, "Command type is required");
    }
}

#[test]
fn command_ids_are_strings_of_at_most_256_bytes() {
    // 128 two-byte characters fill the limit exactly.
    let longest = "é".repeat(MAX_RPC_ID_BYTES / 2);
    assert_eq!(longest.len(), MAX_RPC_ID_BYTES);
    let header = RpcCommandHeader::read(&json!({"id": longest, "type": "ping"})).unwrap();
    assert_eq!(header.id.as_deref(), Some(longest.as_str()));

    // An ID that cannot be repeated fails without one, but names the
    // command, which is not run.
    let too_long = format!("{longest}x");
    let error = RpcCommandHeader::read(&json!({"id": too_long, "type": "ping"})).unwrap_err();
    assert_eq!(error.id, None);
    assert_eq!(error.command.as_deref(), Some("ping"));
    assert_eq!(error.error.code, RpcErrorCode::InvalidRequest);
    assert_eq!(error.error.message, "Command id is longer than 256 bytes");

    for id in [json!(5), json!(true), json!({"id": "r1"}), json!(["r1"])] {
        let error = RpcCommandHeader::read(&json!({"id": id, "type": "set_model"})).unwrap_err();
        assert_golden(
            &error.into_response(),
            r#"{"type":"response","command":"set_model","success":false,"error":"Command id must be a string","code":"invalid_request","retryable":false}"#,
        );
        // Without a string type there is no command to name.
        for record in [json!({"id": id}), json!({"id": id, "type": 3})] {
            let error = RpcCommandHeader::read(&record).unwrap_err();
            assert_eq!((error.id, error.command), (None, None));
            assert_eq!(error.error.message, "Command id must be a string");
        }
    }
    assert!(serde_json::from_str::<RpcCommandHeader>(r#"{"id":1,"type":"ping"}"#).is_err());
}

#[test]
fn hello_picks_the_newest_shared_version_of_quip_rpc() {
    let hello: HelloCommand = serde_json::from_value(json!({
        "id": "h",
        "type": "hello",
        "protocol": "quip-rpc",
        "versions": [1, 2, 7],
        "capabilities": ["journal_events", "teleport"],
        "addedLater": true
    }))
    .unwrap();
    assert_eq!(hello.negotiated_version(), Some(1));
    let known: Vec<_> = hello
        .capabilities
        .iter()
        .filter_map(|name| RpcCapability::from_name(name))
        .collect();
    assert_eq!(known, [RpcCapability::JournalEvents]);

    let without_capabilities: HelloCommand =
        serde_json::from_str(r#"{"protocol":"quip-rpc","versions":[1]}"#).unwrap();
    assert!(without_capabilities.capabilities.is_empty());
    assert_eq!(without_capabilities.negotiated_version(), Some(RPC_VERSION));

    let newer = HelloCommand {
        versions: vec![2, 3],
        ..without_capabilities.clone()
    };
    assert_eq!(newer.negotiated_version(), None);
    let older = HelloCommand {
        versions: vec![0],
        ..without_capabilities.clone()
    };
    assert_eq!(older.negotiated_version(), None);
    let other = HelloCommand {
        protocol: "other-rpc".into(),
        ..without_capabilities
    };
    assert_eq!(other.negotiated_version(), None);

    let answer = HelloData {
        version: 1,
        capabilities: vec!["journal_events".into()],
    };
    assert_golden(
        &answer,
        r#"{"version":1,"capabilities":["journal_events"]}"#,
    );
    assert_ignores_unknown_fields(&answer);
}

#[test]
fn capabilities_round_trip_through_their_names() {
    let names = [
        "cancel",
        "subscribe",
        "get_events",
        "journal_events",
        "inline_images",
        "extension_ui",
    ];
    assert_eq!(RpcCapability::ALL.map(RpcCapability::name), names);
    for capability in RpcCapability::ALL {
        assert_eq!(
            RpcCapability::from_name(capability.name()),
            Some(capability)
        );
    }
    assert_eq!(RpcCapability::from_name("Cancel"), None);
}

fn ready() -> RpcReady {
    RpcReady::new(
        "0.1.0",
        RpcSession {
            id: id(SESSION),
            ephemeral: false,
            cwd: "/abs".into(),
            name: String::new(),
        },
        1234,
        &RpcCapability::ALL,
    )
}

#[test]
fn ready_record_advertises_the_protocol_session_cursor_and_limits() {
    let golden = format!(
        r#"{{"type":"rpc_ready","protocol":"quip-rpc","version":1,"minVersion":1,"quipVersion":"0.1.0","session":{{"id":"{SESSION}","ephemeral":false,"cwd":"/abs","name":""}},"eventCursor":1234,"limits":{{"maxInputRecordBytes":75497472,"maxInFlight":32,"maxOutputRecordBytes":67108864,"outputBudgetBytes":134217728}},"capabilities":["cancel","subscribe","get_events","journal_events","inline_images","extension_ui"]}}"#
    );
    assert_golden(&RpcEvent::RpcReady(Box::new(ready())), &golden);
    assert_ignores_unknown_fields(&ready());
    assert_ignores_unknown_fields(&RpcLimits::default());
    assert_ignores_unknown_fields(&ready().session);
}

#[test]
fn ready_session_names_the_bound_chat() {
    let session = Session {
        id: id(SESSION),
        root_id: id(SESSION),
        parent_id: None,
        copied_from: None,
        cwd: "/work/quip".into(),
        name: "Refactor".into(),
        environment: None,
        binding: None,
        active_branch: id(BRANCH),
        metadata_revision: 3,
        created_at: 1,
        updated_at: 2,
        archived: false,
    };
    assert_eq!(
        RpcSession::new(&session, true),
        RpcSession {
            id: id(SESSION),
            ephemeral: true,
            cwd: "/work/quip".into(),
            name: "Refactor".into(),
        }
    );
}

#[test]
fn limits_hold_the_largest_prompt_and_order_their_budgets() {
    let limits = RpcLimits::DEFAULT;
    assert_eq!(limits.max_input_record_bytes, 72 << 20);
    assert_eq!(limits.max_in_flight, 32);
    assert_eq!(limits.max_output_record_bytes, 64 << 20);
    assert_eq!(limits.output_budget_bytes, 128 << 20);

    const {
        // Sixteen images totaling 32 MiB as base64, and 4 MiB of text with
        // every byte escaped as `\u00XX`, fit in one input line with 5 MiB
        // left for the image objects, the other fields and the `\/` some
        // encoders write for the `/` in base64.
        let images = MAX_PROMPT_IMAGE_BYTES.div_ceil(3) * 4;
        let text = 6 * MAX_STORED_TEXT_BYTES;
        assert!(images + text + (5 << 20) < MAX_RPC_INPUT_RECORD_BYTES);
        // One largest line may be in flight beside smaller ones.
        assert!(MAX_RPC_INPUT_RECORD_BYTES <= RPC_IN_FLIGHT_INPUT_BYTES);
        assert!(MAX_RPC_OUTPUT_RECORD_BYTES <= RPC_RESPONSE_QUEUE_BYTES);
        assert!(RPC_EVENT_QUEUE_BYTES < MAX_RPC_OUTPUT_RECORD_BYTES);
        assert!(RPC_AGENT_END_MESSAGES_BYTES < RPC_EVENT_QUEUE_BYTES);
        // The daemon closes a client idle for 60 s and gives up on a
        // response write after 30 s.
        assert!(RPC_EVENT_WAIT_MS < 30_000);
        assert!(RPC_GENERAL_IDLE_CLOSE.as_secs() < 60);
        assert!(RPC_ANCHOR_KEEPALIVE.as_secs() < 60);
        assert!(RPC_HANDSHAKE_TIMEOUT.as_secs() < RPC_BARRIER_TIMEOUT.as_secs());
    }
}

/// Counts the bytes written to it.
#[derive(Default)]
struct Counter(usize);

impl std::io::Write for Counter {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.0 += bytes.len();
        Ok(bytes.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

#[test]
fn input_lines_hold_the_largest_prompt_however_its_text_is_escaped() {
    // Sixteen images of 2 MiB each total the 32 MiB a prompt may attach.
    let image_bytes = MAX_PROMPT_IMAGE_BYTES / MAX_PROMPT_IMAGES;
    let data = "A".repeat(image_bytes.div_ceil(3) * 4);
    let base64 = MAX_PROMPT_IMAGES * data.len();
    let images: Vec<_> = (0..MAX_PROMPT_IMAGES)
        .map(|_| json!({"type": "image", "data": data, "mimeType": "image/png"}))
        .collect();
    drop(data);
    let mut command = json!({
        "id": "r".repeat(MAX_RPC_ID_BYTES),
        "type": "prompt",
        "message": "",
        "images": images,
        "streamingBehavior": "followUp",
        "expectedRevision": u64::MAX
    });
    drop(images);
    // The 4 MiB of text a prompt may hold, as plain text and as terminal
    // escapes, which take the most room: six bytes each.
    for (unit, escaped) in [("a", 1), ("\u{1b}", 6)] {
        command["message"] = Value::String(unit.repeat(MAX_STORED_TEXT_BYTES));
        let mut line = Counter::default();
        serde_json::to_writer(&mut line, &command).unwrap();
        assert!(
            line.0 > base64 + escaped * MAX_STORED_TEXT_BYTES,
            "{unit:?}"
        );
        assert!(line.0 <= MAX_RPC_INPUT_RECORD_BYTES, "{unit:?}: {}", line.0);
    }
}

fn events() -> Vec<(RpcEvent, String)> {
    vec![
        (
            RpcEvent::SessionBound {
                session: ready().session,
            },
            format!(
                r#"{{"type":"session_bound","session":{{"id":"{SESSION}","ephemeral":false,"cwd":"/abs","name":""}}}}"#
            ),
        ),
        (
            RpcEvent::ConnectionState {
                state: ConnectionState::Lost,
                daemon_pid: None,
                daemon: None,
                revision: None,
            },
            r#"{"type":"connection_state","state":"lost"}"#.into(),
        ),
        (
            RpcEvent::ConnectionState {
                state: ConnectionState::Lost,
                daemon_pid: None,
                daemon: Some(DaemonActivity::Updating),
                revision: Some("1e0240e8".into()),
            },
            r#"{"type":"connection_state","state":"lost","daemon":"updating","revision":"1e0240e8"}"#
                .into(),
        ),
        (
            RpcEvent::ConnectionState {
                state: ConnectionState::Lost,
                daemon_pid: None,
                daemon: Some(DaemonActivity::Restarting),
                revision: None,
            },
            r#"{"type":"connection_state","state":"lost","daemon":"restarting"}"#.into(),
        ),
        (
            RpcEvent::ConnectionState {
                state: ConnectionState::Restored,
                daemon_pid: Some(4242),
                daemon: None,
                revision: None,
            },
            r#"{"type":"connection_state","state":"restored","daemonPid":4242}"#.into(),
        ),
        (
            RpcEvent::RunWait {
                run_id: id(RUN),
                wait: Some(TurnWait::queued(2)),
            },
            format!(
                r#"{{"type":"run_wait","runId":"{RUN}","wait":{{"kind":"queued","ahead":2}}}}"#
            ),
        ),
        (
            RpcEvent::RunWait {
                run_id: id(RUN),
                wait: Some(TurnWait::Queued {
                    ahead: 0,
                    waiting_for: Some(PoolWait::SharedContext),
                }),
            },
            format!(
                r#"{{"type":"run_wait","runId":"{RUN}","wait":{{"kind":"queued","ahead":0,"waiting_for":"shared_context"}}}}"#
            ),
        ),
        (
            RpcEvent::RunWait {
                run_id: id(RUN),
                wait: None,
            },
            format!(r#"{{"type":"run_wait","runId":"{RUN}","wait":null}}"#),
        ),
        (
            RpcEvent::Notice {
                level: NoticeLevel::Warning,
                text: "Ignored 2 project resources".into(),
            },
            r#"{"type":"notice","level":"warning","text":"Ignored 2 project resources"}"#
                .into(),
        ),
        (
            RpcEvent::RunState {
                seq: 9,
                run_id: id(RUN),
                state: RunState::Waiting,
            },
            format!(r#"{{"type":"run_state","seq":9,"runId":"{RUN}","state":"waiting"}}"#),
        ),
        (
            RpcEvent::SessionArchived { seq: 10 },
            r#"{"type":"session_archived","seq":10}"#.into(),
        ),
        (
            RpcEvent::SessionUnarchived { seq: 11 },
            r#"{"type":"session_unarchived","seq":11}"#.into(),
        ),
        (
            RpcEvent::ModelChanged {
                seq: 12,
                model: json!({"id": "qwen", "provider": "local", "contextWindow": 262144}),
            },
            r#"{"type":"model_changed","seq":12,"model":{"id":"qwen","provider":"local","contextWindow":262144}}"#
                .into(),
        ),
        (
            RpcEvent::BranchChanged {
                seq: 13,
                branch_id: id(BRANCH),
            },
            format!(r#"{{"type":"branch_changed","seq":13,"branchId":"{BRANCH}"}}"#),
        ),
        (
            RpcEvent::GoalChanged {
                seq: 14,
                goal: id(GOAL),
                status: GoalStatusKind::Paused,
            },
            format!(r#"{{"type":"goal_changed","seq":14,"goal":"{GOAL}","status":"paused"}}"#),
        ),
    ]
}

#[test]
fn quip_events_have_snake_case_types_and_camel_case_fields() {
    for (event, golden) in events() {
        assert_golden(&event, &golden);
        assert_ignores_unknown_fields(&event);
    }
}

#[test]
fn a_new_pool_constraint_keeps_the_queue_position() {
    let wait: TurnWait = serde_json::from_value(
        json!({"kind": "queued", "ahead": 3, "waiting_for": "future_reason"}),
    )
    .unwrap();
    assert_eq!(
        wait,
        TurnWait::Queued {
            ahead: 3,
            waiting_for: Some(PoolWait::Unknown)
        }
    );
}

#[test]
fn resync_records_name_their_reason_and_the_cursor() {
    let cases = [
        (
            ResyncReason::StreamGap {
                run_id: id(RUN),
                content_index: 2,
                lost_bytes: 4096,
            },
            format!(r#""reason":"stream_gap","runId":"{RUN}","contentIndex":2,"lostBytes":4096"#),
        ),
        (
            ResyncReason::RecordOmitted { seq: 77 },
            r#""reason":"record_omitted","seq":77"#.into(),
        ),
        (
            ResyncReason::SessionChanged,
            r#""reason":"session_changed""#.into(),
        ),
        (
            ResyncReason::BranchChanged,
            r#""reason":"branch_changed""#.into(),
        ),
        (ResyncReason::Replay, r#""reason":"replay""#.into()),
        (
            ResyncReason::Reconnected,
            r#""reason":"reconnected""#.into(),
        ),
        (
            ResyncReason::SessionLost,
            r#""reason":"session_lost""#.into(),
        ),
    ];
    for (reason, fields) in cases {
        let resync = Resync { reason, cursor: 80 };
        assert_golden(&resync, &format!(r#"{{{fields},"cursor":80}}"#));
        assert_golden(
            &RpcEvent::Resync(resync),
            &format!(r#"{{"type":"resync",{fields},"cursor":80}}"#),
        );
        assert_ignores_unknown_fields(&RpcEvent::Resync(resync));
    }
    // A reason added later still tells the client to read its state again.
    let later: RpcEvent = serde_json::from_value(
        json!({"type": "resync", "reason": "daemon_upgraded", "cursor": 81, "since": 3}),
    )
    .unwrap();
    assert_eq!(
        later,
        RpcEvent::Resync(Resync {
            reason: ResyncReason::Unknown,
            cursor: 81
        })
    );
    assert!(serde_json::to_string(&later).is_err());
    // A known reason still needs its fields.
    assert!(
        serde_json::from_value::<RpcEvent>(
            json!({"type": "resync", "reason": "stream_gap", "cursor": 1})
        )
        .is_err()
    );
}

#[test]
fn values_added_later_read_as_unknown_and_are_never_written() {
    // A failure with a code added later still answers its request.
    let response: RpcResponse = serde_json::from_value(json!({
        "id": "r9",
        "type": "response",
        "command": "prompt",
        "success": false,
        "error": "Too many prompts",
        "code": "rate_limited",
        "retryable": true
    }))
    .unwrap();
    assert_eq!(response.id.as_deref(), Some("r9"));
    assert_eq!(response.code, Some(RpcErrorCode::Unknown));
    assert_eq!(response.retryable, Some(true));
    assert!(!RpcErrorCode::Unknown.retryable());
    assert!(serde_json::to_string(&response).is_err());

    let state: RpcEvent =
        serde_json::from_value(json!({"type": "connection_state", "state": "degraded"})).unwrap();
    assert_eq!(
        state,
        RpcEvent::ConnectionState {
            state: ConnectionState::Unknown,
            daemon_pid: None,
            daemon: None,
            revision: None,
        }
    );
    let state: RpcEvent = serde_json::from_value(
        json!({"type": "connection_state", "state": "lost", "daemon": "migrating"}),
    )
    .unwrap();
    assert!(matches!(
        state,
        RpcEvent::ConnectionState {
            daemon: Some(DaemonActivity::Unknown),
            ..
        }
    ));
    let wait: RpcEvent = serde_json::from_value(
        json!({"type": "run_wait", "runId": RUN, "wait": {"kind": "swapping"}}),
    )
    .unwrap();
    assert!(matches!(
        wait,
        RpcEvent::RunWait {
            wait: Some(TurnWait::Unknown),
            ..
        }
    ));
    let notice: RpcEvent =
        serde_json::from_value(json!({"type": "notice", "level": "debug", "text": "t"})).unwrap();
    assert_eq!(
        notice,
        RpcEvent::Notice {
            level: NoticeLevel::Unknown,
            text: "t".into()
        }
    );
    for record in [state, notice] {
        assert!(serde_json::to_string(&record).is_err());
    }
    // Unknown is a fallback, not a name: "unknown" reads as it, and a value
    // of another JSON type is still an error.
    assert_eq!(
        serde_json::from_str::<RpcErrorCode>(r#""unknown""#).unwrap(),
        RpcErrorCode::Unknown
    );
    assert!(serde_json::from_str::<RpcErrorCode>("7").is_err());
    assert!(serde_json::from_str::<NoticeLevel>("null").is_err());
}

#[test]
fn journal_event_records_carry_the_native_event_unchanged() {
    let journal = JournalEvent {
        version: JOURNAL_VERSION,
        sequence: 15,
        recorded_at: 1_700_000_000_000,
        session_id: id(SESSION),
        event: Event::InputQueueChanged {
            branch_id: id(BRANCH),
        },
    };
    let record = RpcEvent::JournalEvent {
        seq: 15,
        event: Box::new(journal.clone()),
    };
    let wire = serde_json::to_value(&record).unwrap();
    assert_eq!(wire["type"], "journal_event");
    assert_eq!(wire["seq"], 15);
    // snake_case keys, exactly as the daemon sends the event.
    assert_eq!(wire["event"], serde_json::to_value(&journal).unwrap());
    assert_eq!(wire["event"]["recorded_at"], 1_700_000_000_000_u64);
    assert_eq!(wire["event"]["event"]["data"]["branch_id"], BRANCH);
    assert_eq!(serde_json::from_value::<RpcEvent>(wire).unwrap(), record);
}

#[test]
fn upstream_session_events_are_not_quip_records() {
    for event in [
        json!({"type": "agent_start"}),
        json!({"type": "message_update", "assistantMessageEvent": {"type": "text_delta"}}),
        json!({"type": "response", "command": "ping", "success": true}),
    ] {
        assert!(serde_json::from_value::<RpcEvent>(event).is_err());
    }
}

#[test]
fn blob_references_use_rpc_names_for_stored_blobs() {
    let stored = BlobRef {
        sha256: "ab".repeat(32),
        byte_length: 2048,
        media_type: "image/png".into(),
    };
    let blob = RpcBlobRef::from(stored.clone());
    assert_golden(
        &blob,
        &format!(
            r#"{{"sha256":"{}","bytes":2048,"mimeType":"image/png"}}"#,
            "ab".repeat(32)
        ),
    );
    assert_ignores_unknown_fields(&blob);
    assert_eq!(BlobRef::from(blob), stored);
}

#[test]
fn event_ranges_are_empty_when_the_command_wrote_nothing() {
    let wrote = RpcEventRange { first: 5, last: 7 };
    assert!(!wrote.is_empty());
    assert!(!RpcEventRange { first: 5, last: 5 }.is_empty());
    assert!(RpcEventRange { first: 6, last: 5 }.is_empty());
    assert_golden(&wrote, r#"{"first":5,"last":7}"#);
}

#[test]
fn responses_ignore_fields_added_later() {
    let response = RpcResponse::failure(
        Some("r".into()),
        Some("compact".into()),
        RpcError::new(RpcErrorCode::Busy, "the quip daemon is busy"),
    )
    .with_receipt(id(COMMAND), 3, 2);
    assert_ignores_unknown_fields(&response);
    assert_eq!(response.retryable, Some(true));
}
