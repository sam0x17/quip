//! The jobs the daemon runs for a command: `compact`, `bash` and
//! `abort_bash`.
//!
//! `compact` and `bash` start in the order of the changes, then give up
//! their place and follow the job on general connections until it ends:
//! a compaction every 250 ms, a shell every 100 ms. Once started, `cancel`
//! asks the daemon to stop the job, and the command answers when the job
//! has ended: `compact` fails `cancelled`, while `bash` succeeds with
//! `cancelled: true`. `abort` stops the bound chat's compactions the same
//! way. A command dropped without `cancel`, as when the host leaves, leaves
//! the job running.
//!
//! Every request names its job, so one the daemon could not be reached
//! for, or was too busy to take, is sent again: a poll until the daemon
//! answers, a start a few times while the daemon's queue is full. A job
//! that may have started never fails `retryable`, since sending the
//! command again would start a second job.
//!
//! `bash` writes the shell's output as `bash_execution_update {id, delta}`
//! records, taken exactly from the running output's byte offsets. Output
//! that fell between two polls is skipped, and the next record says
//! `"gap": true`. When the command ends, the records finish its output:
//! from the final output up to the notes Quip adds about how the command
//! ended, or, when the final one is shortened, from the full captured output
//! at the raw byte the daemon says the last poll's output ended on, or with
//! a last `gap` record when neither can continue them exactly.

use super::{Answer, Data, Outcome, Request, fields};
use crate::rpc::{
    Shared,
    events::{Delta, Manual, delta},
    hydrate::chat,
    output::Mark,
    pool::Pool,
    requests::{Slot, Ticket},
    unexpected,
};
use quip_types::{
    BlobRef, ClientAction, CommandId, CompactionAction, CompactionRequest, CompactionStatus,
    MAX_BLOB_CHUNK_BYTES, MAX_COMPACTION_INSTRUCTIONS_BYTES, NodeId, NodePayload, ServerResult,
    SessionId, UserShellAction, UserShellRecord, UserShellRequest, UserShellScope, UserShellStatus,
    rpc::{RpcBlobRef, RpcError, RpcErrorCode},
};
use serde::Deserialize;
use serde_json::{Map, Value, json};
use std::{
    collections::{HashMap, HashSet},
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::sync::watch;

const COMPACTION_POLL: Duration = Duration::from_millis(250);
const SHELL_POLL: Duration = Duration::from_millis(100);
/// The first wait before a request the daemon did not answer is sent again,
/// doubled after each failure.
pub(super) const FIRST_RETRY: Duration = Duration::from_millis(100);
pub(super) const LAST_RETRY: Duration = Duration::from_secs(2);
/// Sends of a job's start, which holds up the changes read after it, and of
/// a read once the job has ended.
pub(super) const ATTEMPTS: usize = 5;
/// How the daemon ends a `busy` refusal that the same request passes once
/// its queue has room.
pub(super) const SAME_ID_PASSES: &str = "retry the same command ID";

/// The jobs this process runs: the compactions `get_state` reports and
/// `abort` stops, and the shells `abort_bash` stops.
#[derive(Default)]
pub(crate) struct Jobs {
    /// Each compaction's chat and switch, which `abort` turns on.
    compactions: Mutex<HashMap<CommandId, (SessionId, watch::Sender<bool>)>>,
    /// Each shell's switch, which `abort_bash` turns on.
    shells: Mutex<HashMap<CommandId, watch::Sender<bool>>>,
}

impl Jobs {
    /// Whether this process runs a compaction of the chat.
    pub fn compacting(&self, session_id: SessionId) -> bool {
        self.compactions
            .lock()
            .expect("job lock")
            .values()
            .any(|(session, _)| *session == session_id)
    }

    /// Asks every compaction of the chat this process runs to stop, and
    /// returns how many there were.
    pub fn abort_compactions(&self, session_id: SessionId) -> usize {
        let compactions = self.compactions.lock().expect("job lock");
        let mut aborted = 0;
        for (session, switch) in compactions.values() {
            if *session == session_id {
                switch.send_replace(true);
                aborted += 1;
            }
        }
        aborted
    }

    /// Asks every shell this process runs to stop, and returns their IDs.
    fn abort_shells(&self) -> HashSet<CommandId> {
        let shells = self.shells.lock().expect("job lock");
        for switch in shells.values() {
            switch.send_replace(true);
        }
        shells.keys().copied().collect()
    }
}

/// A job in one of [`Jobs`]' lists, removed when dropped.
struct Listed<'a, V> {
    list: &'a Mutex<HashMap<CommandId, V>>,
    id: CommandId,
}

impl<'a, V> Listed<'a, V> {
    fn new(list: &'a Mutex<HashMap<CommandId, V>>, id: CommandId, value: V) -> Self {
        list.lock().expect("job lock").insert(id, value);
        Self { list, id }
    }
}

impl<V> Drop for Listed<'_, V> {
    fn drop(&mut self) {
        self.list.lock().expect("job lock").remove(&self.id);
    }
}

