use super::*;
use crate::execution::tests::Fixture;
use std::{collections::HashSet, ffi::OsString, time::Duration};
use tokio::time::timeout;

/// A chat whose directory is `name` under the fixture, with a goal that
/// blocked on that directory going missing.
async fn blocked_goal(fixture: &mut Fixture, name: &str) -> (std::path::PathBuf, GoalView) {
    let directory = fixture.directory.path().join(name);
    std::fs::create_dir(&directory).unwrap();
    let environment = fixture
        .supervisor
        .environments
        .save([(OsString::from("SHELL"), OsString::from("/bin/sh"))])
        .unwrap();
    let CommandResult::Session(session) = fixture
        .command(Command::CreateSession {
            id: SessionId::new(),
            branch_id: BranchId::new(),
            parent_id: None,
            cwd: directory.to_str().unwrap().into(),
            name: "binding recheck".into(),
            environment: Some(environment),
            tools: None,
        })
        .await
    else {
        panic!("expected a chat");
    };
    std::fs::remove_dir(&directory).unwrap();
    let creation = CommandId::new();
    fixture
        .supervisor
        .control_goal(GoalRequest {
            id: creation,
            session_id: session.id,
            command: GoalUserCommand::Create {
                spec: GoalSpec {
                    objective: "Check the directory.".into(),
                    criteria: vec!["Name every file.".into()],
                },
            },
        })
        .await
        .unwrap();
    fixture.supervisor.schedule_goals().await.unwrap();
    let view = goal(fixture, session.id).await;
    assert_eq!(view.record.checkpoint.status, GoalStatusKind::Blocked);
    assert!(view.reason.as_ref().unwrap().contains("DependencyId(2)"));
    assert_eq!(view.record.id, GoalId(creation.0));
    (directory, view)
}

async fn goal(fixture: &Fixture, session: SessionId) -> GoalView {
    let blobs = fixture.supervisor.blobs.clone();
    fixture
        .journal
        .call(move |store| super::goals::get_goal(store, &blobs, session, None))
        .await
        .unwrap()
        .unwrap()
}

