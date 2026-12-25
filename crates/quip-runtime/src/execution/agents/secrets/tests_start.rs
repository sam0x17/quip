use super::*;

impl Client {
    fn attempt(&mut self, action: &ClientAction) -> Option<ReviewStart> {
        self.connection
            .take_start(Some(self.daemon), Some(self.root), action)
            .map(|s| *s)
    }
}

#[tokio::test]
async fn a_second_socket_or_another_command_cannot_use_the_same_attachment() {
    let f = Fixture::new().await;
    let run = begin(&f).await;
    let mut client = Client::attach(&f, &run).await;
    let action = direct(&run);
    assert!(
        SecretConnection::default()
            .take_start(Some(client.daemon), Some(client.root), &action)
            .is_none()
    );
    assert!(client.poll().await.is_none());
    let granted = client.attempt(&action).unwrap();
    assert!(client.attempt(&action).is_none());
    let ClientAction::StartTurn(mut request) = action else {
        unreachable!()
    };
    assert!(granted.accepts(&request));
    let original = request.id;
    request.id = CommandId::new();
    assert!(!granted.accepts(&request));
    request.id = original;
    let Command::BeginTurn { id, .. } = &mut request.command else {
        unreachable!()
    };
    *id = RunId::new();
    assert!(!granted.accepts(&request));
}

#[tokio::test]
async fn an_ineligible_start_spends_the_attachment() {
    let f = Fixture::new().await;
    let run = begin(&f).await;
    for case in [
        "queue",
        "supersede",
        "role",
        "session",
        "branch",
        "resume",
        "daemon",
    ] {
        let mut client = Client::attach(&f, &run).await;
        let ClientAction::StartTurn(mut request) = direct(&run) else {
            unreachable!()
        };
        let Command::BeginTurn {
            session_id,
            branch_id,
            message,
            from_queue,
            supersede,
            ..
        } = &mut request.command
        else {
            unreachable!()
        };
        match case {
            "queue" => {
                *from_queue = Some(QueuedDraftId {
                    goal_id: GoalId::new(),
                    input_id: NodeId::new(),
                })
            }
            "supersede" => *supersede = Some(run.lease()),
            "role" => message.role = Role::Assistant,
            "session" => *session_id = SessionId::new(),
            "branch" => *branch_id = BranchId::new(),
            "resume" => {
                request.command = Command::ResumeRun {
                    run_id: run.id,
                    expected_epoch: run.epoch,
                }
            }
            "daemon" => {
                assert!(
                    client
                        .connection
                        .take_start(Some(CommandId::new()), Some(client.root), &direct(&run))
                        .is_none()
                );
            }
            _ => unreachable!(),
        }
        let action = if case == "resume" {
            ClientAction::ResumeTurn(request)
        } else {
            ClientAction::StartTurn(request)
        };
        assert!(client.attempt(&action).is_none(), "{case}");
        assert!(client.attempt(&direct(&run)).is_none(), "{case}");
    }
}

#[tokio::test]
async fn a_delayed_start_cannot_follow_a_new_attachment_or_changed_run() {
    let f = Fixture::new().await;
    let run = begin(&f).await;
    for case in [
        "epoch",
        "pause",
        "state",
        "branch",
        "session",
        "run",
        "reconnect",
    ] {
        let mut client = Client::attach(&f, &run).await;
        let grant = client.attempt(&direct(&run));
        assert!(grant.is_some());
        let mut changed = run.clone();
        match case {
            "epoch" => changed.epoch += 1,
            "pause" => changed.pause_requested = true,
            "state" => changed.state = RunState::Waiting,
            "branch" => changed.branch_id = BranchId::new(),
            "session" => changed.session_id = SessionId::new(),
            "run" => changed.id = RunId::new(),
            "reconnect" => {
                client.connection.reset();
                client = Client::attach(&f, &run).await;
            }
            _ => unreachable!(),
        }
        let work =
            f.supervisor
                .coordination
                .register_work(&changed, None, grant, &Cancellation::new());
        assert!(!work.service().available(), "{case}");
        assert!(client.poll().await.is_none());
    }
}

#[tokio::test]
async fn losing_the_review_socket_withdraws_both_participants() {
    let f = Fixture::new().await;
    let root = begin(&f).await;
    let mut client = Client::attach(&f, &root).await;
    let parent = register(&f, &root, &mut client);
    let child = child(&f, &root).await;
    let worker = register_child(&f, &root, &child).await;
    assert!(parent.service().available() && worker.service().available());
    client.connection.reset();
    let mut replacement = Client::attach(&f, &root).await;
    for work in [&worker, &parent] {
        assert!(!work.service().available());
        assert!(!work.0.work.live());
    }
    assert!(replacement.poll().await.is_none());
}

