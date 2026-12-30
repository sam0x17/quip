use super::*;

fn idle() -> Running {
    let mut chat = Running::new();
    assert!(matches!(
        chat.advance(InputBoundary::Final, all(u64::MAX)),
        InputAdvance::Finished(run) if run.state == RunState::Completed
    ));
    chat
}

fn deferred(chat: &Running, text: &str) -> CommandRequest {
    CommandRequest::new(Command::QueueWorkspaceInput {
        session_id: chat.session_id,
        expected_metadata_revision: chat
            .store
            .get_session(chat.session_id)
            .unwrap()
            .metadata_revision,
        branch_id: chat.branch_id,
        expected_revision: chat
            .store
            .get_branch(chat.branch_id)
            .unwrap()
            .context_revision,
        input: QueuedInput {
            id: NodeId::new(),
            kind: QueuedInputKind::Steering,
            text: text.into(),
            expanded: None,
            attachments: Vec::new(),
        },
    })
}

fn later(chat: &Running) -> CommandRequest {
    CommandRequest::new(Command::BeginTurn {
        id: RunId::new(),
        session_id: chat.session_id,
        branch_id: chat.branch_id,
        expected_revision: chat
            .store
            .get_branch(chat.branch_id)
            .unwrap()
            .context_revision,
        user_node_id: NodeId::new(),
        message: Message::text(Role::User, "later"),
        from_queue: None,
        supersede: None,
    })
}

fn candidates(chat: &Running) -> Vec<SessionId> {
    chat.store.workspace_input_candidates(None, 10).unwrap()
}

fn claim(chat: &mut Running) -> Option<Run> {
    chat.store
        .claim_workspace_inputs(chat.session_id, 20)
        .unwrap()
}

#[test]
fn workspace_messages_survive_reopen_and_start_one_ordered_turn() {
    let mut chat = idle();
    assert!(candidates(&chat).is_empty());
    let mut first = deferred(&chat, "/summary");
    let Command::QueueWorkspaceInput { input, .. } = &mut first.command else {
        unreachable!()
    };
    input.expanded = Some("frozen".into());
    let receipt = chat.store.execute(&first, 11).unwrap();
    let CommandResult::QueuedInput(first_id) = receipt.result else {
        unreachable!()
    };
    let second = deferred(&chat, "second");
    let CommandResult::QueuedInput(second_id) = chat.store.execute(&second, 12).unwrap().result
    else {
        unreachable!()
    };
    assert_eq!(chat.queued(), ["/summary", "second"]);
    assert!(chat.delivered().is_empty());
    let path = chat.store.path.clone().unwrap();
    drop(chat.store);
    chat.store = Store::open(path).unwrap();
    assert_eq!(chat.store.execute(&first, 13).unwrap(), receipt);
    assert_eq!(candidates(&chat), [chat.session_id]);
    assert!(
        chat.store
            .workspace_input_candidates(Some(chat.session_id), 10)
            .unwrap()
            .is_empty()
    );
    assert_eq!(chat.queue_changes(), 2);
    let run = claim(&mut chat).unwrap();
    assert_eq!(run.session_id, chat.session_id);
    assert_eq!(run.branch_id, chat.branch_id);
    assert_eq!(run.state, RunState::Running);
    assert_eq!(chat.store.run_origin(run.id).unwrap(), None);
    assert_eq!(
        chat.delivered(),
        [(first_id, "frozen".into()), (second_id, "second".into())]
    );
    assert_eq!(chat.store.execute(&first, 21).unwrap(), receipt);
    assert!(claim(&mut chat).is_none());
    assert_eq!(chat.queue_changes(), 3);
    assert!(candidates(&chat).is_empty());
    assert!(chat.queued().is_empty());
}

