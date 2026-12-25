use super::*;
use crate::execution::tests::Fixture;
use quip_types::secret_use::{
    GitHubRepository, MAX_REVIEW_MS, Reference, Request, Retained, Share, TimedReview,
};
use tokio::{task::JoinHandle, time::timeout};

#[test]
fn review_budget_rounds_down_and_never_grants_the_last_fraction() {
    use pending::remaining_ms;
    let start = Instant::now();
    let expires = start + pending::REVIEW_TIME;
    let millisecond = Duration::from_millis(1);
    let fraction = Duration::from_micros(999);
    assert_eq!(remaining_ms(expires + millisecond, start), None);
    assert_eq!(remaining_ms(expires, start), Some(MAX_REVIEW_MS));
    assert_eq!(
        remaining_ms(expires, expires - millisecond - fraction),
        Some(1)
    );
    assert_eq!(remaining_ms(expires, expires - millisecond), Some(1));
    assert_eq!(remaining_ms(expires, expires - fraction), None);
    assert_eq!(remaining_ms(expires, expires), None);
    assert_eq!(remaining_ms(expires, expires + fraction), None);
}

#[path = "tests_pair.rs"]
mod pairing;

struct Client {
    primary: SecretConnection,
    connection: SecretConnection,
    mail: MailViews,
    daemon: CommandId,
    root: ReviewRoot,
    attachment: CommandId,
    references: Vec<Reference>,
}

impl Client {
    async fn attach(f: &Fixture, run: &Run) -> Self {
        let mail = f.supervisor.mail_views();
        let daemon = CommandId::new();
        let root = run.session_id;
        let bound = ReviewRoot::new(&f.journal.get_session(root).await.unwrap()).unwrap();
        let (primary, registration) = pairing::primary(f, run, daemon, bound).await;
        let mut connection = pairing::connection();
        let Some(Reply::Attached {
            daemon: instance,
            attachment,
        }) = connection
            .exchange(&mail, daemon, bound, pairing::attach(run, registration))
            .await
        else {
            panic!("expected attachment")
        };
        assert_eq!(instance, daemon);
        Self {
            primary,
            connection,
            mail,
            daemon,
            root: bound,
            attachment,
            references: Vec::new(),
        }
    }

    async fn send(&mut self, message: Exchange) -> Option<Reply> {
        let published = match &message {
            Exchange::Publish { references, .. } => references.clone(),
            _ => Vec::new(),
        };
        let reply = self
            .connection
            .exchange(&self.mail, self.daemon, self.root, message)
            .await;
        if reply == Some(Reply::Published) {
            self.references.extend(published);
        }
        reply
    }

    async fn poll(&mut self) -> Option<TimedReview> {
        self.health().await.0
    }

    async fn retained(&mut self) -> Vec<Retained> {
        let (review, retained) = self.health().await;
        assert!(review.is_none());
        retained
    }

    async fn health(&mut self) -> (Option<TimedReview>, Vec<Retained>) {
        let Some(Reply::Pending { review, retained }) = self
            .send(Exchange::Poll {
                attachment: self.attachment,
                references: self.references.clone(),
            })
            .await
        else {
            panic!("expected pending response")
        };
        if let Some(timed) = &review {
            assert!((1..=MAX_REVIEW_MS).contains(&timed.remaining_ms));
        }
        (review.map(|r| *r), retained)
    }

    async fn claim(&mut self, id: CommandId, correlation: CommandId) -> Option<Reply> {
        self.send(Exchange::Claim {
            attachment: self.attachment,
            snapshot: id,
            correlation,
        })
        .await
    }

    async fn claim_current(&mut self, pending: &TimedReview, correlation: CommandId) -> u64 {
        let Some(Reply::Claimed {
            review,
            correlation: echoed,
        }) = self.claim(pending.review.snapshot, correlation).await
        else {
            panic!("expected claimed response")
        };
        assert_eq!(echoed, correlation);
        assert_eq!(review.review, pending.review);
        assert!((1..=pending.remaining_ms).contains(&review.remaining_ms));
        review.remaining_ms
    }

    async fn finish(
        &mut self,
        id: CommandId,
        correlation: CommandId,
        outcome: Status,
    ) -> Option<Reply> {
        self.send(Exchange::Finish {
            attachment: self.attachment,
            snapshot: id,
            correlation,
            outcome,
        })
        .await
    }
}

async fn begin(f: &Fixture) -> Run {
    let run = f.begin().await;
    f.command(Command::AppendNode {
        id: NodeId(run.id.0),
        session_id: run.session_id,
        branch_id: run.branch_id,
        expected_revision: 0,
        payload: NodePayload::Message(Message::text(Role::User, "fixture")),
        lease: Some(run.lease()),
        consume_mail: None,
    })
    .await;
    run
}

fn direct(run: &Run) -> ClientAction {
    ClientAction::StartTurn(Box::new(CommandRequest::new(Command::BeginTurn {
        id: run.id,
        session_id: run.session_id,
        branch_id: run.branch_id,
        expected_revision: 0,
        user_node_id: NodeId(run.id.0),
        message: Message::text(Role::User, "fixture"),
        supersede: None,
        from_queue: None,
    })))
}

fn register(f: &Fixture, run: &Run, client: &mut Client) -> Registration {
    let start = client
        .connection
        .take_start(Some(client.daemon), Some(client.root), &direct(run))
        .unwrap();
    f.supervisor
        .coordination
        .register_work(run, None, Some(*start), &Cancellation::new())
}

// Simulate replacement of executor state even on an identical lease.
// A socket cannot actually start a second turn with the same attachment.
fn replace(f: &Fixture, run: &Run, previous: &Registration) -> Registration {
    let start = ReviewStart::fixture(previous.0.work.owner.unwrap(), run.id);
    f.supervisor
        .coordination
        .register_work(run, None, Some(start), &Cancellation::new())
}