#[tokio::test]
async fn steering_after_start_retires_the_root_and_child_even_on_the_same_lease() {
    let f = Fixture::new().await;
    let run = begin(&f).await;
    let mut client = Client::attach(&f, &run).await;
    let parent = register(&f, &run, &mut client);
    let child = child(&f, &run).await;
    let worker = register_child(&f, &run, &child).await;
    let before = capture(&parent).await;
    let before_child = capture(&worker).await;
    assert_eq!(before_child.scope.root_input(), before.scope.root_input());
    let lease = run.lease();
    f.command(Command::QueueInput {
        session_id: run.session_id,
        branch_id: run.branch_id,
        lease,
        input: QueuedInput {
            id: NodeId::new(),
            kind: QueuedInputKind::Steering,
            text: QueuedBody::Inline("Different task".into()),
            expanded: None,
            attachments: Vec::new(),
        },
    })
    .await;
    let outcome = f
        .journal
        .call(move |store| store.advance_input(lease, false, crate::now_ms()))
        .await
        .unwrap();
    assert!(matches!(outcome, quip_store::InputAdvance::Appended));
    let proposal = start(&f, &run, request(None)).await;
    assert_eq!(
        before.review(proposal, Cancellation::new()).await,
        SecretResult::Withdrawn
    );
    for registration in [&parent, &worker] {
        let service = registration.service();
        assert!(
            service
                .capture(service.work.participant, service.work.branch)
                .await
                .is_none()
        );
        assert!(!service.available());
    }
    assert!(client.poll().await.is_none());
}

#[tokio::test]
async fn a_recorded_turn_cannot_acknowledge_a_fresh_review() {
    let mut f = Fixture::new().await;
    let original = f.begin().await;
    f.command(Command::SetRunState {
        lease: original.lease(),
        state: RunState::Completed,
        reason: None,
    })
    .await;
    let run = Run {
        id: RunId::new(),
        ..original
    };
    let mut client = Client::attach(&f, &run).await;
    let action = direct(&run);
    let grant = client.attempt(&action).map(Box::new);
    assert!(grant.is_some());
    let ClientAction::StartTurn(command) = action else {
        unreachable!()
    };
    f.journal
        .execute_with_disposition((*command).clone())
        .await
        .unwrap();
    let reviewed = f
        .supervisor
        .start(
            (*command).clone(),
            crate::execution::TurnStart::Prompt(None, grant),
            None,
            Default::default(),
        )
        .await;
    assert!(matches!(reviewed, Err(error) if error.code == ErrorCode::Internal));
    let replay = f
        .supervisor
        .start(
            *command,
            crate::execution::TurnStart::Prompt(None, None),
            None,
            Default::default(),
        )
        .await;
    assert!(matches!(replay, Ok(ServerResult::Command(_))));
    assert!(client.poll().await.is_none());
    assert!(
        f.supervisor
            .coordination
            .reviews
            .lock()
            .unwrap()
            .work
            .is_empty()
    );
}

#[path = "tests_ask.rs"]
mod ask;

mod native {
    use super::*;
    use quip_secrets::active::ProtectedBytes;
    use quip_types::secret_use::{NativeBatch, NativeEntry};

    async fn idle() -> (Fixture, Client, NativeBatch) {
        idle_with(Fixture::new().await).await
    }

    async fn idle_with(f: Fixture) -> (Fixture, Client, NativeBatch) {
        let run = begin(&f).await;
        f.command(Command::SetRunState {
            lease: run.lease(),
            state: RunState::Completed,
            reason: None,
        })
        .await;
        let client = Client::attach(&f, &run).await;
        let revision = f
            .journal
            .get_branch(run.branch_id)
            .await
            .unwrap()
            .context_revision;
        let batch = NativeBatch {
            attachment: client.attachment,
            batch: CommandId::new(),
            command: CommandId::new(),
            run: RunId::new(),
            root: run.session_id,
            branch: run.branch_id,
            revision,
            prompt: NodeId::new(),
            entries: vec![NativeEntry {
                reference: Reference::new(CommandId::new(), std::num::NonZeroU64::MIN),
                offset: 0,
                length: 5,
            }],
        };
        (f, client, batch)
    }

    async fn stage(client: &mut Client, batch: &NativeBatch) {
        assert_eq!(
            client
                .send(Exchange::StageNative {
                    batch: Box::new(batch.clone())
                })
                .await,
            Some(Reply::ReceiveNative {
                batch: Box::new(batch.clone())
            })
        );
    }

    fn submit(client: &mut Client, batch: &NativeBatch) -> Option<Box<ReviewStart>> {
        let mut action = ClientAction::SecretReview(Box::new(Exchange::SubmitNative {
            attachment: batch.attachment,
            batch: batch.batch,
            text: batch.entries[0].reference.label().to_owned(),
        }));
        client
            .connection
            .native_start(Some(client.daemon), Some(client.root), &mut action)
    }

