//! Turns: `prompt`, `steer`, `follow_up`, `clear_queue`, `resume_run` and
//! `abort`.
//!
//! A `prompt` that names no extension command starts a turn when the chat
//! has none working, and while one works queues the message for it when the
//! prompt says how (`streamingBehavior` `steer` or `followUp`), as `steer`
//! and `follow_up` always do. After `abort`, a prompt starts a new turn in
//! place of the paused one when the chat can start it over, as the terminal
//! interface's Enter does: a root chat's turn on the active branch that no
//! unfinished goal holds. Any other unfinished turn goes on only with
//! `resume_run`. A turn blocked on a tool call whose effect is unknown, as
//! one a pause cut short is, goes on only once that effect is recorded,
//! which this RPC cannot do: the answer names the command that can, or says
//! that only a new chat goes on when the chat is ephemeral.
//!
//! A slash command that names a prompt template or a skill is expanded by
//! the daemon first, and the turn or the queued message carries the
//! expansion, so a later change to the template cannot alter it. A skill
//! the daemon found but could not read is reported in a `notice`, and the
//! command is then expanded as a template only, or sent as typed. Images
//! arrive as base64 and are uploaded before the command that names them; a
//! queued message names each of its images, `[image 1]` and on, at its end,
//! and the turn takes it without the names unless it has no other text.
//!
//! A start that loses a race with another client, such as a turn started or
//! a message added meanwhile, reads the chat again and decides once more,
//! and so does a queued message whose turn changed. A start the daemon
//! holds back, while the turn it replaces stops or while it runs as many
//! turns as it may, is sent again for up to [`RpcTuning::request`], with a
//! `notice` that says what it waits for.
//!
//! `abort` cancels the prompts, queued messages and resumes read before it
//! that have not sent their command, which answer `cancelled`, as does one
//! of them whose command the daemon then refuses. It stops this process's
//! compactions of the chat, waits for the starts and resumes already sent,
//! then asks the working turn to pause. It then waits, holding no daemon
//! connection, until the turn has stopped working and the event stream has
//! written that change, and answers with the turn's state. `cancel` stops
//! only that wait: the pause stays requested, and `abort` answers
//! `cancelled` with `applied: true`. SIGINT stops the same, for what was
//! read before it, without the wait. The queue is kept: its messages go to
//! the turn that resumes or replaces the paused one, and `clear_queue`
//! takes them back.
//!
//! [`RpcTuning::request`]: crate::rpc::RpcTuning::request

use super::{
    Answer, Data, Receipt,
    events::session_head,
    extensions, fields,
    jobs::{self, ATTEMPTS, FIRST_RETRY, LAST_RETRY, Resend, SAME_ID_PASSES, Unanswered},
};
use crate::{
    prompt::{Attachment, PromptUpload, UserPrompt, markers},
    rpc::{
        Shared,
        events::RunSeen,
        hydrate::chat,
        output::Mark,
        pool::{Lease, Pool},
        requests::{self, Slot, Ticket},
        unexpected,
    },
    turn::{self, ExpansionError, TemplateRequests, template_candidate},
};
use base64::{Engine, engine::general_purpose::STANDARD};
use quip_types::{
    Branch, BranchId, ClientAction, Command, CommandOutcome, CommandRequest, CommandResult,
    EXECUTOR_FINISHING, EventSequence, GoalCard, NodeId, QueuedInputKind, Run, RunId, RunLease,
    RunState, ServerResult, Session, ToolInvocationId, ToolState,
    rpc::{NoticeLevel, RpcError, RpcErrorCode, RpcEvent},
};
use serde::Deserialize;
use serde_json::{Value, json};
use std::{
    collections::HashSet,
    sync::Arc,
    time::{Duration, Instant},
};
use tokio::sync::{RwLock, watch};

/// How often `abort` asks the daemon whether the turn it paused has
/// stopped, in case the event stream cannot show it, as when the bound
/// ephemeral chat is gone.
const ABORT_POLL: Duration = Duration::from_secs(1);

/// The answer to a prompt sent while a turn works without saying how to
/// queue it, worded as the reference agent words it.
const STREAMING: &str = "Agent is already processing. Specify streamingBehavior ('steer' or 'followUp') to queue the message.";
/// The answer to a prompt in a chat whose unfinished turn cannot be started
/// over.
const UNFINISHED: &str = "An unfinished turn is paused; send resume_run to continue it.";
/// Tool calls listed per request when looking for unknown outcomes.
const TOOL_PAGE: u32 = 100;
/// The answer while the turn `abort` paused is still stopping.
const PAUSING: &str = "The turn is still pausing; send the message again once abort has answered.";
const NOT_RUNNING: &str = "No turn is running; send prompt instead.";