async fn capture(registration: &Registration) -> Generation {
    let service = registration.service();
    service
        .capture(service.work.participant, service.work.branch)
        .await
        .unwrap()
}

fn action() -> Operation {
    Operation::LatestWorkflowRun {
        repository: GitHubRepository::new("test", "checks").unwrap(),
    }
}

fn request(reference: Option<Reference>) -> Call {
    Call::Request(Request {
        action: action(),
        reference,
    })
}

async fn start(f: &Fixture, run: &Run, call: Call) -> pending::Proposal {
    let invocation = ToolInvocationId::new();
    let call_id = invocation.to_string();
    let lease = run.lease();
    let node = NodeId::new();
    let branch = f.journal.get_branch(run.branch_id).await.unwrap();
    let mut message = Message::text(Role::Assistant, "One operation.");
    message.content.push(ContentBlock::tool_call(
        &call_id,
        call.name(),
        call.arguments(),
    ));
    f.command(Command::AppendNode {
        session_id: run.session_id,
        branch_id: run.branch_id,
        expected_revision: branch.context_revision,
        id: node,
        payload: NodePayload::Message(message),
        lease: Some(lease),
        consume_mail: None,
    })
    .await;
    f.command(Command::PrepareTool {
        lease,
        id: invocation,
        call_id: call_id.clone(),
        name: call.name().into(),
        arguments: call.arguments(),
        effect: EffectKind::Mutating,
    })
    .await;
    f.command(Command::StartTool {
        lease,
        id: invocation,
    })
    .await;
    pending::Proposal {
        node,
        invocation,
        call_id,
        call,
    }
}

async fn present(
    client: &mut Client,
    generation: Generation,
    proposal: pending::Proposal,
) -> (Review, JoinHandle<SecretResult>) {
    let (timed, task) = present_timed(client, generation, proposal).await;
    (timed.review, task)
}

