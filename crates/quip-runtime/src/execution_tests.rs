use super::*;
use crate::{StateGuard, journal::Job};
use quip_store::Store;
use std::{
    ffi::OsString,
    sync::atomic::{AtomicUsize, Ordering},
    time::Duration,
};
use tokio::{sync::OwnedSemaphorePermit, task::JoinHandle, time::timeout};

struct Worker(JoinHandle<()>);

impl Drop for Worker {
    fn drop(&mut self) {
        self.0.abort();
    }
}

struct Fixture {
    supervisor: Supervisor,
    journal: JournalHandle,
    drop_job_after: Arc<AtomicUsize>,
    completed_jobs: Arc<AtomicUsize>,
    _worker: Worker,
    // Even a regression that accidentally starts an executor cannot contact a model.
    _model_admission: OwnedSemaphorePermit,
    directory: tempfile::TempDir,
}

impl Fixture {
    async fn new() -> Self {
        let directory = tempfile::tempdir().unwrap();
        let paths = RuntimePaths::new(
            directory.path().join("state"),
            directory.path().join("config"),
        )
        .unwrap();
        drop(StateGuard::acquire(&paths).unwrap());
        let (sender, mut receiver) = mpsc::channel::<Job>(64);
        let journal = JournalHandle(sender, None);
        let drop_job_after = Arc::new(AtomicUsize::new(0));
        let discard = drop_job_after.clone();
        let completed_jobs = Arc::new(AtomicUsize::new(0));
        let completed = completed_jobs.clone();
        let mut store = Store::in_memory().unwrap();
        let worker = tokio::spawn(async move {
            while let Some(job) = receiver.recv().await {
                let drop_job = loop {
                    let remaining = discard.load(Ordering::SeqCst);
                    if remaining == 0 {
                        break false;
                    }
                    if discard
                        .compare_exchange(
                            remaining,
                            remaining - 1,
                            Ordering::SeqCst,
                            Ordering::SeqCst,
                        )
                        .is_ok()
                    {
                        break remaining == 1;
                    }
                };
                if drop_job {
                    // Lose this command before application, then continue serving
                    // reads so finalization can inspect the authoritative epoch.
                    drop(job);
                } else {
                    completed.fetch_add(1, Ordering::SeqCst);
                    job(&mut store);
                }
            }
        });
        let config = ExecutionConfig::qwen(
            "http://127.0.0.1:9/v1/chat/completions",
            "supervisor-test",
            std::env::current_exe().unwrap(),
            8192,
            1024,
        )
        .unwrap();
        let supervisor = Supervisor::new(config, &paths, journal.clone(), None).unwrap();
        let model_admission = supervisor.admission.clone().acquire_owned().await.unwrap();
        Self {
            supervisor,
            journal,
            drop_job_after,
            completed_jobs,
            _worker: Worker(worker),
            _model_admission: model_admission,
            directory,
        }
    }

    async fn command(&self, command: Command) -> CommandResult {
        self.journal
            .execute_with_disposition(CommandRequest::new(command))
            .await
            .unwrap()
            .outcome
            .result
    }

    async fn begin(&self) -> Run {
        let environment = self
            .supervisor
            .environments
            .save([(OsString::from("SHELL"), OsString::from("/bin/sh"))])
            .unwrap();
        let CommandResult::Session(session) = self
            .command(Command::CreateSession {
                id: SessionId::new(),
                branch_id: BranchId::new(),
                parent_id: None,
                cwd: self.directory.path().to_str().unwrap().into(),
                name: "supervisor test".into(),
                environment: Some(environment),
            })
            .await
        else {
            panic!("create_session did not return a session");
        };
        let CommandResult::Run(run) = self
            .command(Command::BeginRun {
                id: RunId::new(),
                session_id: session.id,
                branch_id: session.active_branch,
            })
            .await
        else {
            panic!("begin_run did not return a run");
        };
        run
    }

