//! A background command can finish on either side of a timer's wake claim.

use super::*;
use quip_store::{JobEnding, JobLimits};

const DEADLINE: TimestampMs = 1010;

fn waiting_with_job() -> (Fixture, JobId) {
    let mut f = Fixture::new();
    let lease = f.run(f.root, f.branch);
    let id = jobs::started_bash(&mut f, lease, "build");
    let job = jobs::job(&f, lease, id);
    assert!(f.store.record_job(&job, JobLimits::default(), 4).unwrap());
    f.store
        .execute(
            &CommandRequest::new(Command::SettleTool {
                lease,
                id,
                outcome: ToolOutcome {
                    content: vec![ContentBlock::text(JOB_DETACHED_NOTE)],
                    is_error: false,
                    structured_content: serde_json::json!({"status": "detached", "job": job.id}),
                },
            }),
            5,
        )
        .unwrap();
    timers::arm(&mut f, lease, 10);
    assert!(matches!(
        f.store.advance_input(lease, true, 11).unwrap(),
        InputAdvance::Finished(_)
    ));
    assert_eq!(f.store.send_due_agent_notices(12).unwrap(), Some(DEADLINE));
    (f, job.id)
}

fn exit(f: &mut Fixture, job: JobId, now: TimestampMs) {
    let ending = JobEnding::Exited {
        exit_code: Some(0),
        timed_out: false,
        killed: false,
        by_user: false,
        tail: "build complete".into(),
        output: None,
        notes: Vec::new(),
    };
    f.store.end_job(job, &ending, now).unwrap().unwrap();
}

fn read_exit_and_finish(f: &mut Fixture, lease: RunLease, job: JobId, sequence: MailSequence) {
    let (root, branch) = (f.root, f.branch);
    let inbox = f.store.read_agent_inbox(root, sequence - 1, 8).unwrap();
    assert_eq!(inbox.len(), 1);
    assert!(matches!(
        &inbox[0].context.as_ref().unwrap().event,
        Some(MailEvent::JobExited { job: id, exit_code: Some(0), tail, .. })
            if *id == job && tail == "build complete"
    ));
    consume(f, root, branch, lease, sequence);
    assert!(matches!(
        f.store.advance_input(lease, true, DEADLINE + 10).unwrap(),
        InputAdvance::Finished(_)
    ));
    f.store
        .settle_agent_turn(lease.run_id, DEADLINE + 11)
        .unwrap();
    f.reopen();
    assert_eq!(f.store.send_due_agent_notices(DEADLINE + 20).unwrap(), None);
    let cursor = f.store.mailbox_cursor(root).unwrap();
    assert_eq!(cursor.accepted, sequence);
    assert_eq!(cursor.consumed, sequence);
    assert_eq!(cursor.read, sequence);
    assert_eq!(f.store.agent_wait(root).unwrap(), None);
    assert!(!f.store.agent_wake_pending(root).unwrap());
    assert!(!candidates(f).contains(&root));
}

#[test]
fn job_exit_wins_before_the_claim_even_if_the_timer_already_expired() {
    for expired in [false, true] {
        let (mut f, job) = waiting_with_job();
        let now = if expired {
            assert_eq!(f.store.send_due_agent_notices(DEADLINE).unwrap(), None);
            assert!(f.store.agent_wait_is_ready(f.root).unwrap());
            DEADLINE + 1
        } else {
            DEADLINE - 2
        };
        exit(&mut f, job, now);
        let claim = f
            .store
            .claim_agent_turn(f.root, "fixture-qwen", now + 1)
            .unwrap()
            .unwrap();
        assert!(matches!(
            claim.trigger,
            AgentTurnTrigger::Mailbox { sequence: 1, .. }
        ));
        assert_eq!(f.store.agent_wait(f.root).unwrap(), None);
        read_exit_and_finish(&mut f, claim.run.lease(), job, 1);
    }
}

#[test]
fn job_exit_after_a_timer_claim_reaches_the_awake_turn_once() {
    let (mut f, job) = waiting_with_job();
    let (root, branch) = (f.root, f.branch);
    assert_eq!(f.store.send_due_agent_notices(DEADLINE).unwrap(), None);
    let claim = f
        .store
        .claim_agent_turn(root, "fixture-qwen", DEADLINE)
        .unwrap()
        .unwrap();
    let wait = AgentWait::Timer { timeout_seconds: 1 };
    assert_eq!(claim.trigger, AgentTurnTrigger::WaitResolved { wait });
    let lease = claim.run.lease();
    consume(&mut f, root, branch, lease, 1);
    exit(&mut f, job, DEADLINE + 1);
    assert!(matches!(
        f.store.advance_input(lease, true, DEADLINE + 2).unwrap(),
        InputAdvance::Mail
    ));
    read_exit_and_finish(&mut f, lease, job, 2);
}