const START_UNCONFIRMED: &str =
    "the quip daemon may have started the turn; read the chat before prompting again";
const QUEUE_UNCONFIRMED: &str =
    "the quip daemon may have queued the message; read get_queue before sending it again";
const TAKE_UNCONFIRMED: &str =
    "the quip daemon may have emptied the queue; read get_queue before clearing it again";
const RESUME_UNCONFIRMED: &str =
    "the quip daemon may have resumed the turn; read the chat before resuming again";

/// The turns this process starts or resumes, which `abort` waits for.
#[derive(Default)]
pub(crate) struct Turns {
    /// Held shared by each start and resume while it sends its command, and
    /// alone by `abort` while it finds the turn to pause, so it pauses a
    /// turn being started too.
    gate: RwLock<()>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Message {
    message: String,
    #[serde(default)]
    images: Option<Vec<Image>>,
    #[serde(default)]
    streaming_behavior: Option<Behavior>,
}

/// An upstream image block: `{type: "image", data, mimeType}`. The type is
/// read from the bytes.
#[derive(Deserialize)]
struct Image {
    data: String,
}

#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq)]
enum Behavior {
    #[serde(rename = "steer")]
    Steer,
    #[serde(rename = "followUp")]
    FollowUp,
}

impl Behavior {
    fn kind(self) -> QueuedInputKind {
        match self {
            Self::Steer => QueuedInputKind::Steering,
            Self::FollowUp => QueuedInputKind::FollowUp,
        }
    }
}

/// What a message asks for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Ask {
    /// `prompt`, with how to queue the message while a turn works.
    Prompt(Option<QueuedInputKind>),
    /// `steer` or `follow_up`.
    Queue(QueuedInputKind),
}

/// What a message does, given the chat's state.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Plan {
    /// Start a turn, in place of this paused or interrupted one when given.
    Start(Option<RunLease>),
    /// Queue the message for the working turn.
    Queue {
        lease: RunLease,
        branch_id: BranchId,
        kind: QueuedInputKind,
    },
}

/// The chat as a message reads it before deciding.
struct Chat {
    session: Session,
    branch: Branch,
    /// The chat's unfinished run, if any.
    run: Option<Run>,
    /// Read only for a run that is not working.
    goal: Option<GoalCard>,
}

fn working(state: RunState) -> bool {
    matches!(state, RunState::Running | RunState::Waiting)
}

fn conflict(message: &str) -> RpcError {
    RpcError::new(RpcErrorCode::Conflict, message)
}

fn not_running(message: &str) -> RpcError {
    RpcError::new(RpcErrorCode::NotRunning, message)
}

// Both conflict replies can acquire more specific recovery instructions
// after we inspect the unfinished run's tool calls.
const RESUME_HINT: &str = "; send resume_run to continue it.";

fn blocked(run: &Run) -> RpcError {
    let reason = run
        .reason
        .as_deref()
        .map(|reason| format!(": {reason}"))
        .unwrap_or_default();
    conflict(&format!(
        "The unfinished turn is blocked{reason}{RESUME_HINT}"
    ))
}

/// The answer when the daemon refused a new turn in place of the unfinished
/// one, with the daemon's reason.
fn not_replaced(error: &RpcError) -> RpcError {
    let reason = error
        .message
        .strip_prefix("conflict: ")
        .unwrap_or(&error.message);
    conflict(&format!(
        "An unfinished turn cannot be replaced: {reason}{RESUME_HINT}"
    ))
}

/// The answer for the turn `run`, which goes on only once the effects of
/// `unknown`, its tool calls whose outcome is unknown, are recorded: how to
/// record them in a saved chat, or that an ephemeral chat cannot be helped.
fn unsettled(run: RunId, unknown: &[(ToolInvocationId, String)], ephemeral: bool) -> RpcError {
    let calls = unknown
        .iter()
        .map(|(tool, name)| format!("{name} {tool}"))
        .collect::<Vec<_>>()
        .join(", ");
    let (blocked, what, how) = match unknown {
        [(tool, _)] => (
            "a tool call whose effect is unknown".to_owned(),
            "it",
            format!("record it with `quip run reconcile-effect {run} {tool} succeeded|failed`"),
        ),
        _ => (
            format!("{} tool calls whose effects are unknown", unknown.len()),
            "each",
            format!(
                "record each with `quip run reconcile-effect {run} <tool-id> succeeded|failed`"
            ),
        ),
    };
    let text = if ephemeral {
        format!(
            "The turn is blocked on {blocked} ({calls}). An ephemeral chat's tool calls cannot be recorded from outside the chat; check what {what} did, then send new_session to go on in a new chat."
        )
    } else {
        format!(
            "The turn is blocked on {blocked} ({calls}). Check what {what} did, {how}, then send resume_run."
        )
    };
    conflict(&text)
}

