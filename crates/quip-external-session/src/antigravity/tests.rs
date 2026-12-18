use super::*;
use serde_json::json;

fn start() -> Replay {
    Replay::new("chat_1", "/project").unwrap()
}

fn push(replay: &mut Replay, update: Value) -> Result<(), ReplayError> {
    replay.push(&json!({"sessionId":"chat_1","update":update}))
}

fn chunk(role: &str, id: Option<&str>, text: &str) -> Value {
    json!({
        "sessionUpdate": format!("{role}_message_chunk"),
        "messageId": id, "content":{"type":"text","text":text}
    })
}

fn question() -> Replay {
    let mut replay = start();
    push(&mut replay, chunk("user", Some("1"), "Who?")).unwrap();
    replay
}

#[test]
fn antigravity_history_is_stable_across_chunk_boundaries() {
    let mut streamed = start();
    for text in ["Wh", "o?"] {
        push(&mut streamed, chunk("user", Some("q"), text)).unwrap();
    }
    push(&mut streamed, chunk("agent", None, "Hello ")).unwrap();
    push(
        &mut streamed,
        json!({"sessionUpdate":"session_info_update","title":"private"}),
    )
    .unwrap();
    push(&mut streamed, chunk("agent", None, "🌏")).unwrap();
    let mut whole = question();
    push(&mut whole, chunk("agent", Some("abcdef"), "Hello 🌏")).unwrap();
    let bytes = streamed.finish().unwrap();
    assert_eq!(bytes, whole.finish().unwrap());
    let read = decode(&bytes).unwrap();
    assert_eq!(read.session_id, "chat_1");
    assert_eq!(read.cwd, "/project");
    assert_eq!(read.turns, 1);
    assert_eq!(read.entries.len(), 2);
    assert_eq!(read.entries[1].0.number, 3);
    assert!(matches!(&read.entries[1].1, Record::Assistant(text) if text.text == "Hello 🌏"));
}