#[test]
fn taking_a_workspace_message_prevents_its_delivery_and_the_last_take_cancels_the_start() {
    let mut chat = idle();
    let send = deferred(&chat, "edit this");
    let CommandResult::QueuedInput(id) = chat.store.execute(&send, 11).unwrap().result else {
        unreachable!()
    };
    assert_eq!(candidates(&chat), [chat.session_id]);
    let take = CommandRequest::new(Command::TakeQueuedInput {
        session_id: chat.session_id,
        branch_id: chat.branch_id,
        id,
        max_bytes: 100,
    });
    assert!(matches!(
        chat.store.execute(&take, 12).unwrap().result,
        CommandResult::TakenInputs(items)
            if items.len() == 1 && items[0].text.complete() == Some("edit this")
    ));
    chat.store.execute(&send, 13).unwrap();
    assert!(candidates(&chat).is_empty());
    assert!(claim(&mut chat).is_none());
    assert!(chat.store.active_run(chat.session_id).unwrap().is_none());
    assert!(chat.delivered().is_empty());
}

#[test]
fn workspace_input_cannot_revive_a_live_or_paused_run_or_its_ordinary_queue() {
    let mut chat = Running::new();
    let send = deferred(&chat, "new");
    assert!(matches!(
        chat.store.execute(&send, 11),
        Err(StoreError::Conflict(_))
    ));
    chat.queue(QueuedInputKind::Steering, "ordinary");
    chat.store
        .execute(
            &CommandRequest::new(Command::SetRunState {
                lease: chat.lease,
                state: RunState::Paused,
                reason: None,
            }),
            12,
        )
        .unwrap();
    assert!(matches!(
        chat.store.execute(&send, 13),
        Err(StoreError::Conflict(_))
    ));
    assert!(candidates(&chat).is_empty());
    assert!(claim(&mut chat).is_none());
    let paused = chat.store.get_run(chat.lease.run_id).unwrap().lease();
    chat.store
        .execute(
            &CommandRequest::new(Command::SetRunState {
                lease: paused,
                state: RunState::Cancelled,
                reason: None,
            }),
            14,
        )
        .unwrap();
    assert!(matches!(
        chat.store.execute(&send, 15),
        Err(StoreError::Conflict(_))
    ));
    assert!(claim(&mut chat).is_none());
    assert_eq!(chat.queued(), ["ordinary"]);
    assert!(chat.store.replay_command(&send).unwrap().is_none());
}

#[test]
fn a_fresh_turn_after_workspace_release_appends_older_inputs_before_its_prompt() {
    let mut chat = idle();
    let first = deferred(&chat, "first");
    chat.store.execute(&first, 11).unwrap();
    let mut prompt = later(&chat);
    let Command::BeginTurn {
        expected_revision, ..
    } = &mut prompt.command
    else {
        unreachable!()
    };
    *expected_revision += 1;
    assert!(matches!(
        chat.store.execute(&prompt, 12),
        Err(StoreError::Conflict(_))
    ));
    assert_eq!(chat.queued(), ["first"]);
    assert!(chat.delivered().is_empty());
    let prompt = later(&chat);
    chat.store.execute(&prompt, 13).unwrap();
    let texts: Vec<_> = chat.delivered().into_iter().map(|(_, text)| text).collect();
    assert_eq!(texts, ["first", "later"]);
    assert!(claim(&mut chat).is_none());
    assert!(chat.queued().is_empty());
}

#[test]
fn workspace_prompts_cannot_follow_a_changed_directory_or_environment() {
    let mut chat = idle();
    let old = deferred(&chat, "old");
    let change = move |expected_revision| {
        CommandRequest::new(Command::SetSessionCwdOverride {
            session_id: chat.session_id,
            expected_revision,
            cwd: Some("/other".into()),
            descendants: false,
        })
    };
    let rev = chat
        .store
        .get_session(chat.session_id)
        .unwrap()
        .metadata_revision;
    chat.store.execute(&change(rev), 11).unwrap();
    assert!(matches!(
        chat.store.execute(&old, 12),
        Err(StoreError::Conflict(_))
    ));
    let send = deferred(&chat, "new");
    chat.store.execute(&send, 13).unwrap();
    for request in [
        change(rev + 1),
        CommandRequest::new(Command::RefreshSessionEnvironment {
            session_id: chat.session_id,
            expected_revision: rev + 1,
            environment: EnvironmentId::new(),
            cwd: None,
            descendants: false,
        }),
    ] {
        assert!(
            matches!(chat.store.execute(&request, 14), Err(StoreError::Conflict(message)) if message.contains("queued messages"))
        );
    }
    assert_eq!(chat.queued(), ["new"]);
    assert!(claim(&mut chat).is_some());
    chat.store.execute(&change(rev + 1), 16).unwrap();
}