/// The tool calls of `run` whose outcome is unknown, with their names.
async fn unknown_tools(
    pool: &Arc<Pool>,
    run: RunId,
) -> Result<Vec<(ToolInvocationId, String)>, RpcError> {
    let mut lease = pool.general().await?;
    let mut unknown = Vec::new();
    let mut after = None;
    loop {
        let list = ClientAction::ListRunTools {
            run_id: run,
            after,
            limit: TOOL_PAGE,
        };
        let ServerResult::Tools(tools) = lease.request(list).await? else {
            return Err(unexpected("tool calls"));
        };
        unknown.extend(
            tools
                .iter()
                .filter(|tool| tool.state == ToolState::OutcomeUnknown)
                .map(|tool| (tool.id, tool.name.clone())),
        );
        if tools.len() < TOOL_PAGE as usize {
            return Ok(unknown);
        }
        after = tools.last().map(|tool| tool.id);
    }
}

/// `error`, the daemon's or this process's refusal to start or resume a
/// turn while the chat's `run` is unfinished, unless the run waits for the
/// effect of a tool call to be recorded: then the answer says how.
async fn unless_unsettled(pool: &Arc<Pool>, run: Option<&Run>, error: RpcError) -> RpcError {
    let Some(run) = run.filter(|run| !working(run.state) && !run.state.is_terminal()) else {
        return error;
    };
    if error.code != RpcErrorCode::Conflict {
        return error;
    }
    match unknown_tools(pool, run.id).await {
        Ok(unknown) if !unknown.is_empty() => {
            let mut hint = unsettled(run.id, &unknown, pool.binding.ephemeral_chat());
            // Keep the refusal, including a daemon conflict that may give
            // more detail. A plain resume would still fail at this point.
            let reason = error
                .message
                .strip_suffix(RESUME_HINT)
                .unwrap_or(&error.message);
            if reason != "The unfinished turn is blocked" {
                hint.message = format!("{reason}\n{}", hint.message);
            }
            hint
        }
        // A failed look leaves the refusal as it was.
        _ => error,
    }
}

/// Decides what a message does.
fn plan(ask: Ask, chat: &Chat) -> Result<Plan, RpcError> {
    let Some(run) = chat.run.as_ref().filter(|run| !run.state.is_terminal()) else {
        return match ask {
            Ask::Prompt(_) => Ok(Plan::Start(None)),
            Ask::Queue(_) => Err(not_running(NOT_RUNNING)),
        };
    };
    let starts_over = chat.session.parent_id.is_none()
        && run.branch_id == chat.branch.id
        && !chat
            .goal
            .as_ref()
            .is_some_and(|goal| !goal.status.is_terminal());
    match (run.state, ask) {
        (RunState::Running | RunState::Waiting, _) if run.pause_requested => Err(conflict(PAUSING)),
        (RunState::Running | RunState::Waiting, Ask::Prompt(None)) => Err(conflict(STREAMING)),
        (RunState::Running | RunState::Waiting, Ask::Prompt(Some(kind)) | Ask::Queue(kind)) => {
            Ok(Plan::Queue {
                lease: run.lease(),
                branch_id: run.branch_id,
                kind,
            })
        }
        (RunState::Paused | RunState::Interrupted, Ask::Prompt(_)) if starts_over => {
            Ok(Plan::Start(Some(run.lease())))
        }
        (RunState::Blocked, Ask::Prompt(_)) => Err(blocked(run)),
        (_, Ask::Prompt(_)) => Err(conflict(UNFINISHED)),
        (_, Ask::Queue(_)) => Err(not_running(NOT_RUNNING)),
    }
}

/// How an attempt to start a turn or queue a message failed.
enum Attempt {
    /// The daemon refused it because the chat changed since it was read:
    /// nothing was applied, and the message is decided again.
    Refused(RpcError),
    Failed(RpcError),
}

impl From<RpcError> for Attempt {
    fn from(error: RpcError) -> Self {
        Self::Failed(error)
    }
}

// Extensions see the original message before image decoding, template
// expansion and turn selection. Validate before dispatching to them too.
fn ordinary_message(command: &str, record: Value) -> Result<Message, RpcError> {
    let message: Message = fields(command, record)?;
    if markers::marked(&message.message) {
        return Err(RpcError::invalid_request(markers::BLOCKED));
    }
    Ok(message)
}

/// `prompt`: runs the extension command the message names, or starts a
/// turn, or queues the message for the working one.
pub(super) async fn prompt(
    shared: &Arc<Shared>,
    ticket: &Ticket,
    slot: &mut Slot,
    record: Value,
) -> Result<Answer, RpcError> {
    let message = ordinary_message("prompt", record)?;
    if let Some(answer) = extensions::prompt(shared, ticket, slot, &message.message).await? {
        return Ok(answer);
    }
    let kind = message.streaming_behavior.map(Behavior::kind);
    turn(shared, ticket, Ask::Prompt(kind), message).await
}

