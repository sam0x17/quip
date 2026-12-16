//! `mail.wake_claim`: from agent mail's acceptance to the claim of the run
//! it starts for its recipient (performance design 4.9), reported against
//! agent-comms §1.4's bound.
//!
//! The case creates a root chat in the fixture's project directory and
//! spawns a coordinated child of it with the research workspace, as the user
//! does with `/agents`. The fake backend answers every model request with a
//! short final message, so the child's first turn completes and the child
//! finishes; anything that wakes up after it, such as the root on the
//! child's completion notice, runs to its end before the samples start.
//!
//! Each cycle sends the child an update from the user (`AgentCommand` with
//! `Send`, over the socket, as the terminal client sends it) and times from
//! the daemon's reply, which it sends once the mail is committed, to the
//! first `GetActiveRun` reply that shows the child's new run. A connection
//! of its own, opened before the mail is sent, polls about every
//! millisecond. A finished child answers user mail in a one-turn answer run,
//! which §1.4 bounds by the claim (about 200 ms) and the admission queue;
//! user mail is exempt from the spacing between mail-started turns, and
//! nothing else runs, so the queue is empty. The cycle then waits for every
//! run to end before the next. `send_ms` reports the `AgentCommand` round
//! trip itself.

use super::{Bench, Case, Collected, PREDICATE_TIMEOUT, Recorder, millis};
use crate::{Error, fake_backend::Response};
use quip_runtime::Client;
use quip_types::{
    AgentCommandResult, AgentControlRequest, AgentSendArgs, AgentSpawnArgs, AgentUserCommand,
    AgentWorkspaceChoice, BranchId, ClientAction, Command, CommandId, CommandRequest,
    DeliveryDecision, MailKind, RunId, RunState, ServerResult, SessionId,
};
use serde_json::json;
use std::time::{Duration, Instant};

/// agent-comms §1.4's bound for an idle or finished recipient of user mail:
/// the claim, about 200 ms, with an empty queue and no spacing.
pub const WAKE_CLAIM_BOUND_MS: f64 = 200.0;
/// How often the claim is polled for.
const POLL: Duration = Duration::from_millis(1);
/// How long a turn and whatever it wakes may take to end.
const TURN_LIMIT: Duration = Duration::from_secs(60);
/// No run active for this long counts as settled.
const SETTLED: Duration = Duration::from_millis(500);
/// Answers the fake backend keeps queued, more than one cycle's turns.
const QUEUED: usize = 4;
/// The text of every answer.
const ANSWER: &str = "Done.";

pub(super) fn run(bench: &Bench, case: &Case, recorder: &Recorder) -> Collected {
    let mut collected = Collected::new("ms");
    if let Err(error) = cycles(bench, case, &mut collected) {
        collected.problem(format!(
            "{}: {}",
            case.id,
            recorder.redactor.text(&error.to_string())
        ));
    }
    for problem in bench.backend().http().problems() {
        collected.problem(format!("{}: fake backend: {problem}", case.id));
    }
    collected
}

/// The root and its finished child.
struct Chats {
    root: SessionId,
    child: SessionId,
}

fn cycles(bench: &Bench, case: &Case, collected: &mut Collected) -> Result<(), Error> {
    let chats = setup(bench)?;
    if !settle(bench, &chats)? {
        collected.problem(format!(
            "{}: the child's first turn and what it woke did not end within {} s",
            case.id,
            TURN_LIMIT.as_secs()
        ));
        return Ok(());
    }
    for cycle in 0..case.warmups + case.samples {
        let sample = cycle.checked_sub(case.warmups);
        top_up(bench);
        let mut sender = bench.connect()?;
        let mut poller = bench.connect()?;
        let sent = Instant::now();
        let decision = bench.block_on(send(&mut sender, &chats))?;
        let accepted = Instant::now();
        if decision != DeliveryDecision::Wake {
            collected.problem(format!(
                "{}: cycle {cycle}: the mail was not set to wake the child: {decision:?}",
                case.id
            ));
            return Ok(());
        }
        let claimed = bench.block_on(claim(&mut poller, chats.child, PREDICATE_TIMEOUT))?;
        let (claim_ms, run) = match claimed {
            Some((run, at)) => (millis(accepted, at), Some(run)),
            None => (f64::INFINITY, None),
        };
        let send_ms = millis(sent, accepted);
        if let Some(sample) = sample {
            collected.samples.push(claim_ms);
            collected
                .breakdown
                .entry("send_ms")
                .or_default()
                .push(send_ms);
            collected.rows.push(json!({
                "sample": sample,
                "claim_ms": claim_ms,
                "send_ms": send_ms,
            }));
        }
        let Some(run) = run else {
            collected.problem(format!(
                "{}: cycle {cycle}: the child's run was not claimed within {} s",
                case.id,
                PREDICATE_TIMEOUT.as_secs()
            ));
            return Ok(());
        };
        let ended = bench.wait_run(run, TURN_LIMIT)?;
        if ended.state != RunState::Completed {
            collected.problem(format!(
                "{}: cycle {cycle}: the child's answer run ended {:?}",
                case.id, ended.state
            ));
        }
        if !settle(bench, &chats)? {
            collected.problem(format!(
                "{}: cycle {cycle}: runs were still active {} s after the answer run",
                case.id,
                TURN_LIMIT.as_secs()
            ));
            return Ok(());
        }
    }
    Ok(())
}

