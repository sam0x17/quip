use super::*;

fn peer() -> ProcessIdentity {
    ProcessIdentity {
        pid: 101,
        start_identity: "start".into(),
        boot_identity: "boot".into(),
        process_group: None,
    }
}

pub(super) fn connection() -> SecretConnection {
    let mut connection = SecretConnection::default();
    connection.set_peer(peer());
    connection
}

pub(super) fn attach(run: &Run, registration: CommandId) -> Exchange {
    Exchange::Attach {
        root: run.session_id,
        branch: run.branch_id,
        registration,
    }
}

fn registration(run: &Run, revision: Revision) -> Exchange {
    Exchange::Register {
        root: run.session_id,
        branch: run.branch_id,
        revision,
    }
}

pub(super) async fn primary(
    f: &Fixture,
    run: &Run,
    daemon: CommandId,
    bound: ReviewRoot,
) -> (SecretConnection, CommandId) {
    let mut original = connection();
    let revision = f
        .journal
        .get_branch(run.branch_id)
        .await
        .unwrap()
        .context_revision;
    let Some(Reply::Registered {
        daemon: instance,
        registration,
    }) = original
        .exchange(
            &f.supervisor.mail_views(),
            daemon,
            bound,
            registration(run, revision),
        )
        .await
    else {
        panic!("expected registration")
    };
    assert_eq!(instance, daemon);
    assert!(!registration.0.is_nil());
    (original, registration)
}

#[tokio::test]
async fn registration_requires_a_current_binding_and_a_second_socket() {
    let f = Fixture::new().await;
    let run = begin(&f).await;
    let bound = ReviewRoot::new(&f.journal.get_session(run.session_id).await.unwrap()).unwrap();
    let daemon = CommandId::new();
    let mail = f.supervisor.mail_views();
    let revision = f
        .journal
        .get_branch(run.branch_id)
        .await
        .unwrap()
        .context_revision;
    let register = || registration(&run, revision);
    let mut unwitnessed = SecretConnection::default();
    assert!(
        unwitnessed
            .exchange(&mail, daemon, bound, register())
            .await
            .is_none()
    );
    let mut reset = connection();
    reset.reset();
    assert!(
        reset
            .exchange(&mail, daemon, bound, register())
            .await
            .is_none()
    );
    let mut stale = connection();
    assert!(
        stale
            .exchange(&mail, daemon, bound, registration(&run, revision + 1))
            .await
            .is_none()
    );
    assert!(
        stale
            .exchange(&mail, daemon, bound, register())
            .await
            .is_none()
    );
    for failure in [
        "primary dropped",
        "same socket",
        "repeated registration",
        "expired",
    ] {
        let (mut original, id) = primary(&f, &run, daemon, bound).await;
        match failure {
            "primary dropped" => drop(original),
            "same socket" => assert!(
                original
                    .exchange(&mail, daemon, bound, attach(&run, id))
                    .await
                    .is_none()
            ),
            "repeated registration" => assert!(
                original
                    .exchange(&mail, daemon, bound, register())
                    .await
                    .is_none()
            ),
            "expired" => {
                let mut state = mail.0.reviews.lock().unwrap();
                state.registrations.get_mut(&id).unwrap().expires = Instant::now();
            }
            _ => unreachable!(),
        }
        assert!(
            connection()
                .exchange(&mail, daemon, bound, attach(&run, id))
                .await
                .is_none(),
            "{failure}"
        );
        assert!(mail.0.reviews.lock().unwrap().registrations.is_empty());
    }
}