    #[tokio::test]
    async fn secret_staging_rejects_partial_bodies_and_changed_tickets() {
        let (f, mut client, mut batch) = idle().await;
        batch.entries.push(NativeEntry {
            reference: Reference::new(CommandId::new(), std::num::NonZeroU64::MIN),
            offset: 128,
            length: 2,
        });
        stage(&mut client, &batch).await;
        let filter = f.supervisor.coordination.active_filter(batch.root);
        let body = || ProtectedBytes::new(b"first".to_vec());
        assert!(
            client
                .connection
                .stage_values(&batch, vec![body()])
                .await
                .is_none()
        );
        assert!(
            client
                .connection
                .stage_values(&batch, vec![body(), body()])
                .await
                .is_none()
        );
        let mut changed = batch.clone();
        changed.batch = CommandId::new();
        assert!(
            client
                .connection
                .stage_values(&changed, vec![body(), ProtectedBytes::new(b"ok".to_vec())])
                .await
                .is_none()
        );
        assert!(filter.is_empty());
        assert!(submit(&mut client, &batch).is_none());
    }

    async fn staged(client: &mut Client, batch: &NativeBatch) {
        stage(client, batch).await;
        client
            .connection
            .stage_values(batch, vec![ProtectedBytes::new(b"first".to_vec())])
            .await
            .unwrap();
    }

    fn submitted(client: &mut Client, batch: &NativeBatch) -> (Box<ReviewStart>, CommandRequest) {
        let granted = submit(client, batch).unwrap();
        assert!(submit(client, batch).is_none());
        let request = batch
            .request(batch.entries[0].reference.label().to_owned())
            .unwrap();
        assert!(granted.accepts(&request));
        (granted, request)
    }

    #[tokio::test]
    async fn secret_filter_precedes_admission_but_only_an_applied_turn_gets_the_grant() {
        let (f, mut client, batch) = idle().await;
        let filter = f.supervisor.coordination.active_filter(batch.root);
        staged(&mut client, &batch).await;
        assert_ne!(filter.redact("first"), "first");
        let (mut granted, request) = submitted(&mut client, &batch);
        let coordination = &f.supervisor.coordination;
        let allowed = || {
            coordination
                .reviews
                .lock()
                .unwrap()
                .terminals
                .get(&batch.root)
                .unwrap()
                .grants
                .contains_key(batch.entries[0].reference.label())
        };
        assert!(!allowed());
        let (granted, run) = f
            .journal
            .call(move |store| {
                assert!(granted.ready(store));
                let applied = store.execute_with_disposition(&request, crate::now_ms())?;
                assert_eq!(applied.disposition, CommandDisposition::Applied);
                let CommandResult::Run(run) = applied.outcome.result else {
                    panic!("missing native run")
                };
                granted.activate(store, &run, Instant::now).unwrap();
                assert!(!granted.accepts(&request));
                assert!(granted.activate(store, &run, Instant::now).is_err());
                Ok((granted, run))
            })
            .await
            .unwrap();
        assert!(allowed());
        let work = coordination.register_work(&run, None, Some(*granted), &Cancellation::new());
        assert!(work.service().available());
        client.connection.reset();
        assert!(filter.is_empty());
    }

    #[tokio::test]
    async fn even_an_applied_turn_cannot_register_a_ticket_without_promotion() {
        let (f, mut client, batch) = idle().await;
        staged(&mut client, &batch).await;
        let (start, request) = submitted(&mut client, &batch);
        let run = f
            .journal
            .call(move |store| {
                let applied = store.execute_with_disposition(&request, crate::now_ms())?;
                assert_eq!(applied.disposition, CommandDisposition::Applied);
                let CommandResult::Run(run) = applied.outcome.result else {
                    panic!("missing native run")
                };
                Ok(run)
            })
            .await
            .unwrap();
        let c = &f.supervisor.coordination;
        let work = c.register_work(&run, None, Some(*start), &Cancellation::new());
        assert!(!work.service().available());
        assert!(!c.reviews.lock().unwrap().work.contains_key(&run.session_id));
    }