#[tokio::test]
async fn a_goal_blocked_on_its_directory_runs_again_once_a_later_check_finds_it() {
    timeout(Duration::from_secs(10), async {
        let mut fixture = Fixture::new().await;
        let (directory, blocked) = blocked_goal(&mut fixture, "mounted").await;
        let session = blocked.record.session_id;
        // The block arms a check in 30 seconds, which the goal scheduler
        // wakes for.
        let due = fixture.supervisor.binding_recheck_at.unwrap();
        let now = crate::now_ms();
        assert!(due > now && due <= now + BINDING_RECHECK_MS, "{due} {now}");
        assert_eq!(fixture.supervisor.goal_deadline(), Some(due));

        // While the directory is still missing, the check writes nothing and
        // looks again later.
        fixture.supervisor.binding_recheck_at = Some(crate::now_ms());
        fixture.supervisor.schedule_goals().await.unwrap();
        assert_eq!(goal(&fixture, session).await.record, blocked.record);
        let again = fixture.supervisor.binding_recheck_at.unwrap();
        assert!(again > crate::now_ms());

        // Once it is back, as on a remounted volume, the goal is ready again
        // without the user, and no check stays armed.
        std::fs::create_dir(&directory).unwrap();
        fixture.supervisor.recheck_binding_blocks().await;
        let ready = goal(&fixture, session).await;
        assert_eq!(ready.record.checkpoint.status, GoalStatusKind::Running);
        assert!(ready.record.checkpoint.attempt.is_none());
        assert_eq!(fixture.supervisor.binding_recheck_at, None);
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn a_temporarily_unreadable_goal_keeps_its_only_recovery_timer() {
    timeout(Duration::from_secs(10), async {
        let mut fixture = Fixture::new().await;
        let (directory, blocked) = blocked_goal(&mut fixture, "offline").await;
        let session = blocked.record.session_id;
        let checkpoint = fixture
            .supervisor
            .quip_paths
            .state
            .join("blobs")
            .join(&blocked.record.checkpoint.state.sha256);
        let offline = fixture.directory.path().join("saved-checkpoint");
        std::fs::rename(&checkpoint, &offline).unwrap();
        fixture.supervisor.binding_recheck_at = Some(crate::now_ms());
        fixture.supervisor.schedule_goals().await.unwrap();
        let next = fixture.supervisor.binding_recheck_at.unwrap();
        assert!(next > crate::now_ms());
        assert_eq!(fixture.supervisor.goal_deadline(), Some(next));

        std::fs::rename(offline, checkpoint).unwrap();
        assert_eq!(goal(&fixture, session).await.record, blocked.record);
        std::fs::create_dir(directory).unwrap();
        fixture.supervisor.binding_recheck_at = Some(crate::now_ms());
        fixture.supervisor.schedule_goals().await.unwrap();
        let recovered = goal(&fixture, session).await;
        assert_eq!(recovered.record.id, blocked.record.id);
        assert_ne!(recovered.record.checkpoint.status, GoalStatusKind::Blocked);
        assert_eq!(fixture.supervisor.binding_recheck_at, None);
    })
    .await
    .unwrap();
}

/// A root chat in `directory` with a snapshot of its own.
async fn root_chat(fixture: &Fixture, directory: &std::path::Path) -> Session {
    let environment = fixture
        .supervisor
        .environments
        .save([(OsString::from("SHELL"), OsString::from("/bin/sh"))])
        .unwrap();
    let CommandResult::Session(session) = fixture
        .command(Command::CreateSession {
            id: SessionId::new(),
            branch_id: BranchId::new(),
            parent_id: None,
            cwd: directory.to_str().unwrap().into(),
            name: "coordinating chat".into(),
            environment: Some(environment),
            tools: None,
        })
        .await
    else {
        panic!("expected a chat");
    };
    session
}

/// The child `id` the user spawned under `parent`, which reads and works in
/// `workspace`.
async fn spawned(fixture: &Fixture, parent: SessionId, id: AgentId, workspace: AgentWorkspace) {
    let blobs = fixture.supervisor.blobs.clone();
    fixture
        .journal
        .call(move |store| {
            store.execute_agent(
                &AgentRequest {
                    id: CommandId::new(),
                    command: AgentCommand::Spawn(Box::new(SpawnAgent {
                        context: None,
                        effort: None,
                        reason: None,
                        id,
                        parent_id: parent,
                        branch_id: BranchId::new(),
                        parent_goal: None,
                        name: "Worker".into(),
                        objective: "Check the fixture.".into(),
                        model: None,
                        permissions: AgentPermissions {
                            files: AgentFileAccess::Read,
                            shell: false,
                            browser: false,
                            spawn: false,
                        },
                        workspace,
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
}

async fn agent(fixture: &Fixture, id: AgentId) -> AgentRecord {
    fixture
        .journal
        .call(move |store| store.get_agent(id))
        .await
        .unwrap()
}

/// The bodies of the status mail `from` sent `to`, oldest first.
async fn notices(fixture: &Fixture, from: SessionId, to: SessionId) -> Vec<String> {
    fixture
        .journal
        .call(move |store| store.read_agent_inbox(to, 0, 64))
        .await
        .unwrap()
        .into_iter()
        .filter(|envelope| {
            envelope.item.mail.from == from && envelope.item.mail.kind == MailKind::Status
        })
        .map(|envelope| envelope.item.mail.body)
        .collect()
}

#[tokio::test]
async fn a_worktree_child_whose_directory_returns_resumes_within_one_check() {
    timeout(Duration::from_secs(10), async {
        let mut fixture = Fixture::new().await;
        let root = root_chat(&fixture, fixture.directory.path()).await;
        let worktree = fixture.directory.path().join("worktree");
        let child = SessionId::new();
        let workspace = AgentWorkspace::Worktree {
            directory: worktree.to_str().unwrap().into(),
            branch: format!("quip/{child}"),
            base_commit: "a".repeat(40),
        };
        spawned(&fixture, root.id, child, workspace).await;

        // The scheduler cannot prepare the child's first turn: the child
        // pauses for it instead of failing, and its parent hears once.
        fixture.supervisor.schedule_agents().await.unwrap();
        let paused = agent(&fixture, child).await;
        assert_eq!(paused.state, AgentState::Paused);
        assert_eq!(paused.paused_by(), Some(PauseCause::Environment));
        let reason = format!("working directory missing: {}", worktree.display());
        assert_eq!(paused.reason.as_deref(), Some(reason.as_str()));
        assert!(fixture.supervisor.active.is_empty());
        let sent = notices(&fixture, child, root.id).await;
        assert_eq!(sent.len(), 1, "{sent:?}");
        assert!(sent[0].contains("does not exist"), "{}", sent[0]);
        // A directory chosen in the root chat would not move the worktree.
        assert!(!sent[0].contains("root chat"), "{}", sent[0]);
        let due = fixture.supervisor.binding_recheck_at.unwrap();
        let now = crate::now_ms();
        assert!(due > now && due <= now + BINDING_RECHECK_MS, "{due} {now}");

        // A check while the directory is still gone writes nothing and arms
        // the next one.
        fixture.supervisor.binding_recheck_at = Some(crate::now_ms());
        fixture.supervisor.schedule_goals().await.unwrap();
        assert_eq!(agent(&fixture, child).await, paused);
        assert_eq!(notices(&fixture, child, root.id).await.len(), 1);
        assert!(fixture.supervisor.binding_recheck_at.unwrap() > crate::now_ms());

        // Once the directory is back, the next check resumes the child, which
        // waits for the scheduler, and no check stays armed.
        std::fs::create_dir(&worktree).unwrap();
        fixture.supervisor.binding_recheck_at = Some(crate::now_ms());
        fixture.supervisor.schedule_goals().await.unwrap();
        let resumed = agent(&fixture, child).await;
        assert_eq!(resumed.state, AgentState::Pending);
        assert_eq!(resumed.paused_by(), None);
        assert_eq!(resumed.reason, None);
        assert_eq!(fixture.supervisor.binding_recheck_at, None);
        assert_eq!(notices(&fixture, child, root.id).await.len(), 1);
        let paused = fixture
            .journal
            .call(|store| store.environment_paused_agents(None, 8))
            .await
            .unwrap();
        assert!(paused.is_empty(), "{paused:?}");
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn a_child_left_paused_by_a_resumed_root_pauses_when_its_worktree_is_gone() {
    timeout(Duration::from_secs(10), async {
        let mut fixture = Fixture::new().await;
        let root = root_chat(&fixture, fixture.directory.path()).await;
        let worktree = fixture.directory.path().join("worktree");
        let child = SessionId::new();
        let workspace = AgentWorkspace::Worktree {
            directory: worktree.to_str().unwrap().into(),
            branch: format!("quip/{child}"),
            base_commit: "a".repeat(40),
        };
        spawned(&fixture, root.id, child, workspace).await;
        // The root has a turn of its own, which takes no other.
        let CommandResult::Run(run) = fixture
            .command(Command::BeginRun {
                id: RunId::new(),
                session_id: root.id,
                branch_id: root.active_branch,
            })
            .await
        else {
            panic!("expected a run");
        };
        fixture.supervisor.schedule_agents().await.unwrap();
        assert_eq!(
            agent(&fixture, child).await.paused_by(),
            Some(PauseCause::Environment)
        );

        // The user pauses the root, and the worktree comes back: the child
        // stays paused with the root.
        fixture
            .command(Command::RequestRunPause { lease: run.lease() })
            .await;
        std::fs::create_dir(&worktree).unwrap();
        fixture.supervisor.binding_recheck_at = Some(crate::now_ms());
        fixture.supervisor.schedule_goals().await.unwrap();
        assert_eq!(
            agent(&fixture, child).await.paused_by(),
            Some(PauseCause::Ancestor)
        );
        assert_eq!(fixture.supervisor.binding_recheck_at, None);

        // The worktree goes again before the user resumes the root.
        std::fs::remove_dir(&worktree).unwrap();
        let CommandResult::Run(paused) = fixture
            .command(Command::SetRunState {
                lease: run.lease(),
                state: RunState::Paused,
                reason: None,
            })
            .await
        else {
            panic!("expected the run");
        };
        fixture
            .command(Command::ResumeRun {
                run_id: paused.id,
                expected_epoch: paused.epoch,
            })
            .await;

        // The scheduler's next look pauses the child for its worktree, its
        // parent hears the fix again, and the check is armed.
        fixture.supervisor.schedule_agents().await.unwrap();
        let repaused = agent(&fixture, child).await;
        assert_eq!(repaused.state, AgentState::Paused);
        assert_eq!(repaused.paused_by(), Some(PauseCause::Environment));
        let reason = format!("working directory missing: {}", worktree.display());
        assert_eq!(repaused.reason.as_deref(), Some(reason.as_str()));
        assert_eq!(notices(&fixture, child, root.id).await.len(), 2);
        assert!(fixture.supervisor.binding_recheck_at.is_some());
        let listed = fixture
            .journal
            .call(|store| store.environment_paused_agents(None, 8))
            .await
            .unwrap();
        assert_eq!(listed, [child]);
        assert!(fixture.supervisor.active.is_empty());
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn a_child_with_mail_waits_for_a_check_that_reads_no_snapshot_while_its_worktree_is_gone() {
    timeout(Duration::from_secs(10), async {
        let mut fixture = Fixture::new().await;
        let root = root_chat(&fixture, fixture.directory.path()).await;
        let worktree = fixture.directory.path().join("worktree");
        let child = SessionId::new();
        let workspace = AgentWorkspace::Worktree {
            directory: worktree.to_str().unwrap().into(),
            branch: format!("quip/{child}"),
            base_commit: "a".repeat(40),
        };
        spawned(&fixture, root.id, child, workspace).await;
        fixture.supervisor.schedule_agents().await.unwrap();
        let paused = agent(&fixture, child).await;
        assert_eq!(paused.paused_by(), Some(PauseCause::Environment));

        // The user asks the paused child something, which keeps it among the
        // scheduler's candidates.
        ask_child(&fixture, root.id, child).await;
        let candidates = fixture
            .journal
            .call(|store| store.agent_candidates(None, 8))
            .await
            .unwrap();
        assert!(candidates.contains(&child), "{candidates:?}");

        // A snapshot that exists but cannot be read stays unseen: the
        // scheduler leaves the paused child to the check, and the check
        // reads no snapshot while the directory it names is missing.
        let snapshot = fixture
            .supervisor
            .quip_paths
            .state
            .join("environments")
            .join(format!("{}.json", root.environment.unwrap()));
        let saved = std::fs::read(&snapshot).unwrap();
        std::fs::write(&snapshot, b"not a snapshot").unwrap();
        for _ in 0..2 {
            fixture.supervisor.schedule_agents().await.unwrap();
            assert_eq!(agent(&fixture, child).await, paused);
        }
        fixture.supervisor.binding_recheck_at = Some(crate::now_ms());
        fixture.supervisor.schedule_goals().await.unwrap();
        assert_eq!(agent(&fixture, child).await, paused);
        assert_eq!(notices(&fixture, child, root.id).await.len(), 1);
        assert!(fixture.supervisor.binding_recheck_at.is_some());

        // Once the directory is back, the check reads the snapshot and tells
        // the parent what is wrong now.
        std::fs::create_dir(&worktree).unwrap();
        fixture.supervisor.binding_recheck_at = Some(crate::now_ms());
        fixture.supervisor.schedule_goals().await.unwrap();
        let invalid = agent(&fixture, child).await;
        assert_eq!(invalid.paused_by(), Some(PauseCause::Environment));
        assert_eq!(
            invalid.reason.as_deref(),
            Some("environment snapshot invalid")
        );
        assert_eq!(notices(&fixture, child, root.id).await.len(), 2);

        // With the snapshot readable again the check resumes the child, and
        // the question still wakes it.
        std::fs::write(&snapshot, saved).unwrap();
        fixture.supervisor.binding_recheck_at = Some(crate::now_ms());
        fixture.supervisor.schedule_goals().await.unwrap();
        let resumed = agent(&fixture, child).await;
        assert_eq!(resumed.state, AgentState::Pending);
        assert_eq!(fixture.supervisor.binding_recheck_at, None);
        let candidates = fixture
            .journal
            .call(|store| store.agent_candidates(None, 8))
            .await
            .unwrap();
        assert!(candidates.contains(&child), "{candidates:?}");
        assert!(fixture.supervisor.active.is_empty());
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn a_root_that_cannot_take_its_wake_is_skipped_and_logged_once_until_its_fix() {
    timeout(Duration::from_secs(10), async {
        let mut fixture = Fixture::new().await;
        let gone = fixture.directory.path().join("gone");
        std::fs::create_dir(&gone).unwrap();
        let root = root_chat(&fixture, &gone).await;
        let child = SessionId::new();
        spawned(&fixture, root.id, child, AgentWorkspace::Shared).await;
        std::fs::remove_dir(&gone).unwrap();

        // The child shares the missing directory and pauses; its notice wakes
        // the root, which cannot run there either. The root's wake waits,
        // logged once, and nothing is made terminal.
        fixture.supervisor.schedule_agents().await.unwrap();
        assert_eq!(
            agent(&fixture, child).await.paused_by(),
            Some(PauseCause::Environment)
        );
        for _ in 0..2 {
            fixture.supervisor.schedule_agents().await.unwrap();
            assert_eq!(
                fixture.supervisor.binding_skips,
                HashSet::from([(root.id, "working directory missing")])
            );
            assert!(fixture.supervisor.active.is_empty());
        }
        let candidates = fixture
            .journal
            .call(|store| store.agent_candidates(None, 8))
            .await
            .unwrap();
        assert!(candidates.contains(&root.id), "{candidates:?}");
        assert_eq!(notices(&fixture, child, root.id).await.len(), 1);

        // Choosing a directory for the root and its descendants resumes the
        // child and forgets the logged skip.
        let elsewhere = fixture.directory.path().join("elsewhere");
        std::fs::create_dir(&elsewhere).unwrap();
        fixture
            .supervisor
            .change_binding(CommandRequest::new(Command::SetSessionCwdOverride {
                session_id: root.id,
                expected_revision: root.metadata_revision,
                cwd: Some(elsewhere.to_str().unwrap().into()),
                descendants: true,
            }))
            .await
            .unwrap();
        assert!(fixture.supervisor.binding_skips.is_empty());
        let resumed = agent(&fixture, child).await;
        assert_eq!(resumed.state, AgentState::Pending);
        assert_eq!(resumed.paused_by(), None);
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn a_child_whose_snapshot_is_gone_resumes_when_its_root_is_refreshed_with_descendants() {
    timeout(Duration::from_secs(10), async {
        let mut fixture = Fixture::new().await;
        let root = root_chat(&fixture, fixture.directory.path()).await;
        let child = SessionId::new();
        spawned(&fixture, root.id, child, AgentWorkspace::Shared).await;
        fixture
            .supervisor
            .environments
            .discard(root.environment.unwrap())
            .unwrap();

        fixture.supervisor.schedule_agents().await.unwrap();
        let paused = agent(&fixture, child).await;
        assert_eq!(paused.paused_by(), Some(PauseCause::Environment));
        assert_eq!(
            paused.reason.as_deref(),
            Some("environment snapshot missing")
        );
        let sent = notices(&fixture, child, root.id).await;
        assert_eq!(sent.len(), 1, "{sent:?}");
        assert!(sent[0].contains("/env refresh"), "{}", sent[0]);

        let environment = fixture
            .supervisor
            .environments
            .save([(OsString::from("SHELL"), OsString::from("/bin/sh"))])
            .unwrap();
        fixture
            .supervisor
            .change_binding(CommandRequest::new(Command::RefreshSessionEnvironment {
                session_id: root.id,
                expected_revision: root.metadata_revision,
                environment,
                cwd: None,
                descendants: true,
            }))
            .await
            .unwrap();
        let resumed = agent(&fixture, child).await;
        assert_eq!(resumed.state, AgentState::Pending);
        assert_eq!(resumed.paused_by(), None);
        // The check armed by the pause still runs once and finds nothing.
        fixture.supervisor.binding_recheck_at = Some(crate::now_ms());
        fixture.supervisor.schedule_goals().await.unwrap();
        assert_eq!(fixture.supervisor.binding_recheck_at, None);
        assert_eq!(agent(&fixture, child).await, resumed);
    })
    .await
    .unwrap();
}

async fn apply_agent(fixture: &Fixture, actor: quip_store::AgentActor, command: AgentCommand) {
    let blobs = fixture.supervisor.blobs.clone();
    fixture
        .journal
        .call(move |store| {
            store.execute_agent(
                &AgentRequest {
                    id: CommandId::new(),
                    command,
                },
                actor,
                &quip_store::AgentPolicy::new("supervisor-test".into()),
                &blobs,
                crate::now_ms(),
            )
        })
        .await
        .unwrap();
}

async fn ask_child(fixture: &Fixture, from: SessionId, to: AgentId) {
    apply_agent(
        fixture,
        quip_store::AgentActor::User,
        AgentCommand::SendMail(Box::new(AgentMail {
            id: MailId::new(),
            from,
            to,
            reply_to: None,
            kind: MailKind::Question,
            body: "Still there?".into(),
            attachments: Vec::new(),
        })),
    )
    .await;
}

async fn set_child_state(fixture: &Fixture, child: AgentId, state: AgentState) {
    let actor = match state {
        AgentState::Pending => quip_store::AgentActor::User,
        _ => quip_store::AgentActor::Controller,
    };
    apply_agent(
        fixture,
        actor,
        AgentCommand::Update {
            id: child,
            expected_revision: agent(fixture, child).await.revision,
            state,
            reason: None,
            result: None,
        },
    )
    .await;
}

/// A readable snapshot with a relative skill root fails preparation
/// without a typed directory or snapshot error.
async fn change_skill_root(fixture: &mut Fixture, child: AgentId, home: &str) {
    let session = fixture
        .journal
        .call(move |store| store.get_session(child))
        .await
        .unwrap();
    let environment = fixture
        .supervisor
        .environments
        .save([
            (OsString::from("SHELL"), OsString::from("/bin/sh")),
            (OsString::from("HOME"), OsString::from(home)),
        ])
        .unwrap();
    fixture
        .supervisor
        .change_binding(CommandRequest::new(Command::RefreshSessionEnvironment {
            session_id: child,
            expected_revision: session.metadata_revision,
            environment,
            cwd: None,
            descendants: false,
        }))
        .await
        .unwrap();
}

#[tokio::test]
async fn a_preparation_refusal_fails_only_a_fresh_assignment_and_keeps_its_details_private() {
    let mut fixture = Fixture::new().await;
    let root = root_chat(&fixture, fixture.directory.path()).await;
    let child = SessionId::new();
    spawned(&fixture, root.id, child, AgentWorkspace::Shared).await;
    change_skill_root(&mut fixture, child, "private-relative-path").await;

    // Pending children are candidates even while a parent is paused.
    let CommandResult::Run(run) = fixture
        .command(Command::BeginRun {
            id: RunId::new(),
            session_id: root.id,
            branch_id: root.active_branch,
        })
        .await
    else {
        panic!("expected a run")
    };
    let CommandResult::Run(paused) = fixture
        .command(Command::SetRunState {
            lease: run.lease(),
            state: RunState::Paused,
            reason: None,
        })
        .await
    else {
        panic!("expected a paused run")
    };
    fixture.supervisor.schedule_agents().await.unwrap();
    assert_eq!(agent(&fixture, child).await.state, AgentState::Pending);
    assert!(notices(&fixture, child, root.id).await.is_empty());

    fixture
        .command(Command::ResumeRun {
            run_id: paused.id,
            expected_epoch: paused.epoch,
        })
        .await;
    fixture.supervisor.schedule_agents().await.unwrap();
    let failed = agent(&fixture, child).await;
    assert_eq!(failed.state, AgentState::Failed);
    assert_eq!(failed.reason.as_deref(), Some("turn setup failed"));
    let sent = notices(&fixture, child, root.id).await;
    assert_eq!(sent.len(), 1);
    assert!(sent[0].contains(failed.reason.as_deref().unwrap()));
    assert!(!sent[0].contains("private-relative-path"));
    assert!(
        fixture
            .supervisor
            .active
            .values()
            .all(|run| run.session_id != child)
    );
}

#[tokio::test]
async fn a_waiting_child_keeps_its_wake_across_a_preparation_refusal_and_its_recheck() {
    question_before_repair(AgentState::Waiting).await;
}

#[tokio::test]
async fn a_pending_child_keeps_questions_received_before_its_first_run() {
    question_before_repair(AgentState::Pending).await;
}

async fn question_before_repair(state: AgentState) {
    let mut fixture = Fixture::new().await;
    let root = root_chat(&fixture, fixture.directory.path()).await;
    let child = SessionId::new();
    spawned(&fixture, root.id, child, AgentWorkspace::Shared).await;
    if state == AgentState::Waiting {
        set_child_state(&fixture, child, state).await;
    }
    ask_child(&fixture, root.id, child).await;
    change_skill_root(&mut fixture, child, "private-relative-path").await;
    let before = agent(&fixture, child).await;
    assert_eq!(before.state, state);

    fixture.supervisor.schedule_agents().await.unwrap();
    let due = fixture.supervisor.agent_deadline().unwrap();
    let now = crate::now_ms();
    assert!(due > now && due <= now + BINDING_RECHECK_MS);
    for _ in 0..2 {
        fixture.supervisor.schedule_agents().await.unwrap();
        assert_eq!(agent(&fixture, child).await, before);
        assert_eq!(
            fixture.supervisor.binding_skips,
            HashSet::from([(child, "turn setup failed")])
        );
        assert_eq!(fixture.supervisor.agent_deadline(), Some(due));
        assert!(fixture.supervisor.active.is_empty());
        assert!(
            fixture
                .journal
                .call(move |store| store.agent_wake_pending(child))
                .await
                .unwrap()
        );
    }
    assert!(notices(&fixture, child, root.id).await.is_empty());
    fixture.supervisor.setup_retry_at = Some(crate::now_ms());
    fixture.supervisor.schedule_agents().await.unwrap();
    assert_eq!(fixture.supervisor.agent_deadline(), None);
    assert_eq!(agent(&fixture, child).await, before);

    change_skill_root(&mut fixture, child, "/fixture").await;
    assert!(fixture.supervisor.binding_skips.is_empty());
    fixture.supervisor.schedule_agents().await.unwrap();
    fixture.supervisor.schedule_agents().await.unwrap();
    assert_eq!(agent(&fixture, child).await.state, AgentState::Running);
    assert_eq!(fixture.supervisor.active.len(), 1);
    assert!(
        fixture
            .supervisor
            .active
            .values()
            .all(|run| run.session_id == child && !run.answering)
    );
}

#[tokio::test]
async fn a_resumed_or_interrupted_child_keeps_its_run_when_preparation_fails() {
    for state in [RunState::Paused, RunState::Interrupted] {
        let mut fixture = Fixture::new().await;
        let root = root_chat(&fixture, fixture.directory.path()).await;
        let child = SessionId::new();
        spawned(&fixture, root.id, child, AgentWorkspace::Shared).await;
        let claim = fixture
            .journal
            .call(move |store| store.claim_agent_turn(child, "supervisor-test", crate::now_ms()))
            .await
            .unwrap()
            .unwrap();
        let CommandResult::Run(stopped) = fixture
            .command(Command::SetRunState {
                lease: claim.run.lease(),
                state,
                reason: None,
            })
            .await
        else {
            panic!("expected a stopped run")
        };
        fixture
            .supervisor
            .finish_agent_turn(stopped.id, state == RunState::Interrupted)
            .await
            .unwrap();
        change_skill_root(&mut fixture, child, "private-relative-path").await;
        if state == RunState::Paused {
            let paused = agent(&fixture, child).await;
            assert_eq!(paused.paused_by(), Some(PauseCause::User));
            ask_child(&fixture, root.id, child).await;
            fixture.supervisor.schedule_agents().await.unwrap();
            assert_eq!(agent(&fixture, child).await, paused);
            set_child_state(&fixture, child, AgentState::Pending).await;
        }
        let before = agent(&fixture, child).await;
        fixture.supervisor.schedule_agents().await.unwrap();
        assert_eq!(agent(&fixture, child).await, before);
        assert!(
            fixture
                .supervisor
                .binding_skips
                .contains(&(child, "turn setup failed"))
        );
        assert_eq!(
            fixture
                .journal
                .call(move |store| store.active_run(child))
                .await
                .unwrap(),
            Some(stopped.clone())
        );
        assert!(!fixture.supervisor.active.contains_key(&stopped.id));
        change_skill_root(&mut fixture, child, "/fixture").await;
        fixture.supervisor.schedule_agents().await.unwrap();
        assert!(fixture.supervisor.active.contains_key(&stopped.id));
    }
}

#[tokio::test]
async fn an_unavailable_mail_fallback_preserves_a_finished_child_and_its_question() {
    let mut fixture = Fixture::new().await;
    let directory = fixture.directory.path().join("root");
    std::fs::create_dir(&directory).unwrap();
    let root = root_chat(&fixture, &directory).await;
    let child = SessionId::new();
    spawned(
        &fixture,
        root.id,
        child,
        AgentWorkspace::Worktree {
            directory: fixture
                .directory
                .path()
                .join("gone")
                .to_str()
                .unwrap()
                .into(),
            branch: format!("quip/{child}"),
            base_commit: "a".repeat(40),
        },
    )
    .await;
    set_child_state(&fixture, child, AgentState::Failed).await;
    let closed = agent(&fixture, child).await;
    ask_child(&fixture, root.id, child).await;
    // A general setup failure must not authorize a fallback to a valid root.
    change_skill_root(&mut fixture, child, "private-relative-path").await;
    fixture.supervisor.schedule_agents().await.unwrap();
    assert!(
        fixture
            .supervisor
            .binding_skips
            .contains(&(child, "turn setup failed"))
    );
    assert_eq!(agent(&fixture, child).await, closed);
    // Closing the assignment already sent failure mail to the root.
    // Only the root may be running, and it must keep that same run.
    assert_eq!(fixture.supervisor.active.len(), 1);
    let (&only, run) = fixture.supervisor.active.iter().next().unwrap();
    assert_eq!(run.session_id, root.id);
    change_skill_root(&mut fixture, child, "/fixture").await;
    std::fs::remove_dir(&directory).unwrap();
    for _ in 0..2 {
        fixture.supervisor.schedule_agents().await.unwrap();
        assert!(
            fixture
                .supervisor
                .binding_skips
                .contains(&(child, "working directory missing"))
        );
        assert_eq!(agent(&fixture, child).await, closed);
        assert!(
            fixture
                .journal
                .call(move |store| store.agent_wake_pending(child))
                .await
                .unwrap()
        );
        assert_eq!(fixture.supervisor.active.len(), 1);
        assert!(fixture.supervisor.active.contains_key(&only));
    }
    std::fs::create_dir(&directory).unwrap();
    fixture.supervisor.schedule_agents().await.unwrap();
    assert_eq!(agent(&fixture, child).await, closed);
    assert!(fixture.supervisor.binding_skips.is_empty());
    let answer = fixture
        .journal
        .call(move |store| {
            let run = store.active_run(child)?.unwrap();
            store.answer_run(run.id)
        })
        .await
        .unwrap()
        .unwrap();
    assert_eq!(answer.tools, AnswerTools::MailOnly);
}
