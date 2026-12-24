use super::*;
use crate::{Settings, journal::Job};
use quip_store::{CommandDisposition, Store};
use quip_types::{CommandResult, GoalId, Message, QueuedDraftId, ToolFlags};

/// A saved root with one run and a real journal queue. The test never opens
/// an MCP connection, launches a process or supplies an entry value.
struct Fixture {
    _root: tempfile::TempDir,
    reviews: Reviews,
    journal: JournalHandle,
    settings: SettingsStore,
    request: CommandRequest,
    run: Run,
}

impl Fixture {
    fn new() -> Self {
        let root = tempfile::tempdir().unwrap();
        let settings = SettingsStore::open(root.path().join("config")).unwrap();
        settings.initialize(Settings::default()).unwrap();
        let mut store = Store::in_memory().unwrap();
        let session_id = SessionId::new();
        let branch_id = BranchId::new();
        store
            .execute(
                &CommandRequest::new(Command::CreateSession {
                    id: session_id,
                    branch_id,
                    parent_id: None,
                    cwd: root.path().to_str().unwrap().into(),
                    name: "Example".into(),
                    environment: None,
                    tools: None,
                }),
                1,
            )
            .unwrap();
        let request = CommandRequest::new(Command::BeginTurn {
            id: RunId::new(),
            session_id,
            branch_id,
            expected_revision: 0,
            user_node_id: NodeId::new(),
            message: Message::text(Role::User, "Review"),
            from_queue: None,
            supersede: None,
        });
        let accepted = store.execute_with_disposition(&request, 2).unwrap();
        assert_eq!(accepted.disposition, CommandDisposition::Applied);
        let CommandResult::Run(run) = accepted.outcome.result else {
            panic!("expected a run")
        };
        let (send, mut jobs) = mpsc::channel::<Job>(8);
        let journal = JournalHandle::new(send);
        tokio::spawn(async move {
            while let Some(job) = jobs.recv().await {
                job(&mut store);
            }
        });
        Self {
            _root: root,
            reviews: Reviews::default(),
            settings,
            journal,
            request,
            run,
        }
    }

    fn connection(&self) -> Connection {
        self.reviews.connection(&self.journal, &self.settings)
    }

    async fn applied(&self) -> Connection {
        let client = self.connection();
        assert!(client.poll(self.run.session_id).await.is_none());
        let ticket = client.submit(&self.request).unwrap();
        self.reviews.applied(ticket, self.request.id, &self.run);
        client
    }

    fn ask(&self, review: &GentSecretReview) -> Option<Pending> {
        self.reviews
            .ask(self.run.session_id, self.run.lease(), review.clone())
    }
}

fn offer() -> GentSecretReview {
    GentSecretReview {
        id: CommandId::new(),
        request_id: CommandId::new().to_string(),
        purpose: "Example".into(),
        chat_id: SessionId::new().to_string(),
        node_id: SessionId::new().to_string(),
        node_name: "Test".into(),
        registration_generation: 1,
        expires_at: crate::now_ms() / 1000 + 300,
        recipient: None,
        authorize: false,
    }
}

