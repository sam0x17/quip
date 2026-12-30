//! Detached shell jobs: recording under limits, the status mail an end
//! sends, and a restart that fences a call that had just detached.

use super::*;
use quip_store::{JobEnding, JobLimits, MailView, NewJob};

const VIEW: MailView = MailView::running(PausedRootMail::Hold);

fn watch(f: &mut Fixture, session: SessionId, lease: RunLease) -> JobId {
    let id = tool_call(
        f,
        lease,
        "bash",
        serde_json::json!({"command":"traffic", "monitor":"traffic", "every_seconds":60, "timeout":120}),
        EffectKind::Unknown,
    );
    let mut detached = job(f, lease, id);
    detached.session_id = session;
    detached.command = "traffic".into();
    assert!(
        f.store
            .record_job(&detached, JobLimits::default(), 10)
            .unwrap()
    );
    f.store
        .execute(
            &CommandRequest::new(Command::SettleTool {
                lease,
                id,
                outcome: ToolOutcome {
                    content: vec![ContentBlock::text("Monitoring traffic.")],
                    is_error: false,
                    structured_content: serde_json::json!({"status":"detached","job":detached.id}),
                },
            }),
            11,
        )
        .unwrap();
    detached.id
}

fn detached_shell(f: &mut Fixture, session: SessionId, lease: RunLease, call: &str) -> JobId {
    let id = started_bash(f, lease, call);
    let mut shell = job(f, lease, id);
    shell.session_id = session;
    shell.timeout_at = JobRecord::NO_TIMEOUT;
    assert!(f.store.record_job(&shell, JobLimits::default(), 4).unwrap());
    f.store
        .execute(
            &CommandRequest::new(Command::SettleTool {
                lease,
                id,
                outcome: ToolOutcome {
                    content: vec![ContentBlock::text(JOB_DETACHED_NOTE)],
                    is_error: false,
                    structured_content: serde_json::json!({"status":"detached","job":shell.id}),
                },
            }),
            5,
        )
        .unwrap();
    shell.id
}

#[test]
fn running_job_reminders_wake_once_per_interval_across_restarts_and_end_on_exit() {
    let mut f = Fixture::new();
    let (root, branch) = (f.root, f.branch);
    let lease = f.run(root, branch);
    let id = detached_shell(&mut f, root, lease, "long");
    run_state(&mut f, lease, RunState::Completed);
    let period = 30 * 60_000;
    let first = 3 + period;
    assert_eq!(
        f.store
            .send_due_agent_notices_with_jobs(first - 1, 30)
            .unwrap(),
        Some(first)
    );
    assert!(!f.store.agent_wake_pending(root).unwrap());
    for _ in 0..2 {
        f.reopen();
        assert_eq!(
            f.store.send_due_agent_notices_with_jobs(first, 30).unwrap(),
            Some(first + period)
        );
        assert!(f.store.agent_wake_pending(root).unwrap());
    }
    let inbox = f.store.read_agent_inbox(root, 0, 10).unwrap();
    assert_eq!(inbox.len(), 1);
    let context = inbox[0].context.as_ref().unwrap();
    assert_eq!(context.origin, AgentMailOrigin::System);
    assert!(!context.quiet);
    assert_eq!(
        context.event,
        Some(MailEvent::JobRunning {
            job: id,
            elapsed_minutes: 30
        })
    );
    let mail = &inbox[0].item.mail;
    assert_eq!(
        (mail.from, mail.to, mail.kind),
        (root, root, MailKind::Status)
    );
    assert!(mail.body.contains(&id.to_string()) && mail.body.contains("30 min"));
    assert!(!mail.body.contains("cargo") && mail.attachments.is_empty());
    read_and_finish(&mut f, root, branch, first + 1);
    let late = first + 4 * period;
    f.reopen();
    assert_eq!(
        f.store.send_due_agent_notices_with_jobs(late, 30).unwrap(),
        Some(late + period)
    );
    let inbox = f.store.read_agent_inbox(root, 1, 10).unwrap();
    assert_eq!(inbox.len(), 1);
    assert_eq!(
        inbox[0].context.as_ref().unwrap().event,
        Some(MailEvent::JobRunning {
            job: id,
            elapsed_minutes: 150
        })
    );
    assert_eq!(
        f.store
            .send_due_agent_notices_with_jobs(late + 1, 5)
            .unwrap(),
        Some(late + 300_000)
    );
    f.store
        .end_job(
            id,
            &JobEnding::Lost {
                reason: "gone".into(),
            },
            late + 2,
        )
        .unwrap();
    f.reopen();
    assert_eq!(
        f.store
            .send_due_agent_notices_with_jobs(late + period, 30)
            .unwrap(),
        None
    );
    assert_eq!(f.store.mailbox_cursor(root).unwrap().accepted, 3);
    assert!(
        matches!(&f.store.read_agent_inbox(root, 2, 10).unwrap()[0].context.as_ref().unwrap().event, Some(MailEvent::JobLost { job }) if *job == id)
    );
    f.store.check_consistency().unwrap();
}

