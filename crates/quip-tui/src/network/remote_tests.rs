//! SSH history catch-up and archive recovery on the worker's actual socket.

use super::*;
use tokio::net::UnixStream;

fn running(chat: &Session, id: RunId) -> Run {
    Run {
        id,
        session_id: chat.id,
        branch_id: chat.active_branch,
        epoch: 1,
        state: RunState::Running,
        reason: None,
        pause_requested: false,
        pause_reason: None,
        final_response: None,
        attempt_started_at: None,
        model_retry: None,
    }
}

async fn reconnect(listener: &UnixListener, chat: &Session) -> BufReader<UnixStream> {
    let (socket, _) = listener.accept().await.unwrap();
    let mut stream = BufReader::new(socket);
    let request = read_request(&mut stream).await;
    assert!(
        matches!(request.action, ClientAction::BindSession { session_id } if session_id == chat.id)
    );
    let result = if chat.archived {
        Err(ProtocolError::new(
            ErrorCode::NotFound,
            "This chat was deleted.",
        ))
    } else {
        Ok(ServerResult::BoundSession {
            session: chat.clone(),
            ephemeral: false,
        })
    };
    reply_result(&mut stream, &request, result).await;
    stream
}

#[tokio::test]
async fn ssh_slow_history_and_catch_up_reach_a_running_turn() {
    tokio::time::timeout(Duration::from_secs(10), async {
        let (_directory, mut paths, listener) = fixture();
        paths.remote = true;
        let (chat, branch) = session();
        let (mut worker, mut rx) = attached_worker(paths, &chat, &branch);
        let first = chain(&branch, None, &texts(2, "first"));
        let skipped = chain(&branch, Some(newest(&first)), &texts(1, "skipped"));
        let page = chain(&branch, Some(newest(&skipped)), &texts(100, "later"));
        let run = running(&chat, RunId::new());
        let reads = [
            read_branch(&first),
            read_after(branch.id, newest(&first), Ok(page.clone())),
        ];
        let current = run.clone();
        let server = tokio::spawn(async move {
            let mut stream = reconnect(&listener, &chat).await;
            for (revision, read) in [2, 3].into_iter().zip(reads) {
                serve(
                    &mut stream,
                    vec![get_session(&chat), get_branch(&branch, revision)],
                )
                .await;
                let request = read_request(&mut stream).await;
                assert_eq!(request_timeout(false, &request.action), REQUEST_TIMEOUT);
                tokio::time::sleep(REQUEST_TIMEOUT + Duration::from_millis(100)).await;
                reply_result(&mut stream, &request, read(&request.action)).await;
                serve(
                    &mut stream,
                    vec![
                        active_run(Some(current.clone())),
                        queued_inputs(),
                        step(|action| {
                            assert!(matches!(action, ClientAction::GetTurnPreview { .. }));
                            Ok(ServerResult::TurnPreview(None))
                        }),
                        mailbox(),
                    ],
                )
                .await;
            }
            finished(stream).await;
        });
        for expected in [ids(&first), ids(&page)] {
            worker.refresh().await.unwrap();
            assert_eq!(windows(&drain(&mut rx)), [expected]);
            assert_eq!(worker.run.as_ref(), Some(&run));
        }
        assert_eq!(
            request_timeout(
                true,
                &ClientAction::GetActiveRun {
                    session_id: run.session_id
                }
            ),
            REQUEST_TIMEOUT
        );
        drop(worker);
        server.await.unwrap();
    })
    .await
    .unwrap();
}

async fn archived_metadata(stream: &mut BufReader<UnixStream>, chat: &Session) {
    let request = read_request(stream).await;
    assert!(
        matches!(request.action, ClientAction::GetSession { session_id } if session_id == chat.id)
    );
    reply(stream, &request, ServerResult::Session(chat.clone())).await;
}

async fn show_replacement(listener: &UnixListener, replacement: Session) {
    let id = replacement.id;
    let (socket, _) = listener.accept().await.unwrap();
    let mut picker = BufReader::new(socket);
    for page in [vec![replacement], vec![]] {
        let request = read_request(&mut picker).await;
        assert!(matches!(
            request.action,
            ClientAction::ListSessionPage { .. }
        ));
        reply(&mut picker, &request, ServerResult::Sessions(page)).await;
    }
    let cards = read_request(&mut picker).await;
    assert!(
        matches!(&cards.action, ClientAction::ListSessionCards { ids } if ids.as_slice() == [id])
    );
    reply(
        &mut picker,
        &cards,
        ServerResult::SessionCards {
            cards: vec![],
            more: vec![],
        },
    )
    .await;
    finished(picker).await;
}