    async fn pause(&self, lease: RunLease) -> Run {
        let CommandResult::Run(run) = self
            .command(Command::SetRunState {
                lease,
                state: RunState::Paused,
                reason: Some("test pause".into()),
            })
            .await
        else {
            panic!("set_run_state did not return a run");
        };
        run
    }

    fn install_waiting_actor(&mut self, run: &Run) {
        let lease = run.lease();
        let cancellation = Cancellation::new();
        let token = cancellation.clone();
        let journal = self.journal.clone();
        let task = self.supervisor.tasks.spawn(async move {
            token.cancelled().await;
            journal
                .execute_with_disposition(CommandRequest::new(Command::SetRunState {
                    lease,
                    state: RunState::Paused,
                    reason: Some("test cleanup".into()),
                }))
                .await
                .unwrap();
            (lease, Ok(()))
        });
        self.supervisor.active.insert(
            lease.run_id,
            ActiveRun {
                ephemeral: None,
                goal: None,
                session_id: run.session_id,
                directory: PathBuf::new(),
                shared_writer: false,
                answering: false,
                coordinated_turn: false,
                lease,
                generation_stop: cancellation.child_token(),
                cancellation,
                task: task.id(),
            },
        );
    }

    async fn stop(&mut self) {
        for active in self.supervisor.active.values() {
            active.cancellation.cancel();
        }
        while let Some(completion) = self.supervisor.next_completion().await {
            self.supervisor.finished(completion).await.unwrap();
        }
    }
}

#[tokio::test]
async fn resume_waits_for_the_previous_actor_to_return_and_be_reaped() {
    timeout(Duration::from_secs(10), async {
        let mut fixture = Fixture::new().await;
        let run = fixture.begin().await;
        let lease = run.lease();
        let (paused_tx, paused_rx) = oneshot::channel();
        let (release_tx, release_rx) = oneshot::channel();
        let journal = fixture.journal.clone();
        let task = fixture.supervisor.tasks.spawn(async move {
            let outcome = journal
                .execute_with_disposition(CommandRequest::new(Command::SetRunState {
                    lease,
                    state: RunState::Paused,
                    reason: Some("paused before actor return".into()),
                }))
                .await
                .unwrap();
            let CommandResult::Run(paused) = outcome.outcome.result else {
                panic!("pause did not return a run");
            };
            paused_tx.send(paused).unwrap();
            release_rx.await.unwrap();
            (lease, Ok(()))
        });
        fixture.supervisor.active.insert(
            run.id,
            ActiveRun {
                ephemeral: None,
                goal: None,
                session_id: run.session_id,
                directory: PathBuf::new(),
                shared_writer: false,
                answering: false,
                coordinated_turn: false,
                lease,
                cancellation: Cancellation::new(),
                generation_stop: Cancellation::new(),
                task: task.id(),
            },
        );

        let paused = paused_rx.await.unwrap();
        let request = CommandRequest::new(Command::ResumeRun {
            run_id: run.id,
            expected_epoch: paused.epoch,
        });
        let error = fixture
            .supervisor
            .start(request.clone(), true, None)
            .await
            .unwrap_err();
        assert_eq!(error.code, ErrorCode::Busy);
        assert_eq!(fixture.supervisor.active[&run.id].lease, lease);
        assert_eq!(fixture.journal.get_run(run.id).await.unwrap(), paused);
        let lookup = request.clone();
        assert!(
            fixture
                .journal
                .call(move |store| store.replay_command(&lookup))
                .await
                .unwrap()
                .is_none(),
            "a rejected resume must not consume its durable command ID"
        );

        release_tx.send(()).unwrap();
        let completion = fixture.supervisor.next_completion().await.unwrap();
        fixture.supervisor.finished(completion).await.unwrap();
        assert!(!fixture.supervisor.active.contains_key(&run.id));

        let ServerResult::Command(receipt) =
            fixture.supervisor.start(request, true, None).await.unwrap()
        else {
            panic!("resume did not return its receipt");
        };
        let CommandResult::Run(resumed) = receipt.result else {
            panic!("resume receipt did not contain a run");
        };
        assert!(resumed.epoch > paused.epoch);
        assert_eq!(fixture.supervisor.active[&run.id].lease, resumed.lease());
        fixture.stop().await;
    })
    .await
    .expect("resume/reap ownership regression must not hang");
}