    #[tokio::test]
    async fn a_followup_needs_fresh_promotion_but_keeps_the_same_root_values() {
        let (f, mut client, run, parent, key) = promoted().await;
        let c = &f.supervisor.coordination;
        let previous = parent.service();
        drop(parent);
        f.command(Command::SetRunState {
            lease: run.lease(),
            state: RunState::Completed,
            reason: None,
        })
        .await;
        let batch = NativeBatch {
            attachment: client.attachment,
            batch: CommandId::new(),
            command: CommandId::new(),
            run: RunId::new(),
            root: run.session_id,
            branch: run.branch_id,
            revision: f
                .journal
                .get_branch(run.branch_id)
                .await
                .unwrap()
                .context_revision,
            prompt: NodeId::new(),
            entries: vec![],
        };
        stage(&mut client, &batch).await;
        client
            .connection
            .stage_values(&batch, vec![])
            .await
            .unwrap();
        let mut action = ClientAction::SecretReview(Box::new(Exchange::SubmitNative {
            attachment: client.attachment,
            batch: batch.batch,
            text: "continue".into(),
        }));
        let mut start = client
            .connection
            .native_start(Some(client.daemon), Some(client.root), &mut action)
            .unwrap();
        let ClientAction::StartTurn(request) = action else {
            panic!("missing followup")
        };
        let (start, next) = f
            .journal
            .call(move |store| {
                assert!(start.accepts(&request) && start.ready(store));
                let applied = store.execute_with_disposition(&request, crate::now_ms())?;
                assert_eq!(applied.disposition, CommandDisposition::Applied);
                let CommandResult::Run(next) = applied.outcome.result else {
                    panic!("missing native run")
                };
                start.activate(store, &next, Instant::now).unwrap();
                Ok((start, next))
            })
            .await
            .unwrap();
        let ordinary = c.register_work(&next, None, None, &Cancellation::new());
        assert!(!ordinary.service().available());
        let active = c.register_work(&next, None, Some(*start), &Cancellation::new());
        assert!(!previous.available());
        let generation = capture(&active).await;
        assert!(generation.accepts_ask());
        let mut state = c.reviews.lock().unwrap();
        let terminal = state.direct_terminal(&generation).unwrap();
        assert!(terminal.grants.get(key.label()) == Some(&direct::Creator::root(generation.owner)));
        assert!(!terminal.vault.filter().is_empty());
    }

    #[tokio::test]
    async fn changing_and_restoring_chat_tools_invalidates_a_staged_turn() {
        let (mut f, mut client, batch) = idle().await;
        staged(&mut client, &batch).await;
        let disabled = ToolFlags {
            exclude: vec!["secret_*".into()],
            ..ToolFlags::default()
        };
        for (expected_revision, flags) in [(0, disabled), (1, ToolFlags::default())] {
            f.command(Command::SetChatTools {
                session_id: batch.root,
                expected_revision,
                flags,
            })
            .await;
        }
        let (granted, request) = submitted(&mut client, &batch);
        let result = f
            .supervisor
            .start(
                request,
                crate::execution::TurnStart::Prompt(None, Some(granted)),
                None,
                Default::default(),
            )
            .await;
        assert!(matches!(result, Err(error) if error.code == ErrorCode::Conflict));
        assert_eq!(
            f.journal
                .get_branch(batch.branch)
                .await
                .unwrap()
                .context_revision,
            batch.revision
        );
        client.connection.reset();
        assert!(
            f.supervisor
                .coordination
                .active_filter(batch.root)
                .is_empty()
        );
    }

    #[tokio::test]
    async fn failed_activation_cancels_the_saved_turn_and_retires_the_stage() {
        for change in ["deadline", "settings", "chat tools"] {
            let fixture = Fixture::with(|paths, config| {
                config.agents_from_settings = true;
                crate::SettingsStore::open(&paths.config)
                    .unwrap()
                    .initialize(crate::Settings::default())
                    .unwrap();
            })
            .await;
            let (f, mut client, batch) = idle_with(fixture).await;
            let settings = f.directory.path().join("config/settings.toml");
            let filter = f.supervisor.coordination.active_filter(batch.root);
            staged(&mut client, &batch).await;
            assert!(!filter.is_empty());
            let (mut start, request) = submitted(&mut client, &batch);
            let root = batch.root;
            let run = f
                .journal
                .call(move |store| {
                    assert!(start.ready(store));
                    let applied = store.execute_with_disposition(&request, crate::now_ms())?;
                    assert_eq!(applied.disposition, CommandDisposition::Applied);
                    let CommandResult::Run(run) = applied.outcome.result else {
                        panic!("missing native run")
                    };
                    let mut now = Instant::now();
                    match change {
                        "deadline" => now += Duration::from_secs(20),
                        "settings" => {
                            let saved = settings.with_extension("old");
                            std::fs::rename(&settings, &saved).unwrap();
                            std::fs::copy(saved, &settings).unwrap();
                        }
                        "chat tools" => {
                            store.execute(
                                &CommandRequest::new(Command::SetChatTools {
                                    session_id: root,
                                    expected_revision: 0,
                                    flags: ToolFlags {
                                        exclude: vec!["secret_*".into()],
                                        ..ToolFlags::default()
                                    },
                                }),
                                crate::now_ms(),
                            )?;
                        }
                        _ => unreachable!(),
                    }
                    let error = start.activate(store, &run, || now).unwrap_err();
                    assert_eq!(error.code, ErrorCode::Internal);
                    assert!(error.message.contains("prompt was saved"));
                    assert_eq!(store.get_run(run.id)?.state, RunState::Cancelled);
                    assert!(store.active_run(root)?.is_none());
                    assert!(store.replay_command(&request)?.is_some());
                    Ok(run)
                })
                .await
                .unwrap();
            assert!(filter.is_empty(), "{change}");
            let mut replacement = Client::attach(&f, &run).await;
            client.connection.reset();
            assert!(replacement.poll().await.is_none());
        }
    }