#[test]
fn workspace_admission_checks_branch_revision_and_the_active_branch_again_at_claim() {
    let mut chat = idle();
    let mut stale = deferred(&chat, "stale");
    let Command::QueueWorkspaceInput {
        expected_revision, ..
    } = &mut stale.command
    else {
        unreachable!()
    };
    *expected_revision += 1;
    assert!(matches!(
        chat.store.execute(&stale, 11),
        Err(StoreError::Conflict(_))
    ));
    let send = deferred(&chat, "first");
    chat.store.execute(&send, 12).unwrap();
    let other = BranchId::new();
    chat.store
        .execute(
            &CommandRequest::new(Command::ForkBranch {
                session_id: chat.session_id,
                id: other,
                from: None,
            }),
            13,
        )
        .unwrap();
    for id in [other, chat.branch_id] {
        chat.store
            .execute(
                &CommandRequest::new(Command::SelectBranch {
                    session_id: chat.session_id,
                    expected_revision: chat
                        .store
                        .get_session(chat.session_id)
                        .unwrap()
                        .metadata_revision,
                    branch_id: id,
                }),
                14,
            )
            .unwrap();
        if id == other {
            let wrong = deferred(&chat, "wrong");
            assert!(matches!(
                chat.store.execute(&wrong, 15),
                Err(StoreError::Conflict(_))
            ));
            assert!(candidates(&chat).is_empty());
            assert!(claim(&mut chat).is_none());
            assert_eq!(chat.queued(), ["first"]);
        }
    }
    assert_eq!(claim(&mut chat).unwrap().branch_id, chat.branch_id);
    assert!(chat.store.read_branch(other, None, 10).unwrap().is_empty());
}

#[test]
fn workspace_claim_rolls_back_the_whole_batch_if_a_file_disappears() {
    let mut chat = idle();
    let first = deferred(&chat, "first");
    chat.store.execute(&first, 11).unwrap();
    let mut second = deferred(&chat, "see notes.txt");
    let blobs = std::sync::Arc::new(BlobStore::in_memory());
    let Command::QueueWorkspaceInput { input, .. } = &mut second.command else {
        unreachable!()
    };
    input.attachments.push(InputAttachment {
        label: "notes.txt".into(),
        source: blobs.put(&b"contents"[..], "text/plain", 8).unwrap(),
    });
    chat.store.set_queue_blobs(blobs.clone());
    chat.store.execute(&second, 12).unwrap();
    let before = chat.store.last_event_sequence().unwrap();
    chat.store
        .set_queue_blobs(std::sync::Arc::new(BlobStore::in_memory()));
    assert!(matches!(
        chat.store.claim_workspace_inputs(chat.session_id, 13),
        Err(StoreError::Invalid(_))
    ));
    assert_eq!(chat.store.last_event_sequence().unwrap(), before);
    assert!(chat.store.active_run(chat.session_id).unwrap().is_none());
    assert_eq!(chat.queued(), ["first", "see notes.txt"]);
    assert!(chat.delivered().is_empty());
    chat.store.set_queue_blobs(blobs);
    assert!(claim(&mut chat).is_some());
    assert!(chat.queued().is_empty());
}

#[test]
fn workspace_queue_refuses_a_held_goal_and_invalid_prompt_text() {
    let mut chat = idle();
    let invalid = deferred(&chat, " ");
    assert!(matches!(
        chat.store.execute(&invalid, 11),
        Err(StoreError::Invalid(_))
    ));
    let blobs = BlobStore::in_memory();
    let checkpoint = GoalCheckpoint {
        controller_revision: 1,
        status: GoalStatusKind::Blocked,
        wake_at: None,
        attempt: None,
        state: blobs.put(&b"{}"[..], GOAL_STATE_MEDIA_TYPE, 2).unwrap(),
    };
    chat.store
        .execute_goal_operation(&blobs, CommandId::new(), &"held", 12, |tx| {
            tx.create_goal(GoalId::new(), chat.session_id, GoalSlot::Active, checkpoint)?;
            Ok(())
        })
        .unwrap();
    let send = deferred(&chat, "hold");
    assert!(matches!(
        chat.store.execute(&send, 13),
        Err(StoreError::Conflict(_))
    ));
    assert!(candidates(&chat).is_empty());
    assert!(claim(&mut chat).is_none());
}