#[tokio::test]
async fn redemption_checks_the_exact_peer_daemon_and_chat_once() {
    let f = Fixture::new().await;
    let run = begin(&f).await;
    let other = begin(&f).await;
    let bound = ReviewRoot::new(&f.journal.get_session(run.session_id).await.unwrap()).unwrap();
    let other_bound =
        ReviewRoot::new(&f.journal.get_session(other.session_id).await.unwrap()).unwrap();
    let daemon = CommandId::new();
    let mail = f.supervisor.mail_views();
    for change in ["pid", "start", "boot", "group", "daemon", "chat", "context"] {
        let (_original, id) = primary(&f, &run, daemon, bound).await;
        let mut witness = peer();
        let mut instance = daemon;
        let mut scope = bound;
        let mut request = attach(&run, id);
        match change {
            "pid" => witness.pid += 1,
            "start" => witness.start_identity.push('2'),
            "boot" => witness.boot_identity.push('2'),
            "group" => witness.process_group = Some(123),
            "daemon" => instance = CommandId::new(),
            "chat" => {
                scope = other_bound;
                request = attach(&other, id);
            }
            "context" => {
                let branch = f.journal.get_branch(run.branch_id).await.unwrap();
                f.command(Command::AppendNode {
                    id: NodeId::new(),
                    session_id: run.session_id,
                    branch_id: run.branch_id,
                    expected_revision: branch.context_revision,
                    payload: NodePayload::Message(Message::text(Role::User, "new context")),
                    lease: Some(run.lease()),
                    consume_mail: None,
                })
                .await;
            }
            _ => unreachable!(),
        }
        let mut secondary = SecretConnection::default();
        secondary.set_peer(witness);
        assert!(
            secondary
                .exchange(&mail, instance, scope, request)
                .await
                .is_none(),
            "{change}"
        );
        assert!(mail.0.reviews.lock().unwrap().registrations.is_empty());
        assert!(
            connection()
                .exchange(&mail, daemon, bound, attach(&run, id))
                .await
                .is_none(),
            "{change}"
        );
    }
}

#[tokio::test]
async fn attachment_and_child_capture_choose_their_order_once_per_family() {
    use quip_secrets::active::ProtectedBytes;
    let f = Fixture::new().await;
    let root = begin(&f).await;
    let other = begin(&f).await;
    let worker = child(&f, &root).await;
    let session = f.journal.get_session(worker.session_id).await.unwrap();
    let bound = ReviewRoot::new(&f.journal.get_session(root.session_id).await.unwrap()).unwrap();
    let daemon = CommandId::new();
    let mail = f.supervisor.mail_views();
    let place = crate::execution::jobs::JobPlace {
        directory: f.directory.path().to_owned(),
        shared_writer: Some(Arc::new(SharedWriter {
            parent: root.session_id,
            agent: worker.session_id,
        })),
    };

    // A reservation by itself must not disrupt existing work. A child
    // that starts after the reservation also fences its redemption.
    let (_original, id) = primary(&f, &root, daemon, bound).await;
    let prepared = f.supervisor.prepare_execution(session.clone()).unwrap();
    assert!(!prepared.secrets.has_active_binding());
    let host = f
        .supervisor
        .jobs
        .host(&worker, prepared.secrets.clone(), place.clone())
        .unwrap();
    drop(prepared);
    let _unrelated = Client::attach(&f, &other).await;
    assert!(
        connection()
            .exchange(&mail, daemon, bound, attach(&root, id))
            .await
            .is_none()
    );
    drop(host);
    assert!(
        connection()
            .exchange(&mail, daemon, bound, attach(&root, id))
            .await
            .is_none()
    );

    // First entry may occur after the foreground child starts. No raw
    // spool or temporary capture may be selected in that empty window.
    let mut client = Client::attach(&f, &root).await;
    let prepared = f.supervisor.prepare_execution(session).unwrap();
    assert!(!prepared.secrets.has_active());
    assert!(prepared.tool_context.artifacts.keep_capture_in_memory());
    assert!(
        f.supervisor
            .jobs
            .host(&worker, prepared.secrets.clone(), place.clone())
            .is_none()
    );
    client
        .connection
        .protect(
            client.attachment,
            Reference::new(CommandId::new(), std::num::NonZeroU64::MIN),
            ProtectedBytes::new(b"fixture-private-value".to_vec()),
        )
        .await
        .unwrap();
    let mut line = String::from("line: fixture-private-value");
    assert!(prepared.secrets.scrub_active(&mut line));
    assert!(!line.contains("fixture-private-value"));
    client.primary.reset();
    assert!(prepared.secrets.active_protection().is_none());
    assert!(
        f.supervisor
            .jobs
            .host(&worker, prepared.secrets.clone(), place)
            .is_none()
    );
    let (_next, id) = primary(&f, &root, daemon, bound).await;
    assert!(
        connection()
            .exchange(&mail, daemon, bound, attach(&root, id))
            .await
            .is_none()
    );
    drop(prepared);
    let _replacement = Client::attach(&f, &root).await;
}