/// How [`persist`] sends a request again.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Resend {
    /// A job's start, at most [`ATTEMPTS`] times: again while the daemon
    /// cannot be reached or answers that its queue is full. Any other
    /// `busy` refuses the job.
    Start,
    /// A read once the job has ended, at most [`ATTEMPTS`] times: again
    /// while the daemon cannot be reached or is busy.
    Read,
    /// `Inspect` or `Cancel` of a running job, until the daemon answers:
    /// again while it cannot be reached or is busy.
    Poll,
}

/// A request [`persist`] could not get answered.
#[derive(Debug)]
pub(super) struct Unanswered {
    pub error: RpcError,
    /// A send may have reached the daemon, which then lost its answer.
    pub maybe_sent: bool,
}

impl From<Unanswered> for RpcError {
    fn from(unanswered: Unanswered) -> Self {
        unanswered.error
    }
}

/// Sends `action` on a general connection, again with backoff as `resend`
/// allows. Every action sent this way carries its job's ID, so a send that
/// reached the daemon before the connection broke is answered the same way
/// again, and one the daemon refused as busy did nothing.
pub(super) async fn persist(
    pool: &Arc<Pool>,
    action: &ClientAction,
    resend: Resend,
) -> Result<ServerResult, Unanswered> {
    let mut wait = FIRST_RETRY;
    let mut attempt = 0;
    let mut maybe_sent = false;
    loop {
        attempt += 1;
        let error = match pool.general().await {
            // Nothing was sent, as when the daemon at its connection cap
            // leaves the handshake unanswered.
            Err(error) => error,
            Ok(mut lease) => match lease.request(action.clone()).await {
                Ok(result) => return Ok(result),
                Err(error) => {
                    maybe_sent |= matches!(
                        error.code,
                        RpcErrorCode::DaemonUnavailable | RpcErrorCode::DaemonTimeout
                    );
                    error
                }
            },
        };
        let again = match error.code {
            RpcErrorCode::DaemonUnavailable | RpcErrorCode::DaemonTimeout => true,
            RpcErrorCode::Busy => {
                resend != Resend::Start || error.message.ends_with(SAME_ID_PASSES)
            }
            _ => false,
        };
        if !again || (resend != Resend::Poll && attempt >= ATTEMPTS) {
            return Err(Unanswered { error, maybe_sent });
        }
        tokio::time::sleep(wait).await;
        wait = (wait * 2).min(LAST_RETRY);
    }
}

/// `error`, for a job that may have run, as an answer the host must not
/// send again: a new command would start another job. A refusal that is
/// not retryable keeps its code.
fn settled(error: RpcError, note: &str) -> RpcError {
    let code = if error.code.retryable() {
        RpcErrorCode::Internal
    } else {
        error.code
    };
    RpcError::new(code, format!("{}; {note}", error.message))
}

/// The answer of a job's start that failed. A start the daemon may have run
/// without its answer arriving is not retryable.
pub(super) fn unstarted(unanswered: Unanswered, note: &str) -> RpcError {
    match unanswered {
        Unanswered {
            error,
            maybe_sent: true,
        } if error.code.retryable() => settled(error, note),
        Unanswered { error, .. } => error,
    }
}

