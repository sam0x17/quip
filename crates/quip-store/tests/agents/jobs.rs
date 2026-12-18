//! Detached shell jobs: recording under limits, the status mail an end
//! sends, and a restart that fences a call that had just detached.

use super::*;
use quip_store::{JobEnding, JobLimits, MailView, NewJob};

const VIEW: MailView = MailView::running(PausedRootMail::Hold);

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
fn running_count_includes_jobs_beyond_the_summary_preview() {
    let mut fixture = Fixture::new();
    let lease = fixture.run(fixture.root, fixture.branch);
    for call in ["one", "two", "three"] {
        let tool = started_bash(&mut fixture, lease, call);
        let detached = job(&fixture, lease, tool);
        assert!(
            fixture
                .store
                .record_job(&detached, JobLimits::default(), 4)
                .unwrap()
        );
    }
    let summary = fixture
        .store
        .mailbox_summary(fixture.root, VIEW, 5)
        .unwrap();
    assert_eq!(summary.jobs.len(), MailboxSummary::LINES);
    assert_eq!(summary.running_jobs, 3);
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