#[tokio::test]
async fn a_durable_child_monitor_alone_fences_attachment_until_its_end() {
    use quip_store::{JobEnding, JobLimits, NewJob};
    let f = Fixture::new().await;
    let root = begin(&f).await;
    let worker = child(&f, &root).await;
    let other = begin(&f).await;
    let bound = ReviewRoot::new(&f.journal.get_session(root.session_id).await.unwrap()).unwrap();
    let daemon = CommandId::new();
    let mail = f.supervisor.mail_views();
    let (_primary, registration) = primary(&f, &root, daemon, bound).await;
    let lease = worker.lease();
    let tool_id = ToolInvocationId::new();
    f.command(Command::PrepareTool {
        lease,
        id: tool_id,
        call_id: tool_id.to_string(),
        name: "bash".into(),
        arguments: serde_json::json!({"command":"fixture","monitor":"fixture","timeout":60}),
        effect: EffectKind::Unknown,
    })
    .await;
    f.command(Command::StartTool { lease, id: tool_id }).await;
    let job = NewJob {
        id: JobId::new(),
        session_id: worker.session_id,
        run_id: worker.id,
        tool_id,
        command: "fixture".into(),
        process: peer(),
        started_at: 10,
        timeout_at: 60_010,
    };
    let id = job.id;
    // No process or in-memory watcher, as on daemon startup.
    assert!(
        f.journal
            .call(move |store| store.record_job(&job, JobLimits::default(), 11))
            .await
            .unwrap()
    );
    assert!(
        connection()
            .exchange(&mail, daemon, bound, attach(&root, registration))
            .await
            .is_none()
    );
    let _unrelated = Client::attach(&f, &other).await;
    assert!(
        f.journal
            .call(move |store| {
                let saved = store.get_job(id)?.unwrap();
                assert!(store.is_monitor_job(&saved)?);
                assert_eq!(saved.state, JobState::Running);
                store.end_job(
                    id,
                    &JobEnding::Lost {
                        reason: "fixture ended".into(),
                    },
                    12,
                )
            })
            .await
            .unwrap()
            .is_some()
    );
    let _replacement = Client::attach(&f, &root).await;
}

#[tokio::test]
async fn a_secondary_disconnect_spends_the_id_even_while_the_original_is_live() {
    let f = Fixture::new().await;
    let run = begin(&f).await;
    let bound = ReviewRoot::new(&f.journal.get_session(run.session_id).await.unwrap()).unwrap();
    let daemon = CommandId::new();
    let mail = f.supervisor.mail_views();
    let (_original, id) = primary(&f, &run, daemon, bound).await;
    let mut secondary = connection();
    assert!(matches!(
        secondary
            .exchange(&mail, daemon, bound, attach(&run, id))
            .await,
        Some(Reply::Attached { .. })
    ));
    secondary.reset();
    assert!(
        connection()
            .exchange(&mail, daemon, bound, attach(&run, id))
            .await
            .is_none()
    );
}

#[tokio::test]
async fn primary_loss_wipes_the_secondary_and_blocks_new_starts() {
    use quip_secrets::active::ProtectedBytes;
    let f = Fixture::new().await;
    let original = begin(&f).await;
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
    let filter = f.supervisor.coordination.active_filter(run.session_id);
    let reference = Reference::new(CommandId::new(), std::num::NonZeroU64::MIN);
    client
        .connection
        .protect(
            client.attachment,
            reference,
            ProtectedBytes::new(b"fixture".to_vec()),
        )
        .await
        .unwrap();
    assert!(!filter.is_empty());
    client.primary.reset();
    assert!(filter.is_empty());
    let start = client
        .connection
        .take_start(Some(client.daemon), Some(client.root), &direct(&run))
        .expect("reviewed start must not become ordinary");
    assert!(
        !f.journal
            .call(move |store| Ok(start.ready(store)))
            .await
            .unwrap()
    );
    let mut replacement = Client::attach(&f, &run).await;
    drop(client);
    assert!(replacement.poll().await.is_none());
}