/// Where the event stream must reach before a job's answer: the chat's
/// journal head after the job ended. A job whose head cannot be read is
/// answered without waiting, since its result is known.
async fn head(pool: &Arc<Pool>) -> Option<Mark> {
    let wait = ClientAction::WaitEvents {
        session_id: pool.binding.session_id,
        after: 0,
        limit: 0,
        preview: None,
        wait_ms: 0,
    };
    match persist(pool, &wait, Resend::Read).await {
        Ok(ServerResult::EventWait(wait)) => {
            Some(Mark::new(pool.binding.generation, wait.session_head))
        }
        _ => None,
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Compact {
    #[serde(default)]
    custom_instructions: Option<String>,
}

/// `compact`: summarizes the chat's older context into a checkpoint, as
/// `/compact` does, and answers with the summary once the job ends.
pub(super) async fn compact(
    shared: &Arc<Shared>,
    ticket: &Ticket,
    slot: &mut Slot,
    record: Value,
) -> Result<Answer, RpcError> {
    let Compact {
        custom_instructions,
    } = fields("compact", record)?;
    let instructions = custom_instructions.filter(|text| !text.is_empty());
    if instructions
        .as_ref()
        .is_some_and(|text| text.len() > MAX_COMPACTION_INSTRUCTIONS_BYTES || text.contains('\0'))
    {
        return Err(RpcError::invalid_request(format!(
            "Compaction instructions must be valid text up to {MAX_COMPACTION_INSTRUCTIONS_BYTES} bytes."
        )));
    }
    let pool = shared.pool();
    let session_id = pool.binding.session_id;
    let (session, branch) = chat(&mut pool.general().await?, session_id).await?;
    let request = CompactionRequest {
        id: CommandId::new(),
        session_id,
        expected_revision: session.metadata_revision,
        expected_context_revision: branch.context_revision,
        summary_node_id: NodeId::new(),
        instructions,
    };
    ticket.submit()?;
    let (switch, mut aborted) = watch::channel(false);
    let _listed = Listed::new(&shared.jobs.compactions, request.id, (session_id, switch));
    let job = Compaction {
        shared,
        generation: pool.binding.generation,
        node: request.summary_node_id,
    };
    shared
        .events
        .compaction(job.generation, Manual::Started(job.node))
        .await;
    let action = |action: fn(CompactionRequest) -> CompactionAction| {
        ClientAction::Compact(Box::new(action(request.clone())))
    };
    let started = persist(&pool, &action(CompactionAction::Start), Resend::Start)
        .await
        .map_err(|unanswered| unstarted(unanswered, COMPACTION_UNCONFIRMED));
    let mut status = match started.and_then(compaction_status) {
        Ok(status) => status,
        Err(error) => return Err(job.failed(error).await),
    };
    slot.leave();
    let mut cancelling = false;
    while status == CompactionStatus::Running {
        let next = tokio::select! {
            () = tokio::time::sleep(COMPACTION_POLL) => CompactionAction::Inspect,
            () = ticket.cancelled(), if !cancelling => {
                cancelling = true;
                CompactionAction::Cancel
            }
            () = turned_on(&mut aborted), if !cancelling => {
                cancelling = true;
                CompactionAction::Cancel
            }
        };
        let polled = persist(&pool, &action(next), Resend::Poll)
            .await
            .map_err(|unanswered| settled(unanswered.error, COMPACTION_UNFOLLOWED));
        status = match polled.and_then(compaction_status) {
            Ok(status) => status,
            Err(error) => return Err(job.failed(error).await),
        };
    }
    let error = match status {
        CompactionStatus::Completed(_) => return job.completed(&pool).await,
        CompactionStatus::Cancelled => {
            job.end(true, None).await;
            return Err(RpcError::new(
                RpcErrorCode::Cancelled,
                "Compaction cancelled",
            ));
        }
        CompactionStatus::NothingToCompact => RpcError::new(
            RpcErrorCode::Conflict,
            "Nothing to compact (session too small)",
        ),
        CompactionStatus::AlreadyCompacted => {
            RpcError::new(RpcErrorCode::Conflict, "Already compacted")
        }
        CompactionStatus::Failed(message) => RpcError::new(RpcErrorCode::Internal, message),
        CompactionStatus::Interrupted => RpcError::new(
            RpcErrorCode::Internal,
            "The compaction was interrupted before it finished; send compact again",
        ),
        CompactionStatus::Running => unreachable!("the loop waits until the job ends"),
    };
    Err(job.failed(error).await)
}

const COMPACTION_UNCONFIRMED: &str =
    "the quip daemon may have started the compaction; check the chat before compacting it again";
const COMPACTION_UNFOLLOWED: &str =
    "the compaction may still be running; check the chat before compacting it again";

fn compaction_status(result: ServerResult) -> Result<CompactionStatus, RpcError> {
    match result {
        ServerResult::Compaction(status) => Ok(status),
        _ => Err(unexpected("compaction")),
    }
}

/// A compaction that started, whose records the event stream writes.
struct Compaction<'a> {
    shared: &'a Arc<Shared>,
    generation: u64,
    node: NodeId,
}

impl Compaction<'_> {
    /// Writes `compaction_end` for a job that ended without a checkpoint,
    /// before the command's answer.
    async fn end(&self, aborted: bool, error: Option<String>) {
        let change = Manual::Ended {
            node: self.node,
            aborted,
            error,
        };
        self.shared.events.compaction(self.generation, change).await;
        self.shared.output.fence().await;
    }

    async fn failed(&self, error: RpcError) -> RpcError {
        self.end(false, Some(error.message.clone())).await;
        error
    }

    /// The answer of a job that wrote its checkpoint, after the stream has
    /// written the checkpoint's `compaction_end`.
    async fn completed(&self, pool: &Arc<Pool>) -> Result<Answer, RpcError> {
        let read = ClientAction::GetSessionNode {
            session_id: pool.binding.session_id,
            node_id: self.node,
        };
        let read = persist(pool, &read, Resend::Read)
            .await
            .map_err(|unanswered| {
                settled(
                    unanswered.error,
                    "the compaction finished, but its summary could not be read",
                )
            });
        let ServerResult::SessionNode(node) = read? else {
            return Err(unexpected("node"));
        };
        let NodePayload::Compaction {
            summary,
            first_kept,
            ..
        } = node.payload
        else {
            return Err(unexpected("checkpoint"));
        };
        // A compaction that keeps nothing names itself, as entries do.
        let first_kept = first_kept.unwrap_or(node.id).to_string();
        Ok(Answer {
            data: Data::Value(json!({
                "summary": summary,
                "firstKeptEntryId": first_kept,
                "tokensBefore": null,
                "estimatedTokensAfter": null,
            })),
            receipt: None,
            through: head(pool).await,
        })
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Bash {
    command: String,
    #[serde(default)]
    exclude_from_context: bool,
}

/// `bash`: runs a shell command in the chat's directory, as `!` does,
/// writing its output as it arrives, and answers when it ends.
pub(super) async fn bash(
    shared: &Arc<Shared>,
    request: Request<'_>,
    slot: &mut Slot,
    record: Value,
) -> Result<Answer, RpcError> {
    let Bash {
        command,
        exclude_from_context,
    } = fields("bash", record)?;
    let pool = shared.pool();
    let session_id = pool.binding.session_id;
    let ServerResult::Session(session) = pool
        .general()
        .await?
        .request(ClientAction::GetSession { session_id })
        .await?
    else {
        return Err(unexpected("chat"));
    };
    let shell = UserShellRequest {
        id: CommandId::new(),
        session_id,
        branch_id: session.active_branch,
        command,
        exclude_from_context,
    };
    let (scope, id) = (shell.scope(), shell.id);
    let start = ClientAction::UserShell(Box::new(UserShellAction::Start(shell)));
    request.ticket.submit()?;
    let (switch, mut aborted) = watch::channel(false);
    let _listed = Listed::new(&shared.jobs.shells, id, switch);
    let started = persist(&pool, &start, Resend::Start).await;
    let mut shell = shell_record(started.map_err(|unanswered| {
        unstarted(
            unanswered,
            "the quip daemon may have started the shell command; check what it did before running it again",
        )
    })?)?;
    slot.leave();
    let updates = Updates {
        shared,
        id: request.id,
    };
    let mut streamed = Streamed::new();
    let mut cancelling = false;
    while shell.status == UserShellStatus::Running {
        if let Some(update) = streamed.running(&shell) {
            updates.write(&update).await;
        }
        let next = tokio::select! {
            () = tokio::time::sleep(SHELL_POLL) => UserShellAction::Inspect { scope, id },
            () = request.ticket.cancelled(), if !cancelling => {
                cancelling = true;
                UserShellAction::Cancel { scope, id }
            }
            () = turned_on(&mut aborted), if !cancelling => {
                cancelling = true;
                UserShellAction::Cancel { scope, id }
            }
        };
        let next = ClientAction::UserShell(Box::new(next));
        let polled = persist(&pool, &next, Resend::Poll).await.map_err(|unanswered| {
            settled(
                unanswered.error,
                "the shell command may still be running; check what it did before running it again",
            )
        });
        shell = match polled.and_then(shell_record) {
            Ok(shell) => shell,
            Err(error) => {
                // The records end without the rest of the output.
                updates.write(&Update::lost()).await;
                shared.output.fence().await;
                return Err(error);
            }
        };
    }
    match streamed.finished(&shell) {
        Rest::Text(update) => {
            if let Some(update) = update {
                updates.write(&update).await;
            }
        }
        Rest::Captured { artifact, from } => {
            if read_captured(&pool, &updates, &artifact, from)
                .await
                .is_err()
            {
                updates.write(&Update::lost()).await;
            }
        }
        Rest::Lost => updates.write(&Update::lost()).await,
    }
    shared.output.fence().await;
    Ok(Answer {
        data: Data::Value(bash_result(shell)),
        receipt: None,
        through: head(&pool).await,
    })
}

/// Resolves once `switch` is on.
async fn turned_on(switch: &mut watch::Receiver<bool>) {
    if switch.wait_for(|on| *on).await.is_err() {
        std::future::pending::<()>().await;
    }
}

fn shell_record(result: ServerResult) -> Result<UserShellRecord, RpcError> {
    match result {
        ServerResult::UserShell(Some(record)) => Ok(*record),
        ServerResult::UserShell(None) => Err(RpcError::new(
            RpcErrorCode::Internal,
            "The quip daemon has no record of the shell command; check what it did",
        )),
        _ => Err(unexpected("shell")),
    }
}

/// The `bash` answer: the final output, how the command ended, and the full
/// output when the final one is shortened or was not valid UTF-8.
fn bash_result(shell: UserShellRecord) -> Value {
    let mut result = Map::new();
    result.insert("output".into(), shell.output.into());
    let cancelled = shell.status == UserShellStatus::Cancelled;
    match shell.status {
        UserShellStatus::Completed { exit_code } => {
            result.insert("exitCode".into(), exit_code.into());
        }
        UserShellStatus::Failed(failure) => {
            result.insert("failure".into(), failure.into());
        }
        UserShellStatus::Interrupted => {
            result.insert(
                "failure".into(),
                "The shell command was interrupted before it finished.".into(),
            );
        }
        UserShellStatus::Running | UserShellStatus::Cancelled => {}
    }
    result.insert("cancelled".into(), cancelled.into());
    result.insert("truncated".into(), shell.truncated.into());
    if let Some(artifact) = shell.artifact {
        result.insert(
            "fullOutput".into(),
            serde_json::to_value(RpcBlobRef::from(artifact)).expect("references serialize"),
        );
    }
    result.into()
}

/// One `bash_execution_update` record.
#[derive(Debug, PartialEq, Eq)]
struct Update {
    delta: String,
    /// Output was skipped before `delta`.
    gap: bool,
}

impl Update {
    /// The record that ends output the records cannot finish exactly.
    fn lost() -> Self {
        Self {
            delta: String::new(),
            gap: true,
        }
    }
}

/// Where a `bash` command writes its records.
struct Updates<'a> {
    shared: &'a Arc<Shared>,
    /// The command's `id`, which each record repeats.
    id: Option<&'a str>,
}

impl Updates<'_> {
    async fn write(&self, update: &Update) {
        let mut record = Map::new();
        record.insert("type".into(), "bash_execution_update".into());
        if let Some(id) = self.id {
            record.insert("id".into(), id.into());
        }
        record.insert("delta".into(), update.delta.as_str().into());
        if update.gap {
            record.insert("gap".into(), true.into());
        }
        let line = serde_json::to_vec(&record).expect("records serialize");
        self.shared.output.event(line).await;
    }
}