#[test]
fn workspace_messages_stay_editable_without_starting_when_a_chat_is_restored() {
    let mut chat = idle();
    let send = deferred(&chat, "edit later");
    chat.store.execute(&send, 11).unwrap();
    let id = chat.session_id;
    let archive = CommandRequest::new(Command::ArchiveSession {
        session_id: id,
        expected_revision: chat.store.get_session(id).unwrap().metadata_revision,
    });
    chat.store.execute(&archive, 12).unwrap();
    assert!(candidates(&chat).is_empty());
    assert!(claim(&mut chat).is_none());
    let restore = CommandRequest::new(Command::UnarchiveSession {
        session_id: id,
        expected_revision: chat.store.get_session(id).unwrap().metadata_revision,
    });
    chat.store.execute(&restore, 13).unwrap();
    assert!(candidates(&chat).is_empty());
    assert!(claim(&mut chat).is_none());
    assert_eq!(chat.queued(), ["edit later"]);
    assert!(chat.delivered().is_empty());
}

#[test]
fn workspace_messages_take_precedence_over_a_new_goal_or_an_unattended_start() {
    let mut chat = idle();
    let send = deferred(&chat, "please wait");
    chat.store.execute(&send, 11).unwrap();
    let blobs = BlobStore::in_memory();
    let checkpoint = GoalCheckpoint {
        controller_revision: 1,
        status: GoalStatusKind::Blocked,
        wake_at: None,
        attempt: None,
        state: blobs.put(&b"{}"[..], GOAL_STATE_MEDIA_TYPE, 2).unwrap(),
    };
    let goal = chat
        .store
        .execute_goal_operation(&blobs, CommandId::new(), &"held", 12, |tx| {
            tx.create_goal(GoalId::new(), chat.session_id, GoalSlot::Active, checkpoint)?;
            Ok(())
        });
    assert!(matches!(goal, Err(StoreError::Conflict(_))));
    let run = CommandRequest::new(Command::BeginRun {
        id: RunId::new(),
        session_id: chat.session_id,
        branch_id: chat.branch_id,
    });
    assert!(matches!(
        chat.store.execute(&run, 13),
        Err(StoreError::Conflict(_))
    ));
    assert_eq!(chat.queued(), ["please wait"]);
    assert!(claim(&mut chat).is_some());
}

#[test]
fn workspace_observer_questions_get_separate_delivery_without_another_launch() {
    for fresh in [false, true] {
        let mut chat = idle();
        for text in ["/observer Status?", "work"] {
            let send = deferred(&chat, text);
            chat.store.execute(&send, 11).unwrap();
        }
        let before = chat.queue_changes();
        let run = if fresh {
            let prompt = later(&chat);
            let CommandResult::Run(run) = chat.store.execute(&prompt, 12).unwrap().result else {
                unreachable!()
            };
            run
        } else {
            claim(&mut chat).unwrap()
        };
        chat.lease = run.lease();
        assert_eq!(chat.queue_changes(), before + 1);
        assert!(!chat.store.has_workspace_inputs(chat.branch_id).unwrap());
        let texts = |chat: &Running| {
            chat.delivered()
                .into_iter()
                .map(|(_, text)| text)
                .collect::<Vec<_>>()
        };
        if fresh {
            assert_eq!(texts(&chat), ["work", "later"]);
            assert_eq!(chat.queued(), ["/observer Status?"]);
        } else {
            assert_eq!(texts(&chat), ["/observer Status?"]);
            assert_eq!(chat.queued(), ["work"]);
        }
        assert!(matches!(
            chat.store
                .advance_input_with(chat.lease, InputBoundary::Final, all(u64::MAX), 21)
                .unwrap(),
            InputAdvance::Appended
        ));
        assert_eq!(
            texts(&chat).last().unwrap(),
            if fresh { "/observer Status?" } else { "work" }
        );
        assert!(chat.queued().is_empty());
        assert!(candidates(&chat).is_empty());
    }
}
