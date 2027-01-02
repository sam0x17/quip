//! Force SQLite to grow its WAL while the containing volume has no free blocks.

use super::super::{
    DEFAULT, ProcessDaemon, QUIP, RuntimeDirs, cli, history,
    journal::{client, receipt},
    new_chat, run, tools,
};
use quip_runtime::{Client, RuntimeError};
use quip_test_support::{
    bounded::{bounded, eventually},
    journal::integrity,
    ledger::{EffectLedger, shell_quote},
    provider::FakeProvider,
    small_volume::SmallVolume,
    sse,
    store_oracle::consistent,
};
use quip_types::{
    ClientAction, Command, CommandRequest, Message, NodeId, NodePayload, ProtocolError, Role,
    RunId, RunState, ServerResult, Session, StorageArea, ToolState,
};
use rusqlite::{Connection, OpenFlags};
use serde_json::json;
use std::{fs, path::Path, process::ExitStatus, time::Duration};

fn boot<'a>(
    dirs: &'a RuntimeDirs,
    control: &'a RuntimeDirs,
    provider: &FakeProvider,
) -> ProcessDaemon<'a> {
    ProcessDaemon::spawn_with_logs(
        Path::new(QUIP),
        dirs,
        control,
        &[],
        &["--endpoint", &provider.endpoint()],
        None,
    )
}

// A full disk can still accept commits in recycled WAL pages. Make
// SQLite extend the WAL on its next write. Keep a connection open
// without a transaction so the shared memory file survives restarts.
fn truncate_wal(db: &Path) -> Connection {
    let db = Connection::open_with_flags(
        db,
        OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NOFOLLOW,
    )
    .unwrap();
    db.busy_timeout(Duration::from_secs(3)).unwrap();
    let mode: String = db
        .query_row("PRAGMA journal_mode", [], |row| row.get(0))
        .unwrap();
    assert_eq!(mode, "wal");
    let checkpoint: (i64, i64, i64) = db
        .query_row("PRAGMA main.wal_checkpoint(TRUNCATE)", [], |row| {
            Ok((row.get(0)?, row.get(1)?, row.get(2)?))
        })
        .unwrap();
    assert_eq!(checkpoint, (0, 0, 0));
    db
}

fn append(chat: &Session, id: NodeId) -> ClientAction {
    ClientAction::Execute(Box::new(CommandRequest::new(Command::AppendNode {
        session_id: chat.id,
        branch_id: chat.active_branch,
        expected_revision: 0,
        id,
        payload: NodePayload::Message(Message::text(Role::User, "save once")),
        lease: None,
        consume_mail: None,
    })))
}

async fn refused(rpc: &mut Client, action: ClientAction) {
    let error = bounded(rpc.request(action)).await.unwrap_err();
    let RuntimeError::Remote(error) = error else {
        panic!("{error}")
    };
    assert_eq!(error, ProtocolError::storage_full(StorageArea::Journal));
}

async fn status(rpc: &mut Client, daemon: &ProcessDaemon<'_>) -> u64 {
    let ServerResult::Status {
        daemon_pid,
        last_event,
        ..
    } = bounded(rpc.request(ClientAction::Status)).await.unwrap()
    else {
        panic!("expected daemon status")
    };
    assert_eq!(daemon_pid, daemon.id());
    last_event
}

pub(super) async fn idle(volume: &SmallVolume) {
    let dirs = volume.dirs("idle");
    let control = RuntimeDirs::new("idle-control");
    let provider = FakeProvider::start(vec![sse::answer("Done.")]).await;
    let mut daemon = boot(&dirs, &control, &provider);
    daemon.ready().await;
    let note = new_chat(&dirs);
    let chat = new_chat(&dirs);
    let mut rpc = client(&dirs).await;
    let before = status(&mut rpc, &daemon).await;
    let node = NodeId::new();
    let save = append(&note, node);
    let run_id = RunId::new();
    let user = NodeId::new();
    let prompt = ClientAction::StartTurn(Box::new(CommandRequest::new(Command::BeginTurn {
        id: run_id,
        session_id: chat.id,
        branch_id: chat.active_branch,
        expected_revision: 0,
        user_node_id: user,
        message: Message::text(Role::User, "answer once"),
        from_queue: None,
        supersede: None,
    })));
    let db = dirs.state.join("journal.sqlite3");
    let keeper = truncate_wal(&db);
    let ballast = volume.fill();
    for action in [save.clone(), prompt.clone()] {
        refused(&mut rpc, action).await;
        assert_eq!(status(&mut rpc, &daemon).await, before);
        for session in [&note, &chat] {
            assert!(history(&mut rpc, session.active_branch).await.is_empty());
        }
    }
    let printed = run(
        cli(&dirs).args(["--print", "--session", &chat.id.to_string(), "print once"]),
        &[],
    );
    assert_eq!(printed.status.code(), Some(1), "{printed:?}");
    let advice = ProtocolError::storage_full(StorageArea::Journal).message;
    assert!(
        String::from_utf8_lossy(&printed.stderr).contains(&advice),
        "{printed:?}"
    );
    assert_eq!(status(&mut rpc, &daemon).await, before);
    for session in [&note, &chat] {
        assert!(history(&mut rpc, session.active_branch).await.is_empty());
    }
    assert!(provider.request_bodies().is_empty());
    ballast.assert_full();
    ballast.release();
    drop(keeper);

    let saved = receipt(&mut rpc, save.clone()).await;
    assert_eq!(saved.first_event, before + 1);
    assert_eq!(receipt(&mut rpc, save).await, saved);
    assert_eq!(status(&mut rpc, &daemon).await, saved.last_event);
    let accepted = receipt(&mut rpc, prompt.clone()).await;
    assert_eq!(accepted.first_event, saved.last_event + 1);
    tools::completed(&mut rpc, run_id).await;
    let after = status(&mut rpc, &daemon).await;
    assert_eq!(receipt(&mut rpc, prompt).await, accepted);
    assert_eq!(status(&mut rpc, &daemon).await, after);
    let notes = history(&mut rpc, note.active_branch).await;
    assert_eq!(notes.len(), 1);
    assert_eq!(notes[0].id, node);
    let messages = history(&mut rpc, chat.active_branch).await;
    assert_eq!(messages.iter().filter(|n| n.id == user).count(), 1);
    daemon.sigkill();
    assert_eq!(provider.finish().await.len(), 1);
    integrity(&db).unwrap();
    consistent(&db);
}