/// What the records have shown of a shell's output.
#[derive(Debug)]
struct Streamed {
    /// The byte of the decoded output the records reached.
    end: u64,
    /// The byte of the raw output that `end` was decoded from, when known.
    raw: Option<u64>,
    /// The byte of the decoded output the records have shown without a
    /// skip since, up to `end`.
    shown_from: u64,
    /// A hash of that text, to check that the final output starts with it.
    shown_hash: u64,
}

/// The FNV-1a hash of a text that starts with the one `hash` was taken of
/// and goes on with `bytes`.
fn extend_hash(hash: u64, bytes: &[u8]) -> u64 {
    bytes.iter().fold(hash, |hash, byte| {
        (hash ^ u64::from(*byte)).wrapping_mul(0x0000_0100_0000_01b3)
    })
}

/// The FNV-1a hash of no text.
const EMPTY_HASH: u64 = 0xcbf2_9ce4_8422_2325;

/// What finishes the records once the command ended.
#[derive(Debug, PartialEq, Eq)]
enum Rest {
    /// The rest of the final output, if any.
    Text(Option<Update>),
    /// The full captured output from byte `from`.
    Captured { artifact: BlobRef, from: u64 },
    /// The records cannot be finished exactly.
    Lost,
}

impl Streamed {
    fn new() -> Self {
        Self {
            end: 0,
            raw: Some(0),
            shown_from: 0,
            shown_hash: EMPTY_HASH,
        }
    }