#[tokio::test]
async fn stale_success_and_failure_cannot_retire_or_fence_a_new_epoch() {
    timeout(Duration::from_secs(10), async {
        let mut fixture = Fixture::new().await;
        let original = fixture.begin().await;
        let paused = fixture.pause(original.lease()).await;
        let CommandResult::Run(resumed) = fixture
            .command(Command::ResumeRun {
                run_id: original.id,
                expected_epoch: paused.epoch,
            })
            .await
        else {
            panic!("resume did not return a run");
        };
        fixture.install_waiting_actor(&resumed);
        let before = fixture
            .journal
            .call(|store| store.last_event_sequence())
            .await
            .unwrap();

        for result in [Ok(()), Err("obsolete actor failed".into())] {
            fixture
                .supervisor
                .finished(TaskCompletion::Turn(Ok((original.lease(), result))))
                .await
                .unwrap();
            let active = &fixture.supervisor.active[&original.id];
            assert_eq!(active.lease, resumed.lease());
            assert!(!active.cancellation.is_cancelled());
            assert_eq!(fixture.journal.get_run(original.id).await.unwrap(), resumed);
            assert_eq!(
                fixture
                    .journal
                    .call(|store| store.last_event_sequence())
                    .await
                    .unwrap(),
                before,
                "stale completion must not emit a fence for the current actor"
            );
        }
        fixture.stop().await;
    })
    .await
    .expect("stale-completion regression must not hang");
}

#[tokio::test]
async fn failed_fallback_write_retains_ownership_until_a_fence_is_persisted() {
    timeout(Duration::from_secs(10), async {
        let mut fixture = Fixture::new().await;
        let run = fixture.begin().await;
        let lease = run.lease();
        let task = fixture
            .supervisor
            .tasks
            .spawn(async move { (lease, Err("synthetic actor failure".into())) });
        fixture.supervisor.active.insert(
            run.id,
            ActiveRun {
                ephemeral: None,
                goal: None,
                session_id: run.session_id,
                directory: PathBuf::new(),
                shared_writer: false,
                answering: false,
                coordinated_turn: false,
                lease,
                cancellation: Cancellation::new(),
                generation_stop: Cancellation::new(),
                task: task.id(),
            },
        );
        let completion = fixture.supervisor.next_completion().await.unwrap();
        let completed_before = fixture.completed_jobs.load(Ordering::SeqCst);
        // Finalization reads the current pause intent, attempts its fence, and
        // rereads the epoch after a failed write. Drop only that middle job.
        fixture.drop_job_after.store(2, Ordering::SeqCst);

        assert!(fixture.supervisor.finished(completion).await.is_err());
        assert_eq!(fixture.drop_job_after.load(Ordering::SeqCst), 0);
        assert_eq!(
            fixture.completed_jobs.load(Ordering::SeqCst) - completed_before,
            2,
            "both authoritative reads must succeed around the lost fence write"
        );
        assert_eq!(fixture.supervisor.active[&run.id].lease, lease);
        assert_eq!(fixture.journal.get_run(run.id).await.unwrap(), run);

        fixture
            .supervisor
            .finished(TaskCompletion::Turn(Ok((
                lease,
                Err("retry durable actor fence".into()),
            ))))
            .await
            .unwrap();
        assert!(!fixture.supervisor.active.contains_key(&run.id));
        let persisted = fixture.journal.get_run(run.id).await.unwrap();
        assert_eq!(persisted.state, RunState::Interrupted);
        assert!(persisted.epoch > lease.epoch);
    })
    .await
    .expect("failed-finalization regression must not hang");
}