/// `steer` and `follow_up`: queues the message for the working turn.
pub(super) async fn queue(
    shared: &Arc<Shared>,
    ticket: &Ticket,
    command: &str,
    record: Value,
) -> Result<Answer, RpcError> {
    let message = ordinary_message(command, record)?;
    extensions::refuse_queued(shared, &message.message).await?;
    let kind = match command {
        "steer" => QueuedInputKind::Steering,
        _ => QueuedInputKind::FollowUp,
    };
    turn(shared, ticket, Ask::Queue(kind), message).await
}

/// The message with its images, checked against the prompt limits.
fn user_prompt(message: String, images: Vec<Image>) -> Result<UserPrompt, RpcError> {
    let attachments = images
        .into_iter()
        .enumerate()
        .map(|(index, image)| {
            let number = index + 1;
            let bytes = STANDARD.decode(image.data.as_bytes()).map_err(|error| {
                RpcError::invalid_request(format!("Image {number} is not valid base64: {error}"))
            })?;
            Attachment::image(format!("[image {number}]"), bytes)
                .map_err(|error| RpcError::invalid_request(format!("Image {number}: {error}")))
        })
        .collect::<Result<Vec<_>, _>>()?;
    let prompt = UserPrompt::new(message, attachments);
    prompt
        .validate_limits()
        .map_err(|error| RpcError::invalid_request(error.to_string()))?;
    Ok(prompt)
}

/// Starts a turn with the message or queues it, as the chat's state
/// decides, reading the chat again once when the daemon refuses the change
/// because the chat moved on.
async fn turn(
    shared: &Arc<Shared>,
    ticket: &Ticket,
    ask: Ask,
    message: Message,
) -> Result<Answer, RpcError> {
    let prompt = user_prompt(message.message, message.images.unwrap_or_default())?;
    let pool = shared.pool();
    let mut expansion = None;
    let mut uploaded = HashSet::new();
    let mut again = true;
    loop {
        let chat = read(&pool).await?;
        let plan = match plan(ask, &chat) {
            Ok(plan) => plan,
            Err(error) => return Err(unless_unsettled(&pool, chat.run.as_ref(), error).await),
        };
        let expanded = match &expansion {
            Some(expanded) => expanded,
            None => expansion.insert(expand(shared, &pool, &prompt).await?),
        };
        let mut sending = Sending {
            shared,
            ticket,
            pool: &pool,
            prompt: &prompt,
            expanded: expanded.as_deref(),
            uploaded: &mut uploaded,
        };
        let attempt = match plan {
            Plan::Start(supersede) => sending.start(&chat, supersede).await,
            Plan::Queue {
                lease,
                branch_id,
                kind,
            } => sending.queue(&chat, lease, branch_id, kind).await,
        };
        match attempt {
            Ok(answer) => return Ok(answer),
            // Nothing was applied, so `cancel` and `abort` stop the message
            // until it sends its next command.
            Err(Attempt::Refused(_)) if again => {
                ticket.reopen();
                again = false;
            }
            Err(Attempt::Refused(error)) => {
                let error = match plan {
                    Plan::Start(Some(_)) if error.code == RpcErrorCode::Conflict => {
                        not_replaced(&error)
                    }
                    _ => error,
                };
                return Err(unless_unsettled(&pool, chat.run.as_ref(), error).await);
            }
            Err(Attempt::Failed(error)) => return Err(error),
        }
    }
}

/// Reads the chat, its active branch and its unfinished run, with the goal
/// when the run is not working.
async fn read(pool: &Arc<Pool>) -> Result<Chat, RpcError> {
    let session_id = pool.binding.session_id;
    let mut lease = pool.general().await?;
    let (session, branch) = chat(&mut lease, session_id).await?;
    let ServerResult::ActiveRun(run) = lease
        .request(ClientAction::GetActiveRun { session_id })
        .await?
    else {
        return Err(unexpected("run"));
    };
    let goal = match &run {
        Some(run) if !working(run.state) => {
            let ServerResult::GoalCard(goal) = lease
                .request(ClientAction::GetGoalCard { session_id })
                .await?
            else {
                return Err(unexpected("goal"));
            };
            goal
        }
        _ => None,
    };
    Ok(Chat {
        session,
        branch,
        run,
        goal,
    })
}

/// Writes a `notice` record.
async fn notice(shared: &Shared, level: NoticeLevel, text: String) {
    let record = RpcEvent::Notice { level, text };
    let line = serde_json::to_vec(&record).expect("records serialize");
    shared.output.event(line).await;
}

impl TemplateRequests for Lease {
    type Error = RpcError;