    /// The record a running command's output adds, if any. The output is
    /// the newest part of the decoded output, from `output_offset`.
    fn running(&mut self, shell: &UserShellRecord) -> Option<Update> {
        let before = self.end;
        let Delta { text, lost } = delta(&mut self.end, shell.output_offset, &shell.output);
        if lost > 0 || self.end != before + text.len() as u64 {
            // The records skip output here, so the check starts again.
            self.shown_from = self.end - text.len() as u64;
            self.shown_hash = extend_hash(EMPTY_HASH, text.as_bytes());
        } else {
            self.shown_hash = extend_hash(self.shown_hash, text.as_bytes());
        }
        let stop = shell
            .output_offset
            .saturating_add(shell.output.len() as u64);
        self.raw = match shell.output_raw_end {
            Some(raw) => (self.end == stop).then_some(raw),
            // An older daemon does not say. Its raw and decoded offsets
            // agree while the records skip nothing and show no U+FFFD,
            // which may stand for one to three invalid bytes.
            None => self
                .raw
                .filter(|raw| {
                    *raw == before && lost == 0 && !text.contains(char::REPLACEMENT_CHARACTER)
                })
                .map(|_| self.end),
        };
        (lost > 0 || !text.is_empty()).then(|| Update {
            delta: text.to_owned(),
            gap: lost > 0,
        })
    }

    /// What finishes the records of a command that ended. A final output
    /// that is not shortened starts with the whole decoded output, which
    /// the notes about how the command ended follow; a shortened one does
    /// not, but the full captured output is kept beside it.
    fn finished(&mut self, shell: &UserShellRecord) -> Rest {
        if !shell.truncated {
            // An older daemon does not say where its notes start.
            let printed = match shell.printed_bytes {
                None => Some(shell.output.as_str()),
                Some(bytes) => usize::try_from(bytes)
                    .ok()
                    .and_then(|bytes| shell.output.get(..bytes)),
            };
            // The daemon redacts the chat's credentials from the final
            // output, so a credential the records showed changes the text
            // before `end`, and what follows it no longer continues them.
            let Some(printed) = printed.filter(|printed| self.shows(printed)) else {
                return Rest::Lost;
            };
            let Delta { text, .. } = delta(&mut self.end, 0, printed);
            return Rest::Text((!text.is_empty()).then(|| Update {
                delta: text.to_owned(),
                gap: false,
            }));
        }
        match (&shell.artifact, self.raw) {
            (Some(artifact), Some(raw)) if artifact.byte_length == raw => Rest::Text(None),
            (Some(artifact), Some(raw)) if artifact.byte_length > raw => Rest::Captured {
                artifact: artifact.clone(),
                from: raw,
            },
            _ => Rest::Lost,
        }
    }