#[tokio::test]
async fn forced_stop_persists_every_pause_before_signalling_any_executor() {
    use crate::lifecycle::{Lifecycle, LifecycleControl};
    let mut fixture = Fixture::new().await;
    let first = fixture.begin().await;
    let second = fixture.begin().await;
    let ids = [first.id, second.id];
    for run in [&first, &second] {
        let lease = run.lease();
        let cancellation = Cancellation::new();
        let token = cancellation.clone();
        let journal = fixture.journal.clone();
        let task = fixture.supervisor.tasks.spawn(async move {
            token.cancelled().await;
            for id in ids {
                let current = journal.get_run(id).await.unwrap();
                assert!(
                    current.pause_requested,
                    "every intent must precede cancellation"
                );
                assert_eq!(current.pause_reason.as_deref(), Some("user_requested_stop"));
            }
            journal
                .execute_with_disposition(CommandRequest::new(Command::SetRunState {
                    lease,
                    state: RunState::Paused,
                    reason: Some("executor cleanup".into()),
                }))
                .await
                .unwrap();
            (lease, Ok(()))
        });
        fixture.supervisor.active.insert(
            lease.run_id,
            ActiveRun {
                ephemeral: None,
                goal: None,
                session_id: run.session_id,
                directory: PathBuf::new(),
                shared_writer: false,
                answering: false,
                coordinated_turn: false,
                lease,
                generation_stop: cancellation.child_token(),
                cancellation,
                task: task.id(),
            },
        );
    }
    let mut lifecycle = Lifecycle::new(DaemonIdentity {
        instance_id: CommandId::new(),
        pid: std::process::id(),
        state_dir: fixture.directory.path().join("state"),
        config_dir: fixture.directory.path().join("config"),
        executable: std::env::current_exe().unwrap(),
        service_id: None,
    });
    let ticket = ShutdownTicket::new(&lifecycle.status(), true);
    let pending = lifecycle.admission.enter().unwrap();
    let (reply, response) = oneshot::channel();
    let (_written, write_complete) = oneshot::channel();
    lifecycle
        .handle(
            LifecycleControl {
                command: LifecycleCommand::Prepare { ticket },
                reply,
                written: write_complete,
            },
            &fixture.journal,
            Some(&fixture.supervisor),
            None,
        )
        .await;
    assert!(matches!(
        response.await.unwrap().unwrap(),
        ServerResult::Lifecycle(_)
    ));
    lifecycle
        .advance(&fixture.journal, Some(&fixture.supervisor))
        .await;
    for active in fixture.supervisor.active.values() {
        assert!(!active.cancellation.is_cancelled());
        assert!(
            !fixture
                .journal
                .get_run(active.lease.run_id)
                .await
                .unwrap()
                .pause_requested
        );
    }
    drop(pending);
    lifecycle
        .advance(&fixture.journal, Some(&fixture.supervisor))
        .await;
    assert_eq!(
        lifecycle.status().operation.unwrap().phase,
        ShutdownPhase::Draining
    );
    while let Some(completion) = fixture.supervisor.next_completion().await {
        fixture.supervisor.finished(completion).await.unwrap();
    }
    lifecycle
        .advance(&fixture.journal, Some(&fixture.supervisor))
        .await;
    assert_eq!(
        lifecycle.status().operation.unwrap().phase,
        ShutdownPhase::Prepared
    );
    for id in ids {
        let run = fixture.journal.get_run(id).await.unwrap();
        assert_eq!(run.state, RunState::Paused);
        assert_eq!(run.reason.as_deref(), Some("user_requested_stop"));
    }
}