#[test]
fn running_job_reminders_queue_one_per_job_on_the_same_busy_run() {
    let mut f = Fixture::new();
    let root = f.root;
    let lease = f.run(root, f.branch);
    let ids = [
        detached_shell(&mut f, root, lease, "one"),
        detached_shell(&mut f, root, lease, "two"),
    ];
    watch(&mut f, root, lease);
    assert_eq!(
        f.store.send_due_agent_notices_with_jobs(60_003, 0).unwrap(),
        None
    );
    assert_eq!(f.store.mailbox_cursor(root).unwrap().accepted, 0);
    for tick in [60_003, 120_003, 600_003] {
        f.store.send_due_agent_notices_with_jobs(tick, 1).unwrap();
        let cursor = f.store.mailbox_cursor(root).unwrap();
        assert_eq!((cursor.accepted, cursor.consumed), (2, 0));
    }
    let inbox = f.store.read_agent_inbox(root, 0, 10).unwrap();
    for id in ids {
        assert!(
            inbox
                .iter()
                .any(|mail| mail.item.mail.body.contains(&id.to_string()))
        );
    }
    assert!(matches!(
        f.store.advance_input(lease, true, 600_004).unwrap(),
        InputAdvance::Mail
    ));
    let run = f.store.get_run(lease.run_id).unwrap();
    assert_eq!(run.state, RunState::Running);
    assert!(!run.pause_requested);
}

#[test]
fn running_job_reminders_skip_a_paused_chat_and_a_cancelled_child() {
    let mut f = Fixture::new();
    let root = f.root;
    let child = f.spawn(root);
    let lease = f.run_agent(&child);
    detached_shell(&mut f, child.id, lease, "stopped");
    f.store
        .cancel_active_agents(root, &[(child.id, child.assignment_event)], 12)
        .unwrap();
    let lease = f.run(root, f.branch);
    detached_shell(&mut f, root, lease, "paused");
    f.store
        .execute(&CommandRequest::new(Command::RequestRunPause { lease }), 15)
        .unwrap();
    let before = [root, child.id].map(|id| f.store.mailbox_cursor(id).unwrap().accepted);
    assert_eq!(
        f.store.send_due_agent_notices_with_jobs(60_003, 1).unwrap(),
        None
    );
    assert_eq!(
        [root, child.id].map(|id| f.store.mailbox_cursor(id).unwrap().accepted),
        before
    );
}

fn monitor_deadline() -> JobEnding {
    JobEnding::Exited {
        exit_code: Some(137),
        timed_out: true,
        killed: false,
        by_user: false,
        tail: "23/23\n23/23\n".into(),
        output: None,
        notes: Vec::new(),
    }
}

#[test]
fn quiet_monitor_readings_survive_reopen_without_waking_or_duplicating() {
    let mut f = Fixture::new();
    let root = f.root;
    let lease = f.run(root, f.branch);
    let id = watch(&mut f, root, lease);
    run_state(&mut f, lease, RunState::Completed);
    for now in [12, 13] {
        assert!(
            f.store
                .quiet_monitor_event(id, 6, "traffic", "23/23", now)
                .unwrap()
        );
        f.reopen();
        assert!(!f.store.agent_wake_pending(root).unwrap());
        let summary = f.store.mailbox_summary(root, VIEW, now).unwrap();
        assert_eq!(summary.monitor_readings.len(), 1);
        assert_eq!(summary.monitor_readings[0].accepted_at, 12);
    }
    for now in [60_012, 60_013] {
        assert!(
            f.store
                .monitor_event(id, 12, "traffic", "! 22/23", now)
                .unwrap()
        );
        f.reopen();
        assert!(f.store.agent_wake_pending(root).unwrap());
    }
    for now in [120_003, 120_004] {
        f.store
            .end_job(id, &monitor_deadline(), now)
            .unwrap()
            .unwrap();
    }
    let inbox = f.store.read_agent_inbox(root, 0, 10).unwrap();
    assert_eq!(inbox.len(), 3);
    assert!(inbox[0].context.as_ref().unwrap().quiet);
    assert!(!inbox[1].context.as_ref().unwrap().quiet);
    assert!(inbox[2].item.mail.body.starts_with("Monitor ended"));
    f.store.check_consistency().unwrap();
}