    fn ask(
        &mut self,
        action: ClientAction,
    ) -> impl Future<Output = Result<ServerResult, RpcError>> + Send {
        self.request(action)
    }

    fn invalid(error: &RpcError) -> Option<&str> {
        (error.code == RpcErrorCode::InvalidRequest).then_some(error.message.as_str())
    }
}

/// The daemon's expansion of the message's slash command, when it names a
/// prompt template or a skill, as print mode expands it. A skill the daemon
/// found but could not read is a warning `notice` with the daemon's reason.
async fn expand(
    shared: &Shared,
    pool: &Arc<Pool>,
    prompt: &UserPrompt,
) -> Result<Option<String>, RpcError> {
    if prompt
        .template_input()
        .and_then(template_candidate)
        .is_none()
    {
        return Ok(None);
    }
    let mut lease = pool.general().await?;
    let mut warning = None;
    let session_id = pool.binding.session_id;
    let report = |message: &str| warning = Some(message.to_owned());
    let expansion =
        turn::expand_template(&mut lease, session_id, prompt, template_candidate, report).await;
    drop(lease);
    if let Some(warning) = warning {
        notice(shared, NoticeLevel::Warning, warning).await;
    }
    expansion.map_err(|error| match error {
        ExpansionError::Request(error) => error,
        ExpansionError::WrongResponse => unexpected("prompt expansion"),
        ExpansionError::TooLarge => RpcError::invalid_request("The expanded prompt exceeds 4 MiB."),
        ExpansionError::Empty => RpcError::invalid_request("The expanded prompt is empty."),
    })
}

/// A message on its way to the daemon.
struct Sending<'a> {
    shared: &'a Arc<Shared>,
    ticket: &'a Ticket,
    pool: &'a Arc<Pool>,
    prompt: &'a UserPrompt,
    expanded: Option<&'a str>,
    /// The digests uploaded so far.
    uploaded: &'a mut HashSet<String>,
}

impl Sending<'_> {
    /// Uploads what the daemon does not have from this message yet.
    async fn upload(&mut self, uploads: &[PromptUpload]) -> Result<(), RpcError> {
        let uploads = uploads
            .iter()
            .filter(|upload| !self.uploaded.contains(&upload.reference.sha256))
            .collect::<Vec<_>>();
        if uploads.is_empty() {
            return Ok(());
        }
        let mut lease = self.pool.general().await?;
        for upload in uploads {
            let stored = lease.request(upload.action()).await?;
            upload
                .check(&stored)
                .map_err(|error| RpcError::new(RpcErrorCode::Internal, error.to_string()))?;
            self.uploaded.insert(upload.reference.sha256.clone());
        }
        Ok(())
    }

    /// Starts a turn with the message, in place of `supersede` when given.
    async fn start(&mut self, chat: &Chat, supersede: Option<RunLease>) -> Result<Answer, Attempt> {
        let (message, uploads) = self
            .prompt
            .prepare_with_text(self.expanded)
            .map_err(|error| RpcError::invalid_request(error.to_string()))?;
        self.upload(&uploads).await?;
        let run_id = RunId::new();
        let begin = Command::BeginTurn {
            id: run_id,
            session_id: chat.session.id,
            branch_id: chat.branch.id,
            expected_revision: chat.branch.context_revision,
            user_node_id: NodeId::new(),
            message,
            from_queue: None,
            supersede,
        };
        let action = ClientAction::StartTurn(Box::new(CommandRequest::new(begin)));
        let outcome = {
            let _gate = self.shared.turns.gate.read().await;
            self.ticket.submit()?;
            let waiting = "Waiting for the paused turn to stop; the new turn starts next.";
            send(self.shared, self.ticket, self.pool, &action, waiting).await?
        };
        Ok(Answer {
            data: Data::Value(json!({"disposition": "started", "runId": run_id.to_string()})),
            receipt: Some(Receipt::of(&outcome)),
            through: Some(Mark::new(self.pool.binding.generation, outcome.last_event)),
        })
    }

    /// Queues the message for the working turn. Its images are named at
    /// the end of its text, as the queue keeps only the files its text
    /// names, and the message the turn takes is the text without them. A
    /// message of images alone has their names as its text, which the turn
    /// takes, since a queued message needs text.
    async fn queue(
        &mut self,
        chat: &Chat,
        lease: RunLease,
        branch_id: BranchId,
        kind: QueuedInputKind,
    ) -> Result<Answer, Attempt> {
        let invalid = |error: crate::RuntimeError| RpcError::invalid_request(error.to_string());
        let mut expanded = self
            .expanded
            .map(|text| self.prompt.expand_body(text))
            .transpose()
            .map_err(invalid)?;
        let mut prompt = self.prompt.clone();
        if !prompt.attachments.is_empty() {
            let labels = prompt
                .attachments
                .iter()
                .map(|file| file.item.label.as_str())
                .collect::<Vec<_>>()
                .join(" ");
            if prompt.text.trim().is_empty() {
                prompt.text = labels;
            } else {
                expanded.get_or_insert_with(|| prompt.text.clone());
                prompt.text.push(' ');
                prompt.text.push_str(&labels);
            }
        }
        let (input, uploads) = prompt
            .prepare_queued(kind, expanded.as_deref())
            .map_err(invalid)?;
        self.upload(&uploads).await?;
        let queued = input.id;
        let action = ClientAction::Execute(Box::new(CommandRequest::new(Command::QueueInput {
            session_id: chat.session.id,
            branch_id,
            lease,
            input,
        })));
        self.ticket.submit()?;
        let outcome = match jobs::persist(self.pool, &action, Resend::Start).await {
            Ok(ServerResult::Command(outcome)) => *outcome,
            Ok(_) => return Err(unexpected("command").into()),
            // The turn changed or began pausing before the message was
            // queued: nothing was queued.
            Err(Unanswered { error, .. }) if error.code == RpcErrorCode::Conflict => {
                return Err(Attempt::Refused(error));
            }
            Err(unanswered) => return Err(jobs::unstarted(unanswered, QUEUE_UNCONFIRMED).into()),
        };
        Ok(Answer {
            data: Data::Value(json!({"disposition": "queued", "queuedId": queued.to_string()})),
            receipt: Some(Receipt::of(&outcome)),
            through: Some(Mark::new(self.pool.binding.generation, outcome.last_event)),
        })
    }
}