async fn present_timed(
    client: &mut Client,
    generation: Generation,
    proposal: pending::Proposal,
) -> (TimedReview, JoinHandle<SecretResult>) {
    let task = tokio::spawn(generation.review(proposal, Cancellation::new()));
    let review = timeout(Duration::from_secs(3), async {
        loop {
            if let Some(review) = client.poll().await {
                return review;
            }
            assert!(!task.is_finished(), "premature refusal");
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    (review, task)
}

async fn result(task: JoinHandle<SecretResult>) -> SecretResult {
    timeout(Duration::from_secs(3), task)
        .await
        .unwrap()
        .unwrap()
}

#[tokio::test]
async fn private_to_one_socket_and_one_fresh_approval() {
    let f = Fixture::new().await;
    let run = begin(&f).await;
    let root = run.session_id;
    let bound = ReviewRoot::new(&f.journal.get_session(root).await.unwrap()).unwrap();
    let ordinary = f
        .supervisor
        .coordination
        .register_work(&run, None, None, &Cancellation::new());
    assert!(!ordinary.service().available());
    let mut client = Client::attach(&f, &run).await;
    assert!(!ordinary.service().available());
    let registration = register(&f, &run, &mut client);
    assert!(registration.service().available());
    let (_primary, id) = pairing::primary(&f, &run, client.daemon, bound).await;
    let mut other = pairing::connection();
    for message in [
        pairing::attach(&run, id),
        Exchange::Poll {
            attachment: client.attachment,
            references: Vec::new(),
        },
    ] {
        assert!(
            other
                .exchange(&client.mail, client.daemon, bound, message)
                .await
                .is_none()
        );
    }
    let generation = capture(&registration).await;
    let proposal = start(&f, &run, request(None)).await;
    let (first, task) = present_timed(&mut client, generation, proposal).await;
    let id = first.review.snapshot;
    let correlation = CommandId::new();
    assert_eq!(first.review.purpose, ReviewPurpose::Entry);
    assert_eq!(client.finish(id, correlation, Status::Passed).await, None);
    assert_eq!(client.claim(CommandId::new(), correlation).await, None);
    let repeated = client.poll().await.unwrap();
    assert_eq!(repeated.review, first.review);
    assert!(repeated.remaining_ms <= first.remaining_ms);
    client.claim_current(&repeated, correlation).await;
    assert_eq!(client.claim(id, correlation).await, None);
    assert_eq!(
        client.finish(id, CommandId::new(), Status::Passed).await,
        None
    );
    assert_eq!(client.finish(id, correlation, Status::Offered).await, None);
    assert_eq!(
        client.finish(id, correlation, Status::Passed).await,
        Some(Reply::Recorded)
    );
    assert_eq!(result(task).await, SecretResult::Claimed(Status::Passed));
    assert_eq!(client.finish(id, correlation, Status::Passed).await, None);
    assert!(client.poll().await.is_none());
}

#[tokio::test]
async fn a_claimed_refusal_cannot_be_reported_as_a_review_decline() {
    let f = Fixture::new().await;
    let run = begin(&f).await;
    let mut client = Client::attach(&f, &run).await;
    let registration = register(&f, &run, &mut client);
    let (review, task) = present(
        &mut client,
        capture(&registration).await,
        start(&f, &run, request(None)).await,
    )
    .await;
    let correlation = CommandId::new();
    client.claim(review.snapshot, correlation).await.unwrap();
    assert_eq!(
        client
            .send(Exchange::Decline {
                attachment: client.attachment,
                snapshot: review.snapshot,
                reason: quip_types::secret_use::NonUse::Declined,
            })
            .await,
        None
    );
    assert_eq!(
        client
            .finish(review.snapshot, correlation, Status::Refused)
            .await,
        Some(Reply::Recorded)
    );
    assert_eq!(result(task).await, SecretResult::Claimed(Status::Refused));
}

#[tokio::test]
async fn disconnect_before_and_after_claim_have_distinct_outcomes() {
    for (claim, primary) in [(false, false), (true, false), (false, true), (true, true)] {
        let f = Fixture::new().await;
        let run = begin(&f).await;
        let mut client = Client::attach(&f, &run).await;
        let registration = register(&f, &run, &mut client);
        let generation = capture(&registration).await;
        let (review, task) = present(
            &mut client,
            generation,
            start(&f, &run, request(None)).await,
        )
        .await;
        if claim {
            client
                .claim(review.snapshot, CommandId::new())
                .await
                .unwrap();
        }
        if primary {
            client.primary.reset();
        } else {
            client.connection.reset();
        }
        assert!(!registration.service().available());
        assert_eq!(
            result(task).await,
            if claim {
                SecretResult::Claimed(Status::Uncertain)
            } else {
                SecretResult::Withdrawn
            }
        );
        let mut next = Client::attach(&f, &run).await;
        assert!(next.poll().await.is_none());
        assert_eq!(next.claim(review.snapshot, CommandId::new()).await, None);
        drop(client);
        assert!(next.poll().await.is_none());
    }
}

#[tokio::test]
async fn replacing_the_terminal_or_the_same_lease_invalidates_a_generation() {
    for replace_work in [false, true] {
        let f = Fixture::new().await;
        let run = begin(&f).await;
        let mut client = Client::attach(&f, &run).await;
        let registration = register(&f, &run, &mut client);
        let generation = capture(&registration).await;
        let proposal = start(&f, &run, request(None)).await;
        let _replacement = if replace_work {
            let new = replace(&f, &run, &registration);
            assert!(!registration.service().available());
            drop(registration);
            assert!(new.service().available());
            Some(new)
        } else {
            client.connection.reset();
            client = Client::attach(&f, &run).await;
            None
        };
        assert_eq!(
            generation.review(proposal, Cancellation::new()).await,
            SecretResult::Withdrawn
        );
        assert!(client.poll().await.is_none());
    }
}

#[tokio::test]
async fn stop_or_pause_prevents_a_claim_even_without_a_commit_notification() {
    for pause in [false, true] {
        let f = Fixture::new().await;
        let run = begin(&f).await;
        let mut client = Client::attach(&f, &run).await;
        let registration = register(&f, &run, &mut client);
        let (review, task) = present(
            &mut client,
            capture(&registration).await,
            start(&f, &run, request(None)).await,
        )
        .await;
        if pause {
            f.command(Command::RequestRunPause { lease: run.lease() })
                .await;
        } else {
            drop(registration);
        }
        assert_eq!(client.claim(review.snapshot, CommandId::new()).await, None);
        assert_eq!(result(task).await, SecretResult::Withdrawn);
    }
}

#[tokio::test]
async fn restored_settings_do_not_restore_a_review() {
    let f = Fixture::with(|paths, config| {
        config.agents_from_settings = true;
        crate::SettingsStore::open(&paths.config)
            .unwrap()
            .initialize(crate::Settings::default())
            .unwrap();
    })
    .await;
    let run = begin(&f).await;
    let mut client = Client::attach(&f, &run).await;
    let registration = register(&f, &run, &mut client);
    let (review, task) = present(
        &mut client,
        capture(&registration).await,
        start(&f, &run, request(None)).await,
    )
    .await;
    let path = f.directory.path().join("config/settings.toml");
    let original = std::fs::read(&path).unwrap();
    std::fs::write(&path, b"[agents\n").unwrap();
    assert!(!registration.service().available());
    let old = path.with_extension("old");
    std::fs::rename(&path, &old).unwrap();
    std::fs::copy(&old, &path).unwrap();
    std::fs::write(&path, original).unwrap();
    assert!(registration.service().available());
    assert_eq!(client.claim(review.snapshot, CommandId::new()).await, None);
    assert_eq!(result(task).await, SecretResult::Withdrawn);
}

async fn child(f: &Fixture, parent: &Run) -> Run {
    let id = crate::execution::tests::child_with_workspace(
        f,
        parent,
        AgentPermissions::FULL,
        AgentWorkspace::Shared,
    )
    .await;
    let blobs = f.supervisor.blobs.clone();
    let branch_id = f
        .journal
        .call(move |store| {
            let agent = store.get_agent(id)?;
            store.execute_agent(
                &AgentRequest {
                    id: CommandId::new(),
                    command: AgentCommand::Update {
                        id,
                        expected_revision: agent.revision,
                        state: AgentState::Running,
                        reason: None,
                        result: None,
                    },
                },
                AgentActor::Controller,
                &AgentPolicy::new("supervisor-test".into()),
                &blobs,
                crate::now_ms(),
            )?;
            Ok(agent.branch_id)
        })
        .await
        .unwrap();
    let CommandResult::Run(run) = f
        .command(Command::BeginRun {
            id: RunId::new(),
            session_id: id,
            branch_id,
        })
        .await
    else {
        panic!("child run")
    };
    run
}

#[tokio::test]
async fn publication_is_atomic_and_pins_the_selected_lease() {
    use quip_types::secret_use::Selection;
    let f = Fixture::new().await;
    let run = begin(&f).await;
    let mut client = Client::attach(&f, &run).await;
    let registration = register(&f, &run, &mut client);
    let generation = capture(&registration).await;
    let actor = generation.scope.actor();
    let attachment = client.attachment;
    let publish = |owner, references| Exchange::Publish {
        attachment,
        selection: Box::new(Selection {
            owner,
            recipient: owner,
        }),
        references,
    };
    let new = || Reference::new(CommandId::new(), std::num::NonZeroU64::MIN);
    let (a, b, c) = (new(), new(), new());
    let mut stale = actor;
    stale.lease.epoch += 1;
    assert_eq!(client.send(publish(stale, vec![a.clone()])).await, None);
    assert_eq!(client.send(publish(actor, Vec::new())).await, None);
    assert_eq!(
        client
            .send(publish(actor, vec![a.clone(), a.clone()]))
            .await,
        None
    );
    assert_eq!(
        client
            .send(publish(actor, vec![a.clone(), b.clone()]))
            .await,
        Some(Reply::Published)
    );
    assert_eq!(
        client
            .send(publish(actor, vec![c.clone(), a.clone()]))
            .await,
        None
    );
    assert_eq!(
        client.send(publish(actor, vec![c.clone()])).await,
        Some(Reply::Published)
    );
    assert_eq!(client.retained().await.len(), 3);
    assert_eq!(
        client
            .send(publish(actor, (0..14).map(|_| new()).collect()))
            .await,
        None
    );
    let (review, task) = present(
        &mut client,
        generation,
        start(&f, &run, request(Some(b.clone()))).await,
    )
    .await;
    assert_eq!(review.purpose, ReviewPurpose::Selected(b));
    let correlation = CommandId::new();
    client.claim(review.snapshot, correlation).await.unwrap();
    client
        .finish(review.snapshot, correlation, Status::Passed)
        .await
        .unwrap();
    assert_eq!(result(task).await, SecretResult::Claimed(Status::Passed));
    let remaining = client.retained().await;
    assert_eq!(remaining.len(), 2);
    for reference in [a, c] {
        assert!(
            remaining
                .iter()
                .any(|r| r.reference == reference && r.offer.is_none())
        );
    }
}

#[tokio::test]
async fn neither_a_copy_nor_new_work_with_the_same_lease_can_adopt_a_publication() {
    for change in ["copy", "work", "attachment", "settings"] {
        let f = Fixture::with(|paths, config| {
            config.agents_from_settings = true;
            crate::SettingsStore::open(&paths.config)
                .unwrap()
                .initialize(crate::Settings::default())
                .unwrap();
        })
        .await;
        let run = begin(&f).await;
        let mut client = Client::attach(&f, &run).await;
        let mut registration = register(&f, &run, &mut client);
        let actor = capture(&registration).await.scope.actor();
        let mut reference = Reference::new(CommandId::new(), std::num::NonZeroU64::MIN);
        let publish = Exchange::Publish {
            attachment: client.attachment,
            selection: Box::new(quip_types::secret_use::Selection {
                owner: actor,
                recipient: actor,
            }),
            references: vec![reference.clone()],
        };
        assert_eq!(client.send(publish).await, Some(Reply::Published));
        assert_eq!(client.retained().await.len(), 1);
        match change {
            "work" => registration = replace(&f, &run, &registration),
            "attachment" => {
                client.connection.reset();
                client = Client::attach(&f, &run).await;
            }
            "settings" => {
                let path = f.directory.path().join("config/settings.toml");
                let old = path.with_extension("old");
                std::fs::rename(&path, &old).unwrap();
                std::fs::copy(&old, &path).unwrap();
            }
            _ => reference = Reference::new(CommandId::new(), std::num::NonZeroU64::MIN),
        }
        assert_eq!(client.retained().await.len(), usize::from(change == "copy"));
        if change == "attachment" {
            assert!(!registration.service().available());
            let service = registration.service();
            assert!(
                service
                    .capture(service.work.participant, service.work.branch)
                    .await
                    .is_none()
            );
            assert!(client.poll().await.is_none());
            continue;
        }
        let generation = capture(&registration).await;
        assert_eq!(generation.scope.actor(), actor);
        let proposal = start(&f, &run, request(Some(reference))).await;
        assert_eq!(
            timeout(
                Duration::from_secs(3),
                generation.review(proposal, Cancellation::new())
            )
            .await
            .unwrap(),
            SecretResult::Withdrawn
        );
        assert!(client.poll().await.is_none());
    }
}

async fn register_child(f: &Fixture, root: &Run, child: &Run) -> Registration {
    let record = started_child(f, child).await;
    let coordination = &f.supervisor.coordination;
    coordination
        .secret_spawner(AgentActor::Session {
            id: root.session_id,
            lease: root.lease(),
        })
        .unwrap()
        .record(&record);
    coordination.register_work(child, Some(&record), None, &Cancellation::new())
}

#[tokio::test]
async fn contention_does_not_decline_or_displace_an_existing_review() {
    for current in [false, true] {
        let f = Fixture::new().await;
        let root = begin(&f).await;
        let mut client = Client::attach(&f, &root).await;
        let parent = register(&f, &root, &mut client);
        let child = child(&f, &root).await;
        let worker = register_child(&f, &root, &child).await;
        let generation = capture(&worker).await;
        let actor = generation.scope.actor();
        let reference = Reference::new(CommandId::new(), std::num::NonZeroU64::MIN);
        let publish = Exchange::Publish {
            attachment: client.attachment,
            selection: Box::new(quip_types::secret_use::Selection {
                owner: actor,
                recipient: actor,
            }),
            references: vec![reference.clone()],
        };
        assert_eq!(client.send(publish).await, Some(Reply::Published));
        let retained = client.retained().await;
        assert_eq!(retained.len(), 1);
        let (review, task) = present(
            &mut client,
            capture(&parent).await,
            start(&f, &root, request(None)).await,
        )
        .await;
        let requested = if current {
            reference
        } else {
            Reference::new(CommandId::new(), std::num::NonZeroU64::MIN)
        };
        let proposal = start(&f, &child, request(Some(requested))).await;
        assert_eq!(
            timeout(
                Duration::from_secs(3),
                generation.review(proposal, Cancellation::new())
            )
            .await
            .unwrap(),
            if current {
                SecretResult::Busy
            } else {
                SecretResult::Withdrawn
            }
        );
        assert_eq!(client.poll().await.unwrap().review, review);
        assert_eq!(
            client
                .send(Exchange::Decline {
                    attachment: client.attachment,
                    snapshot: review.snapshot,
                    reason: quip_types::secret_use::NonUse::Declined,
                })
                .await,
            Some(Reply::Recorded)
        );
        assert_eq!(result(task).await, SecretResult::Declined);
        assert_eq!(client.retained().await, retained);
    }
}

#[tokio::test]
async fn child_entry_preserves_a_pending_root_review_and_an_unrelated_publication() {
    let f = Fixture::new().await;
    let root = begin(&f).await;
    let mut client = Client::attach(&f, &root).await;
    let parent = register(&f, &root, &mut client);
    let child = child(&f, &root).await;
    let worker = register_child(&f, &root, &child).await;
    let sender = capture(&parent).await;
    let recipient = capture(&worker).await;
    let reference = Reference::new(CommandId::new(), std::num::NonZeroU64::MIN);
    let selection = quip_types::secret_use::Selection {
        owner: sender.scope.actor(),
        recipient: recipient.scope.actor(),
    };
    let publish = Exchange::Publish {
        attachment: client.attachment,
        selection: Box::new(selection),
        references: vec![reference.clone()],
    };
    assert_eq!(client.send(publish).await, Some(Reply::Published));
    let (review, task) = present(&mut client, sender, start(&f, &root, request(None)).await).await;
    assert_eq!(review.purpose, ReviewPurpose::Entry);
    let proposal = start(&f, &child, request(None)).await;
    assert_eq!(
        timeout(
            Duration::from_secs(3),
            recipient.review(proposal, Cancellation::new())
        )
        .await
        .unwrap(),
        SecretResult::Unavailable
    );
    let (pending, retained) = client.health().await;
    assert_eq!(pending.unwrap().review, review);
    assert_eq!(retained.len(), 1);
    assert_eq!(retained[0].reference, reference);
    assert_eq!(retained[0].selection, selection);
    assert!(retained[0].offer.is_none());
    let correlation = CommandId::new();
    client.claim(review.snapshot, correlation).await.unwrap();
    client
        .finish(review.snapshot, correlation, Status::Passed)
        .await
        .unwrap();
    assert_eq!(result(task).await, SecretResult::Claimed(Status::Passed));
    assert_eq!(client.retained().await, retained);
}

#[tokio::test]
async fn either_direction_requires_a_new_invocation_and_second_review() {
    for reverse in [false, true] {
        for outcome in ["spent", "sender", "recipient", "unavailable"] {
            let f = Fixture::new().await;
            let root = begin(&f).await;
            let mut client = Client::attach(&f, &root).await;
            let parent = register(&f, &root, &mut client);
            let child = child(&f, &root).await;
            let worker = register_child(&f, &root, &child).await;
            let (from, to) = if reverse {
                (&child, &root)
            } else {
                (&root, &child)
            };
            let (sender, recipient) = if reverse {
                (worker, parent)
            } else {
                (parent, worker)
            };
            let reference = Reference::new(CommandId::new(), std::num::NonZeroU64::MIN);
            let selection = quip_types::secret_use::Selection {
                owner: capture(&sender).await.scope.actor(),
                recipient: capture(&recipient).await.scope.actor(),
            };
            let publish = Exchange::Publish {
                attachment: client.attachment,
                selection: Box::new(selection),
                references: vec![reference.clone()],
            };
            assert_eq!(client.send(publish.clone()).await, Some(Reply::Published));
            assert_eq!(client.send(publish).await, None);
            // Model an older publication before a check shares its Arc.
            // Neither the offer nor its later redemption gets a fresh limit.
            let limit_ms = MAX_REVIEW_MS / 2;
            {
                let mut state = f.supervisor.coordination.reviews.lock().unwrap();
                let terminal = state.terminals.get_mut(&root.session_id).unwrap();
                let publication = terminal.published.get_mut(reference.label()).unwrap();
                Arc::get_mut(publication.as_mut().unwrap()).unwrap().expires =
                    Instant::now() + Duration::from_millis(limit_ms);
            }
            let call = Call::Share(Share {
                recipient: to.session_id,
                reference: reference.clone(),
                action: action(),
            });
            let (pending_offer, task) = present_timed(
                &mut client,
                capture(&sender).await,
                start(&f, from, call).await,
            )
            .await;
            assert!(pending_offer.remaining_ms <= limit_ms);
            let offer = &pending_offer.review;
            assert_eq!(offer.purpose, ReviewPurpose::Offer(reference.clone()));
            let correlation = CommandId::new();
            let offer_ms = client.claim_current(&pending_offer, correlation).await;
            assert!(
                client
                    .finish(offer.snapshot, correlation, Status::Passed)
                    .await
                    .is_none()
            );
            client
                .finish(offer.snapshot, correlation, Status::Offered)
                .await
                .unwrap();
            assert_eq!(result(task).await, SecretResult::Claimed(Status::Offered));
            let retained = client.retained().await;
            assert_eq!(retained.len(), 1);
            assert_eq!(retained[0].offer, Some(offer.invocation));
            assert_eq!(retained[0].selection, selection);
            f.command(Command::SettleTool {
                lease: from.lease(),
                id: offer.invocation,
                outcome: ToolOutcome {
                    content: vec![ContentBlock::text("Offered.")],
                    is_error: false,
                    structured_content: serde_json::Value::Null,
                },
            })
            .await;
            let generation = capture(&recipient).await;
            let use_call = start(&f, to, request(Some(reference.clone()))).await;
            if outcome == "sender" || outcome == "recipient" {
                drop(if outcome == "sender" {
                    sender
                } else {
                    recipient
                });
                assert!(client.retained().await.is_empty());
                assert_eq!(
                    generation.review(use_call, Cancellation::new()).await,
                    SecretResult::Withdrawn
                );
                assert!(client.poll().await.is_none());
                continue;
            }
            let (pending_use, task) = present_timed(&mut client, generation, use_call).await;
            assert!(pending_use.remaining_ms <= offer_ms);
            let spend = &pending_use.review;
            assert_eq!(
                spend.purpose,
                ReviewPurpose::Redeem {
                    reference: reference.clone(),
                    offer: offer.invocation
                }
            );
            assert_eq!((spend.from, spend.recipient), (offer.from, offer.recipient));
            assert!(client.claim(offer.snapshot, correlation).await.is_none());
            if outcome == "unavailable" {
                unavailable(&mut client, spend, task).await;
                assert!(client.retained().await.is_empty());
                retry_refused(&f, to, &recipient, reference, spend.invocation).await;
                continue;
            }
            let fresh = CommandId::new();
            client.claim_current(&pending_use, fresh).await;
            use quip_types::secret_use::WaitStage;
            let generation = capture(&sender).await;
            let call = observation::wait(&reference, to.session_id, WaitStage::Released);
            let proposal = start(&f, from, call).await;
            let closed = tokio::spawn(generation.observe(proposal, Cancellation::new()));
            observation::observing(&f, root.session_id, &closed).await;
            client
                .finish(spend.snapshot, fresh, Status::NoRuns)
                .await
                .unwrap();
            assert_eq!(result(task).await, SecretResult::Claimed(Status::NoRuns));
            assert_eq!(
                result(closed).await,
                SecretResult::Ready(WaitStage::Released)
            );
        }
    }
}

async fn unavailable(client: &mut Client, review: &Review, task: JoinHandle<SecretResult>) {
    assert_eq!(
        client
            .send(Exchange::Decline {
                attachment: client.attachment,
                snapshot: review.snapshot,
                reason: quip_types::secret_use::NonUse::Unavailable,
            })
            .await,
        Some(Reply::Recorded)
    );
    assert_eq!(result(task).await, SecretResult::Unavailable);
}

async fn retry_refused(
    f: &Fixture,
    run: &Run,
    registration: &Registration,
    reference: Reference,
    id: ToolInvocationId,
) {
    f.command(Command::SettleTool {
        lease: run.lease(),
        id,
        outcome: ToolOutcome {
            content: vec![ContentBlock::text("Unavailable.")],
            is_error: true,
            structured_content: serde_json::Value::Null,
        },
    })
    .await;
    let generation = capture(registration).await;
    let retry = start(f, run, request(Some(reference))).await;
    assert_eq!(
        timeout(
            Duration::from_secs(3),
            generation.review(retry, Cancellation::new())
        )
        .await
        .unwrap(),
        SecretResult::Withdrawn
    );
}

#[tokio::test]
async fn polling_withdraws_a_local_label_without_reviving_it_or_losing_its_sibling() {
    let f = Fixture::new().await;
    let run = begin(&f).await;
    let mut client = Client::attach(&f, &run).await;
    let registration = register(&f, &run, &mut client);
    let generation = capture(&registration).await;
    let actor = generation.scope.actor();
    let new = || Reference::new(CommandId::new(), std::num::NonZeroU64::MIN);
    let (expired, live) = (new(), new());
    let publish = Exchange::Publish {
        attachment: client.attachment,
        selection: Box::new(quip_types::secret_use::Selection {
            owner: actor,
            recipient: actor,
        }),
        references: vec![expired.clone(), live.clone()],
    };
    assert_eq!(client.send(publish).await, Some(Reply::Published));
    let (_, task) = present(
        &mut client,
        generation,
        start(&f, &run, request(Some(expired.clone()))).await,
    )
    .await;
    client.references.remove(0);
    let retained = client.retained().await;
    assert_eq!(result(task).await, SecretResult::Withdrawn);
    assert_eq!(retained.len(), 1);
    assert_eq!(retained[0].reference, live);
    client.references.extend([expired, new()]);
    assert_eq!(client.retained().await, retained);
    let disabled = ToolFlags {
        exclude: vec!["secret_*".into()],
        ..ToolFlags::default()
    };
    for (rev, flags) in [(0, disabled), (1, ToolFlags::default())] {
        f.command(Command::SetChatTools {
            session_id: run.session_id,
            expected_revision: rev,
            flags,
        })
        .await;
        assert!(client.retained().await.is_empty());
    }
}

#[tokio::test]
async fn failed_setup_retires_only_the_reserved_selection_before_claim() {
    let f = Fixture::new().await;
    let run = begin(&f).await;
    let mut client = Client::attach(&f, &run).await;
    let registration = register(&f, &run, &mut client);
    let generation = capture(&registration).await;
    let actor = generation.scope.actor();
    let new = || Reference::new(CommandId::new(), std::num::NonZeroU64::MIN);
    let (reserved, untouched) = (new(), new());
    let publish = Exchange::Publish {
        attachment: client.attachment,
        selection: Box::new(quip_types::secret_use::Selection {
            owner: actor,
            recipient: actor,
        }),
        references: vec![reserved.clone(), untouched.clone()],
    };
    assert_eq!(client.send(publish).await, Some(Reply::Published));
    let (review, task) = present(
        &mut client,
        generation,
        start(&f, &run, request(Some(reserved.clone()))).await,
    )
    .await;
    unavailable(&mut client, &review, task).await;
    let retained = client.retained().await;
    assert_eq!(retained.len(), 1);
    assert_eq!(retained[0].reference, untouched);
    retry_refused(&f, &run, &registration, reserved, review.invocation).await;
    assert_eq!(client.retained().await, retained);
}

async fn started_child(f: &Fixture, run: &Run) -> AgentRecord {
    let id = run.session_id;
    f.journal
        .call(move |store| store.get_agent(id))
        .await
        .unwrap()
}

#[tokio::test]
async fn later_interactive_work_cannot_adopt_an_unattended_assignment() {
    let f = Fixture::new().await;
    let root = begin(&f).await;
    let mut client = Client::attach(&f, &root).await;
    let coordination = &f.supervisor.coordination;
    let actor = AgentActor::Session {
        id: root.session_id,
        lease: root.lease(),
    };
    assert!(coordination.secret_spawner(actor).is_none());
    let child = child(&f, &root).await;
    let record = started_child(&f, &child).await;
    let parent = register(&f, &root, &mut client);
    let worker = coordination.register_work(&child, Some(&record), None, &Cancellation::new());
    assert!(!worker.service().available());
    let stale = coordination.secret_spawner(actor).unwrap();
    let _newer = replace(&f, &root, &parent);
    drop(parent);
    stale.record(&record);
    let rejected = coordination.register_work(&child, Some(&record), None, &Cancellation::new());
    assert!(!rejected.service().available());
}

#[tokio::test]
async fn a_changed_assignment_cannot_use_an_earlier_spawn() {
    let f = Fixture::new().await;
    let root = begin(&f).await;
    let mut client = Client::attach(&f, &root).await;
    let _parent = register(&f, &root, &mut client);
    let coordination = &f.supervisor.coordination;
    let child = child(&f, &root).await;
    let mut record = started_child(&f, &child).await;
    coordination
        .secret_spawner(AgentActor::Session {
            id: root.session_id,
            lease: root.lease(),
        })
        .unwrap()
        .record(&record);
    record.assignment_event += 1;
    let worker = coordination.register_work(&child, Some(&record), None, &Cancellation::new());
    assert!(!worker.service().available());
}

#[tokio::test]
async fn in_flight_check_requires_the_exact_claim_and_still_live_work() {
    let f = Fixture::new().await;
    let run = begin(&f).await;
    let mut client = Client::attach(&f, &run).await;
    let registration = register(&f, &run, &mut client);
    let (review, task) = present(
        &mut client,
        capture(&registration).await,
        start(&f, &run, request(None)).await,
    )
    .await;
    let snapshot = review.snapshot;
    let correlation = CommandId::new();
    let attachment = client.attachment;
    let check = |correlation| Exchange::Check {
        attachment,
        snapshot,
        correlation,
    };
    assert!(client.send(check(correlation)).await.is_none());
    client.claim(snapshot, correlation).await.unwrap();
    assert!(client.send(check(CommandId::new())).await.is_none());
    assert_eq!(
        client.send(check(correlation)).await,
        Some(Reply::Active {
            snapshot,
            correlation
        })
    );
    drop(registration);
    assert!(client.send(check(correlation)).await.is_none());
    assert_eq!(result(task).await, SecretResult::Claimed(Status::Uncertain));
}

#[tokio::test]
async fn stale_binding_cannot_attach_or_keep_the_renewed_root_reserved() {
    let f = Fixture::new().await;
    let run = begin(&f).await;
    let mut old = Client::attach(&f, &run).await;
    let registration = register(&f, &run, &mut old);
    let (review, task) = present(
        &mut old,
        capture(&registration).await,
        start(&f, &run, request(None)).await,
    )
    .await;
    let root = run.session_id;
    let expected_revision = f.journal.get_session(root).await.unwrap().metadata_revision;
    let (_primary, id) = pairing::primary(&f, &run, old.daemon, old.root).await;
    f.command(Command::RenameSession {
        session_id: root,
        expected_revision,
        name: "changed".into(),
    })
    .await;
    let mut other = pairing::connection();
    assert!(
        other
            .exchange(&old.mail, old.daemon, old.root, pairing::attach(&run, id))
            .await
            .is_none()
    );
    let mut new = Client::attach(&f, &run).await;
    assert_eq!(result(task).await, SecretResult::Withdrawn);
    assert!(old.claim(review.snapshot, CommandId::new()).await.is_none());
    drop(old);
    assert_eq!(new.poll().await, None);
}

#[tokio::test]
async fn a_transient_read_failure_invalidates_an_unchanged_file() {
    let f = Fixture::with(|paths, config| {
        config.agents_from_settings = true;
        crate::SettingsStore::open(&paths.config)
            .unwrap()
            .initialize(crate::Settings::default())
            .unwrap();
    })
    .await;
    let run = begin(&f).await;
    let mut client = Client::attach(&f, &run).await;
    let registration = register(&f, &run, &mut client);
    let (review, task) = present(
        &mut client,
        capture(&registration).await,
        start(&f, &run, request(None)).await,
    )
    .await;
    let config = f.directory.path().join("config");
    let moved = f.directory.path().join("moved");
    let store = f.supervisor.coordination.saved_settings.as_ref().unwrap();
    let key = store.file_key().unwrap();
    std::fs::rename(&config, &moved).unwrap();
    assert!(store.load_cached().is_err());
    std::fs::rename(&moved, &config).unwrap();
    assert_eq!(store.file_key(), Some(key));
    assert!(registration.service().available());
    assert!(
        client
            .claim(review.snapshot, CommandId::new())
            .await
            .is_none()
    );
    assert_eq!(result(task).await, SecretResult::Withdrawn);
    let _next = capture(&registration).await;
}

#[path = "tests_start.rs"]
mod start_tests;

#[path = "tests_observation.rs"]
mod observation;

#[tokio::test]
async fn child_captures_retire_with_the_exact_registration() {
    let f = Fixture::new().await;
    let run = begin(&f).await;
    let mut client = Client::attach(&f, &run).await;
    let parent = register(&f, &run, &mut client);
    let child = child(&f, &run).await;
    let worker = register_child(&f, &run, &child).await;
    let old = capture(&worker).await;
    let coordination = &f.supervisor.coordination;
    let filter = coordination.active_filter(run.session_id);
    let record = |work: &Registration, bytes: &[u8]| {
        let key = Reference::new(CommandId::new(), std::num::NonZeroU64::MIN);
        let mut state = coordination.reviews.lock().unwrap();
        let t = state.terminal(work.0.work.owner.unwrap()).unwrap();
        assert!(t.native.remember(&key));
        t.vault.insert_bytes(key.clone(), bytes).unwrap();
        t.grants.insert(
            key.label().to_owned(),
            direct::Creator::from(work.0.work.as_ref()),
        );
        key
    };
    let root = record(&parent, b"parent-only");
    let first = record(&worker, b"old-one");
    let second = record(&worker, b"old-two");
    let (epoch, entries) = filter.revision().unwrap();
    assert_eq!(entries, 3);

    // A replacement can have the same run, branch and assignment.
    let replacement = register_child(&f, &run, &child).await;
    assert_eq!(filter.revision(), Some((epoch + 2, 1)));
    let key = record(&replacement, b"replacement");
    drop(worker);
    assert_eq!(filter.revision(), Some((epoch + 2, 2)));
    assert_ne!(filter.redact("replacement"), "replacement");
    {
        let mut state = coordination.reviews.lock().unwrap();
        // A late capture cannot publish after the registration is gone.
        assert!(state.direct_terminal(&old).is_none());
        let t = state.terminal(old.owner).unwrap();
        assert!(t.grants.contains_key(root.label()));
        assert!(t.grants.contains_key(key.label()));
        for expired in [first, second] {
            assert!(!t.grants.contains_key(expired.label()));
            assert!(!t.native.remember(&expired));
        }
    }
    drop(replacement);
    assert_eq!(filter.revision(), Some((epoch + 3, 1)));

    // Losing the parent ends the child's eligibility immediately. The
    // terminal keeps the root value available for its following turn.
    let last = register_child(&f, &run, &child).await;
    record(&last, b"last");
    drop(parent);
    assert!(!last.service().available());
    assert_eq!(filter.revision(), Some((epoch + 4, 1)));
    assert_ne!(filter.redact("parent-only"), "parent-only");
    drop(last);
    assert_eq!(filter.revision(), Some((epoch + 4, 1)));
}

#[tokio::test]
async fn active_filters_follow_the_exact_attachment_and_die_with_it() {
    let f = Fixture::new().await;
    let run = begin(&f).await;
    let mut client = Client::attach(&f, &run).await;
    let coordination = &f.supervisor.coordination;
    let root = run.session_id;
    let filter = coordination.active_filter(root);
    let other = coordination.active_filter(SessionId::new());
    let key = Reference::new(CommandId::new(), std::num::NonZeroU64::MIN);
    let enroll = |key: Reference| {
        let state = coordination.reviews.lock().unwrap();
        let terminal = state.terminals.get(&root).unwrap();
        terminal.vault.insert_bytes(key, b"sample-echo").unwrap();
    };
    let input = client.mail.input_filter(Some(root)).await.unwrap();
    assert!(filter.is_empty());
    assert!(client.mail.input_filter(None).await.unwrap().is_empty());
    enroll(key.clone());
    assert_eq!(input.redact("sample-echo"), "<redacted>");
    assert!(client.mail.input_filter(None).await.is_err());
    assert_eq!(filter.redact("sample-echo"), "<redacted>");
    assert!(other.is_empty());
    client.connection.reset();
    assert!(filter.is_empty());
    assert!(input.is_empty());
    assert!(client.mail.input_filter(None).await.unwrap().is_empty());
    let _next = Client::attach(&f, &run).await;
    enroll(key);
    assert!(filter.is_empty());
    assert!(!coordination.active_filter(root).is_empty());
}

#[tokio::test]
async fn protection_is_private_to_the_attached_chat_and_cannot_replace_an_id() {
    use quip_secrets::active::{MAX_BYTES, ProtectedBytes};
    let f = Fixture::new().await;
    let run = begin(&f).await;
    let mut client = Client::attach(&f, &run).await;
    let filter = client
        .mail
        .input_filter(Some(run.session_id))
        .await
        .unwrap();
    let reference = Reference::new(CommandId::new(), std::num::NonZeroU64::MIN);
    let attachment = client.attachment;
    let request = |attachment, length| Exchange::Protect {
        attachment,
        reference: reference.clone(),
        length,
    };
    let sample = b"path/example\nfixture";
    let length = sample.len() as u32;
    for malformed in [
        request(CommandId::new(), length),
        request(attachment, 0),
        request(attachment, MAX_BYTES as u32 + 1),
    ] {
        assert!(client.send(malformed).await.is_none());
    }
    assert_eq!(
        client.send(request(attachment, length)).await,
        Some(Reply::Receive {
            attachment,
            reference: reference.clone(),
            length
        })
    );
    assert!(filter.is_empty());
    let value = || ProtectedBytes::new(sample.to_vec());
    assert!(
        client
            .connection
            .protect(CommandId::new(), reference.clone(), value())
            .await
            .is_none()
    );
    client
        .connection
        .protect(attachment, reference.clone(), value())
        .await
        .unwrap();
    assert!(
        client
            .connection
            .protect(
                attachment,
                reference.clone(),
                ProtectedBytes::new(b"different".to_vec())
            )
            .await
            .is_none()
    );
    assert_eq!(
        filter.redact("say path/example\nfixture, different"),
        "say <redacted>, different"
    );
    assert_eq!(filter.redact(reference.label()), reference.label());
    client.connection.reset();
    assert!(filter.is_empty());
    assert!(
        client
            .connection
            .protect(attachment, reference, value())
            .await
            .is_none()
    );
}
