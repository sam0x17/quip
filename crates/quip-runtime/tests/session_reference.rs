#![cfg(feature = "client")]
//! The requests `session_reference` makes against a scripted daemon: how a
//! chat reference is resolved, and how a fork copies a chat into a directory
//! with a new environment snapshot, reads a changed chat again once, turns
//! an empty chat into a new empty one, and keeps or removes the snapshot
//! after a refusal.

use quip_runtime::{
    Client, EnvironmentStore, RuntimeError, RuntimePaths,
    session_reference::{self, Reference},
};
use quip_types::*;
use std::{os::unix::fs::PermissionsExt, path::Path, time::Duration};
use tokio::{
    io::{AsyncBufReadExt, AsyncWriteExt, BufReader},
    net::{UnixListener, UnixStream},
    time::timeout,
};

type Reply = Result<ServerResult, ProtocolError>;

/// The state directory a scripted run used, kept until the test is done.
struct Scratch {
    _directory: tempfile::TempDir,
    paths: RuntimePaths,
}

/// Answers each request with the next scripted reply and returns the
/// requests it saw, with the state directory.
async fn scripted(
    replies: Vec<Reply>,
    exercise: impl AsyncFnOnce(&mut Client, &RuntimePaths),
) -> (Vec<ClientAction>, Scratch) {
    scripted_replies(replies.into_iter().map(Some).collect(), exercise).await
}