    /// Whether `output` holds the text the records showed since their last
    /// skip, at the same bytes.
    fn shows(&self, output: &str) -> bool {
        let (Ok(from), Ok(end)) = (usize::try_from(self.shown_from), usize::try_from(self.end))
        else {
            return false;
        };
        output
            .as_bytes()
            .get(from..end)
            .is_some_and(|shown| extend_hash(EMPTY_HASH, shown) == self.shown_hash)
    }
}

/// Writes the full captured output from byte `from` as records, one per
/// chunk read, decoded as the running output is.
async fn read_captured(
    pool: &Arc<Pool>,
    updates: &Updates<'_>,
    artifact: &BlobRef,
    from: u64,
) -> Result<(), RpcError> {
    let mut decoder = Decoder::default();
    let mut offset = from;
    while offset < artifact.byte_length {
        let read = ClientAction::ReadBlob {
            reference: artifact.clone(),
            offset,
            length: MAX_BLOB_CHUNK_BYTES,
        };
        let ServerResult::BlobChunk {
            reference,
            offset: at,
            bytes,
        } = persist(pool, &read, Resend::Read).await?
        else {
            return Err(unexpected("blob"));
        };
        if &reference != artifact
            || at != offset
            || bytes.is_empty()
            || bytes.len() as u64 > artifact.byte_length - offset
        {
            return Err(RpcError::new(
                RpcErrorCode::Internal,
                "the daemon returned an invalid blob chunk",
            ));
        }
        offset += bytes.len() as u64;
        let text = decoder.push(&bytes, offset == artifact.byte_length);
        if !text.is_empty() {
            let update = Update {
                delta: text,
                gap: false,
            };
            updates.write(&update).await;
        }
    }
    Ok(())
}

/// Decodes bytes that arrive in pieces as `String::from_utf8_lossy` decodes
/// them whole: each invalid sequence becomes U+FFFD, and a character split
/// between pieces waits for the rest.
#[derive(Default)]
struct Decoder {
    pending: Vec<u8>,
}

impl Decoder {
    fn push(&mut self, bytes: &[u8], last: bool) -> String {
        self.pending.extend_from_slice(bytes);
        let mut text = String::new();
        let mut rest = self.pending.as_slice();
        loop {
            match std::str::from_utf8(rest) {
                Ok(valid) => {
                    text.push_str(valid);
                    rest = &[];
                    break;
                }
                Err(error) => {
                    let (valid, after) = rest.split_at(error.valid_up_to());
                    text.push_str(std::str::from_utf8(valid).expect("checked above"));
                    match error.error_len() {
                        Some(invalid) => {
                            text.push(char::REPLACEMENT_CHARACTER);
                            rest = &after[invalid..];
                        }
                        // The bytes so far begin a character.
                        None if !last => {
                            rest = after;
                            break;
                        }
                        None => {
                            text.push(char::REPLACEMENT_CHARACTER);
                            rest = &[];
                            break;
                        }
                    }
                }
            }
        }
        self.pending = rest.to_vec();
        text
    }
}

/// `abort_bash`: cancels the shell commands this process runs, on whichever
/// chat and branch, and the one running on the bound chat's active branch,
/// whichever client started it. Succeeds when none runs.
pub(super) async fn abort_bash(shared: &Arc<Shared>) -> Outcome {
    // This process's shells cancel themselves, as `cancel` cancels them.
    let own = shared.jobs.abort_shells();
    let pool = shared.pool();
    let session_id = pool.binding.session_id;
    let cancel = async {
        let ServerResult::Session(session) = pool
            .control(ClientAction::GetSession { session_id })
            .await?
        else {
            return Err(unexpected("chat"));
        };
        let scope = UserShellScope {
            session_id,
            branch_id: session.active_branch,
        };
        let active = UserShellAction::Active(scope);
        let ServerResult::UserShell(shell) = pool
            .control(ClientAction::UserShell(Box::new(active)))
            .await?
        else {
            return Err(unexpected("shell"));
        };
        if let Some(shell) = shell.filter(|shell| {
            shell.status == UserShellStatus::Running && !own.contains(&shell.request.id)
        }) {
            let id = shell.request.id;
            let cancel = UserShellAction::Cancel { scope, id };
            pool.control(ClientAction::UserShell(Box::new(cancel)))
                .await?;
        }
        Ok(Data::None)
    };
    tokio::time::timeout(shared.tuning.request, cancel)
        .await
        .map_err(|_| {
            RpcError::new(
                RpcErrorCode::DaemonTimeout,
                "the quip daemon did not answer in time",
            )
        })?
}

#[cfg(test)]
mod tests {
    use super::*;
    use quip_types::SessionId;
    use serde_json::json;