#[test]
fn a_monitor_wakes_the_chat_once_per_offset_and_reports_its_deadline_once() {
    let mut f = Fixture::new();
    let root = f.root;
    let lease = f.run(root, f.branch);
    let id = watch(&mut f, root, lease);
    run_state(&mut f, lease, RunState::Completed);
    assert!(!f.store.agent_wake_pending(root).unwrap());
    for (offset, now) in [(6, 12), (6, 13), (12, 60_012)] {
        assert!(
            f.store
                .monitor_event(id, offset, "traffic", "23/23", now)
                .unwrap()
        );
        f.reopen();
        assert!(f.store.agent_wake_pending(root).unwrap());
    }
    let inbox = f.store.read_agent_inbox(root, 0, 10).unwrap();
    assert_eq!(inbox.len(), 2);
    for (item, offset) in inbox.iter().zip([6, 12]) {
        let mail = &item.item.mail;
        assert_eq!(
            (mail.from, mail.to, mail.kind),
            (root, root, MailKind::Status)
        );
        assert_eq!(mail.body, "Monitor event: 23/23 · traffic");
        assert!(mail.attachments.is_empty());
        let context = item.context.as_ref().unwrap();
        assert_eq!(context.origin, AgentMailOrigin::System);
        assert!(!context.quiet);
        assert_eq!(context.event, Some(MailEvent::Monitor { job: id, offset }));
    }

    for now in [120_003, 120_004] {
        let ended = f
            .store
            .end_job(id, &monitor_deadline(), now)
            .unwrap()
            .unwrap();
        assert_eq!(ended.ended_at, Some(120_003));
    }
    assert!(
        !f.store
            .monitor_event(id, 18, "traffic", "late", 120_005)
            .unwrap()
    );
    let inbox = f.store.read_agent_inbox(root, 0, 10).unwrap();
    assert_eq!(inbox.len(), 3);
    let end = &inbox[2];
    assert!(end.item.mail.body.starts_with("Monitor ended"));
    for absent in ["timeout", "failure", "23/23", "printed nothing"] {
        assert!(!end.item.mail.body.contains(absent));
    }
    assert!(matches!(
        &end.context.as_ref().unwrap().event,
        Some(MailEvent::JobExited { job, tail, .. }) if *job == id && tail.is_empty()
    ));
    let summary = f.store.mailbox_summary(root, VIEW, 120_006).unwrap();
    assert!(summary.unread[0].preview.starts_with("Monitor ended"));
    f.store.check_consistency().unwrap();
}

#[test]
fn monitor_events_follow_the_job_across_branches_in_one_chat() {
    let mut f = Fixture::new();
    let root = f.root;
    let lease = f.run(root, f.branch);
    let id = watch(&mut f, root, lease);
    let ordinary = started_bash(&mut f, lease, "ordinary");
    let ordinary = job(&f, lease, ordinary);
    assert!(
        f.store
            .record_job(&ordinary, JobLimits::default(), 12)
            .unwrap()
    );
    assert!(
        !f.store
            .is_monitor_job(&f.store.get_job(ordinary.id).unwrap().unwrap())
            .unwrap()
    );
    assert!(
        f.store
            .is_monitor_job(&f.store.get_job(id).unwrap().unwrap())
            .unwrap()
    );
    for (target, offset, label, text) in [
        (JobId::new(), 1, "traffic", "ok"),
        (ordinary.id, 1, "traffic", "ok"),
        (id, 0, "traffic", "ok"),
        (id, 2, "traffic", "hello\u{2029}second"),
        (id, 1, "traffic", "  "),
        (id, 1, "traffic\n", "ok"),
        (id, 1, "traffic", &"x".repeat(4097)),
    ] {
        assert!(
            !f.store
                .monitor_event(target, offset, label, text, 13)
                .unwrap()
        );
    }
    assert!(
        f.store
            .monitor_event(id, 1, "traffic", "first branch", 13)
            .unwrap()
    );
    run_state(&mut f, lease, RunState::Cancelled);
    let other = BranchId::new();
    f.store
        .execute(
            &CommandRequest::new(Command::ForkBranch {
                session_id: root,
                id: other,
                from: None,
            }),
            14,
        )
        .unwrap();
    let revision = f.store.get_session(root).unwrap().metadata_revision;
    f.store
        .execute(
            &CommandRequest::new(Command::SelectBranch {
                session_id: root,
                branch_id: other,
                expected_revision: revision,
            }),
            15,
        )
        .unwrap();
    assert!(
        f.store
            .is_monitor_job(&f.store.get_job(id).unwrap().unwrap())
            .unwrap()
    );
    assert!(
        f.store
            .monitor_event(id, 2, "traffic", "other branch", 16)
            .unwrap()
    );
    f.store
        .end_job(id, &monitor_deadline(), 120_003)
        .unwrap()
        .unwrap();
    let inbox = f.store.read_agent_inbox(root, 0, 10).unwrap();
    assert_eq!(inbox.len(), 3);
    assert!(inbox[0].item.mail.body.contains("first branch"));
    assert!(inbox[1].item.mail.body.contains("other branch"));
    assert!(inbox[2].item.mail.body.contains("Monitor ended"));
}

