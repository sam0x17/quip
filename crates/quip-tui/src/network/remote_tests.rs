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

fn remote_metadata(chat: &Session, label: Option<&str>) -> Step {
    let session = chat.clone();
    let checkout = label.map(str::to_owned);
    step(move |action| {
        assert!(
            matches!(action, ClientAction::GetSessionActivity {
            session_id, branch_id, after: None, checkout: true,
        } if *session_id == session.id && *branch_id == session.active_branch),
            "{action:?}"
        );
        Ok(ServerResult::SessionActivity {
            session,
            cursor: quip_types::UsageCursor {
                through: 1,
                imports: 0,
            },
            recount: false,
            checkout,
        })
    })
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
async fn ssh_checkout_changes_share_the_metadata_poll_without_counting_or_idle_redraws() {
    tokio::time::timeout(Duration::from_secs(5), async {
        let (_directory, mut paths, listener) = fixture();
        paths.remote = true;
        let (chat, branch) = session();
        let (mut worker, mut rx) = attached_worker(paths, &chat, &branch);
        let steps = vec![
            remote_metadata(&chat, Some("main • 12345678")),
            remote_metadata(&chat, Some("main • 12345678")),
            remote_metadata(&chat, Some("main • abcdef12")),
            remote_metadata(&chat, None),
            step(|action| {
                assert!(matches!(action, ClientAction::GetSessionActivity {checkout:true,..}));
                refused(ErrorCode::InvalidRequest)
            }),
            get_session(&chat),
            get_session(&chat),
        ];
        let peer = chat.clone();
        let server = tokio::spawn(async move {
            let mut stream = reconnect(&listener, &peer).await;
            serve(&mut stream, steps).await;
            finished(stream).await;
        });
        for expected in [Some(Some("main • 12345678")), None, Some(Some("main • abcdef12")), Some(None), None, None] {
            assert_eq!(worker.refresh_session(chat.id).await.unwrap(), chat);
            let updates = drain(&mut rx);
            if let Some(value) = expected {
                assert!(matches!(updates.as_slice(), [Update::Checkout {session_id,cwd,label}]
                    if *session_id == chat.id && cwd == chat.effective_cwd() && label.as_deref() == value));
            } else {
                assert!(updates.is_empty());
            }
        }
        drop(worker);
        server.await.unwrap();
    }).await.unwrap();
}

#[tokio::test]
async fn ssh_checkout_tracks_the_display_across_silent_and_visible_reconnects() {
    tokio::time::timeout(Duration::from_secs(5), async {
        let (_directory, mut paths, listener) = fixture();
        paths.remote = true;
        let (chat, branch) = session();
        let (mut worker, mut rx) = attached_worker(paths, &chat, &branch);
        let peer = chat.clone();
        let server = tokio::spawn(async move {
            let mut stream = reconnect(&listener, &peer).await;
            let label = Some("trunk • 12345678");
            serve(
                &mut stream,
                vec![remote_metadata(&peer, label), remote_metadata(&peer, label)],
            )
            .await;
            finished(stream).await;
            let mut stream = reconnect(&listener, &peer).await;
            serve(
                &mut stream,
                vec![remote_metadata(&peer, None), remote_metadata(&peer, None)],
            )
            .await;
            finished(stream).await;
        });
        worker.refresh_session(chat.id).await.unwrap();
        assert!(matches!(
            drain(&mut rx).as_slice(),
            [Update::Checkout { label: Some(_), .. }]
        ));
        let error = TuiError::Runtime(RuntimeError::Io(std::io::ErrorKind::TimedOut.into()));
        assert!(worker.connection_failed(&error).await);
        assert!(matches!(
            drain(&mut rx).as_slice(),
            [Update::Connection(Some(_))]
        ));
        worker.answered().await;
        worker.refresh_session(chat.id).await.unwrap();
        assert!(matches!(
            drain(&mut rx).as_slice(),
            [
                Update::Connection(None),
                Update::Checkout { label: Some(_), .. }
            ]
        ));
        worker.client = None;
        worker.refresh_session(chat.id).await.unwrap();
        assert!(matches!(
            drain(&mut rx).as_slice(),
            [Update::Checkout { label: None, .. }]
        ));
        worker.refresh_session(chat.id).await.unwrap();
        assert!(drain(&mut rx).is_empty());
        drop(worker);
        server.await.unwrap();
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn a_failed_chat_poll_cannot_reject_input_waiting_in_the_client() {
    tokio::time::timeout(Duration::from_secs(5), async {
        for remote in [false, true] {
            let (_directory, mut paths, listener) = fixture();
            paths.remote = remote;
            let (chat, branch) = session();
            let (mut worker, mut rx) = attached_worker(paths, &chat, &branch);
            let run = running(&chat, RunId::new());
            worker.run = Some(run.clone());
            let (inputs, mut actions) = mpsc::channel(1);
            let server = tokio::spawn(async move {
                let mut stream = if remote {
                    reconnect(&listener, &chat).await
                } else {
                    BufReader::new(listener.accept().await.unwrap().0)
                };
                let metadata = if remote {
                    remote_metadata(&chat, None)
                } else {
                    get_session(&chat)
                };
                serve(&mut stream, vec![metadata]).await;
                let read = read_request(&mut stream).await;
                assert!(matches!(read.action, ClientAction::GetBranch { .. }));
                // Enter arrives while the daemon is answering the poll.
                let input = Action::QueueInput {
                    session_id: chat.id,
                    branch_id: branch.id,
                    target: QueueTarget::Run(run.lease()),
                    kind: QueuedInputKind::Steering,
                    text: "check progress".into(),
                    literal: false,
                    attachments: vec![],
                };
                assert!(inputs.try_send(input).is_ok());
                reply_result(&mut stream, &read, refused(ErrorCode::Busy)).await;

                let send = read_request(&mut stream).await;
                let ClientAction::Execute(command) = &send.action else {
                    panic!("expected the queued message")
                };
                assert!(
                    matches!(&command.command, Command::QueueInput { lease, input, .. }
                    if *lease == run.lease() && input.text.complete() == Some("check progress"))
                );
                reply_result(&mut stream, &send, refused(ErrorCode::Conflict)).await;
                finished(stream).await;
            });
            worker.tick().await.unwrap();
            assert!(
                matches!(drain(&mut rx).as_slice(), [Update::Status(message)]
                if message.contains("refused"))
            );
            // Only the queue request's own refusal returns the draft.
            worker.handle(actions.try_recv().unwrap()).await.unwrap();
            assert!(
                matches!(drain(&mut rx).as_slice(), [Update::Error { draft: Some(text), .. }]
                if text == "check progress")
            );
            drop(worker);
            server.await.unwrap();
        }
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn history_navigation_failures_do_not_reject_a_pending_send() {
    tokio::time::timeout(Duration::from_secs(5), async {
        for older in [true, false] {
            let (_directory, mut paths, listener) = fixture();
            paths.remote = true;
            let (chat, branch) = session();
            let (mut worker, mut rx) = attached_worker(paths, &chat, &branch);
            let before = NodeId::new();
            let action = if older { Action::Older(before) } else { Action::Latest };
            let server = async {
                let mut stream = reconnect(&listener, &chat).await;
                let read = read_request(&mut stream).await;
                if older {
                    assert!(matches!(read.action, ClientAction::ReadBranch { before: Some(id), .. } if id == before));
                } else {
                    assert!(matches!(read.action, ClientAction::GetSessionActivity { checkout: true, session_id, .. } if session_id == chat.id));
                }
                reply_result(&mut stream, &read, refused(ErrorCode::Busy)).await;
            };
            let (result, ()) = tokio::join!(worker.handle(action), server);
            result.unwrap();
            assert!(
                matches!(drain(&mut rx).as_slice(), [Update::Status(message)]
                if message.contains("refused"))
            );
        }
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn a_failed_read_after_compaction_does_not_reject_the_next_send() {
    tokio::time::timeout(Duration::from_secs(5), async {
        let (_directory, mut paths, listener) = fixture();
        paths.remote = true;
        let (chat, branch) = session();
        let (mut worker, mut rx) = attached_worker(paths, &chat, &branch);
        let id = CommandId::new();
        let request = CompactionRequest {
            id,
            session_id: chat.id,
            expected_revision: chat.metadata_revision,
            expected_context_revision: branch.context_revision,
            summary_node_id: NodeId::new(),
            instructions: None,
        };
        let server = async {
            let mut stream = reconnect(&listener, &chat).await;
            let start = read_request(&mut stream).await;
            assert!(matches!(start.action, ClientAction::Compact(_)));
            let done = CompactionStatus::Completed(Box::new(chat.clone()));
            reply_result(&mut stream, &start, Ok(ServerResult::Compaction(done))).await;
            let read = read_request(&mut stream).await;
            assert!(matches!(read.action, ClientAction::GetSessionActivity { checkout: true, session_id, .. } if session_id == chat.id));
            reply_result(&mut stream, &read, refused(ErrorCode::Busy)).await;
        };
        let (result, ()) = tokio::join!(worker.handle(Action::Compact(request)), server);
        result.unwrap();
        assert!(matches!(
            drain(&mut rx).as_slice(),
            [Update::Compaction { id: finished, state: SummaryUpdate::Finished(_) }, Update::Status(message)]
                if *finished == id && message.contains("refused")
        ));
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn ssh_chat_polls_still_signal_upgrade_and_reconnect() {
    tokio::time::timeout(Duration::from_secs(5), async {
        for upgrade in [false, true] {
            let (_directory, mut paths, listener) = fixture();
            paths.remote = true;
            let (chat, branch) = session();
            let (mut worker, mut rx) = attached_worker(paths, &chat, &branch);
            let server = async {
                let mut stream = reconnect(&listener, &chat).await;
                let read = read_request(&mut stream).await;
                assert!(matches!(read.action, ClientAction::GetSessionActivity { checkout: true, session_id, .. } if session_id == chat.id));
                if upgrade {
                    let error = ProtocolError::new(
                        ErrorCode::VersionMismatch,
                        quip_runtime::NEWER_DAEMON_HINT,
                    );
                    reply_result(&mut stream, &read, Err(error)).await;
                }
            };
            let (result, ()) = tokio::join!(worker.tick(), server);
            let error = result.unwrap_err();
            if !worker.connection_failed(&error).await {
                worker.error(error, None).await;
            }
            let updates = drain(&mut rx);
            if upgrade {
                assert!(matches!(
                    updates.as_slice(),
                    [Update::Upgrade { draft: None }]
                ));
            } else {
                assert!(matches!(updates.as_slice(), [Update::Connection(Some(_))]));
            }
        }
    })
    .await
    .unwrap();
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
                    vec![remote_metadata(&chat, None), get_branch(&branch, revision)],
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
            serve(&mut refresh, vec![remote_metadata(&chat, None)]).await;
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
                ClientAction::GetSessionActivity { session_id, checkout: true, .. } if session_id == original_id));
            replacement.archived = true;
            reply(&mut refresh, &read, ServerResult::SessionActivity {
                session: replacement,
                cursor: quip_types::UsageCursor { through: 1, imports: 0 },
                recount: false,
                checkout: Some("wrong".to_owned())
            }).await;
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