    #[tokio::test]
    async fn secret_staging_does_not_promote_a_redaction_only_label() {
        let (_f, mut client, batch) = idle().await;
        client
            .connection
            .protect(
                client.attachment,
                batch.entries[0].reference.clone(),
                ProtectedBytes::new(b"first".to_vec()),
            )
            .await
            .unwrap();
        assert!(
            client
                .send(Exchange::StageNative {
                    batch: Box::new(batch.clone())
                })
                .await
                .is_none()
        );
        assert!(submit(&mut client, &batch).is_none());
    }

    pub(super) async fn promoted() -> (Fixture, Client, Run, Registration, Reference) {
        let (f, mut client, batch) = idle().await;
        staged(&mut client, &batch).await;
        let (mut start, request) = submitted(&mut client, &batch);
        let (start, run) = f
            .journal
            .call(move |store| {
                assert!(start.ready(store));
                let applied = store.execute_with_disposition(&request, crate::now_ms())?;
                assert_eq!(applied.disposition, CommandDisposition::Applied);
                let CommandResult::Run(run) = applied.outcome.result else {
                    panic!("missing native run")
                };
                start.activate(store, &run, Instant::now).unwrap();
                Ok((start, run))
            })
            .await
            .unwrap();
        let parent =
            f.supervisor
                .coordination
                .register_work(&run, None, Some(*start), &Cancellation::new());
        (f, client, run, parent, batch.entries[0].reference.clone())
    }

    mod family {
        use super::*;
        use exchange::native::family::Grant;
        use quip_types::secret_use::Selection;

        async fn setup() -> (Fixture, Client, Registration, Registration, Reference) {
            let (f, client, run, parent, key) = promoted().await;
            let child = child(&f, &run).await;
            let worker = register_child(&f, &run, &child).await;
            (f, client, parent, worker, key)
        }

        async fn permit(work: &Registration, key: &Reference) -> Option<Arc<Grant>> {
            let service = work.service();
            let g = service
                .capture(service.work.participant, service.work.branch)
                .await?;
            let key = key.clone();
            service
                .coordination
                .journal
                .call(move |store| Ok(g.native_share(store, &key)))
                .await
                .unwrap()
        }