#[test]
fn monitor_events_reserve_notice_space_for_the_end() {
    let mut f = Fixture::new();
    let root = f.root;
    let lease = f.run(root, f.branch);
    let id = watch(&mut f, root, lease);
    for offset in 1..=256 {
        assert!(
            f.store
                .monitor_event(id, offset, "traffic", "ok", offset + 20)
                .unwrap()
        );
    }
    assert!(
        !f.store
            .monitor_event(id, 257, "traffic", "held", 300)
            .unwrap()
    );
    assert!(
        f.store
            .monitor_event(id, 256, "traffic", "ok", 301)
            .unwrap()
    );
    f.store
        .end_job(id, &monitor_deadline(), 120_003)
        .unwrap()
        .unwrap();
    assert_eq!(f.store.mailbox_cursor(root).unwrap().accepted, 257);
}

#[test]
fn cancelling_an_agent_fences_its_monitor_before_the_process_is_reaped() {
    let mut f = Fixture::new();
    let root = f.root;
    let child = f.spawn(root);
    let lease = f.run_agent(&child);
    let id = watch(&mut f, child.id, lease);
    f.store
        .cancel_active_agents(root, &[(child.id, child.assignment_event)], 12)
        .unwrap();
    let before = f.store.mailbox_cursor(child.id).unwrap().accepted;
    assert!(!f.store.monitor_event(id, 3, "traffic", "ok", 13).unwrap());
    f.store
        .end_job(id, &monitor_deadline(), 120_003)
        .unwrap()
        .unwrap();
    assert_eq!(f.store.mailbox_cursor(child.id).unwrap().accepted, before);
}

#[test]
fn a_monitor_that_exits_stops_or_is_lost_reports_the_actual_outcome() {
    let exited = |code, by_user| JobEnding::Exited {
        exit_code: Some(code),
        timed_out: false,
        killed: by_user,
        by_user,
        tail: "last observation".into(),
        output: None,
        notes: Vec::new(),
    };
    for (ending, state, message) in [
        (exited(0, false), JobState::Exited, "Monitor ended"),
        (
            exited(3, false),
            JobState::Exited,
            "failed with exit code 3",
        ),
        (exited(137, true), JobState::Killed, "The user killed"),
        (
            JobEnding::Lost {
                reason: "no process".into(),
            },
            JobState::Lost,
            "outcome is unknown",
        ),
    ] {
        let mut f = Fixture::new();
        let root = f.root;
        let lease = f.run(root, f.branch);
        let id = watch(&mut f, root, lease);
        let ended = f.store.end_job(id, &ending, 12).unwrap().unwrap();
        assert_eq!(ended.state, state);
        let notices = f.store.read_agent_inbox(root, 0, 10).unwrap();
        assert_eq!(notices.len(), 1);
        let body = &notices[0].item.mail.body;
        assert!(body.starts_with("Monitor "));
        assert!(body.contains(message), "{body}");
        assert!(!body.contains("last observation"));
        let summary = f.store.mailbox_summary(root, VIEW, 13).unwrap();
        assert_eq!(
            summary.unread[0].preview.starts_with("Monitor ended"),
            message == "Monitor ended",
        );
    }
}

pub(super) fn started_bash(fixture: &mut Fixture, lease: RunLease, call: &str) -> ToolInvocationId {
    let id = ToolInvocationId::new();
    for command in [
        Command::PrepareTool {
            lease,
            id,
            call_id: call.into(),
            name: "bash".into(),
            arguments: serde_json::json!({"command": "cargo build"}),
            effect: EffectKind::Unknown,
        },
        Command::StartTool { lease, id },
    ] {
        fixture
            .store
            .execute(&CommandRequest::new(command), 3)
            .unwrap();
    }
    id
}

