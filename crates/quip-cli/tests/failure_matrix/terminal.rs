//! Exercise the real interactive client across a daemon crash and rejected drafts.
use super::*;
use quip_test_support::{
    fault::{Action, Errno, FaultPlan, wait_reached},
    fixture_bin::fixture_bin,
    http::{Reply, WireFault},
    provider::FakeProvider,
    pty::{Predicate, Size, Spawn, Terminal, inverse_cells, rows},
    sse,
};
use std::time::Duration;

const LIMIT: Duration = Duration::from_secs(15);

fn client(dirs: &RuntimeDirs) -> Spawn {
    Spawn::new(fixture_bin("quip-test-support", "quip-pty-exec"), QUIP)
        .cwd(&dirs.cwd)
        .size(Size::new(124, 38))
        .env("PATH", "/usr/bin:/bin")
        .env("TERM", "xterm-256color")
        .env("SHELL", "/bin/sh")
        .env("HOME", dirs.path())
        .arg("--state-dir")
        .arg(&dirs.state)
        .arg("--config-dir")
        .arg(&dirs.config)
}

fn attach(dirs: &RuntimeDirs, session: quip_types::SessionId) -> Terminal {
    let terminal = Terminal::spawn(
        client(dirs)
            .arg("resume")
            .arg(session.to_string())
            .arg("--offline"),
    )
    .unwrap();
    expect(&terminal, "recovery fixture");
    terminal
}