#[tokio::test]
async fn ssh_archive_recovers_the_original_receipt_then_leaves_the_same_name_replacement_alone() {
    tokio::time::timeout(Duration::from_secs(6), async {
        let (_directory, mut paths, listener) = fixture();
        paths.remote = true;
        let (mut chat, branch) = session();
        let (replacement, _) = session();
        let replacement_id = replacement.id;
        let original_id = chat.id;
        assert_eq!(chat.name, replacement.name);
        let (mut worker, mut rx) = attached_worker(paths, &chat, &branch);
        let prompt = UserPrompt::from("hello");
        worker.pending =
            Some(prompt_pending(chat.clone(), branch, &prompt, None, None, None).unwrap());
        let server = tokio::spawn(async move {
            let mut first = reconnect(&listener, &chat).await;
            let start = read_request(&mut first).await;
            let ClientAction::StartTurn(command) = start.action else {
                panic!("expected turn")
            };
            let Command::BeginTurn { id, session_id, .. } = command.command else {
                panic!("expected begin")
            };
            assert_eq!(session_id, original_id);
            drop(first);
            chat.archived = true;
            for command_id in [CommandId::new(), command.id] {
                let mut retry = reconnect(&listener, &chat).await;
                archived_metadata(&mut retry, &chat).await;
                let replay = read_request(&mut retry).await;
                let ClientAction::StartTurn(repeated) = &replay.action else {
                    panic!("expected the same turn")
                };
                assert_eq!(repeated, &command);
                let outcome = CommandOutcome {
                    command_id,
                    first_event: 1,
                    last_event: 2,
                    result: CommandResult::Run(running(&chat, id)),
                };
                reply(
                    &mut retry,
                    &replay,
                    ServerResult::Command(Box::new(outcome)),
                )
                .await;
                finished(retry).await;
            }
            let mut refresh = reconnect(&listener, &chat).await;
            archived_metadata(&mut refresh, &chat).await;
            finished(refresh).await;
            show_replacement(&listener, replacement).await;
        });
        worker.finish_pending().await.unwrap();
        assert!(worker.link.connection().is_some());
        assert!(worker.pending.is_some());
        while worker.link.hold().is_some() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        // An unrelated receipt cannot release the original draft.
        worker.finish_pending().await.unwrap();
        assert!(worker.pending.is_some() && worker.run.is_none());
        worker.finish_pending().await.unwrap();
        assert!(worker.pending.is_none() && worker.link.lost_receipt.is_none());
        assert!(worker.attached.is_none() && worker.branch.is_none() && worker.run.is_none());
        assert!(worker.link.connection().is_none() && worker.client.is_none());
        let updates = drain(&mut rx);
        assert!(
            updates
                .iter()
                .any(|u| matches!(u, Update::Connection(None)))
        );
        assert!(updates.iter().any(|u| matches!(u, Update::Accepted)));
        assert!(!updates.iter().any(|u| matches!(u, Update::Error { .. })));
        assert!(updates.iter().any(|u| matches!(u,
            Update::Session(chat) if chat.archived && chat.id == original_id
        )));
        assert!(matches!(updates.last(), Some(Update::Picker(rows))
            if rows.len() == 1 && rows[0].session.id == replacement_id));
        server.await.unwrap();
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn ssh_archive_never_sends_a_new_prompt_or_accepts_another_chats_metadata() {
    tokio::time::timeout(Duration::from_secs(5), async {
        let (_directory, mut paths, listener) = fixture();
        paths.remote = true;
        let (mut chat, branch) = session();
        let (mut replacement, _) = session();
        let original_id = chat.id;
        let (mut worker, mut rx) = attached_worker(paths, &chat, &branch);
        let prompt = UserPrompt::from("unsent");
        worker.pending =
            Some(prompt_pending(chat.clone(), branch, &prompt, None, None, None).unwrap());
        let server = tokio::spawn(async move {
            chat.archived = true;
            finished(reconnect(&listener, &chat).await).await;
            let mut refresh = reconnect(&listener, &chat).await;
            let read = read_request(&mut refresh).await;
            assert!(matches!(read.action,
                ClientAction::GetSession { session_id } if session_id == original_id));
            replacement.archived = true;
            reply(&mut refresh, &read, ServerResult::Session(replacement)).await;
            finished(refresh).await;
        });
        worker.finish_pending().await.unwrap();
        assert!(drain(&mut rx).iter().any(|update| matches!(update,
            Update::Error { draft: Some(text), .. } if text == "unsent"
        )));
        assert!(worker.refresh().await.is_err());
        assert_eq!(worker.attached.as_ref().unwrap().id, original_id);
        assert!(worker.client.is_none());
        server.await.unwrap();
    })
    .await
    .unwrap();
}