    fn running(output: &str, output_offset: u64) -> UserShellRecord {
        UserShellRecord {
            request: UserShellRequest {
                id: CommandId::new(),
                session_id: SessionId::new(),
                branch_id: quip_types::BranchId::new(),
                command: "seq 1 100000".into(),
                exclude_from_context: true,
            },
            status: UserShellStatus::Running,
            output: output.into(),
            truncated: output_offset > 0,
            artifact: None,
            output_offset,
            printed_bytes: None,
            output_raw_end: None,
        }
    }

    fn finished(output: &str, artifact: Option<u64>) -> UserShellRecord {
        UserShellRecord {
            status: UserShellStatus::Completed { exit_code: 0 },
            printed_bytes: Some(output.len() as u64),
            truncated: artifact.is_some(),
            artifact: artifact.map(|byte_length| BlobRef {
                sha256: "0".repeat(64),
                byte_length,
                media_type: "application/octet-stream".into(),
            }),
            ..running(output, 0)
        }
    }

    fn text(delta: &str) -> Option<Update> {
        Some(Update {
            delta: delta.into(),
            gap: false,
        })
    }

    #[test]
    fn running_output_is_written_once_from_its_offsets() {
        let mut streamed = Streamed::new();
        assert_eq!(streamed.running(&running("", 0)), None);
        assert_eq!(streamed.running(&running("one\n", 0)), text("one\n"));
        // The same tail again adds nothing.
        assert_eq!(streamed.running(&running("one\n", 0)), None);
        // A tail that dropped its start continues where the records ended.
        assert_eq!(streamed.running(&running("e\ntwo\n", 2)), text("two\n"));
        assert_eq!(streamed.raw, Some(8));
        assert_eq!(streamed.finished(&finished("one\ntwo\nend\n", None)), {
            Rest::Text(text("end\n"))
        });
    }

    #[test]
    fn notes_about_how_a_command_ended_are_not_written_as_its_output() {
        let note = "Command cancelled; partial external effects may require reconciliation.";
        let cancelled = |printed_bytes| UserShellRecord {
            status: UserShellStatus::Cancelled,
            printed_bytes,
            ..finished(&format!("started\nmore\n\n{note}"), None)
        };
        let mut streamed = Streamed::new();
        streamed.running(&running("started\n", 0));
        assert_eq!(
            streamed.finished(&cancelled(Some(13))),
            Rest::Text(text("more\n"))
        );
        // Everything the command printed was already written.
        let mut complete = Streamed::new();
        complete.running(&running("started\nmore\n", 0));
        assert_eq!(complete.finished(&cancelled(Some(13))), Rest::Text(None));
        // A length past the output.
        let mut invalid = Streamed::new();
        assert_eq!(invalid.finished(&cancelled(Some(500))), Rest::Lost);
        // An older daemon's notes cannot be told from the output.
        let mut older = Streamed::new();
        older.running(&running("started\nmore\n", 0));
        assert_eq!(
            older.finished(&cancelled(None)),
            Rest::Text(text(&format!("\n{note}")))
        );
    }

    #[test]
    fn a_final_output_that_no_longer_starts_with_the_records_ends_them_with_a_gap() {
        // The daemon redacted a credential the records already showed.
        let mut shown = Streamed::new();
        shown.running(&running("key sk-secret-value\n", 0));
        assert_eq!(
            shown.finished(&finished("key <redacted:API_KEY>\nmore\n", None)),
            Rest::Lost
        );
        // One after what the records showed is part of the rest.
        let mut later = Streamed::new();
        later.running(&running("start\n", 0));
        assert_eq!(
            later.finished(&finished("start\nkey <redacted:API_KEY>\n", None)),
            Rest::Text(text("key <redacted:API_KEY>\n"))
        );
        // After a gap only the text since it is compared.
        let mut gapped = Streamed::new();
        gapped.running(&running("0123", 0));
        gapped.running(&running("89", 8));
        assert_eq!(
            gapped.finished(&finished("0123456789ab", None)),
            Rest::Text(text("ab"))
        );
        let mut changed = Streamed::new();
        changed.running(&running("0123", 0));
        changed.running(&running("89", 8));
        assert_eq!(
            changed.finished(&finished("01234567xyab", None)),
            Rest::Lost
        );
    }

    #[test]
    fn output_lost_between_polls_is_marked_as_a_gap() {
        let mut streamed = Streamed::new();
        streamed.running(&running("0123", 0));
        assert_eq!(
            streamed.running(&running("89", 8)),
            Some(Update {
                delta: "89".into(),
                gap: true,
            }),
            "bytes 4 to 8 were never seen"
        );
        assert_eq!(streamed.raw, None, "an older daemon's raw offset is lost");
        // A final output that is not shortened is the whole output, so the
        // records still finish exactly.
        assert_eq!(
            streamed.finished(&finished("0123456789ab", None)),
            Rest::Text(text("ab"))
        );
        // A shortened one after a gap cannot be continued from an older
        // daemon's records.
        let mut gapped = Streamed::new();
        gapped.running(&running("01", 0));
        gapped.running(&running("89", 8));
        assert_eq!(gapped.finished(&finished("9ab", Some(12))), Rest::Lost);
    }