fn expect(terminal: &Terminal, text: &str) {
    terminal
        .wait_for(Predicate::contains(text), LIMIT)
        .unwrap_or_else(|e| panic!("{e:?}\n{}", terminal.contents()));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn tui_survives_daemon_sigkill_and_shows_the_interrupted_turn() {
    let dirs = RuntimeDirs::new("pty-stream");
    let partial = "partial marker 125";
    let provider = FakeProvider::start(vec![
        Reply::sse(vec![sse::text(partial)]).with_fault(WireFault::HoldOpen),
    ])
    .await;
    let mut first = tools::launch(&dirs, &provider, None).await;
    let session = new_chat(&dirs);
    let terminal = attach(&dirs, session.id);
    terminal.write(b"Stream the marker\r").unwrap();
    expect(&terminal, partial);
    first.sigkill();
    terminal.write(b"draft text").unwrap();
    expect(&terminal, "draft text");
    let mut restored = tools::launch(&dirs, &provider, None).await;
    expect(&terminal, "interrupted · /run-resume");
    expect(&terminal, "Error: Reply interrupted");
    let screen = terminal.contents();
    assert_eq!(screen.matches(partial).count(), 1);
    assert_eq!(screen.matches("Error:").count(), 1);
    assert!(terminal.screen(|screen| {
        let lines = rows(screen);
        inverse_cells(screen).iter().any(|&(row, col)| {
            col == 10
                && lines[row as usize]
                    .split_once('│')
                    .is_some_and(|(draft, logo)| {
                        draft.trim_end() == "draft text"
                            && draft.chars().count() == 113
                            && logo.chars().any(|c| ('\u{2801}'..='\u{28ff}').contains(&c))
                    })
        })
    }));
    assert_eq!(provider.request_bodies().len(), 1);
    drop(terminal);
    restored.sigkill();
    assert_eq!(provider.finish().await.len(), 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_new_message_after_a_crashed_mutation_keeps_its_result_unknown() {
    let dirs = RuntimeDirs::new("pty-tool");
    let provider = FakeProvider::start(vec![
        sse::reply_then_tool(
            "once",
            "bash",
            serde_json::json!({"command":"echo unexpected > marker"}),
        ),
        sse::answer("Recovered marker 551."),
    ])
    .await;
    let point = "tool.dispatch.after_start";
    let plan = FaultPlan::new()
        .daemon(point, Action::Pause)
        .markers(dirs.path());
    let mut first = tools::launch(&dirs, &provider, Some(&plan)).await;
    let run = tools::start(&dirs, &mut journal::client(&dirs).await).await;
    assert_eq!(wait_reached(dirs.path(), point, DEFAULT).await, first.id());
    first.sigkill();
    let mut restored = tools::launch(&dirs, &provider, None).await;
    let terminal = attach(&dirs, run.session_id);
    expect(&terminal, "blocked");
    expect(&terminal, "Outcome unknown.");
    terminal.write(b"/run-resume\r").unwrap();
    expect(
        &terminal,
        "Send a new message to continue without repeating the tool call.",
    );
    assert!(!terminal.contents().contains("/reconcile"));
    assert_eq!(provider.request_bodies().len(), 1);
    let mut rpc = journal::client(&dirs).await;
    let calls = tools::tools(&mut rpc, run.id).await;
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].state, quip_types::ToolState::OutcomeUnknown);
    terminal.write(b"Continue from here.\r").unwrap();
    expect(&terminal, "Recovered marker 551.");
    assert!(!dirs.cwd.join("marker").exists());
    assert_eq!(
        tools::get_run(&mut rpc, run.id).await.state,
        quip_types::RunState::Cancelled
    );
    drop(terminal);
    restored.sigkill();
    let requests = provider.finish().await;
    assert_eq!(requests.len(), 2);
    let messages = requests[1]["messages"].as_array().unwrap();
    let results = messages
        .iter()
        .filter(|m| m["role"] == "tool")
        .collect::<Vec<_>>();
    assert_eq!(results.len(), 1);
    assert!(
        results[0]["content"]
            .to_string()
            .contains("may have taken effect")
    );
    assert!(
        messages.last().unwrap()["content"]
            .to_string()
            .contains("Continue from here.")
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn enter_after_a_lost_shell_receipt_never_replays_the_effect_or_its_sibling() {
    use serde_json::json;
    let dirs = RuntimeDirs::new("pty-effect");
    let marker = dirs.cwd.join("marker");
    let calls = ["printf x >> marker", "printf y >> marker"]
        .into_iter()
        .enumerate()
        .map(|(index, command)| {
            json!({
                "index": index, "id": format!("step{index}"), "type": "function",
                "function": {"name": "bash", "arguments": json!({"command": command}).to_string()}
            })
        })
        .collect::<Vec<_>>();
    let provider = FakeProvider::start(vec![
        Reply::sse(vec![
            sse::text("I will run both commands."),
            sse::delta(json!({"tool_calls": calls}), json!("tool_calls")),
            sse::done(),
        ]),
        sse::answer("Recovered after the write."),
    ])
    .await;
    // Stop inside the transaction after the shell exited, while its
    // output and the tool result can still roll back together.
    let point = "journal.commit.before";
    let plan = FaultPlan::new()
        .daemon(&format!("{point}/settle_tool_and_append"), Action::Pause)
        .markers(dirs.path());
    let mut first = tools::launch(&dirs, &provider, Some(&plan)).await;
    let run = tools::start(&dirs, &mut journal::client(&dirs).await).await;
    assert_eq!(wait_reached(dirs.path(), point, DEFAULT).await, first.id());
    assert_eq!(std::fs::read(&marker).unwrap(), b"x");
    first.sigkill();

    let mut restored = tools::launch(&dirs, &provider, None).await;
    let terminal = attach(&dirs, run.session_id);
    expect(&terminal, "Outcome unknown.");
    let mut rpc = journal::client(&dirs).await;
    let before = tools::tools(&mut rpc, run.id).await;
    assert_eq!(before.len(), 1);
    assert!(before[0].process.is_some());
    assert_eq!(before[0].state, quip_types::ToolState::OutcomeUnknown);
    terminal.write(b"Check where we left off.\r").unwrap();
    expect(&terminal, "Recovered after the write.");
    let after = tools::tools(&mut rpc, run.id).await;
    assert_eq!(after.len(), 2);
    let original = after.iter().find(|t| t.id == before[0].id).unwrap();
    assert_eq!(original.process, before[0].process);
    assert_eq!(original.state, quip_types::ToolState::Settled);
    assert_eq!(
        original.outcome.as_ref().unwrap().structured_content["outcome_unknown"],
        true
    );
    let skipped = after.iter().find(|t| t.id != before[0].id).unwrap();
    assert_eq!(skipped.arguments["command"], "printf y >> marker");
    assert_eq!(skipped.state, quip_types::ToolState::Settled);
    assert!(skipped.process.is_none());
    assert!(skipped.outcome.as_ref().unwrap().is_error);
    drop(terminal);
    restored.sigkill();
    let requests = provider.finish().await;
    assert_eq!(requests.len(), 2);
    let results = requests[1]["messages"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|m| m["role"] == "tool")
        .collect::<Vec<_>>();
    assert_eq!(results.len(), 2);
    let calls = requests[1]["messages"]
        .as_array()
        .unwrap()
        .iter()
        .find_map(|message| message["tool_calls"].as_array())
        .unwrap();
    assert_eq!(calls.len(), 2);
    assert_ne!(calls[0]["id"], calls[1]["id"]);
    assert_eq!(results[0]["tool_call_id"], calls[0]["id"]);
    assert!(
        results[0]["content"]
            .to_string()
            .contains("Inspect the current state")
    );
    assert_eq!(results[1]["tool_call_id"], calls[1]["id"]);
    assert!(results[1]["content"].to_string().contains("Not run:"));
    assert_eq!(std::fs::read(marker).unwrap(), b"x");
    quip_test_support::store_oracle::consistent(&dirs.state.join("journal.sqlite3"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn storage_full_rejection_keeps_the_draft() {
    let dirs = RuntimeDirs::new("pty-full");
    let provider = FakeProvider::start(vec![sse::answer("Saved marker 181.")]).await;
    let plan = FaultPlan::new()
        .daemon("blob.write.data", Action::Error(Errno::Enospc))
        .on_hit(1);
    let mut service = tools::launch(&dirs, &provider, Some(&plan)).await;
    let session = new_chat(&dirs);
    let terminal = attach(&dirs, session.id);
    let draft = format!("long draft start {} draft ending", "a".repeat(256 * 1024));
    terminal
        .write(format!("\x1b[200~{draft}\x1b[201~").as_bytes())
        .unwrap();
    expect(&terminal, "draft ending");
    terminal.write(b"\r").unwrap();
    expect(
        &terminal,
        "Error: No space left on device while writing the chat files. Free space, then retry.",
    );
    expect(&terminal, "draft ending");
    assert!(provider.request_bodies().is_empty());
    terminal.write(b"\r").unwrap();
    expect(&terminal, "Saved marker 181.");
    assert_eq!(provider.count_containing(&draft), 1);
    drop(terminal);
    service.sigkill();
    assert_eq!(provider.finish().await.len(), 1);
}

/// An unreadable selection keeps the launch prompt on hold. Changing the
/// unknown field marks a real retry without depending on how long it takes.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn quit_during_tool_selection_retry_leaves_the_chat_untouched() {
    let dirs = RuntimeDirs::new("pty-flags");
    let provider = FakeProvider::start(vec![]).await;
    let mut service = tools::launch(&dirs, &provider, None).await;
    let session = new_chat(&dirs);
    let id = session.id.to_string();
    success(
        cli(&dirs).args(["session", "tools", &id, "--tools", "read"]),
        &[],
    );
    let store = rusqlite::Connection::open(dirs.state.join("journal.sqlite3")).unwrap();
    let unreadable = |field: &str| {
        let record = serde_json::json!({"revision": 1, "flags": {(field): true}}).to_string();
        assert_eq!(
            store
                .execute(
                    "UPDATE chat_tool_flags SET record = ?2 WHERE session_id = ?1",
                    [&id, &record],
                )
                .unwrap(),
            1
        );
        record
    };
    unreadable("first_field");
    let mut terminal = Terminal::spawn(client(&dirs).args([
        "--offline",
        "--session",
        &id,
        "--no-tools",
        "Deferred marker 964",
    ]))
    .unwrap();
    expect(&terminal, "first_field");
    let expected = unreadable("second_field");
    expect(&terminal, "second_field");
    let screen = terminal.contents();
    assert!(!screen.contains("recovery fixture"), "{screen}");
    assert!(!screen.contains("Deferred marker 964"), "{screen}");
    terminal.write(b"/quit\r").unwrap();
    let finish = terminal.finish(LIMIT).unwrap();
    assert!(
        finish.status.is_some_and(|status| status.success()),
        "{finish:?}"
    );
    assert!(finish.terminal_restored(), "{finish:?}");
    let saved: String = store
        .query_row(
            "SELECT record FROM chat_tool_flags WHERE session_id = ?1",
            [&id],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(saved, expected);
    drop(store);
    let mut rpc = journal::client(&dirs).await;
    assert!(history(&mut rpc, session.active_branch).await.is_empty());
    service.sigkill();
    assert!(provider.finish().await.is_empty());
}
