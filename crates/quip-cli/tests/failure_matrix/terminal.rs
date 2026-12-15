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
        inverse_cells(screen)
            .iter()
            .any(|&(row, col)| lines[row as usize].trim_end() == "draft text" && col == 10)
    }));
    assert_eq!(provider.request_bodies().len(), 1);
    drop(terminal);
    restored.sigkill();
    assert_eq!(provider.finish().await.len(), 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_crashed_mutation_requires_reconciliation_before_interactive_resume() {
    let dirs = RuntimeDirs::new("pty-tool");
    let provider = FakeProvider::start(vec![
        sse::tool(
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
    expect(&terminal, "/reconcile [tool-id] succeeded|failed");
    expect(&terminal, "Error: Check what the tool did.");
    assert_eq!(provider.request_bodies().len(), 1);
    let mut rpc = journal::client(&dirs).await;
    let calls = tools::tools(&mut rpc, run.id).await;
    assert_eq!(calls.len(), 1);
    tools::reconcile(&dirs, &calls[0], "failed");
    terminal.write(b"/run-resume\r").unwrap();
    expect(&terminal, "Recovered marker 551.");
    assert!(!dirs.cwd.join("marker").exists());
    drop(terminal);
    restored.sigkill();
    assert_eq!(provider.finish().await.len(), 2);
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