/// Sends a turn's start or resume, again while the daemon cannot be
/// reached, a few times, and while it answers that the same command passes
/// later, for up to [`RpcTuning::request`](crate::rpc::RpcTuning::request),
/// with a `notice` for each reason it gives: `waiting` while the turn the
/// command replaces or resumes stops. An `abort` read after the `ticket`'s
/// request stops that wait, since the daemon accepted nothing. A refusal
/// because the chat changed is [`Attempt::Refused`].
async fn send(
    shared: &Shared,
    ticket: &Ticket,
    pool: &Arc<Pool>,
    action: &ClientAction,
    waiting: &str,
) -> Result<CommandOutcome, Attempt> {
    let unconfirmed = match action {
        ClientAction::ResumeTurn(_) => RESUME_UNCONFIRMED,
        _ => START_UNCONFIRMED,
    };
    let deadline = Instant::now() + shared.tuning.request;
    let mut wait = FIRST_RETRY;
    let mut unreachable = 0;
    let mut maybe_sent = false;
    let mut told = None;
    loop {
        let error = match pool.general().await {
            // Nothing was sent.
            Err(error) => error,
            Ok(mut lease) => match lease.request(action.clone()).await {
                Ok(ServerResult::Command(outcome)) => return Ok(*outcome),
                Ok(_) => return Err(unexpected("command").into()),
                Err(error) => {
                    maybe_sent |= matches!(
                        error.code,
                        RpcErrorCode::DaemonUnavailable | RpcErrorCode::DaemonTimeout
                    );
                    error
                }
            },
        };
        // The daemon answers a command it applied from its receipt, so a
        // refusal means nothing was applied, whatever an earlier send did.
        let held = error.code == RpcErrorCode::Busy && error.message.ends_with(SAME_ID_PASSES);
        match error.code {
            RpcErrorCode::DaemonUnavailable | RpcErrorCode::DaemonTimeout
                if unreachable + 1 < ATTEMPTS =>
            {
                unreachable += 1;
            }
            RpcErrorCode::Busy if held && Instant::now() + wait < deadline => {
                if told.as_ref() != Some(&error.message) {
                    let text = if error.message == EXECUTOR_FINISHING {
                        waiting.to_owned()
                    } else {
                        let reason = error.message.trim_end_matches(SAME_ID_PASSES);
                        format!(
                            "Waiting for the quip daemon: {}.",
                            reason.trim_end_matches([';', ' '])
                        )
                    };
                    notice(shared, NoticeLevel::Info, text).await;
                    told = Some(error.message.clone());
                }
            }
            RpcErrorCode::Busy if held => return Err(error.into()),
            RpcErrorCode::Conflict | RpcErrorCode::Busy => return Err(Attempt::Refused(error)),
            _ => {
                let unanswered = Unanswered { error, maybe_sent };
                return Err(jobs::unstarted(unanswered, unconfirmed).into());
            }
        }
        tokio::select! {
            () = tokio::time::sleep(wait) => {}
            () = ticket.aborted(), if held => return Err(requests::cancelled().into()),
        }
        wait = (wait * 2).min(LAST_RETRY);
    }
}