#[tokio::test]
async fn receipt_reader_resumed_run_and_queued_prompt_cannot_claim_a_terminal() {
    let f = Fixture::new();
    let client = f.connection();
    assert!(client.submit(&f.request).is_none());
    let session = f.run.session_id;
    client.poll(session).await;
    let mut queued = f.request.clone();
    let Command::BeginTurn { from_queue, .. } = &mut queued.command else {
        unreachable!()
    };
    *from_queue = Some(QueuedDraftId {
        goal_id: GoalId::new(),
        input_id: NodeId::new(),
    });
    assert!(client.submit(&queued).is_none());
    let first = client.submit(&f.request).unwrap();
    let second = client.submit(&f.request).unwrap();
    let review = offer();
    // Replaying the same wire command produces a new ticket. The old
    // completion cannot activate this new submission.
    f.reviews.applied(first, f.request.id, &f.run);
    f.reviews.applied(second, CommandId::new(), &f.run);
    assert!(f.ask(&review).is_none());
    let request = f.request.clone();
    let replay = f
        .journal
        .call(move |store| store.execute_with_disposition(&request, 3))
        .await
        .unwrap();
    assert_ne!(replay.disposition, CommandDisposition::Applied);
    assert!(f.ask(&review).is_none());
    f.reviews.applied(second, f.request.id, &f.run);
    let mut stale = f.run.lease();
    stale.epoch += 1;
    assert!(f.reviews.ask(session, stale, review.clone()).is_none());
    assert!(
        f.ask(&GentSecretReview {
            expires_at: crate::now_ms() / 1000,
            ..review.clone()
        })
        .is_none()
    );
    assert!(f.ask(&review).is_some());
}

#[tokio::test]
async fn ambiguous_clients_disconnect_and_rebind_cancel_even_before_the_bind_reply() {
    for mode in 0..6 {
        let f = Fixture::new();
        let client = f.applied().await;
        let session = f.run.session_id;
        let review = offer();
        let mut pending = f.ask(&review).unwrap();
        assert_eq!(client.poll(session).await.as_deref(), Some(&review));
        match mode {
            0 => drop(client),
            1 => client.observe(&ClientAction::BindSession {
                session_id: SessionId::new(),
            }),
            2 => {
                let other = f.connection();
                assert!(other.poll(session).await.is_none());
                assert!(other.submit(&f.request).is_none());
                assert!(client.poll(session).await.is_none());
            }
            3 => client.observe(&ClientAction::StartTurn(Box::new(f.request.clone()))),
            4 => client.observe(&ClientAction::GetMailboxSummary {
                session_id: SessionId::new(),
                gent_secrets: true,
            }),
            _ => {
                f.reviews
                    .0
                    .lock()
                    .unwrap()
                    .get_mut(&client.id)
                    .unwrap()
                    .last_poll = Instant::now() - POLL_LIMIT;
                assert!(client.poll(session).await.is_none());
            }
        }
        assert!(pending.receive.is_closed());
        assert!(pending.next().await.is_none());
        let replacement = f.connection();
        assert!(replacement.poll(session).await.is_none());
        assert!(
            replacement
                .decide(session, review.id, Decision::Open)
                .await
                .is_none()
        );
        assert!(f.ask(&review).is_none());
    }
}

#[tokio::test]
async fn only_an_offered_matching_review_can_open_once_and_stay_visible_until_done() {
    let f = Fixture::new();
    let client = f.applied().await;
    let review = offer();
    let session = f.run.session_id;
    let mut pending = f.ask(&review).unwrap();
    assert!(f.ask(&offer()).is_none());
    assert!(
        client
            .decide(session, review.id, Decision::Open)
            .await
            .is_none()
    );
    assert_eq!(client.poll(session).await.as_deref(), Some(&review));
    assert!(
        client
            .decide(session, CommandId::new(), Decision::Open)
            .await
            .is_none()
    );
    assert!(
        client
            .decide(SessionId::new(), review.id, Decision::Open)
            .await
            .is_none()
    );
    assert!(
        client
            .decide(session, review.id, Decision::Allow)
            .await
            .is_none()
    );
    let launch = GentSecretLaunch {
        binary: std::fs::metadata(std::env::current_exe().unwrap())
            .unwrap()
            .into(),
        executable: "/example/gent".into(),
        home: "/example".into(),
        request_id: review.request_id.clone(),
        chat_id: review.chat_id.clone(),
        registration_generation: review.registration_generation,
        node_id: review.node_id.clone(),
        expires_at: review.expires_at,
    };
    let (opened, ()) = tokio::join!(client.decide(session, review.id, Decision::Open), async {
        let answer = pending.next().await.unwrap();
        assert_eq!(answer.decision, Decision::Open);
        answer.reply.send(Some(Box::new(launch.clone()))).unwrap();
    });
    assert!(
        matches!(opened, Some(ServerResult::GentSecretReviewed { launch: Some(actual) }) if *actual == launch)
    );
    assert_eq!(client.poll(session).await.as_deref(), Some(&review));
    assert!(
        client
            .decide(session, review.id, Decision::Open)
            .await
            .is_none()
    );
    let (done, ()) = tokio::join!(client.decide(session, review.id, Decision::Done), async {
        let answer = pending.next().await.unwrap();
        assert_eq!(answer.decision, Decision::Done);
        answer.reply.send(None).unwrap();
    });
    assert!(matches!(
        done,
        Some(ServerResult::GentSecretReviewed { launch: None })
    ));
    assert!(
        client
            .decide(session, review.id, Decision::Done)
            .await
            .is_none()
    );
    assert!(client.poll(session).await.is_none());
}

