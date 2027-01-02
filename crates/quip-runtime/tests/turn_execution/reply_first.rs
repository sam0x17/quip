use super::{
    agents::say, memory::wire, permissions_live::advertised, retry::start_retrying, settings::turn,
    *,
};
use quip_test_support::sse;

const TASK: &str = "Save the report.";
const DISCARDED: &str = "discarded.txt";
const REPLY: &str = "I will save the report now.";

// Use the raw stream fragments so the complete response can omit text entirely.
fn raw_call(id: &str, name: &str, args: Value) -> String {
    sse::tool_call(id, name, args) + &sse::finish("tool_calls") + &sse::done()
}

fn write(prefix: String, path: &str) -> String {
    prefix + &raw_call("save", "write", json!({"path":path, "content":"saved"}))
}

async fn awaiting_reply(listener: &TcpListener, trigger: &str) -> TcpStream {
    let (stream, body) = wire(listener).await;
    let messages = body["messages"].to_string();
    assert!(messages.contains(trigger));
    assert!(
        !messages.contains(DISCARDED),
        "silent write reached the parent history"
    );
    assert!(messages.contains("Reply in visible text"));
    assert!(advertised(&body, "write"));
    stream
}

async fn correct_write(listener: &TcpListener, trigger: &str, rejected: String) {
    let (mut attempt, body) = wire(listener).await;
    let messages = body["messages"].to_string();
    assert!(messages.contains(trigger));
    assert!(advertised(&body, "write"));
    reply(&mut attempt, &rejected).await;

    let mut retry = awaiting_reply(listener, trigger).await;
    assert!(messages.contains("Reply in visible text"));
    reply(&mut retry, &write(sse::text(REPLY), "report.txt")).await;
    let (mut next, body) = wire(listener).await;
    let messages = body["messages"].as_array().unwrap();
    let answer = messages
        .iter()
        .find(|m| m["role"] == "assistant" && m["content"].to_string().contains(REPLY))
        .expect("visible reply alongside the accepted write");
    let call = &answer["tool_calls"][0];
    assert_eq!(call["function"]["name"], "write");
    assert!(messages.iter().any(|m| {
        m["role"] == "tool"
            && m["tool_call_id"] == call["id"]
            && m["content"].to_string().contains("report.txt")
    }));
    say(&mut next, "Saved.").await;
}

async fn check_saved(fixture: &Fixture, client: &mut Client, run: &Run) {
    assert_eq!(
        finished_run(client, run.id).await.state,
        RunState::Completed
    );
    assert!(!fixture.cwd.join(DISCARDED).exists());
    assert_eq!(
        fs::read_to_string(fixture.cwd.join("report.txt")).unwrap(),
        "saved"
    );
    let calls = invocations(client, run.id).await;
    let mut writes = calls.iter().filter(|call| call.name == "write");
    assert_eq!(writes.next().unwrap().state, ToolState::Settled);
    assert!(
        writes.next().is_none(),
        "discarded write entered the journal"
    );
}

#[tokio::test]
async fn a_fresh_prompt_rejects_silent_blank_and_thinking_only_writes() {
    let late = sse::text("  ")
        + &sse::tool_call(
            "save",
            "write",
            json!({"path":DISCARDED, "content":"saved"}),
        )
        + &sse::text("Too late.")
        + &sse::finish("tool_calls")
        + &sse::done();
    for attempt in [
        write(String::new(), DISCARDED),
        write(sse::text(" \t\n"), DISCARDED),
        write(sse::thinking("Plan."), DISCARDED),
        write(sse::text("\u{034f}\u{2800}\u{fe0f}"), DISCARDED),
        write(
            sse::text(&format!(
                "{}Hidden.",
                " ".repeat(MAX_TEXT_BLOB_PREVIEW_BYTES)
            )),
            DISCARDED,
        ),
        late,
    ] {
        Box::pin(opening_case(attempt)).await;
    }
}

async fn opening_case(attempt: String) {
    let (listener, endpoint) = listener().await;
    let fixture = Fixture::new();
    let (daemon, mut client) = start_retrying(&fixture, &endpoint, retry::QUICK).await;
    let session = fixture.session(&mut client).await;
    let run = turn(&mut client, &session, TASK).await;
    correct_write(&listener, TASK, attempt).await;
    check_saved(&fixture, &mut client, &run).await;
    daemon.stop().await;
}