pub(super) fn job(fixture: &Fixture, lease: RunLease, tool: ToolInvocationId) -> NewJob {
    NewJob {
        id: JobId::new(),
        session_id: fixture.root,
        run_id: lease.run_id,
        tool_id: tool,
        command: "cargo build".into(),
        process: ProcessIdentity {
            pid: 4123,
            start_identity: "start".into(),
            boot_identity: "boot".into(),
            process_group: Some(4123),
        },
        // The call started its command a second before it detached.
        started_at: 3,
        timeout_at: 120_003,
    }
}

#[test]
fn a_pause_recorded_after_process_binding_prevents_detachment() {
    for stop in [false, true] {
        let mut fixture = Fixture::new();
        let lease = fixture.run(fixture.root, fixture.branch);
        let id = started_bash(&mut fixture, lease, "foreground");
        let pending = job(&fixture, lease, id);
        let pause = if stop {
            Command::RequestRunStopPause { lease }
        } else {
            Command::RequestRunPause { lease }
        };
        for command in [
            Command::BindToolProcess {
                lease,
                id,
                process: pending.process.clone(),
            },
            pause,
        ] {
            fixture
                .store
                .execute(&CommandRequest::new(command), 4)
                .unwrap();
        }

        let before = version(&fixture);
        let adopted = fixture
            .store
            .record_job(&pending, JobLimits::default(), 5)
            .unwrap();
        assert!(!adopted);
        assert_eq!(version(&fixture), before);
        assert!(fixture.store.get_job(pending.id).unwrap().is_none());
        let tool = fixture.store.get_tool(id).unwrap();
        assert_eq!(tool.state, ToolState::Started);
        assert_eq!(tool.process, Some(pending.process));
    }
}

#[test]
fn recovery_includes_running_jobs_beyond_the_listing_limit() {
    let mut fixture = Fixture::new();
    let lease = fixture.run(fixture.root, fixture.branch);
    let limits = JobLimits {
        per_session: 257,
        per_root: 257,
    };
    let mut expected = Vec::new();
    for index in 0..257 {
        let tool = started_bash(&mut fixture, lease, &format!("job-{index}"));
        let mut detached = job(&fixture, lease, tool);
        detached.started_at += index;
        let now = detached.started_at + 1;
        assert!(fixture.store.record_job(&detached, limits, now).unwrap());
        expected.push(detached.id);
    }

    fixture.reopen();
    let recovered = fixture.store.running_jobs_for_recovery().unwrap();
    let ids = recovered.iter().map(|job| job.id).collect::<Vec<_>>();
    assert_eq!(ids, expected);
    for session in [None, Some(fixture.root)] {
        let listed = fixture.store.running_jobs(session).unwrap();
        assert_eq!(listed.as_slice(), &recovered[..256]);
    }
}

#[test]
fn lost_job_keeps_surviving_output_without_claiming_an_exit() {
    let mut fixture = Fixture::new();
    let lease = fixture.run(fixture.root, fixture.branch);
    let tool = started_bash(&mut fixture, lease, "lost");
    let detached = job(&fixture, lease, tool);
    assert!(
        fixture
            .store
            .record_job(&detached, JobLimits::default(), 4)
            .unwrap()
    );
    let output = fixture
        .blobs
        .put(&b"recovered bytes"[..], "text/plain", 64)
        .unwrap();
    for _ in 0..2 {
        let ended = fixture
            .store
            .end_lost_job_with_output(detached.id, "computer restarted".into(), output.clone(), 9)
            .unwrap()
            .unwrap();
        assert_eq!(ended.state, JobState::Lost);
        assert_eq!(ended.exit_code, None);
        assert_eq!(ended.output.as_ref(), Some(&output));
    }
    fixture.reopen();
    let inbox = fixture.store.read_agent_inbox(fixture.root, 0, 10).unwrap();
    assert_eq!(inbox.len(), 1);
    let mail = &inbox[0].item.mail;
    assert_eq!(mail.attachments, [output]);
    assert!(mail.body.contains("outcome is unknown"));
    assert!(!mail.body.contains("recovered bytes"));
}

#[test]
fn every_background_job_slot_has_a_preview_without_expanding_unread_mail() {
    let mut f = Fixture::new();
    let root = f.root;
    let lease = f.run(root, f.branch);
    let commands =
        ["first", "second", "third"].map(|call| detached_shell(&mut f, root, lease, call));
    let monitor = watch(&mut f, root, lease);
    for offset in 1..=3 {
        assert!(
            f.store
                .monitor_event(monitor, offset, "traffic", "ok", 12 + offset)
                .unwrap()
        );
    }
    let summary = f.store.mailbox_summary(root, VIEW, 16).unwrap();
    assert_eq!(summary.running_jobs, 4);
    assert_eq!(summary.jobs.len(), 4);
    for id in commands.into_iter().chain([monitor]) {
        assert!(summary.jobs.iter().any(|job| job.id == id));
    }
    assert_eq!(summary.monitor.unwrap().job, monitor);
    assert_eq!(summary.unread.len(), 2);
    let wire = serde_json::to_vec(&summary).unwrap();
    assert_eq!(
        serde_json::from_slice::<MailboxSummary>(&wire).unwrap(),
        summary
    );
}