    #[test]
    fn a_shortened_final_output_is_finished_from_the_captured_output() {
        let mut streamed = Streamed::new();
        streamed.running(&running("abc", 0));
        let shell = finished("tail only", Some(10));
        assert_eq!(
            streamed.finished(&shell),
            Rest::Captured {
                artifact: shell.artifact.clone().unwrap(),
                from: 3,
            }
        );
        // Everything was already written.
        let mut complete = Streamed::new();
        complete.running(&running("0123456789", 0));
        assert_eq!(
            complete.finished(&finished("6789", Some(10))),
            Rest::Text(None)
        );
        // An older daemon's replacement character may have been fewer raw
        // bytes.
        let mut replaced = Streamed::new();
        replaced.running(&running("a\u{FFFD}b", 0));
        assert_eq!(replaced.finished(&finished("b", Some(9))), Rest::Lost);
        // No captured output to read.
        let mut missing = Streamed::new();
        missing.running(&running("abc", 0));
        let shell = UserShellRecord {
            artifact: None,
            ..finished("c", Some(9))
        };
        assert_eq!(missing.finished(&shell), Rest::Lost);
    }

    /// A running record from a daemon that says where its decoded output's
    /// end came from in the raw output.
    fn decoded(output: &str, output_offset: u64, raw_end: u64) -> UserShellRecord {
        UserShellRecord {
            output_raw_end: Some(raw_end),
            ..running(output, output_offset)
        }
    }

    #[test]
    fn the_daemon_s_raw_offset_continues_a_shortened_output_exactly() {
        let captured = |shell: &UserShellRecord, from| Rest::Captured {
            artifact: shell.artifact.clone().unwrap(),
            from,
        };
        // A U+FFFD the command printed is three raw bytes, as decoded.
        let mut printed = Streamed::new();
        printed.running(&decoded("a\u{FFFD}b", 0, 5));
        let shell = finished("b", Some(9));
        assert_eq!(printed.finished(&shell), captured(&shell, 5));
        // A replaced invalid byte is one.
        let mut replaced = Streamed::new();
        replaced.running(&decoded("a\u{FFFD}b", 0, 3));
        assert_eq!(replaced.finished(&shell), captured(&shell, 3));
        // After a gap the records go on from where the last poll ended.
        let mut gapped = Streamed::new();
        gapped.running(&decoded("01", 0, 2));
        assert!(gapped.running(&decoded("89", 8, 10)).unwrap().gap);
        let shell = finished("9ab", Some(12));
        assert_eq!(gapped.finished(&shell), captured(&shell, 10));
        // Raw output past what was captured cannot be continued.
        let mut beyond = Streamed::new();
        beyond.running(&decoded("abc", 0, 3));
        assert_eq!(beyond.finished(&finished("c", Some(2))), Rest::Lost);
        // An older daemon's record after a replaced byte loses the offset.
        let mut mixed = Streamed::new();
        mixed.running(&decoded("a\u{FFFD}", 0, 2));
        mixed.running(&running("a\u{FFFD}b", 0));
        assert_eq!(mixed.raw, None);
    }

    #[test]
    fn captured_output_decodes_as_the_whole_would() {
        let bytes = "héllo wörld".as_bytes();
        for split in 0..=bytes.len() {
            let mut decoder = Decoder::default();
            let mut text = decoder.push(&bytes[..split], false);
            text.push_str(&decoder.push(&bytes[split..], true));
            assert_eq!(text, "héllo wörld", "split at {split}");
        }
        let invalid = b"a\xffb\xe2\x82";
        let mut decoder = Decoder::default();
        let mut text = decoder.push(&invalid[..3], false);
        assert_eq!(text, "a\u{FFFD}b");
        text.push_str(&decoder.push(&invalid[3..], false));
        assert_eq!(text, "a\u{FFFD}b", "a split character waits");
        text.push_str(&decoder.push(&[], true));
        assert_eq!(text, String::from_utf8_lossy(invalid));
    }

    #[test]
    fn the_answer_says_how_the_command_ended() {
        let completed = bash_result(finished("ok\n", None));
        assert_eq!(
            completed,
            json!({"output": "ok\n", "exitCode": 0, "cancelled": false, "truncated": false})
        );
        let cancelled = bash_result(UserShellRecord {
            status: UserShellStatus::Cancelled,
            ..finished("partial", Some(4096))
        });
        assert_eq!(cancelled["cancelled"], true);
        assert!(cancelled.get("exitCode").is_none(), "{cancelled}");
        assert_eq!(cancelled["truncated"], true);
        assert_eq!(cancelled["fullOutput"]["bytes"], 4096);
        let failed = bash_result(UserShellRecord {
            status: UserShellStatus::Failed("Shell execution did not finish normally.".into()),
            ..finished("", None)
        });
        assert_eq!(
            failed["failure"],
            "Shell execution did not finish normally."
        );
        assert_eq!(failed["cancelled"], false);
    }
}