        #[tokio::test]
        async fn native_share_is_separate_from_publication_and_clear_in_both_directions() {
            for reverse in [false, true] {
                let (_f, client, parent, worker, mut key) = setup().await;
                let (from, to) = if reverse {
                    (&worker, &parent)
                } else {
                    (&parent, &worker)
                };
                let sender = capture(from).await;
                let recipient = capture(to).await;
                let owner = sender.owner;
                let creator = direct::Creator::from(from.0.work.as_ref());
                if reverse {
                    // Synthetic successful child capture. No process is spawned.
                    key = Reference::new(CommandId::new(), std::num::NonZeroU64::MIN);
                    let mut state = client.mail.0.reviews.lock().unwrap();
                    let terminal = state.terminal(owner).unwrap();
                    assert!(terminal.native.remember(&key));
                    terminal
                        .vault
                        .insert_bytes(key.clone(), b"child-only")
                        .unwrap();
                    terminal.grants.insert(key.label().to_owned(), creator);
                }
                let filter = client.mail.0.active_filter(owner.root);
                let before = filter.revision();
                let choice = Selection {
                    owner: sender.scope.actor(),
                    recipient: recipient.scope.actor(),
                };
                let foreground = Cancellation::new();
                let end = Instant::now() + pending::REVIEW_TIME;
                let other = Reference::new(CommandId::new(), std::num::NonZeroU64::MIN);
                client
                    .connection
                    .protect(
                        client.attachment,
                        other.clone(),
                        ProtectedBytes::new(b"filter-only".to_vec()),
                    )
                    .await
                    .unwrap();
                let propose = |a, b, reference| {
                    client
                        .connection
                        .propose_native_share(a, b, reference, end, &foreground)
                };
                assert!(propose(&sender, &recipient, other.clone()).is_none());
                assert!(propose(&recipient, &sender, key.clone()).is_none());
                assert!(propose(&sender, &sender, key.clone()).is_none());
                assert!(
                    client
                        .connection
                        .propose_native_share(
                            &sender,
                            &recipient,
                            key.clone(),
                            Instant::now(),
                            &foreground
                        )
                        .is_none()
                );
                let approved = propose(&sender, &recipient, key.clone()).unwrap();
                let replay = propose(&sender, &recipient, key.clone()).unwrap();
                let mut changed = choice;
                changed.recipient.lease.epoch += 1;
                assert!(
                    propose(&sender, &recipient, key.clone())
                        .unwrap()
                        .approve_for_test(&key, changed)
                        .await
                        .is_none()
                );
                assert!(
                    propose(&sender, &recipient, key.clone())
                        .unwrap()
                        .approve_for_test(&other, choice)
                        .await
                        .is_none()
                );
                assert!(permit(to, &key).await.is_none());
                let protected = filter.revision();
                assert_ne!(protected, before);
                approved.approve_for_test(&key, choice).await.unwrap();
                assert!(replay.approve_for_test(&key, choice).await.is_none());
                assert_eq!(filter.revision(), protected);
                let grant = permit(to, &key).await.unwrap();
                assert!(Arc::ptr_eq(&grant, &permit(to, &key).await.unwrap()));
                assert!(propose(&recipient, &sender, key.clone()).is_none());
                assert!(permit(to, &other).await.is_none());
                {
                    let mut state = client.mail.0.reviews.lock().unwrap();
                    let terminal = state.terminal(owner).unwrap();
                    assert!(
                        !terminal.clear_native(direct::Creator::from(to.0.work.as_ref()), &key)
                    );
                    assert!(terminal.grants.get(key.label()) == Some(&creator));
                    assert!(terminal.clear_native(creator, &key));
                }
                timeout(Duration::from_secs(1), grant.interrupted())
                    .await
                    .unwrap();
                assert!(permit(to, &key).await.is_none());
                assert!(propose(&sender, &recipient, key.clone()).is_none());
            }
        }

        #[tokio::test]
        async fn native_share_ends_with_either_work_the_primary_or_the_display() {
            for loss in [
                "sender",
                "recipient",
                "primary",
                "foreground",
                "before approval",
            ] {
                let (_f, mut client, parent, worker, key) = setup().await;
                let sender = capture(&parent).await;
                let recipient = capture(&worker).await;
                let choice = Selection {
                    owner: sender.scope.actor(),
                    recipient: recipient.scope.actor(),
                };
                let foreground = Cancellation::new();
                let proposal = client
                    .connection
                    .propose_native_share(
                        &sender,
                        &recipient,
                        key.clone(),
                        Instant::now() + pending::REVIEW_TIME,
                        &foreground,
                    )
                    .unwrap();
                if loss == "before approval" {
                    foreground.cancel();
                    assert!(proposal.approve_for_test(&key, choice).await.is_none());
                    assert!(permit(&worker, &key).await.is_none());
                    continue;
                }
                proposal.approve_for_test(&key, choice).await.unwrap();
                let grant = permit(&worker, &key).await.unwrap();
                match loss {
                    "sender" => drop(parent),
                    "recipient" => worker.0.work.stop.cancel(),
                    "primary" => client.primary.reset(),
                    "foreground" => foreground.cancel(),
                    _ => unreachable!(),
                }
                timeout(Duration::from_secs(1), grant.interrupted())
                    .await
                    .unwrap();
                assert!(permit(&worker, &key).await.is_none());
                assert!(
                    client
                        .connection
                        .propose_native_share(
                            &sender,
                            &recipient,
                            key.clone(),
                            Instant::now() + pending::REVIEW_TIME,
                            &Cancellation::new()
                        )
                        .is_none()
                );
            }
        }