#[tokio::test]
async fn forced_stop_storage_failure_keeps_admission_closed_without_cancelling() {
    use crate::lifecycle::{Lifecycle, LifecycleControl};
    let mut fixture = Fixture::new().await;
    let run = fixture.begin().await;
    fixture.install_waiting_actor(&run);
    let mut lifecycle = Lifecycle::new(DaemonIdentity {
        instance_id: CommandId::new(),
        pid: std::process::id(),
        state_dir: fixture.directory.path().join("state"),
        config_dir: fixture.directory.path().join("config"),
        executable: std::env::current_exe().unwrap(),
        service_id: None,
    });
    let ticket = ShutdownTicket::new(&lifecycle.status(), true);
    let (reply, response) = oneshot::channel();
    let (_written, write_complete) = oneshot::channel();
    lifecycle
        .handle(
            LifecycleControl {
                command: LifecycleCommand::Prepare { ticket },
                reply,
                written: write_complete,
            },
            &fixture.journal,
            Some(&fixture.supervisor),
            None,
        )
        .await;
    response.await.unwrap().unwrap();
    fixture.drop_job_after.store(1, Ordering::SeqCst);
    lifecycle
        .advance(&fixture.journal, Some(&fixture.supervisor))
        .await;
    assert_eq!(
        lifecycle.status().operation.unwrap().phase,
        ShutdownPhase::Failed
    );
    assert!(!lifecycle.admission.is_open());
    assert!(
        !fixture.supervisor.active[&run.id]
            .cancellation
            .is_cancelled()
    );
    assert!(
        !fixture
            .journal
            .get_run(run.id)
            .await
            .unwrap()
            .pause_requested
    );
    fixture.stop().await;
}

#[test]
fn image_token_estimates_follow_the_backend_quip_manages() {
    let endpoint = || EndpointConfig::new("http://127.0.0.1:9/v1/chat/completions").unwrap();
    let helper = std::env::current_exe().unwrap();
    let images = |config: ExecutionConfig| config.provider.profile().image_tokens;
    assert_eq!(
        images(
            ExecutionConfig::qwen_with_endpoint(
                endpoint(),
                "external",
                helper.clone(),
                32_768,
                4_096
            )
            .unwrap()
        ),
        ImageTokenProfile::Qwen4Conservative,
        "an external endpoint may skip oMLX's 2048-pixel downscale"
    );
    assert_eq!(
        images(
            ExecutionConfig::omlx_with_endpoint(
                endpoint(),
                "managed",
                helper.clone(),
                32_768,
                4_096
            )
            .unwrap()
        ),
        ImageTokenProfile::Qwen4Omlx
    );
    assert_eq!(
        images(
            ExecutionConfig::llama_with_endpoint(endpoint(), "managed", helper, 32_768, 4_096)
                .unwrap()
        ),
        ImageTokenProfile::Qwen4LlamaCpp
    );
}

/// A child the user spawned for `run`'s session, for coordination tests.
async fn coordinated_child(fixture: &Fixture, run: &Run) -> AgentId {
    let parent = run.session_id;
    let blobs = fixture.supervisor.blobs.clone();
    let execution = fixture
        .journal
        .call(move |store| {
            store.execute_agent(
                &AgentRequest {
                    id: CommandId::new(),
                    command: AgentCommand::Spawn(Box::new(SpawnAgent {
                        id: SessionId::new(),
                        parent_id: parent,
                        branch_id: BranchId::new(),
                        parent_goal: None,
                        name: "Reader".into(),
                        objective: "Read the fixture.".into(),
                        model: None,
                        permissions: AgentPermissions {
                            files: AgentFileAccess::Read,
                            shell: false,
                            browser: false,
                            spawn: false,
                        },
                        workspace: AgentWorkspace::Research,
                    })),
                },
                quip_store::AgentActor::User,
                &quip_store::AgentPolicy::new("supervisor-test".into()),
                &blobs,
                crate::now_ms(),
            )
        })
        .await
        .unwrap();
    let AgentCommandResult::Agent(child) = execution.outcome.result else {
        panic!("expected an agent receipt");
    };
    child.id
}