/// A missing reply closes the connection after reading the request.
async fn scripted_replies(
    replies: Vec<Option<Reply>>,
    exercise: impl AsyncFnOnce(&mut Client, &RuntimePaths),
) -> (Vec<ClientAction>, Scratch) {
    let directory = tempfile::Builder::new()
        .prefix("quip-reference-")
        .tempdir_in("/tmp")
        .unwrap();
    // Environment snapshots are stored only in a private state directory.
    std::fs::set_permissions(directory.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
    let paths = RuntimePaths::new(directory.path(), directory.path().join("config")).unwrap();
    let listener = UnixListener::bind(paths.socket()).unwrap();
    let server = tokio::spawn(async move {
        let (stream, _) = listener.accept().await.unwrap();
        let mut stream: BufReader<UnixStream> = BufReader::new(stream);
        let mut seen = Vec::new();
        for result in replies {
            let mut frame = Vec::new();
            assert!(stream.read_until(b'\n', &mut frame).await.unwrap() > 0);
            let request: ClientRequest = serde_json::from_slice(&frame).unwrap();
            seen.push(request.action);
            let Some(result) = result else { return seen };
            let mut bytes = serde_json::to_vec(&ServerResponse {
                version: PROTOCOL_VERSION,
                request_id: request.request_id,
                result,
            })
            .unwrap();
            bytes.push(b'\n');
            stream.get_mut().write_all(&bytes).await.unwrap();
        }
        let mut rest = Vec::new();
        assert_eq!(
            stream.read_until(b'\n', &mut rest).await.unwrap(),
            0,
            "an unscripted request: {}",
            String::from_utf8_lossy(&rest)
        );
        seen
    });
    let seen = timeout(Duration::from_secs(10), async {
        let mut client = Client::connect(&paths).await.unwrap();
        exercise(&mut client, &paths).await;
        drop(client);
        server.await.unwrap()
    })
    .await
    .unwrap();
    let scratch = Scratch {
        _directory: directory,
        paths,
    };
    (seen, scratch)
}

fn chat(name: &str, revision: Revision) -> Session {
    let id = SessionId::new();
    Session {
        id,
        root_id: id,
        parent_id: None,
        copied_from: None,
        cwd: "/elsewhere".into(),
        name: name.into(),
        environment: Some(EnvironmentId::new()),
        binding: None,
        active_branch: BranchId::new(),
        metadata_revision: revision,
        created_at: 1,
        updated_at: 1,
        archived: false,
    }
}

fn branch(chat: &Session, context_revision: Revision) -> Reply {
    Ok(ServerResult::Branch(Branch {
        id: chat.active_branch,
        session_id: chat.id,
        head: None,
        context_revision,
    }))
}

fn created(chat: Session) -> Reply {
    Ok(ServerResult::Command(Box::new(CommandOutcome {
        command_id: CommandId::new(),
        first_event: 1,
        last_event: 1,
        result: CommandResult::Session(chat),
    })))
}

fn refused(code: ErrorCode, message: &str) -> Reply {
    Err(ProtocolError::new(code, message))
}

fn command(action: &ClientAction) -> &Command {
    let ClientAction::Execute(request) = action else {
        panic!("expected a command, got {action:?}");
    };
    &request.command
}

/// The working directory a fork records: canonical, as the daemon requires.
fn here() -> String {
    std::fs::canonicalize(".")
        .unwrap()
        .to_str()
        .unwrap()
        .to_owned()
}

/// The fork's snapshot, and whether it is still stored.
fn snapshot(paths: &RuntimePaths, action: &ClientAction) -> (EnvironmentId, bool) {
    let environment = match command(action) {
        Command::ForkSession { environment, .. } | Command::CreateSession { environment, .. } => {
            environment.expect("a fork binds a snapshot")
        }
        other => panic!("expected a fork, got {other:?}"),
    };
    (
        environment,
        !EnvironmentStore::is_missing(&paths.state, environment),
    )
}

#[tokio::test]
async fn a_reference_is_resolved_by_the_daemon_with_the_working_directory() {
    let found = chat("plans", 1);
    let expected = found.clone();
    let (seen, _scratch) = scripted(
        vec![
            Ok(ServerResult::SessionMatch(Some(found))),
            Ok(ServerResult::SessionMatch(None)),
        ],
        async |client, _| {
            let cwd = Path::new("/work");
            assert_eq!(
                session_reference::resolve(client, "3F2A", cwd)
                    .await
                    .unwrap(),
                Some(expected)
            );
            assert_eq!(
                session_reference::resolve(client, "nothing", cwd)
                    .await
                    .unwrap(),
                None
            );
        },
    )
    .await;
    let references: Vec<_> = seen
        .iter()
        .map(|action| match action {
            ClientAction::ResolveSession { reference, cwd } => (reference.as_str(), cwd.as_str()),
            other => panic!("expected a resolve, got {other:?}"),
        })
        .collect();
    assert_eq!(references, [("3F2A", "/work"), ("nothing", "/work")]);
    assert_eq!(
        Reference::parse("3F2A", Path::new("/work")),
        Reference::Chat("3F2A".into())
    );
}

/// The copy runs in the current directory, bound to a snapshot of this
/// process's environment, and the snapshot stays with it.
#[tokio::test]
async fn a_fork_copies_the_active_path_into_the_current_directory() {
    let source = chat("plans", 4);
    let mut copy = chat("plans", 1);
    copy.cwd = here();
    let (from, expected) = (source.clone(), copy.clone());
    let (seen, scratch) = scripted(
        vec![branch(&source, 7), created(copy)],
        async |client, paths| {
            let forked = session_reference::fork(client, paths, &from, Path::new("."))
                .await
                .unwrap();
            assert_eq!(forked, expected);
        },
    )
    .await;
    assert!(
        matches!(&seen[0], ClientAction::GetBranch { branch_id } if *branch_id == source.active_branch),
        "{:?}",
        seen
    );
    let Command::ForkSession {
        source_session_id,
        expected_revision,
        expected_context_revision,
        target,
        cwd,
        ..
    } = command(&seen[1])
    else {
        panic!("expected a fork, got {:?}", seen[1]);
    };
    assert_eq!(*source_session_id, source.id);
    assert_eq!((*expected_revision, *expected_context_revision), (4, 7));
    assert_eq!(*target, SessionForkTarget::ActiveLeaf);
    assert_eq!(cwd.as_deref(), Some(here().as_str()));
    let (_, stored) = snapshot(&scratch.paths, &seen[1]);
    assert!(stored);
}

/// A chat changed since it was read is read again and the fork sent once
/// more against its new revisions, but only once.
#[tokio::test]
async fn a_fork_of_a_changed_chat_is_retried_once() {
    let source = chat("plans", 4);
    let mut changed = source.clone();
    changed.metadata_revision = 5;
    let copy = chat("plans", 1);
    let stale = "conflict: expected revision 4, current revision is 5";
    let from = source.clone();
    let (seen, _scratch) = scripted(
        vec![
            branch(&source, 7),
            refused(ErrorCode::Conflict, stale),
            Ok(ServerResult::Session(changed.clone())),
            branch(&source, 8),
            created(copy.clone()),
        ],
        async |client, paths| {
            let forked = session_reference::fork(client, paths, &from, Path::new("."))
                .await
                .unwrap();
            assert_eq!(forked, copy);
        },
    )
    .await;
    assert!(
        matches!(&seen[2], ClientAction::GetSession { session_id } if *session_id == source.id),
        "{:?}",
        seen
    );
    let Command::ForkSession {
        expected_revision,
        expected_context_revision,
        ..
    } = command(&seen[4])
    else {
        panic!("expected a fork, got {:?}", seen[4]);
    };
    assert_eq!((*expected_revision, *expected_context_revision), (5, 8));

    let from = source.clone();
    let (seen, scratch) = scripted(
        vec![
            branch(&source, 7),
            refused(ErrorCode::Conflict, stale),
            Ok(ServerResult::Session(changed)),
            branch(&source, 8),
            refused(
                ErrorCode::Conflict,
                "conflict: expected revision 5, current revision is 6",
            ),
        ],
        async |client, paths| {
            let error = session_reference::fork(client, paths, &from, Path::new("."))
                .await
                .unwrap_err();
            let RuntimeError::Remote(error) = error else {
                panic!("expected the daemon's refusal, got {error:?}");
            };
            assert_eq!(
                session_reference::refusal(&error),
                "expected revision 5, current revision is 6"
            );
        },
    )
    .await;
    // Refused for certain: the snapshot is bound to nothing and removed.
    let (_, stored) = snapshot(&scratch.paths, &seen[4]);
    assert!(!stored);
}

/// A chat with nothing to copy gives a new empty chat in the directory, with
/// its name, its saved tool selection and the fork's snapshot.
#[tokio::test]
async fn an_empty_chat_forks_into_a_new_empty_chat_with_its_name_and_tools() {
    let source = chat("plans", 2);
    let flags = ToolFlags {
        tools: Some(vec!["read".into()]),
        ..ToolFlags::default()
    };
    let copy = chat("plans", 1);
    let from = source.clone();
    let (seen, scratch) = scripted(
        vec![
            branch(&source, 1),
            refused(
                ErrorCode::InvalidRequest,
                "invalid operation: nothing to clone yet",
            ),
            Ok(ServerResult::ChatTools(ChatToolsState {
                session_id: source.id,
                record: ToolFlagRecord {
                    revision: 1,
                    flags: flags.clone(),
                },
                ancestors: Vec::new(),
            })),
            created(copy.clone()),
        ],
        async |client, paths| {
            let forked = session_reference::fork(client, paths, &from, Path::new("."))
                .await
                .unwrap();
            assert_eq!(forked, copy);
        },
    )
    .await;
    assert!(
        matches!(&seen[2], ClientAction::GetChatTools { session_id } if *session_id == source.id),
        "{:?}",
        seen
    );
    let Command::CreateSession {
        parent_id,
        cwd,
        name,
        tools,
        ..
    } = command(&seen[3])
    else {
        panic!("expected a new chat, got {:?}", seen[3]);
    };
    assert_eq!(*parent_id, None);
    assert_eq!(*cwd, here());
    assert_eq!(name, "plans");
    assert_eq!(tools.as_ref(), Some(&flags));
    let (fork_snapshot, _) = snapshot(&scratch.paths, &seen[1]);
    let (empty_snapshot, stored) = snapshot(&scratch.paths, &seen[3]);
    assert_eq!(fork_snapshot, empty_snapshot);
    assert!(stored);
}

/// The daemon's refusal comes back as is. A definite refusal removes the
/// snapshot; a busy or failing daemon may have made the copy, so the
/// snapshot stays for `quip env purge`.
#[tokio::test]
async fn a_refused_fork_keeps_the_snapshot_only_when_the_copy_may_exist() {
    for (code, message, kept_snapshot) in [
        (
            ErrorCode::Conflict,
            "conflict: wait for the current response to finish before changing the session tree",
            false,
        ),
        (ErrorCode::Busy, SHUTDOWN_ADMISSION_CLOSED, false),
        (ErrorCode::Busy, "busy: the journal is busy", true),
        (ErrorCode::Internal, "the journal failed", true),
    ] {
        let source = chat("plans", 1);
        let from = source.clone();
        let (seen, scratch) = scripted(
            vec![branch(&source, 1), refused(code, message)],
            async |client, paths| {
                let error = session_reference::fork(client, paths, &from, Path::new("."))
                    .await
                    .unwrap_err();
                let RuntimeError::Remote(error) = error else {
                    panic!("expected the daemon's refusal, got {error:?}");
                };
                assert_eq!(error.code, code);
            },
        )
        .await;
        let (_, stored) = snapshot(&scratch.paths, &seen[1]);
        assert_eq!(stored, kept_snapshot, "{message}");
    }
}

/// A draining daemon has accepted no import, while an internal failure may
/// have happened after the journal committed the chat.
#[tokio::test]
async fn a_refused_import_discards_only_a_definitely_unused_snapshot() {
    for (code, message, kept) in [
        (ErrorCode::Busy, SHUTDOWN_ADMISSION_CLOSED, false),
        (ErrorCode::Internal, "the journal failed", true),
    ] {
        let (seen, scratch) = scripted(vec![refused(code, message)], async |client, paths| {
            let preview = SessionImportPreview {
                format: SessionImportFormat::Quip,
                sha256: "a".repeat(64),
                name: "import".into(),
                cwd: None,
                branches: 1,
                nodes: 1,
                existing: None,
                foreign: None,
            };
            let result =
                quip_runtime::commit_import(client, paths, &preview, Some(Path::new("."))).await;
            assert!(matches!(result, Err(RuntimeError::Remote(error)) if error.code == code));
        })
        .await;
        let [ClientAction::SessionTransfer(request)] = seen.as_slice() else {
            panic!("expected one commit");
        };
        let SessionTransferAction::Commit {
            environment: Some(id),
            ..
        } = request.as_ref()
        else {
            panic!("expected a commit with a snapshot");
        };
        assert_eq!(
            !EnvironmentStore::is_missing(&scratch.paths.state, *id),
            kept,
            "{message}"
        );
    }
}

#[tokio::test]
async fn a_foreign_import_keeps_the_bound_snapshot_if_its_reply_is_lost() {
    use quip_runtime::interchange_client::ForeignImportSnapshot;
    let preview = ForeignImportPreview {
        agent: ExternalAgent::Codex,
        external_session_id: "fixture".into(),
        source_file: "fixture.jsonl".into(),
        title: None,
        recorded_cwd: None,
        cwd: here(),
        cwd_source: CwdSource::Client,
        folder_trusted: false,
        turns: 1,
        entries: 2,
        materialized_from_turn: 1,
        spliced_harness: 0,
        findings: FindingCounts::default(),
        redactions: 0,
        read_only: false,
        status: ReimportStatus::New,
        fit: None,
        notices: vec![],
        prepared_key: "fixture".into(),
    };
    for (reply, kept) in [
        (None, true),
        (
            Some(refused(ErrorCode::Busy, SHUTDOWN_ADMISSION_CLOSED)),
            false,
        ),
        (Some(refused(ErrorCode::Conflict, "changed")), false),
        (Some(refused(ErrorCode::Internal, "journal failed")), true),
    ] {
        let (seen, scratch) = scripted_replies(vec![reply], async |client, paths| {
            let cancelled = ForeignImportSnapshot::capture(paths).unwrap();
            let id = cancelled.id();
            drop(cancelled);
            assert!(EnvironmentStore::is_missing(&paths.state, id));
            let snapshot = ForeignImportSnapshot::capture(paths).unwrap();
            assert!(snapshot.commit(client, &preview).await.is_err());
        })
        .await;
        let [ClientAction::SessionTransfer(request)] = seen.as_slice() else {
            panic!("expected one commit");
        };
        let SessionTransferAction::CommitForeign(commit) = request.as_ref() else {
            panic!("expected a foreign commit");
        };
        let environment = commit.environment.unwrap();
        assert_eq!(
            !EnvironmentStore::is_missing(&scratch.paths.state, environment),
            kept
        );
    }
}