/// Creates the root and spawns its child, whose first turn starts at once.
/// The root runs in the fixture target's environment, which holds only the
/// fixture's `PATH` and `HOME`, never the harness's.
fn setup(bench: &Bench) -> Result<Chats, Error> {
    top_up(bench);
    let environment = bench.session(bench.target)?.environment;
    let root = SessionId::new();
    let created = bench.request(ClientAction::Execute(Box::new(CommandRequest::new(
        Command::CreateSession {
            id: root,
            branch_id: BranchId::new(),
            parent_id: None,
            cwd: bench.project().display().to_string(),
            name: "Mail root".into(),
            environment,
            tools: None,
        },
    ))))?;
    if !matches!(created, ServerResult::Command(_)) {
        return Err(unexpected("CreateSession", &created));
    }
    let spawned = bench.request(ClientAction::AgentCommand(Box::new(AgentControlRequest {
        id: CommandId::new(),
        session_id: root,
        command: AgentUserCommand::Spawn(Box::new(AgentSpawnArgs {
            context: None,
            effort: None,
            reason: None,
            name: Some("Mail recipient".into()),
            objective: "Report when the fixture has been read.".into(),
            model: None,
            workspace: Some(AgentWorkspaceChoice::Research),
            permissions: None,
        })),
    })))?;
    match spawned {
        ServerResult::AgentCommand(outcome) => match outcome.result {
            AgentCommandResult::Agent(child) => Ok(Chats {
                root,
                child: child.id,
            }),
            other => Err(Error::Fixture(format!("Spawn answered {other:?}"))),
        },
        other => Err(unexpected("Spawn", &other)),
    }
}

/// Keeps answers queued for every model request a cycle makes.
fn top_up(bench: &Bench) {
    let missing = QUEUED.saturating_sub(bench.scripted());
    bench.script((0..missing).map(|_| Response::text(ANSWER)));
}

/// Sends the child an update from the user; returns what acceptance decided.
async fn send(client: &mut Client, chats: &Chats) -> Result<DeliveryDecision, Error> {
    let reply = client
        .request(ClientAction::AgentCommand(Box::new(AgentControlRequest {
            id: CommandId::new(),
            session_id: chats.root,
            command: AgentUserCommand::Send(Box::new(AgentSendArgs {
                recipient: Some(chats.child),
                kind: MailKind::Update,
                body: "The fixture changed; check it again.".into(),
                reply_to: None,
                attachments: Vec::new(),
            })),
        })))
        .await?;
    match reply {
        ServerResult::AgentCommand(outcome) => match outcome.result {
            AgentCommandResult::Mail(mail) => Ok(mail
                .delivery
                .map_or(DeliveryDecision::Unknown, |delivery| delivery.decision)),
            other => Err(Error::Fixture(format!("Send answered {other:?}"))),
        },
        other => Err(unexpected("Send", &other)),
    }
}

/// Polls `session`'s active run until one shows; returns it and when the
/// reply that showed it arrived, or `None` after `timeout`.
async fn claim(
    client: &mut Client,
    session: SessionId,
    timeout: Duration,
) -> Result<Option<(RunId, Instant)>, Error> {
    let deadline = Instant::now() + timeout;
    loop {
        let reply = client
            .request(ClientAction::GetActiveRun {
                session_id: session,
            })
            .await?;
        let at = Instant::now();
        match reply {
            ServerResult::ActiveRun(Some(run)) => return Ok(Some((run.id, at))),
            ServerResult::ActiveRun(None) => {}
            other => return Err(unexpected("GetActiveRun", &other)),
        }
        if at >= deadline {
            return Ok(None);
        }
        tokio::time::sleep(POLL).await;
    }
}

/// Waits until neither chat has had an active run for [`SETTLED`]; false
/// when one is still active after [`TURN_LIMIT`].
fn settle(bench: &Bench, chats: &Chats) -> Result<bool, Error> {
    let deadline = Instant::now() + TURN_LIMIT;
    let mut idle_since = None;
    loop {
        let now = Instant::now();
        let active =
            bench.active_run(chats.root)?.is_some() || bench.active_run(chats.child)?.is_some();
        if active {
            idle_since = None;
        } else if idle_since.get_or_insert(now).elapsed() >= SETTLED {
            return Ok(true);
        }
        if now >= deadline {
            return Ok(false);
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

fn unexpected(action: &str, result: &ServerResult) -> Error {
    Error::Fixture(format!("{action} answered {result:?}"))
}