/// Start an `agent_wait` invocation as the executor journals it.
async fn started_wait(fixture: &Fixture, lease: RunLease, wait: AgentWait) -> ToolInvocationId {
    let id = ToolInvocationId::new();
    fixture
        .command(Command::PrepareTool {
            lease,
            id,
            call_id: id.to_string(),
            name: "agent_wait".into(),
            arguments: serde_json::to_value(wait).unwrap(),
            effect: EffectKind::Mutating,
        })
        .await;
    fixture.command(Command::StartTool { lease, id }).await;
    id
}

/// Every coordination call the store refuses reaches the model as a refusal.
/// Only a worktree spawn and Git workspace changes may report an unknown
/// outcome, and those are not exercised here. agent_list reads only its own
/// children, which model input cannot make the store refuse.
#[tokio::test]
async fn refused_coordination_calls_are_refusals_not_unknown_outcomes() {
    use quip_agent::executor::{
        AgentFollowUpArgs, AgentInterruptArgs, AgentTargetArgs, CoordinatedCall,
    };
    timeout(Duration::from_secs(10), async {
        let mut fixture = Fixture::new().await;
        let run = fixture.begin().await;
        let lease = run.lease();
        let session = fixture.journal.get_session(run.session_id).await.unwrap();
        let prepared = fixture.supervisor.prepare_execution(session).unwrap();
        let tools = fixture
            .supervisor
            .agent_tools(run.session_id, &prepared.tool_context);
        let stranger = SessionId::new();
        let unknown_child = AgentWait::Child {
            agent_id: stranger,
            timeout_seconds: None,
        };
        let unknown_question = AgentWait::Answer {
            correlation_id: MailId::new(),
            timeout_seconds: None,
        };
        let calls = vec![
            (
                "send",
                ToolInvocationId::new(),
                CoordinatedCall::Send(AgentSendArgs {
                    recipient: Some(stranger),
                    kind: MailKind::Update,
                    body: "Hello.".into(),
                    reply_to: None,
                    attachments: Vec::new(),
                }),
            ),
            (
                "follow-up",
                ToolInvocationId::new(),
                CoordinatedCall::FollowUp(AgentFollowUpArgs {
                    agent_id: stranger,
                    objective: Some("Read it again.".into()),
                }),
            ),
            (
                "interrupt",
                ToolInvocationId::new(),
                CoordinatedCall::Interrupt(AgentInterruptArgs {
                    agent_id: stranger,
                    reason: Some("Wait for the schema.".into()),
                }),
            ),
            (
                "result",
                ToolInvocationId::new(),
                CoordinatedCall::Result(AgentTargetArgs { agent_id: stranger }),
            ),
            (
                "child wait",
                started_wait(&fixture, lease, unknown_child).await,
                CoordinatedCall::Wait(unknown_child),
            ),
            (
                "answer wait",
                started_wait(&fixture, lease, unknown_question).await,
                CoordinatedCall::Wait(unknown_question),
            ),
            (
                "research spawn",
                ToolInvocationId::new(),
                CoordinatedCall::Spawn(AgentSpawnArgs {
                    name: None,
                    objective: String::new(),
                    model: None,
                    workspace: Some(AgentWorkspaceChoice::Research),
                    permissions: None,
                }),
            ),
        ];
        let live = Cancellation::new();
        for (name, invocation, call) in calls {
            match tools.call(lease, invocation, call, &live).await {
                Err(ToolError::Refused(text)) => {
                    assert!(text.starts_with("Not "), "{name}: {text}");
                }
                Err(error) => panic!("{name} was not refused: {error:?}"),
                Ok(_) => panic!("{name} succeeded"),
            }
        }
        fixture.stop().await;
    })
    .await
    .expect("coordination refusals must not hang");
}