#[test]
fn running_count_includes_jobs_beyond_the_summary_preview() {
    let mut fixture = Fixture::new();
    let lease = fixture.run(fixture.root, fixture.branch);
    let slots = JobLimits::default().per_session;
    let raised = JobLimits {
        per_session: slots + 1,
        ..JobLimits::default()
    };
    for index in 0..=slots {
        let tool = started_bash(&mut fixture, lease, &format!("job-{index}"));
        let detached = job(&fixture, lease, tool);
        assert!(fixture.store.record_job(&detached, raised, 4).unwrap());
    }
    let summary = fixture
        .store
        .mailbox_summary(fixture.root, VIEW, 5)
        .unwrap();
    assert_eq!(summary.jobs.len(), usize::from(slots));
    assert_eq!(summary.running_jobs, u32::from(raised.per_session));
}

#[test]
fn jobs_detach_under_limits_and_their_end_wakes_the_chat_once() {
    let mut fixture = Fixture::new();
    let lease = fixture.run(fixture.root, fixture.branch);
    let first = started_bash(&mut fixture, lease, "first");
    let second = started_bash(&mut fixture, lease, "second");
    assert!(version(&fixture) < 15);
    assert!(fixture.store.running_jobs(None).unwrap().is_empty());

    let limits = JobLimits {
        per_session: 1,
        per_root: 16,
    };
    let detached = job(&fixture, lease, first);
    assert!(fixture.store.record_job(&detached, limits, 4).unwrap());
    let card = fixture.store.session_card(fixture.root).unwrap();
    assert!(card.background.running_job);
    assert!(!card.background.standalone_timer);
    assert_eq!(
        version(&fixture),
        16,
        "the first job takes the jobs step, with every other agent step"
    );
    // A second job of the session is over its limit and stays in the
    // foreground, as is one over its root's limit.
    let over = job(&fixture, lease, second);
    assert!(!fixture.store.record_job(&over, limits, 5).unwrap());
    assert_eq!(
        fixture.store.try_record_job(&over, limits, 5).unwrap(),
        quip_store::JobAdmission::Full
    );
    let root_limit = JobLimits {
        per_session: 4,
        per_root: 1,
    };
    assert!(!fixture.store.record_job(&over, root_limit, 5).unwrap());
    assert_eq!(
        fixture.store.try_record_job(&over, root_limit, 5).unwrap(),
        quip_store::JobAdmission::Full
    );
    // Only a started call of the job's run detaches.
    let mut stray = job(&fixture, lease, first);
    stray.run_id = RunId::new();
    assert!(matches!(
        fixture.store.record_job(&stray, JobLimits::default(), 5),
        Err(StoreError::Conflict(_))
    ));

    fixture.reopen();
    let running = fixture.store.running_jobs(Some(fixture.root)).unwrap();
    assert_eq!(running.len(), 1);
    let record = &running[0];
    assert_eq!(record.id, detached.id);
    assert_eq!(record.tool_id, first);
    assert_eq!(record.process, detached.process);
    assert_eq!((record.started_at, record.timeout_at), (3, 120_003));
    assert_eq!(record.state, JobState::Running);
    assert_eq!(
        fixture.store.running_job(fixture.root).unwrap(),
        Some(detached.id)
    );
    let summary = fixture
        .store
        .mailbox_summary(fixture.root, VIEW, 10)
        .unwrap();
    assert_eq!(summary.jobs.len(), 1);
    assert_eq!(summary.jobs[0].id, detached.id);
    assert_eq!(summary.jobs[0].label, "cargo build");

    let output = fixture
        .blobs
        .put(&b"compiling\nerror: oops\n"[..], "text/plain", 64)
        .unwrap();
    let ending = JobEnding::Exited {
        exit_code: Some(101),
        timed_out: false,
        killed: false,
        by_user: false,
        tail: "error: oops\n".into(),
        output: Some(output.clone()),
        notes: Vec::new(),
    };
    let ended = fixture
        .store
        .end_job(detached.id, &ending, 9)
        .unwrap()
        .unwrap();
    assert_eq!(ended.state, JobState::Exited);
    assert_eq!(ended.exit_code, Some(101));
    assert_eq!(ended.output, Some(output.clone()));
    assert_eq!(ended.ended_at, Some(9));
    assert!(fixture.store.running_job(fixture.root).unwrap().is_none());
    // Ending it again changes nothing and sends nothing more.
    let again = fixture.store.end_job(detached.id, &ending, 12).unwrap();
    assert_eq!(again.as_ref(), Some(&ended));
    let inbox = fixture.store.read_agent_inbox(fixture.root, 0, 10).unwrap();
    assert_eq!(inbox.len(), 1);
    let notice = &inbox[0];
    assert_eq!(notice.item.mail.from, fixture.root);
    assert_eq!(notice.item.mail.to, fixture.root);
    assert_eq!(notice.item.mail.kind, MailKind::Status);
    assert_eq!(notice.item.mail.attachments, vec![output.clone()]);
    let body = &notice.item.mail.body;
    assert!(body.contains("failed with exit code 101"), "{body}");
    assert!(body.contains("error: oops"), "{body}");
    assert!(body.contains("captured output is attached"), "{body}");
    let context = notice.context.as_ref().unwrap();
    assert!(!context.quiet, "a job's end wakes its chat");
    assert_eq!(
        context.event,
        Some(MailEvent::JobExited {
            job: detached.id,
            exit_code: Some(101),
            timed_out: false,
            killed_by_user: false,
            tail: "error: oops\n".into(),
            output: Some(output),
        })
    );

    // The finished run's chat wakes for it.
    fixture
        .store
        .execute(
            &CommandRequest::new(Command::SetRunState {
                lease,
                state: RunState::Cancelled,
                reason: None,
            }),
            13,
        )
        .unwrap();
    assert!(fixture.store.agent_wake_pending(fixture.root).unwrap());
}