/// `clear_queue`: takes every message queued on the active branch and
/// answers with their texts.
pub(super) async fn clear_queue(shared: &Arc<Shared>, ticket: &Ticket) -> Result<Answer, RpcError> {
    let pool = shared.pool();
    let session_id = pool.binding.session_id;
    let (_, branch) = chat(&mut pool.general().await?, session_id).await?;
    // This RPC has no draft. A whole queue of originals plus separators fits one frame.
    let take = Command::TakeQueuedInputs {
        session_id,
        branch_id: branch.id,
        max_bytes: quip_types::MAX_FRAME_BYTES,
    };
    let action = ClientAction::Execute(Box::new(CommandRequest::new(take)));
    ticket.submit()?;
    let outcome = match jobs::persist(&pool, &action, Resend::Start).await {
        Ok(ServerResult::Command(outcome)) => *outcome,
        Ok(_) => return Err(unexpected("command")),
        Err(unanswered) => return Err(jobs::unstarted(unanswered, TAKE_UNCONFIRMED)),
    };
    let CommandResult::TakenInputs(inputs) = &outcome.result else {
        return Err(unexpected("queue"));
    };
    let (mut steering, mut follow_up) = (Vec::new(), Vec::new());
    for input in inputs {
        // The text the turn would have taken: a template's frozen
        // expansion, or the message without the names of its images.
        let text = input
            .expanded
            .as_ref()
            .unwrap_or(&input.text)
            .complete()
            .ok_or_else(|| unexpected("queue text"))?;
        match input.kind {
            QueuedInputKind::Steering => steering.push(text),
            QueuedInputKind::FollowUp => follow_up.push(text),
        }
    }
    Ok(Answer {
        data: Data::Value(json!({"steering": steering, "followUp": follow_up})),
        receipt: Some(Receipt::of(&outcome)),
        through: Some(Mark::new(pool.binding.generation, outcome.last_event)),
    })
}

/// `resume_run`: continues the chat's paused, blocked or interrupted turn.
pub(super) async fn resume_run(shared: &Arc<Shared>, ticket: &Ticket) -> Result<Answer, RpcError> {
    let pool = shared.pool();
    let session_id = pool.binding.session_id;
    let ServerResult::ActiveRun(run) = pool
        .general()
        .await?
        .request(ClientAction::GetActiveRun { session_id })
        .await?
    else {
        return Err(unexpected("run"));
    };
    let run = match run {
        Some(run) if working(run.state) => {
            return Err(conflict("The turn is already running."));
        }
        Some(run) if !run.state.is_terminal() => run,
        _ => return Err(not_running("No unfinished turn to resume.")),
    };
    let resume = Command::ResumeRun {
        run_id: run.id,
        expected_epoch: run.epoch,
    };
    let action = ClientAction::ResumeTurn(Box::new(CommandRequest::new(resume)));
    let sent = {
        let _gate = shared.turns.gate.read().await;
        ticket.submit()?;
        let waiting = "Waiting for the paused turn to stop; it resumes next.";
        send(shared, ticket, &pool, &action, waiting).await
    };
    let outcome = match sent {
        Ok(outcome) => outcome,
        Err(Attempt::Refused(error)) => {
            return Err(unless_unsettled(&pool, Some(&run), error).await);
        }
        Err(Attempt::Failed(error)) => return Err(error),
    };
    Ok(Answer {
        data: Data::Value(json!({"runId": run.id.to_string()})),
        receipt: Some(Receipt::of(&outcome)),
        through: Some(Mark::new(pool.binding.generation, outcome.last_event)),
    })
}

/// What `abort` and SIGINT stopped.
pub(crate) struct Stopped {
    /// Whether anything was stopped: a prompt or queued message, a
    /// compaction or a turn.
    pub any: bool,
    /// The turn asked to pause.
    turn: Option<Pausing>,
}

/// A turn asked to pause, and where the chat's journal was before it was
/// read: any later change of the turn shows in the events after it.
struct Pausing {
    /// The connections of the chat the turn is in.
    pool: Arc<Pool>,
    run: RunId,
    floor: EventSequence,
}

impl Pausing {
    /// Whether the event stream has shown the turn stop working, or moved
    /// on to another chat.
    fn shown(&self, seen: &RunSeen) -> bool {
        seen.generation != self.pool.binding.generation
            || (seen.seq > self.floor
                && seen
                    .run
                    .is_some_and(|(run, state)| run != self.run || !working(state)))
    }