/// Reading and pausing share one check that the target is a direct child, so
/// its refusal must suit both.
#[tokio::test]
async fn reading_or_pausing_an_agent_that_is_not_a_direct_child_is_refused() {
    use quip_agent::executor::{AgentInterruptArgs, AgentTargetArgs, CoordinatedCall};
    timeout(Duration::from_secs(10), async {
        let mut fixture = Fixture::new().await;
        let run = fixture.begin().await;
        let child = coordinated_child(&fixture, &run).await;
        let session = fixture.journal.get_session(run.session_id).await.unwrap();
        let prepared = fixture.supervisor.prepare_execution(session).unwrap();
        // The child asks about itself: its parent is the root, not the child.
        let tools = fixture
            .supervisor
            .agent_tools(child, &prepared.tool_context);
        let live = Cancellation::new();
        for (verb, call) in [
            (
                "Not read",
                CoordinatedCall::Result(AgentTargetArgs { agent_id: child }),
            ),
            (
                "Not paused",
                CoordinatedCall::Interrupt(AgentInterruptArgs {
                    agent_id: child,
                    reason: None,
                }),
            ),
        ] {
            let Err(ToolError::Refused(text)) = tools
                .call(run.lease(), ToolInvocationId::new(), call, &live)
                .await
            else {
                panic!("{verb}: expected a refusal");
            };
            assert_eq!(
                text,
                format!(
                    "{verb}: agent {child} is not your direct child; \
                     you can only act on agents you started. Nothing was changed."
                )
            );
        }
        let record = fixture
            .journal
            .call(move |store| store.get_agent(child))
            .await
            .unwrap();
        assert_ne!(record.state, AgentState::Paused);
        fixture.stop().await;
    })
    .await
    .expect("direct-child refusals must not hang");
}

/// A child learns that mail arrives by itself and how to report.
#[tokio::test]
async fn child_instruction_says_mail_arrives_by_itself() {
    timeout(Duration::from_secs(10), async {
        let mut fixture = Fixture::new().await;
        let run = fixture.begin().await;
        let child = coordinated_child(&fixture, &run).await;
        let record = fixture
            .journal
            .call(move |store| store.get_agent(child))
            .await
            .unwrap();
        assert!(agents::child_instruction(&record).contains(
            "Messages from your parent arrive automatically; do not poll. When you need an answer, send a question; you do not need agent_wait. If you end your turn with an unanswered question, Quip keeps you waiting and wakes you with the answer. Do not send acknowledgement-only messages. Report your result with agent_send kind result, or in your final message."
        ));
        fixture.stop().await;
    })
    .await
    .expect("the instruction must not hang");
}

/// agent_mail_read returns whole messages the session sent or received and
/// refuses any other, through the daemon's own handler.
#[tokio::test]
async fn agent_mail_read_returns_whole_messages_the_session_may_read() {
    use quip_agent::executor::{AgentMailReadArgs, CoordinatedCall};
    timeout(Duration::from_secs(10), async {
        let mut fixture = Fixture::new().await;
        let run = fixture.begin().await;
        let lease = run.lease();
        let child = coordinated_child(&fixture, &run).await;
        let session = fixture.journal.get_session(run.session_id).await.unwrap();
        let prepared = fixture.supervisor.prepare_execution(session).unwrap();
        let tools = fixture
            .supervisor
            .agent_tools(run.session_id, &prepared.tool_context);
        let live = Cancellation::new();
        let body = format!("{}The end of the objective.", "Use fixture A. ".repeat(300));
        let invocation = ToolInvocationId::new();
        tools
            .call(
                lease,
                invocation,
                CoordinatedCall::Send(AgentSendArgs {
                    recipient: Some(child),
                    kind: MailKind::Update,
                    body: body.clone(),
                    reply_to: None,
                    attachments: Vec::new(),
                }),
                &live,
            )
            .await
            .unwrap();
        let sent = MailId(invocation.0);
        let read = tools
            .call(
                lease,
                ToolInvocationId::new(),
                CoordinatedCall::MailRead(AgentMailReadArgs { mail: vec![sent] }),
                &live,
            )
            .await
            .unwrap();
        let text = read
            .result
            .content
            .iter()
            .filter_map(|block| match block {
                ContentBlock::Text { text } => Some(text.as_str()),
                _ => None,
            })
            .collect::<String>();
        assert!(text.contains(&format!(
            "update {sent} from you to {child}, sent by an agent"
        )));
        assert!(text.contains("The end of the objective."));
        assert_eq!(read.result.structured_content["mail"][0], sent.to_string());
        let stranger = MailId::new();
        match tools
            .call(
                lease,
                ToolInvocationId::new(),
                CoordinatedCall::MailRead(AgentMailReadArgs {
                    mail: vec![sent, stranger],
                }),
                &live,
            )
            .await
        {
            Err(ToolError::Refused(text)) => assert_eq!(
                text,
                format!(
                    "Not read: {} is not a message you sent or received. Nothing was read.",
                    &stranger.to_string()[..8]
                )
            ),
            other => panic!("expected a refusal, got {other:?}"),
        }
        fixture.stop().await;
    })
    .await
    .expect("reading mail must not hang");
}