        #[tokio::test]
        async fn native_share_requires_unmodified_work_policy_and_a_separate_label() {
            for change in ["replacement", "settings", "published"] {
                let (f, mut client, parent, worker, key) = setup().await;
                let sender = capture(&parent).await;
                let recipient = capture(&worker).await;
                let selection = Selection {
                    owner: sender.scope.actor(),
                    recipient: recipient.scope.actor(),
                };
                let foreground = Cancellation::new();
                let proposal = client
                    .connection
                    .propose_native_share(
                        &sender,
                        &recipient,
                        key.clone(),
                        Instant::now() + pending::REVIEW_TIME,
                        &foreground,
                    )
                    .unwrap();
                match change {
                    "replacement" => {
                        let run = f
                            .journal
                            .call(move |store| store.get_run(selection.owner.lease.run_id))
                            .await
                            .unwrap();
                        let _replacement = replace(&f, &run, &parent);
                        assert!(!parent.service().available());
                    }
                    "settings" => {
                        let disabled = ToolFlags {
                            exclude: vec!["secret_run".into()],
                            ..ToolFlags::default()
                        };
                        for (expected_revision, flags) in [(0, disabled), (1, ToolFlags::default())]
                        {
                            f.command(Command::SetChatTools {
                                session_id: selection.recipient.session,
                                expected_revision,
                                flags,
                            })
                            .await;
                            if expected_revision == 0 {
                                let restricted = capture(&worker).await;
                                assert!(!restricted.scope.allows(quip_types::secret_use::RUN));
                                assert!(
                                    client
                                        .connection
                                        .propose_native_share(
                                            &sender,
                                            &restricted,
                                            key.clone(),
                                            Instant::now() + pending::REVIEW_TIME,
                                            &foreground,
                                        )
                                        .is_none()
                                );
                            }
                        }
                    }
                    "published" => {
                        let publish = Exchange::Publish {
                            attachment: client.attachment,
                            selection: Box::new(selection),
                            references: vec![key.clone()],
                        };
                        assert_eq!(client.send(publish).await, Some(Reply::Published));
                    }
                    _ => unreachable!(),
                }
                assert!(proposal.approve_for_test(&key, selection).await.is_none());
                assert!(permit(&worker, &key).await.is_none());
            }
        }

        mod command {
            use super::*;
            use direct::input::Input;
            use quip_secrets::active::ProtectedInput;

            fn own(work: &Registration, bytes: &[u8]) -> Reference {
                let key = Reference::new(CommandId::new(), std::num::NonZeroU64::MIN);
                let mut state = work.0.coordination.reviews.lock().unwrap();
                let terminal = state.terminal(work.0.work.owner.unwrap()).unwrap();
                assert!(terminal.native.remember(&key));
                terminal.vault.insert_bytes(key.clone(), bytes).unwrap();
                terminal.grants.insert(
                    key.label().to_owned(),
                    direct::Creator::from(work.0.work.as_ref()),
                );
                key
            }

            async fn approve(
                client: &Client,
                sender: &Registration,
                recipient: &Registration,
                key: &Reference,
            ) -> Cancellation {
                let from = capture(sender).await;
                let to = capture(recipient).await;
                let selection = Selection {
                    owner: from.scope.actor(),
                    recipient: to.scope.actor(),
                };
                let foreground = Cancellation::new();
                client
                    .connection
                    .propose_native_share(
                        &from,
                        &to,
                        key.clone(),
                        Instant::now() + pending::REVIEW_TIME,
                        &foreground,
                    )
                    .unwrap()
                    .approve_for_test(key, selection)
                    .await
                    .unwrap();
                foreground
            }

            async fn expand(
                work: &Registration,
                template: &str,
            ) -> Option<(Arc<Input>, ProtectedInput)> {
                let g = capture(work).await;
                let template = template.to_owned();
                work.0
                    .coordination
                    .journal
                    .call(move |store| {
                        Ok(Input::expand(&g, store, &template)
                            .map(|(access, bytes)| (Arc::new(access), bytes)))
                    })
                    .await
                    .unwrap()
            }

            async fn recheck(work: &Registration, access: &Arc<Input>, template: &str) -> bool {
                let g = capture(work).await;
                let access = access.clone();
                let template = template.to_owned();
                work.0
                    .coordination
                    .journal
                    .call(move |store| {
                        Ok(access.recheck(&g, store, &template) == Some(SecretResult::Executed))
                    })
                    .await
                    .unwrap()
            }

            #[tokio::test]
            async fn every_marker_requires_ownership_or_the_exact_recipient_grant() {
                for reverse in [false, true] {
                    let (_f, client, parent, worker, root_key) = setup().await;
                    let child_key = own(&worker, b"second");
                    let (from, to, shared, local) = if reverse {
                        (&worker, &parent, child_key, root_key)
                    } else {
                        (&parent, &worker, root_key, child_key)
                    };
                    let template =
                        format!("{} {} {}", shared.label(), local.label(), shared.label());
                    assert!(expand(to, local.label()).await.is_some());
                    assert!(expand(to, &template).await.is_none());
                    let _foreground = approve(&client, from, to, &shared).await;
                    let (access, input) = expand(to, &template).await.unwrap();
                    let expected = if reverse {
                        "second first second"
                    } else {
                        "first second first"
                    };
                    assert_eq!(input.as_bytes(), expected.as_bytes());
                    drop(input);
                    assert!(recheck(to, &access, &template).await);
                    assert!(expand(from, &template).await.is_none());

                    let other = Reference::new(CommandId::new(), std::num::NonZeroU64::MIN);
                    let incomplete = format!("{template} {}", other.label());
                    assert!(expand(to, &incomplete).await.is_none());
                    client
                        .connection
                        .protect(
                            client.attachment,
                            other,
                            ProtectedBytes::new(b"filter-only".to_vec()),
                        )
                        .await
                        .unwrap();
                    assert!(expand(to, &incomplete).await.is_none());
                    {
                        let mut state = to.0.coordination.reviews.lock().unwrap();
                        let terminal = state.terminal(to.0.work.owner.unwrap()).unwrap();
                        let creator = direct::Creator::from(to.0.work.as_ref());
                        assert!(!terminal.clear_native(creator, &shared));
                        assert!(terminal.clear_native(creator, &local));
                    }
                    assert!(!recheck(to, &access, &template).await);
                    assert!(expand(to, shared.label()).await.is_some());
                }
            }

