use super::{
    agents::say, memory::wire, permissions_live::advertised, retry::start_retrying, settings::turn,
    *,
};
use quip_test_support::sse;

const TASK: &str = "Save the report.";
const REPORT: &str = "report.txt";
const REMINDER: &str = "You skipped an update.";

// Use the raw stream fragments so the complete response can omit text entirely.
fn raw_call(id: &str, name: &str, args: Value) -> String {
    sse::tool_call(id, name, args) + &sse::finish("tool_calls") + &sse::done()
}

fn write(prefix: String, path: &str) -> String {
    prefix + &raw_call("save", "write", json!({"path":path, "content":"saved"}))
}

async fn accept_write(listener: &TcpListener, prefix: String, missed: bool) {
    let (mut attempt, body) = wire(listener).await;
    let messages = body["messages"].to_string();
    assert!(messages.contains(TASK) && messages.contains("Reply briefly before tools."));
    assert!(advertised(&body, "write"));
    reply(&mut attempt, &write(prefix, REPORT)).await;

    let (mut next, body) = wire(listener).await;
    let messages = body["messages"].as_array().unwrap();
    let call = messages
        .iter()
        .find_map(|m| {
            (m["role"] == "assistant" && m["tool_calls"][0]["function"]["name"] == "write")
                .then(|| &m["tool_calls"][0])
        })
        .expect("the write must reach the tool on the first attempt");
    assert!(messages.iter().any(|m| {
        m["role"] == "tool"
            && m["tool_call_id"] == call["id"]
            && m["content"].to_string().contains(REPORT)
    }));
    assert_eq!(body["messages"].to_string().contains(REMINDER), missed);
    say(&mut next, "Saved.").await;
}

async fn check_saved(fixture: &Fixture, client: &mut Client, run: &Run) {
    assert_eq!(
        finished_run(client, run.id).await.state,
        RunState::Completed
    );
    assert_eq!(
        fs::read_to_string(fixture.cwd.join(REPORT)).unwrap(),
        "saved"
    );
    let calls = invocations(client, run.id).await;
    let mut writes = calls.iter().filter(|call| call.name == "write");
    assert_eq!(writes.next().unwrap().state, ToolState::Settled);
    assert!(writes.next().is_none(), "write ran twice");
    assert!(
        !history(client, run.branch_id)
            .await
            .iter()
            .any(|n| matches!(n.payload, NodePayload::InterruptedAssistant { .. }))
    );
}

#[tokio::test]
async fn silent_calls_run_and_thinking_counts_as_narration() {
    for (prefix, missed) in [
        (String::new(), true),
        (sse::text("  "), true),
        (sse::thinking("I’ll fix the mismatch."), false),
        (sse::thinking("  "), true),
        (sse::text("I’ll save the report."), false),
        (sse::text("\u{034f}\u{2800}\u{fe0f}"), true),
    ] {
        Box::pin(opening_case(prefix, missed)).await;
    }
}

async fn opening_case(prefix: String, missed: bool) {
    let (listener, endpoint) = listener().await;
    let fixture = Fixture::new();
    let mut policy = retry::QUICK;
    policy.enabled = false;
    let (daemon, mut client) = start_retrying(&fixture, &endpoint, policy).await;
    let session = fixture.session(&mut client).await;
    let run = turn(&mut client, &session, TASK).await;
    accept_write(&listener, prefix, missed).await;
    check_saved(&fixture, &mut client, &run).await;
    daemon.stop().await;
}

#[tokio::test]
async fn delivered_steering_prompts_a_reply_without_blocking_the_next_tool() {
    let (listener, endpoint) = listener().await;
    let fixture = Fixture::new();
    let (daemon, mut client) = start_retrying(&fixture, &endpoint, retry::QUICK).await;
    let session = fixture.session(&mut client).await;
    let run = turn(&mut client, &session, "Inspect the directory.").await;
    let (mut first, _) = wire(&listener).await;
    queue_modes::queue(&mut client, &session, &run, QueuedInputKind::Steering, TASK).await;
    let inspect = sse::text("I will check the directory.") + &raw_call("list", "ls", json!({}));
    reply(&mut first, &inspect).await;
    accept_write(&listener, String::new(), true).await;
    check_saved(&fixture, &mut client, &run).await;
    let calls = invocations(&mut client, run.id).await;
    assert_eq!(calls[0].name, "ls");
    assert_eq!(calls[0].state, ToolState::Settled);
    daemon.stop().await;
}

#[tokio::test]
async fn advice_and_interventions_prompt_a_reply_without_blocking_the_next_tool() {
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
    accept_write(&listener, String::new(), true).await;
    if feedback == "ADVISE" {
        let (mut stream, review) = wire(&listener).await;
        observer::check_observer(&review);
        say(&mut stream, "QUIET").await;
    }
    check_saved(&fixture, &mut client, &run).await;
    daemon.stop().await;
}

#[tokio::test]
async fn repeated_silent_calls_never_exhaust_retries_and_narration_clears_the_hint() {
    let (listener, endpoint) = listener().await;
    let fixture = Fixture::new();
    let (daemon, mut client) = start_retrying(&fixture, &endpoint, retry::QUICK).await;
    let session = fixture.session(&mut client).await;
    let run = turn(&mut client, &session, "ok fix that").await;
    for step in 0..=5 {
        let (mut stream, body) = wire(&listener).await;
        assert_eq!(
            body["messages"].to_string().contains(REMINDER),
            (1..=4).contains(&step)
        );
        if step == 5 {
            say(&mut stream, "Done.").await;
        } else {
            let prefix = if step == 4 {
                sse::thinking("I found the mismatch.")
            } else {
                String::new()
            };
            reply(
                &mut stream,
                &(prefix + &raw_call(&format!("list-{step}"), "ls", json!({}))),
            )
            .await;
        }
    }
    assert_eq!(
        finished_run(&mut client, run.id).await.state,
        RunState::Completed
    );
    assert_eq!(invocations(&mut client, run.id).await.len(), 5);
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
            5 => sse::thinking("I found the missing path and will check its parent."),
            _ => String::new(),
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