/// A call that a stopped turn has not run yet is refused as not run, whether
/// the turn stopped before dispatch or while a spawn waited for its turn.
#[tokio::test]
async fn coordination_calls_stopped_before_they_run_are_not_run() {
    use quip_agent::executor::{CoordinatedCall, NOT_RUN};
    timeout(Duration::from_secs(10), async {
        let mut fixture = Fixture::new().await;
        let run = fixture.begin().await;
        let lease = run.lease();
        let child = coordinated_child(&fixture, &run).await;
        let session = fixture.journal.get_session(run.session_id).await.unwrap();
        let prepared = fixture.supervisor.prepare_execution(session).unwrap();
        let tools = fixture
            .supervisor
            .agent_tools(run.session_id, &prepared.tool_context);

        let stopped = Cancellation::new();
        stopped.cancel();
        let send = CoordinatedCall::Send(AgentSendArgs {
            recipient: Some(child),
            kind: MailKind::Update,
            body: "Use fixture A.".into(),
            reply_to: None,
            attachments: Vec::new(),
        });
        match tools
            .call(lease, ToolInvocationId::new(), send, &stopped)
            .await
        {
            Err(ToolError::Refused(text)) => assert_eq!(text, NOT_RUN),
            other => panic!("expected a not-run refusal, got {other:?}"),
        }
        let accepted = fixture
            .journal
            .call(move |store| store.mailbox_cursor(child))
            .await
            .unwrap()
            .accepted;
        assert_eq!(accepted, 0);

        // Another spawn holds the lock; this one stops while it waits.
        let held = fixture.supervisor.coordination.hold_spawn_lock().await;
        let stopping = Cancellation::new();
        let spawn = CoordinatedCall::Spawn(AgentSpawnArgs {
            name: None,
            objective: "Read the other fixture.".into(),
            model: None,
            workspace: Some(AgentWorkspaceChoice::Research),
            permissions: None,
        });
        let call = tools.call(lease, ToolInvocationId::new(), spawn, &stopping);
        tokio::pin!(call);
        assert!(
            timeout(Duration::from_millis(50), &mut call).await.is_err(),
            "the spawn must wait for the lock"
        );
        stopping.cancel();
        match call.await {
            Err(ToolError::Refused(text)) => assert_eq!(text, NOT_RUN),
            other => panic!("expected a not-run refusal, got {other:?}"),
        }
        drop(held);
        let parent = run.session_id;
        let children = fixture
            .journal
            .call(move |store| store.list_agents(parent, None, 10))
            .await
            .unwrap();
        assert_eq!(children.len(), 1);
        fixture.stop().await;
    })
    .await
    .expect("stopped coordination calls must not hang");
}