            #[tokio::test]
            async fn revoking_either_borrowed_marker_cancels_and_drains_the_command() {
                for clear in [false, true] {
                    let (_f, client, parent, worker, first) = setup().await;
                    let second = own(&parent, b"second");
                    let first_focus = approve(&client, &parent, &worker, &first).await;
                    let _second_focus = approve(&client, &parent, &worker, &second).await;
                    let template =
                        format!("{} {} {}", first.label(), second.label(), first.label());
                    let (access, input) = expand(&worker, &template).await.unwrap();
                    assert_eq!(input.as_bytes(), b"first second first");
                    assert!(recheck(&worker, &access, &template).await);
                    let g = capture(&worker).await;
                    let operation = Cancellation::new();
                    let helper = async {
                        assert!(!operation.is_cancelled());
                        if clear {
                            let mut state = client.mail.0.reviews.lock().unwrap();
                            let terminal = state.terminal(g.owner).unwrap();
                            assert!(terminal.clear_native(
                                direct::Creator::from(parent.0.work.as_ref()),
                                &second,
                            ));
                        } else {
                            first_focus.cancel();
                        }
                        operation.cancelled().await;
                        // Even a late success cannot undo the observed loss.
                        Ok(0)
                    };
                    let outcome = timeout(
                        Duration::from_secs(2),
                        access.execute(&g, &operation, helper),
                    )
                    .await
                    .unwrap();
                    assert!(matches!(outcome, Err(ToolError::Uncertain(_))));
                    assert!(operation.is_cancelled());
                    drop(input);
                    assert!(!recheck(&worker, &access, &template).await);
                    assert!(expand(&worker, &template).await.is_none());
                    let remaining = if clear { &first } else { &second };
                    assert!(expand(&worker, remaining.label()).await.is_some());
                }
            }

            #[tokio::test]
            async fn lost_sender_or_primary_blocks_binding_even_with_an_expanded_input() {
                for primary in [false, true] {
                    let (f, mut client, parent, worker, key) = setup().await;
                    let _foreground = approve(&client, &parent, &worker, &key).await;
                    let (access, _input) = expand(&worker, key.label()).await.unwrap();
                    let g = capture(&worker).await;
                    if primary {
                        client.primary.reset();
                    } else {
                        drop(parent);
                    }
                    let operation = Cancellation::new();
                    let helper = async {
                        assert!(operation.is_cancelled());
                        Err(ToolError::Cancelled)
                    };
                    assert!(matches!(
                        access.execute(&g, &operation, helper).await,
                        Err(ToolError::Cancelled)
                    ));
                    assert!(
                        f.journal
                            .call(move |store| {
                                Ok(access.recheck(&g, store, key.label()).is_none())
                            })
                            .await
                            .unwrap()
                    );
                }
            }

            #[tokio::test]
            async fn changed_then_restored_permissions_cancel_a_borrowed_command() {
                let (f, client, parent, worker, key) = setup().await;
                let _foreground = approve(&client, &parent, &worker, &key).await;
                let (access, _input) = expand(&worker, key.label()).await.unwrap();
                let g = capture(&worker).await;
                let operation = Cancellation::new();
                let helper = async {
                    let disabled = ToolFlags {
                        exclude: vec!["secret_run".into()],
                        ..ToolFlags::default()
                    };
                    for (expected_revision, flags) in [(0, disabled), (1, ToolFlags::default())] {
                        f.command(Command::SetChatTools {
                            session_id: g.scope.actor().session,
                            expected_revision,
                            flags,
                        })
                        .await;
                    }
                    operation.cancelled().await;
                    Err(ToolError::Cancelled)
                };
                let outcome = timeout(
                    Duration::from_secs(5),
                    access.execute(&g, &operation, helper),
                )
                .await
                .unwrap();
                assert!(matches!(outcome, Err(ToolError::Cancelled)));
                assert!(operation.is_cancelled());
                assert!(!recheck(&worker, &access, key.label()).await);
                assert!(expand(&worker, key.label()).await.is_none());
            }
        }
    }
}

#[path = "tests_use.rs"]
mod use_once;