    /// Waits until the turn has stopped working, and returns the event the
    /// answer follows: the one the stream showed it in, or the chat's head
    /// when the daemon said so first.
    async fn stopped(&self, runs: &mut watch::Receiver<RunSeen>) -> Result<Mark, RpcError> {
        let pool = &self.pool;
        let generation = pool.binding.generation;
        let mut streaming = true;
        loop {
            let seen = *runs.borrow_and_update();
            if self.shown(&seen) {
                return Ok(Mark::new(generation, seen.seq));
            }
            tokio::select! {
                changed = runs.changed(), if streaming => streaming = changed.is_ok(),
                () = tokio::time::sleep(ABORT_POLL) => {
                    let run = active_run(pool).await?;
                    if run.is_none_or(|run| run.id != self.run || !working(run.state)) {
                        return Ok(Mark::new(generation, session_head(pool).await?));
                    }
                }
            }
        }
    }
}

async fn active_run(pool: &Arc<Pool>) -> Result<Option<Run>, RpcError> {
    let session_id = pool.binding.session_id;
    match pool
        .control(ClientAction::GetActiveRun { session_id })
        .await?
    {
        ServerResult::ActiveRun(run) => Ok(run),
        _ => Err(unexpected("run")),
    }
}

/// A retry abort leaves other work, including an ordinary wait, alone.
pub(super) async fn abort_retry(shared: &Arc<Shared>, ticket: &Ticket) -> super::Outcome {
    let pool = shared.pool();
    pool.binding.check()?;
    let _guard = shared.turns.gate.write().await;
    ticket.submit()?;
    let session_id = pool.binding.session_id;
    match pool
        .control(ClientAction::CancelScheduledRetry { session_id })
        .await?
    {
        ServerResult::ActiveRun(_) => Ok(Data::None),
        _ => Err(unexpected("scheduled retry")),
    }
}

async fn pause(pool: &Arc<Pool>, run: &Run) -> Result<(), RpcError> {
    if run.pause_requested {
        return Ok(());
    }
    let command = Command::RequestRunPause { lease: run.lease() };
    let action = ClientAction::CancelTurn(Box::new(CommandRequest::new(command)));
    match pool.control(action).await {
        Ok(_) => Ok(()),
        // Another client may have paused or resumed the run first.
        Err(error) if error.code == RpcErrorCode::Conflict => Ok(()),
        Err(error) => Err(error),
    }
}

/// Stops what `abort` stops, without waiting for the turn: cancels the
/// prompts, queued messages and resumes that have not sent their command,
/// stops this process's compactions of the chat, waits for the starts and
/// resumes being sent, and asks the working turn to pause.
///
/// It stops the turn input read before the request numbered `before`, as
/// [`Requests::abort_turns`](crate::rpc::requests::Requests::abort_turns)
/// does.
pub(crate) async fn stop(shared: &Arc<Shared>, before: u64) -> Result<Stopped, RpcError> {
    let cancelled = shared.requests.abort_turns(before);
    let pool = shared.pool();
    let compactions = shared.jobs.abort_compactions(pool.binding.session_id);
    pool.binding.check()?;
    let gate = shared.turns.gate.write().await;
    let floor = session_head(&pool).await?;
    let run = active_run(&pool).await?.filter(|run| working(run.state));
    if let Some(run) = &run {
        pause(&pool, run).await?;
    }
    drop(gate);
    Ok(Stopped {
        any: cancelled > 0 || compactions > 0 || run.is_some(),
        turn: run.map(|run| Pausing {
            pool,
            run: run.id,
            floor,
        }),
    })
}

/// `abort`: stops the turn, and answers once it has stopped working with
/// its state, and the goal's when the chat has one.
pub(super) async fn abort(shared: &Arc<Shared>, ticket: &Ticket) -> Result<Answer, RpcError> {
    // What abort asks stays asked: from here on `cancel` stops only the
    // wait, and abort answers that it did.
    ticket.submit()?;
    let mut runs = shared.events.runs();
    let stopped = stop(shared, ticket.seq()).await?;
    let Some(pausing) = stopped.turn else {
        return Ok(Data::Value(json!({})).into());
    };
    let through = tokio::select! {
        biased;
        () = ticket.cancelled() => return Err(requests::cancelled().applied()),
        through = pausing.stopped(&mut runs) => through?,
    };
    let pool = &pausing.pool;
    let ServerResult::Run(run) = pool
        .control(ClientAction::GetRun {
            run_id: pausing.run,
        })
        .await?
    else {
        return Err(unexpected("run"));
    };
    let ServerResult::GoalCard(goal) = pool
        .control(ClientAction::GetGoalCard {
            session_id: run.session_id,
        })
        .await?
    else {
        return Err(unexpected("goal"));
    };
    let mut data = json!({"runId": run.id.to_string(), "state": run.state});
    if let Some(goal) = goal {
        data["goal"] = json!({"objective": goal.objective, "status": goal.status});
    }
    Ok(Answer {
        data: Data::Value(data),
        receipt: None,
        through: Some(through),
    })
}

#[cfg(test)]
#[path = "prompt_tests.rs"]
mod tests;