#[tokio::test]
async fn destination_authorization_cannot_open_a_helper_or_survive_a_tool_revocation() {
    let f = Fixture::new();
    let client = f.applied().await;
    let review = GentSecretReview {
        authorize: true,
        recipient: Some(SessionId::new().to_string()),
        ..offer()
    };
    let session = f.run.session_id;
    let mut pending = f.ask(&review).unwrap();
    assert_eq!(client.poll(session).await.as_deref(), Some(&review));
    for decision in [Decision::Open, Decision::Done] {
        assert!(client.decide(session, review.id, decision).await.is_none());
    }
    f.journal
        .call(move |store| {
            store.execute(
                &CommandRequest::new(Command::SetChatTools {
                    session_id: session,
                    expected_revision: 0,
                    flags: ToolFlags {
                        exclude: vec!["mcp__gent__gent_secret_request".into()],
                        ..Default::default()
                    },
                }),
                3,
            )
        })
        .await
        .unwrap();
    assert!(
        client
            .decide(session, review.id, Decision::Allow)
            .await
            .is_none()
    );
    assert!(pending.receive.is_closed());
    assert!(pending.next().await.is_none());
}

#[tokio::test]
async fn awaiting_authorization_and_opened_entry_have_distinct_decisions() {
    let f = Fixture::new();
    let client = f.applied().await;
    let session = f.run.session_id;
    for decision in [Decision::Allow, Decision::Skip] {
        let review = GentSecretReview {
            authorize: true,
            recipient: Some(SessionId::new().to_string()),
            ..offer()
        };
        let mut pending = f.ask(&review).unwrap();
        assert_eq!(client.poll(session).await.as_deref(), Some(&review));
        let (result, ()) = tokio::join!(client.decide(session, review.id, decision), async {
            let answer = pending.next().await.unwrap();
            assert_eq!(answer.decision, decision);
            answer.reply.send(None).unwrap();
        });
        assert!(matches!(
            result,
            Some(ServerResult::GentSecretReviewed { launch: None })
        ));
        assert!(client.decide(session, review.id, decision).await.is_none());
        assert!(client.poll(session).await.is_none());
    }
}

#[tokio::test]
async fn a_second_reader_revokes_a_decision_during_an_identity_check() {
    let f = Fixture::new();
    let client = f.applied().await;
    let other = f.connection();
    let session = f.run.session_id;
    let review = GentSecretReview {
        authorize: true,
        recipient: Some(SessionId::new().to_string()),
        ..offer()
    };
    let mut pending = f.ask(&review).unwrap();
    assert_eq!(client.poll(session).await.as_deref(), Some(&review));
    let (result, ()) = tokio::join!(client.decide(session, review.id, Decision::Allow), async {
        let answer = pending.next().await.unwrap();
        assert!(pending.active());
        assert!(other.poll(session).await.is_none());
        assert!(!pending.active());
        drop(answer);
    });
    assert!(result.is_none());
}