fn storage_exit(owner: &ProcessDaemon<'_>, status: ExitStatus) {
    let log = fs::read_to_string(&owner.logs()[1]).unwrap();
    assert_eq!(status.code(), Some(1), "{log}");
    assert!(!log.contains("panicked"), "{log}");
    let advice = ProtocolError::storage_full(StorageArea::Journal).message;
    assert_eq!(log.matches(&advice).count(), 1, "{log}");
}

pub(super) async fn active(volume: &SmallVolume) {
    let dirs = volume.dirs("active");
    let control = RuntimeDirs::new("active-control");
    let armed = control.cwd.join("armed");
    let release = control.cwd.join("release");
    let ledger = EffectLedger::new(control.cwd.join("effects"));
    // The barriers and ledger stay writable when the journal fills.
    // The final marker proves the shell emitted the full MiB.
    let command = format!(
        "{} && : > {} && n=0 &&
         while [ ! -f {} ]; do
           n=$((n+1))
           [ \"$n\" -lt 1000 ] || exit 77
           sleep 0.02
         done && printf '%1048576s' x && {}",
        ledger.shell_append("started"),
        shell_quote(armed.to_str().unwrap()),
        shell_quote(release.to_str().unwrap()),
        ledger.shell_append("emitted"),
    );
    let provider = FakeProvider::start(vec![sse::reply_then_tool(
        "fill",
        "bash",
        json!({"command": command}),
    )])
    .await;
    let mut daemon = boot(&dirs, &control, &provider);
    daemon.ready().await;
    let mut rpc = client(&dirs).await;
    let original = tools::start(&dirs, &mut rpc).await;
    eventually("shell ready to write", DEFAULT, || armed.is_file()).await;
    assert_eq!(ledger.entries(), ["started"]);
    let before = history(&mut rpc, original.branch_id).await;
    assert!(!before.is_empty());
    let calls = tools::tools(&mut rpc, original.id).await;
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].state, ToolState::Started);
    let db = dirs.state.join("journal.sqlite3");
    let keeper = truncate_wal(&db);
    let ballast = volume.fill();
    fs::write(&release, b"go").unwrap();
    let exit = bounded(async {
        loop {
            if let Some(exit) = daemon.try_wait() {
                break exit;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await;
    storage_exit(&daemon, exit);
    assert_eq!(ledger.entries(), ["started", "emitted"]);
    ballast.assert_full();
    integrity(&db).unwrap();
    consistent(&db);
    let mut full = boot(&dirs, &control, &provider);
    match full.ready_or_exit().await {
        Err(exit) => storage_exit(&full, exit),
        Ok(()) => {
            let mut rpc = client(&dirs).await;
            let cursor = status(&mut rpc, &full).await;
            refused(
                &mut rpc,
                ClientAction::Execute(Box::new(super::create(&dirs, 1))),
            )
            .await;
            assert_eq!(status(&mut rpc, &full).await, cursor);
            assert_eq!(history(&mut rpc, original.branch_id).await, before);
            full.sigkill();
        }
    }
    ballast.assert_full();
    ballast.release();
    drop(keeper);
    integrity(&db).unwrap();
    consistent(&db);
    let mut next = boot(&dirs, &control, &provider);
    next.ready().await;
    let mut rpc = client(&dirs).await;
    let recovered = tools::get_run(&mut rpc, original.id).await;
    assert_eq!(recovered.state, RunState::Blocked);
    assert_eq!(recovered.reason.as_deref(), Some("tool_outcome_unknown"));
    assert_eq!(recovered.epoch, original.epoch + 1);
    let pending = tools::tools(&mut rpc, original.id).await;
    assert_eq!(pending.len(), 1);
    assert_eq!(pending[0].id, calls[0].id);
    assert_eq!(pending[0].state, ToolState::OutcomeUnknown);
    assert_eq!(pending[0].result_node_id, None);
    assert_eq!(history(&mut rpc, original.branch_id).await, before);
    next.sigkill();
    assert_eq!(provider.finish().await.len(), 1);
    assert_eq!(ledger.entries(), ["started", "emitted"]);
    integrity(&db).unwrap();
    consistent(&db);
}