#[tokio::test]
async fn delivered_steering_requires_a_new_reply_after_an_accepted_tool() {
    let (listener, endpoint) = listener().await;
    let fixture = Fixture::new();
    let (daemon, mut client) = start_retrying(&fixture, &endpoint, retry::QUICK).await;
    let session = fixture.session(&mut client).await;
    let run = turn(&mut client, &session, "Inspect the directory.").await;
    let (mut first, _) = wire(&listener).await;
    queue_modes::queue(&mut client, &session, &run, QueuedInputKind::Steering, TASK).await;
    let inspect = sse::text("I will check the directory.") + &raw_call("list", "ls", json!({}));
    reply(&mut first, &inspect).await;
    correct_write(&listener, TASK, write(String::new(), DISCARDED)).await;
    check_saved(&fixture, &mut client, &run).await;
    let calls = invocations(&mut client, run.id).await;
    assert_eq!(calls[0].name, "ls");
    assert_eq!(calls[0].state, ToolState::Settled);
    daemon.stop().await;
}

#[tokio::test]
async fn progress_advice_and_final_intervention_each_require_a_new_reply() {
    for feedback in ["ADVISE", "INTERVENE"] {
        Box::pin(review_case(feedback)).await;
    }
}

async fn review_case(feedback: &str) {
    let (listener, endpoint) = listener().await;
    let fixture = Fixture::new();
    let (daemon, mut client) = start_retrying(&fixture, &endpoint, retry::QUICK).await;
    let session = fixture.session(&mut client).await;
    observer::enable(&mut client, session.id).await;
    let run = turn(&mut client, &session, "Inspect the directory.").await;
    if feedback == "ADVISE" {
        // Three settled groups trigger a progress review. Once the parent
        // has replied, the next two calls need no additional text.
        let list = |id| raw_call(id, "ls", json!({}));
        for response in [
            sse::text("I will check the directory.") + &list("one"),
            list("two"),
            list("three"),
        ] {
            let (mut stream, body) = wire(&listener).await;
            assert!(settings::system(&body).contains("every few tool calls"));
            reply(&mut stream, &response).await;
        }
    } else {
        let (mut stream, _) = wire(&listener).await;
        say(&mut stream, "The report is ready.").await;
    }
    let (mut stream, review) = wire(&listener).await;
    observer::check_observer(&review);
    say(&mut stream, &format!("{feedback} {TASK}")).await;
    correct_write(&listener, TASK, write(String::new(), DISCARDED)).await;
    if feedback == "ADVISE" {
        let (mut stream, review) = wire(&listener).await;
        observer::check_observer(&review);
        say(&mut stream, "QUIET").await;
    }
    check_saved(&fixture, &mut client, &run).await;
    daemon.stop().await;
}

#[tokio::test]
async fn persistent_silent_writes_block_after_two_output_retries() {
    let (listener, endpoint) = listener().await;
    let fixture = Fixture::new();
    let (daemon, mut client) = start_retrying(&fixture, &endpoint, retry::QUICK).await;
    let session = fixture.session(&mut client).await;
    let run = turn(&mut client, &session, TASK).await;
    for _ in 0..3 {
        let mut stream = awaiting_reply(&listener, TASK).await;
        reply(&mut stream, &write(String::new(), DISCARDED)).await;
    }
    tokio::select! {
        stopped = finished_run(&mut client, run.id) => assert_eq!(stopped.state, RunState::Blocked),
        _ = listener.accept() => panic!("unexpected fourth attempt"),
    }
    assert!(invocations(&mut client, run.id).await.is_empty());
    assert!(!fixture.cwd.join(DISCARDED).exists());
    daemon.stop().await;
}

#[tokio::test]
async fn a_long_tool_sequence_gets_a_progress_hint_until_the_parent_speaks() {
    let (listener, endpoint) = listener().await;
    let fixture = Fixture::new();
    let (daemon, mut client) = start_retrying(&fixture, &endpoint, retry::QUICK).await;
    let session = fixture.session(&mut client).await;
    let run = turn(&mut client, &session, "Check the files.").await;
    for step in 0..=6 {
        let (mut stream, body) = wire(&listener).await;
        let messages = body["messages"].to_string();
        assert_eq!(
            messages.contains("Give a one-sentence update now"),
            matches!(step, 4 | 5),
            "step {step}"
        );
        if step == 6 {
            say(&mut stream, "Done.").await;
            break;
        }
        let prefix = match step {
            0 => sse::text("I’ll check the files."),
            5 => sse::text("I found the missing path and will check its parent."),
            _ => sse::thinking("Checking another directory."),
        };
        let call = raw_call(&format!("check-{step}"), "ls", json!({"path":"."}));
        reply(&mut stream, &(prefix + &call)).await;
    }
    assert_eq!(
        finished_run(&mut client, run.id).await.state,
        RunState::Completed
    );
    assert_eq!(invocations(&mut client, run.id).await.len(), 6);
    daemon.stop().await;
}