#[test]
fn a_timeout_kill_or_loss_reads_as_a_known_end() {
    let mut fixture = Fixture::new();
    let lease = fixture.run(fixture.root, fixture.branch);
    let mut texts = Vec::new();
    for (call, ending) in [
        (
            "timeout",
            JobEnding::Exited {
                exit_code: Some(137),
                timed_out: true,
                killed: false,
                by_user: false,
                tail: String::new(),
                output: None,
                notes: Vec::new(),
            },
        ),
        (
            "kill",
            JobEnding::Exited {
                exit_code: Some(137),
                timed_out: false,
                killed: true,
                by_user: true,
                tail: "partial\n".into(),
                output: None,
                notes: Vec::new(),
            },
        ),
        (
            "lost",
            JobEnding::Lost {
                reason: "its process no longer ran".into(),
            },
        ),
    ] {
        let tool = started_bash(&mut fixture, lease, call);
        let detached = job(&fixture, lease, tool);
        assert!(
            fixture
                .store
                .record_job(&detached, JobLimits::default(), 4)
                .unwrap()
        );
        let ended = fixture
            .store
            .end_job(detached.id, &ending, 9)
            .unwrap()
            .unwrap();
        let inbox = fixture.store.read_agent_inbox(fixture.root, 0, 10).unwrap();
        let notice = inbox.last().unwrap();
        texts.push((ended.state, notice.item.mail.body.clone()));
        let event = notice.context.as_ref().unwrap().event.clone().unwrap();
        match ending {
            JobEnding::Exited { by_user, .. } => assert!(matches!(
                event,
                MailEvent::JobExited { killed_by_user, .. } if killed_by_user == by_user
            )),
            JobEnding::Lost { .. } => assert_eq!(event, MailEvent::JobLost { job: detached.id }),
        }
    }
    assert_eq!(texts[0].0, JobState::TimedOut);
    assert!(texts[0].1.contains("reached its timeout"), "{}", texts[0].1);
    assert!(texts[0].1.contains("120-second"), "{}", texts[0].1);
    assert!(texts[0].1.contains("printed nothing"), "{}", texts[0].1);
    assert_eq!(texts[1].0, JobState::Killed);
    assert!(texts[1].1.starts_with("The user killed"), "{}", texts[1].1);
    assert_eq!(texts[2].0, JobState::Lost);
    assert!(texts[2].1.contains("outcome is unknown"), "{}", texts[2].1);
    // None of them leaves a tool call whose outcome is unknown.
    assert!(
        !fixture
            .store
            .session_has_unknown_tool_effects(fixture.root)
            .unwrap()
    );
}