#[test]
fn antigravity_history_keeps_restricted_content_out_of_transfers() {
    let mut replay = question();
    for update in [
        json!({"sessionUpdate":"agent_thought_chunk","content":{"type":"text","text":"hidden"}}),
        json!({"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"hidden","annotations":{"audience":["assistant"]}}}),
        json!({"sessionUpdate":"agent_message_chunk","content":{"type":"resource_link","uri":"file:///hidden","name":"hidden"}}),
        json!({"sessionUpdate":"agent_message_chunk","content":{"type":"audio","mimeType":"audio/wav","data":"hidden"}}),
        json!({"sessionUpdate":"agent_message_chunk","content":{"type":"resource","resource":{"uri":"file:///hidden","text":"hidden"}}}),
        json!({"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"answer","_meta":{"private":"hidden"}}}),
    ] {
        push(&mut replay, update).unwrap();
    }
    let bytes = replay.finish().unwrap();
    assert!(!std::str::from_utf8(&bytes).unwrap().contains("hidden"));
    let read = decode(&bytes).unwrap();
    assert!(
        matches!(&read.entries[1].1, Record::Assistant(text) if text.omitted == 4 && text.text.ends_with("answer"))
    );
}

#[test]
fn antigravity_tool_updates_replace_the_output_for_the_matching_call() {
    let mut replay = question();
    for update in [
        json!({"sessionUpdate":"tool_call","toolCallId":"hidden_1","title":"hidden","rawInput":{"text":"hidden"},"rawOutput":"hidden"}),
        json!({"sessionUpdate":"tool_call","toolCallId":"hidden_2","status":"completed","name":"test","title":"hidden"}),
        json!({"sessionUpdate":"tool_call_update","toolCallId":"hidden_1","status":"in_progress","content":[{"type":"content","content":{"type":"text","text":"hidden"}}]}),
        json!({"sessionUpdate":"tool_call_update","toolCallId":"hidden_1","name":"check","status":"failed","content":[
            {"type":"content","content":{"type":"text","text":"final"}},
            {"type":"terminal","terminalId":"hidden"}
        ]}),
        json!({"sessionUpdate":"tool_call_update","toolCallId":"hidden_1","name":null,"content":null,"status":null}),
    ] {
        push(&mut replay, update).unwrap();
    }
    let bytes = replay.finish().unwrap();
    assert!(!std::str::from_utf8(&bytes).unwrap().contains("hidden"));
    let read = decode(&bytes).unwrap();
    assert!(matches!(&read.entries[1].1, Record::Tool {
        name, missing_input: true, status: ToolStatus::Failed, output
    } if name == "check" && output.text.starts_with("final") && output.omitted == 1));
    assert!(matches!(&read.entries[2].1, Record::Tool {
        name, status: ToolStatus::Completed, ..
    } if name == "test"));
}

#[test]
fn antigravity_errors_invalidate_the_entire_replay() {
    assert!(matches!(Replay::new("chat", "relative"), Err(Invalid)));
    assert!(matches!(
        Replay::new("../../chat", "/project"),
        Err(Invalid)
    ));
    assert_eq!(start().finish(), Err(Incomplete));
    assert_eq!(
        push(&mut start(), chunk("agent", None, "orphan")),
        Err(Incomplete)
    );
    let mut mixed = question();
    assert_eq!(
        mixed.push(&json!({"sessionId":"x","update":chunk("agent", None, "oops")})),
        Err(MixedSession)
    );
    assert_eq!(mixed.finish(), Err(Incomplete));
    for invalid in [
        json!({"sessionUpdate":"agent_message_chunk","content":{"type":"text"}}),
        json!({"sessionUpdate":"tool_call_update","toolCallId":"missing"}),
        json!({"sessionUpdate":"tool_call","title":"x","toolCallId":"bad","status":"unknown"}),
        json!({"sessionUpdate":"compaction_summary_chunk"}),
        json!({"sessionUpdate":"session_message_chunk"}),
        chunk("agent", Some("1"), "other role"),
    ] {
        let mut replay = question();
        assert!(push(&mut replay, invalid).is_err());
        assert_eq!(replay.finish(), Err(Incomplete));
    }
    let mut replay = question();
    let tool = json!({"sessionUpdate":"tool_call","toolCallId":"a","title":"running"});
    push(&mut replay, tool.clone()).unwrap();
    assert_eq!(replay.finish(), Err(Incomplete));
    let mut replay = question();
    push(&mut replay, tool.clone()).unwrap();
    assert_eq!(push(&mut replay, tool), Err(Invalid));
    let mut replay = question();
    push(&mut replay, chunk("agent", Some("a"), "done")).unwrap();
    push(&mut replay, chunk("user", Some("q"), "again")).unwrap();
    assert_eq!(
        push(&mut replay, chunk("agent", Some("a"), "stale")),
        Err(Invalid)
    );
}

#[test]
fn antigravity_daemon_rejects_partial_or_noncanonical_history() {
    let mut replay = question();
    push(&mut replay, chunk("agent", None, "reply")).unwrap();
    let text = String::from_utf8(replay.finish().unwrap()).unwrap();
    let (first, _) = text.rsplit_once("reply").unwrap();
    let (header, body) = text.split_once('\n').unwrap();
    for corrupt in [
        first.to_owned(),
        format!("{header}\n{}\n", body.lines().next().unwrap()),
        format!("{text}{body}"),
        text.replace("reply", "reply\",\"secret\":\"unexpected"),
        text.replace("\"antigravity_replay\":1", "\"antigravity_replay\":2"),
        text.replace("/project", "relative"),
        text.replace("\"omitted\":0", "\"omitted\":100"),
        text.replace('\n', "\r\n"),
    ] {
        assert!(decode(corrupt.as_bytes()).is_err());
    }
}

#[test]
fn antigravity_replay_bounds_events_text_and_tool_records() {
    let mut replay = question();
    replay.events = lines::MAX_LINES;
    assert_eq!(push(&mut replay, chunk("user", Some("1"), "!")), Err(Limit));
    let mut replay = question();
    replay.remaining = 1;
    assert_eq!(push(&mut replay, chunk("agent", None, "🌏")), Err(Limit));
    let mut replay = question();
    replay.window.nodes = WindowLimits::default().max_entries - 1;
    assert_eq!(
        push(
            &mut replay,
            json!({"sessionUpdate":"tool_call","toolCallId":"one","title":"test"})
        ),
        Err(Limit)
    );
    let mut replay = start();
    for i in 0..2_000 {
        push(&mut replay, chunk("user", None, &format!("question {i}"))).unwrap();
        push(&mut replay, chunk("agent", None, "ok")).unwrap();
    }
    let read = decode(&replay.finish().unwrap()).unwrap();
    assert_eq!(read.turns, 2_000);
    assert_eq!(read.entries.len(), 4_000);
}