#[test]
fn a_restart_settles_a_call_that_detached_as_detached() {
    let mut fixture = Fixture::new();
    let lease = fixture.run(fixture.root, fixture.branch);
    let detaching = started_bash(&mut fixture, lease, "detaching");
    let other = started_bash(&mut fixture, lease, "other");
    let detached = job(&fixture, lease, detaching);
    assert!(
        fixture
            .store
            .record_job(&detached, JobLimits::default(), 4)
            .unwrap()
    );
    // The daemon stopped before the detaching call settled.
    fixture.reopen();
    fixture.store.recover_interrupted(20).unwrap();
    let tool = fixture.store.get_tool(detaching).unwrap();
    assert_eq!(tool.state, ToolState::Settled);
    let outcome = tool.outcome.unwrap();
    assert!(!outcome.is_error);
    assert_eq!(outcome.structured_content["status"], "detached");
    assert_eq!(
        outcome.structured_content["job"],
        detached.id.to_string().as_str()
    );
    assert_eq!(outcome.structured_content["pid"], 4123);
    assert_eq!(outcome.structured_content["outcome_unknown"], false);
    // A call that had not detached keeps an unknown outcome.
    assert_eq!(
        fixture.store.get_tool(other).unwrap().state,
        ToolState::OutcomeUnknown
    );
    assert_eq!(
        fixture.store.running_job(fixture.root).unwrap(),
        Some(detached.id)
    );
}

#[test]
fn a_journal_with_agents_takes_the_jobs_step_cleanly() {
    let mut fixture = Fixture::new();
    // The first spawn takes the jobs step with the other agent steps.
    let child = fixture.spawn(fixture.root);
    assert_eq!(version(&fixture), 16);
    let question = send(child.id, fixture.root, MailKind::Question, None, "Which?");
    let writer = AgentActor::Session {
        id: child.id,
        lease: fixture.run_agent(&child),
    };
    fixture.operation(writer, &question).unwrap();
    let AgentActor::Session { lease, .. } = writer else {
        unreachable!()
    };
    let tool = started_bash(&mut fixture, lease, "build");
    let mut detached = job(&fixture, lease, tool);
    detached.session_id = child.id;
    assert!(
        fixture
            .store
            .record_job(&detached, JobLimits::default(), 4)
            .unwrap()
    );
    fixture.reopen();
    assert_eq!(version(&fixture), 16);
    // Agents, their mail and the job all read back.
    let agent = fixture.store.get_agent(child.id).unwrap();
    assert_eq!(agent.state, AgentState::Running);
    assert_eq!(
        fixture.store.mailbox_cursor(fixture.root).unwrap().accepted,
        1
    );
    assert_eq!(
        fixture.store.running_job(child.id).unwrap(),
        Some(detached.id)
    );
    assert!(fixture.store.running_job(fixture.root).unwrap().is_none());
}

/// Only a question, a redirect, or anything the user sent, while unread,
/// needs a reply soon enough to detach a long call.
#[test]
fn mail_needs_a_reply_when_it_asks_redirects_or_comes_from_the_user() {
    let mut fixture = Fixture::new();
    let (root, branch) = (fixture.root, fixture.branch);
    let child = fixture.spawn(root);
    let child_lease = fixture.run_agent(&child);
    let root_lease = fixture.run(root, branch);
    let (parent, writer) = (
        AgentActor::Session {
            id: root,
            lease: root_lease,
        },
        AgentActor::Session {
            id: child.id,
            lease: child_lease,
        },
    );
    assert!(!fixture.store.reply_needed_mail(root).unwrap());
    let update = send(child.id, root, MailKind::Update, None, "Halfway there.");
    accepted(fixture.operation(writer, &update).unwrap());
    assert!(!fixture.store.reply_needed_mail(root).unwrap());
    let question = send(child.id, root, MailKind::Question, None, "Which fixture?");
    let question = accepted(fixture.operation(writer, &question).unwrap());
    assert!(fixture.store.reply_needed_mail(root).unwrap());
    consume(
        &mut fixture,
        root,
        branch,
        root_lease,
        question.item.sequence,
    );
    assert!(!fixture.store.reply_needed_mail(root).unwrap());
    // The user, acting as the child, sends an update.
    let user = send(child.id, root, MailKind::Update, None, "Use the second.");
    accepted(fixture.operation(AgentActor::User, &user).unwrap());
    assert!(fixture.store.reply_needed_mail(root).unwrap());

    assert!(!fixture.store.reply_needed_mail(child.id).unwrap());
    let redirect = send(root, child.id, MailKind::Redirect, None, "Stop and test.");
    accepted(fixture.operation(parent, &redirect).unwrap());
    assert!(fixture.store.reply_needed_mail(child.id).unwrap());
}
