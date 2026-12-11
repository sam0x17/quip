//! Session threads (CP §5, §8.2, §8.3, §13, §14.1): one live thread per
//! chat in the user's Codex daemon, continued while the chat's history only
//! grows, and released otherwise.
//!
//! A step whose chat has a parked [`Session`] continues it when the history
//! it projects is exactly what the thread holds followed by new items
//! ([`plan`]), and the controls the thread was started with are unchanged:
//!
//! | Thread | Continues when the history is | Then |
//! | --- | --- | --- |
//! | idle | what it holds, then one or more items, none of them a call or a call's output | inject the new items, then `turn/start` |
//! | held calls | what it holds, then exactly the held calls' outputs in call order, then only user or developer messages | inject those messages, then answer the calls in order |
//!
//! Anything else releases the thread, and the step starts a fresh one.
//!
//! [`LiveThread`] owns a thread while Quip holds it: its connection, its
//! event route and its lease. Releasing it (CP §14.1) interrupts its open
//! turn and waits, at most [`PipeOptions::cancel_wait`], for the turn to
//! end, then unsubscribes and deletes the lease. A turn the thread reported
//! started goes in the lease first, even when `turn/start`'s answer never
//! came (CP §8.1). Only Codex's refusals for a thread it doesn't have or a
//! turn that isn't running mean there is nothing to release; a request
//! refused as overloaded is sent again, at most [`OVERLOAD_RETRIES`] more
//! times (CP §11.1). A turn that doesn't end in time, any other refusal,
//! or a connection that fails meanwhile, keeps the lease for the sweep.
//! Dropping a `LiveThread` releases it in the background.

use super::{
    lease::Lease,
    stream::{HeldCall, is_echo_turn},
};
use quip_codex_pipe::{
    Connection, Error as PipeError, ThreadEvent, ThreadEvents, ThreadId, ThreadNotification,
    ToolCallAnswer, ToolOutput, TurnId,
};
use serde_json::{Value, json};
use std::{
    collections::{HashMap, HashSet},
    future::Future,
    sync::Arc,
    time::Duration,
};
use tokio::time::Instant;

/// How many session threads one pipe keeps live at most (CP §13, D9).
pub const MAX_LIVE_THREADS: usize = 4;

/// How long a parked session thread lives unused (CP §5.4, D9).
pub const IDLE_TTL: Duration = Duration::from_secs(10 * 60);

/// How long the connection stays open after the last step once no session
/// lives (CP §4.1).
pub const CONNECTION_IDLE: Duration = Duration::from_secs(60);

/// How long `thread/start`, `thread/inject_items`, `turn/start`,
/// `turn/interrupt` and `thread/unsubscribe` may each take before the
/// connection is treated as lost (CP §8.2).
pub const RPC_WATCHDOG: Duration = Duration::from_secs(10);

/// How long a release waits for an interrupted turn to end before it
/// unsubscribes anyway and keeps the lease for the sweep (CP §8.3).
pub const CANCEL_WAIT: Duration = Duration::from_secs(2);

/// How many more times a release's `turn/interrupt` or `thread/unsubscribe`
/// is sent while the daemon refuses it as overloaded (CP §11.1).
pub const OVERLOAD_RETRIES: u32 = 3;

/// The pause before such a request is sent again: from half to one and a
/// half times this, at random.
pub const OVERLOAD_BACKOFF: Duration = Duration::from_millis(250);

/// The wait before calibration runs again after one that failed for its
/// surroundings ([`super::calibrate::environmental`]).
pub const CALIBRATION_RETRY: Duration = Duration::from_secs(60);

/// The longest wait before calibration runs again.
pub const CALIBRATION_RETRY_MAX: Duration = Duration::from_secs(60 * 60);

/// The pipe's lifetimes and limits. `[providers.codex.pipe]` in Quip's
/// settings sets the first three (CP §3.2, milestone C3).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PipeOptions {
    /// Whether a chat keeps its thread between steps (CP §5, D4). Off, every
    /// step runs on a fresh thread released when it ends (CP §5.5).
    pub session_threads: bool,
    /// [`MAX_LIVE_THREADS`] by default.
    pub max_live_threads: usize,
    /// [`IDLE_TTL`] by default.
    pub idle_ttl: Duration,
    /// [`CONNECTION_IDLE`] by default.
    pub connection_idle: Duration,
    /// [`RPC_WATCHDOG`] by default.
    pub rpc_watchdog: Duration,
    /// [`CANCEL_WAIT`] by default.
    pub cancel_wait: Duration,
    /// The `codex` binary calibration runs (CP §12.2), when the caller
    /// knows it; it must report the daemon's version.
    pub codex_binary: Option<std::path::PathBuf>,
    /// The `PATH` calibration looks for `codex` on when a step's route
    /// names none ([`super::CodexPipeSettings::codex_path`]). `None` looks
    /// nowhere.
    pub codex_path: Option<std::ffi::OsString>,
    /// How long after a calibration that failed for its surroundings the
    /// next one may run, doubling for each such failure in a row up to
    /// [`CALIBRATION_RETRY_MAX`]; [`CALIBRATION_RETRY`] by default.
    pub calibration_retry: Duration,
}

impl Default for PipeOptions {
    fn default() -> Self {
        Self {
            session_threads: true,
            max_live_threads: MAX_LIVE_THREADS,
            idle_ttl: IDLE_TTL,
            connection_idle: CONNECTION_IDLE,
            rpc_watchdog: RPC_WATCHDOG,
            cancel_wait: CANCEL_WAIT,
            codex_binary: None,
            codex_path: None,
            calibration_retry: CALIBRATION_RETRY,
        }
    }
}

/// Runs one of the daemon's requests under the watchdog. A request that
/// takes longer than `limit` closes the connection, which fails everything
/// else waiting on it, and fails with [`PipeError::Timeout`].
pub(crate) async fn watch<T>(
    connection: &Connection,
    limit: Duration,
    what: &'static str,
    call: impl Future<Output = Result<T, PipeError>>,
) -> Result<T, PipeError> {
    match tokio::time::timeout(limit, call).await {
        Ok(result) => result,
        Err(_) => {
            connection.close();
            Err(PipeError::Timeout(what))
        }
    }
}

/// Runs a release's request under the watchdog ([`watch`]), sending it
/// again, at most [`OVERLOAD_RETRIES`] more times, while the daemon refuses
/// it as overloaded. Such a refusal comes from the daemon's ingress queue
/// before anything is handled, so sending again is safe.
async fn retried<T, F, Fut>(
    connection: &Connection,
    limit: Duration,
    what: &'static str,
    mut call: F,
) -> Result<T, PipeError>
where
    F: FnMut() -> Fut,
    Fut: Future<Output = Result<T, PipeError>>,
{
    let mut retries = 0;
    loop {
        match watch(connection, limit, what, call()).await {
            Err(error) if error.is_overloaded() && retries < OVERLOAD_RETRIES => {
                retries += 1;
                tokio::time::sleep(jittered(OVERLOAD_BACKOFF)).await;
            }
            result => return result,
        }
    }
}

/// `base`, scaled at random by a factor from 0.5 to 1.5.
fn jittered(base: Duration) -> Duration {
    use std::hash::{BuildHasher, RandomState};
    let random = RandomState::new().hash_one(0_u8) % 1000;
    base / 2 + base * u32::try_from(random).unwrap_or(0) / 1000
}

/// What a release's `turn/interrupt` did.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Interrupt {
    /// The daemon took it: the turn ends shortly.
    Sent,
    /// Nothing was running: the daemon has no such thread loaded, or the
    /// turn isn't running.
    NothingRunning,
    /// The turn may still run: the daemon refused for another reason, or
    /// as overloaded past the retries, or the connection failed.
    Failed,
}

/// Interrupts `turn` on `thread` for a release or the sweep (CP §14.1,
/// §14.2).
pub(crate) async fn interrupt(
    connection: &Connection,
    limit: Duration,
    thread: &ThreadId,
    turn: &TurnId,
) -> Interrupt {
    let result = retried(connection, limit, "turn/interrupt request", || {
        connection.turn_interrupt(thread, turn)
    })
    .await;
    match result {
        Ok(()) => Interrupt::Sent,
        Err(error) if error.is_unknown_thread() || error.is_no_active_turn() => {
            Interrupt::NothingRunning
        }
        Err(_) => Interrupt::Failed,
    }
}

/// Unsubscribes from `thread` for a release or the sweep, and says whether
/// that is done: unsubscribed, or not loaded at all. 0.175 answers
/// `notLoaded` for a thread it doesn't have; it refuses only an id no
/// thread can have, and requests to a draining or overloaded daemon.
pub(crate) async fn unsubscribe(
    connection: &Connection,
    limit: Duration,
    thread: &ThreadId,
) -> bool {
    let result = retried(connection, limit, "thread/unsubscribe request", || {
        connection.thread_unsubscribe(thread)
    })
    .await;
    match result {
        Ok(_) => true,
        Err(error) => error.is_unknown_thread(),
    }
}

/// A thread Quip holds in the user's daemon. Dropping it releases the thread
/// in the background.
#[derive(Debug)]
pub(crate) struct LiveThread {
    inner: Option<Inner>,
}

#[derive(Debug)]
struct Inner {
    connection: Arc<Connection>,
    route: ThreadEvents,
    turn: Option<TurnId>,
    lease: Lease,
    rpc: Duration,
    cancel_wait: Duration,
}

impl LiveThread {
    pub(crate) fn new(
        connection: Arc<Connection>,
        route: ThreadEvents,
        lease: Lease,
        options: &PipeOptions,
    ) -> Self {
        Self {
            inner: Some(Inner {
                connection,
                route,
                turn: None,
                lease,
                rpc: options.rpc_watchdog,
                cancel_wait: options.cancel_wait,
            }),
        }
    }

    fn inner(&self) -> &Inner {
        self.inner.as_ref().expect("a live thread until released")
    }

    fn inner_mut(&mut self) -> &mut Inner {
        self.inner.as_mut().expect("a live thread until released")
    }

    pub(crate) fn thread_id(&self) -> &ThreadId {
        self.inner().route.thread_id()
    }

    pub(crate) fn connection(&self) -> &Arc<Connection> {
        &self.inner().connection
    }

    pub(crate) fn route(&mut self) -> &mut ThreadEvents {
        &mut self.inner_mut().route
    }

    /// Records the thread's open turn, or that none is open, in memory and
    /// in the lease. A lease that can't be rewritten keeps its last turn;
    /// the sweep then interrupts a turn that already ended, which does
    /// nothing.
    pub(crate) fn set_turn(&mut self, turn: Option<TurnId>) {
        let inner = self.inner_mut();
        let _ = inner.lease.set_turn(turn.as_ref());
        inner.turn = turn;
    }

    /// The turn ended: a release has nothing to interrupt. The lease keeps
    /// the turn until [`Self::set_turn`] records it.
    pub(crate) fn turn_ended(&mut self) {
        self.inner_mut().turn = None;
    }

    /// The thread's events the step didn't read: those that arrived while
    /// it was parked. Only usage updates are expected; anything else means
    /// the thread changed without Quip.
    pub(crate) fn drain_parked(&mut self) -> Result<(), &'static str> {
        while let Some(event) = self.route().try_recv() {
            match event {
                ThreadEvent::Notification(ThreadNotification::TokenUsage { .. }) => {}
                ThreadEvent::Closed(_) => return Err("the connection closed"),
                _ => return Err("the thread changed while it waited"),
            }
        }
        Ok(())
    }
}

impl Drop for LiveThread {
    fn drop(&mut self) {
        let Some(inner) = self.inner.take() else {
            return;
        };
        match tokio::runtime::Handle::try_current() {
            Ok(runtime) => {
                runtime.spawn(release(inner));
            }
            // Without a runtime the route's own release interrupts the turn
            // and unsubscribes, unanswered; the lease stays for the sweep.
            Err(_) => drop(inner),
        }
    }
}

async fn release(inner: Inner) -> bool {
    let Inner {
        connection,
        mut route,
        turn,
        mut lease,
        rpc,
        cancel_wait,
    } = inner;
    // A turn whose start Quip never saw answered, its connection lost or
    // its caller gone, can still have started; the lease names it for the
    // sweep, which can't list an ephemeral thread's turns.
    let open = open_turn(&mut route, turn.clone());
    if open != turn {
        let _ = lease.set_turn(open.as_ref());
    }
    let turn = open;
    if connection.closed().is_some() {
        return false;
    }
    let thread = route.thread_id().clone();
    let mut keep = false;
    if let Some(turn) = turn {
        match interrupt(&connection, rpc, &thread, &turn).await {
            Interrupt::Sent => keep = !turn_ends(&mut route, &turn, cancel_wait).await,
            Interrupt::NothingRunning => {}
            Interrupt::Failed => keep = true,
        }
    }
    // Even when the turn may still run: dropping the route would
    // unsubscribe anyway, and the kept lease names the turn for the sweep.
    if !unsubscribe(&connection, rpc, &thread).await {
        keep = true;
    }
    drop(route);
    if keep {
        return false;
    }
    lease.remove();
    true
}

/// The thread's open turn: `known`, or by the events still unread on its
/// route, a turn they report started, unless they report it ended. Reads
/// every event that has arrived.
fn open_turn(route: &mut ThreadEvents, known: Option<TurnId>) -> Option<TurnId> {
    let mut open = known;
    while let Some(event) = route.try_recv() {
        match event {
            ThreadEvent::Notification(ThreadNotification::TurnStarted { turn_id })
                if !is_echo_turn(&turn_id) =>
            {
                open = Some(turn_id);
            }
            ThreadEvent::Notification(ThreadNotification::TurnCompleted { turn_id, .. })
                if open.as_ref() == Some(&turn_id) =>
            {
                open = None;
            }
            _ => {}
        }
    }
    open
}

/// Whether `turn` ends on `route` within `wait`.
async fn turn_ends(route: &mut ThreadEvents, turn: &TurnId, wait: Duration) -> bool {
    let deadline = Instant::now() + wait;
    loop {
        match tokio::time::timeout_at(deadline, route.recv()).await {
            Ok(Some(ThreadEvent::Notification(ThreadNotification::TurnCompleted {
                turn_id,
                ..
            }))) if turn_id == *turn => return true,
            Ok(Some(ThreadEvent::Notification(ThreadNotification::ThreadClosed))) => return true,
            Ok(Some(ThreadEvent::Closed(_)) | None) | Err(_) => return false,
            Ok(Some(_)) => {}
        }
    }
}

/// What a session thread holds besides its history: everything that would
/// change the request a fresh thread sends, as a digest (CP §5.1).
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Controls(pub(crate) String);

/// A session thread's turn.
#[derive(Clone, Debug, PartialEq)]
pub(crate) enum TurnState {
    Idle,
    /// The response's calls are held on `turn_id`, in the order the model
    /// made them.
    Held {
        turn_id: TurnId,
        calls: Vec<HeldCall>,
    },
}

/// A chat's live thread between steps.
#[derive(Debug)]
pub(crate) struct Session {
    pub(crate) thread: LiveThread,
    /// The connection it was started on.
    pub(crate) epoch: u64,
    pub(crate) controls: Controls,
    /// What the thread holds, in Quip's projection: what was injected, the
    /// responses as Quip would replay them, and the answered calls' outputs.
    pub(crate) mirror: Vec<Value>,
    pub(crate) turn: TurnState,
    pub(crate) last_used: Instant,
}

/// What a step does with a session thread.
#[derive(Debug, PartialEq)]
pub(crate) enum Plan {
    /// Inject these items on the idle thread, then start a turn.
    Inject(Vec<Value>),
    /// Inject `steering`, when there is any, then answer the held calls in
    /// order; Codex samples once the last answer arrives.
    Answer {
        steering: Vec<Value>,
        answers: Vec<(HeldCall, ToolCallAnswer)>,
    },
    /// Release the thread and start a fresh one, for this reason.
    Fresh(&'static str),
}

/// Decides how a step whose projected history is `items` uses a thread that
/// holds `mirror` with its turn in state `turn` (CP §5.2).
pub(crate) fn plan(mirror: &[Value], turn: &TurnState, items: &[Value]) -> Plan {
    if items.len() < mirror.len() || items[..mirror.len()] != *mirror {
        return Plan::Fresh("the history no longer extends what the thread holds");
    }
    let new = &items[mirror.len()..];
    match turn {
        TurnState::Idle => {
            if new.is_empty() {
                return Plan::Fresh("nothing new to send");
            }
            if new.iter().any(|item| is_call(item) || is_output(item)) {
                return Plan::Fresh("a tool call or result the idle thread never made");
            }
            Plan::Inject(new.to_vec())
        }
        TurnState::Held { calls, .. } => {
            if new.len() < calls.len() {
                return Plan::Fresh("an output missing for a held call");
            }
            let (outputs, rest) = new.split_at(calls.len());
            let mut answers = Vec::with_capacity(calls.len());
            for (call, output) in calls.iter().zip(outputs) {
                let answered = output.get("call_id").and_then(Value::as_str);
                if !is_output(output) || answered != Some(call.call_id.as_str()) {
                    return Plan::Fresh("outputs that don't match the held calls");
                }
                let Some(answer) = answer(output) else {
                    return Plan::Fresh("an output the pipe can't send as an answer");
                };
                answers.push((call.clone(), answer));
            }
            if !rest.iter().all(is_steering) {
                return Plan::Fresh("an item that can't follow the held calls' outputs");
            }
            Plan::Answer {
                steering: rest.to_vec(),
                answers,
            }
        }
    }
}

fn kind(item: &Value) -> Option<&str> {
    item.get("type").and_then(Value::as_str)
}

fn is_call(item: &Value) -> bool {
    kind(item) == Some("function_call")
}

fn is_output(item: &Value) -> bool {
    kind(item) == Some("function_call_output")
}

/// A user or developer message: what may be injected while calls are held,
/// as a queued ("steering") message that lands after their outputs (CP
/// §5.3, D5).
fn is_steering(item: &Value) -> bool {
    kind(item) == Some("message")
        && matches!(
            item.get("role").and_then(Value::as_str),
            Some("user" | "developer")
        )
}

/// A projected `function_call_output` as the answer to its held call (CP
/// §5.3): a string output is one text part, which Codex sends back as the
/// same string; an array is its parts, text and images. Quip's error flag
/// isn't in the projection and Codex doesn't send `success` on, so it is
/// `true`; errors are in the text, as on the direct path.
fn answer(output: &Value) -> Option<ToolCallAnswer> {
    let parts = match output.get("output")? {
        Value::String(text) => vec![ToolOutput::Text(text.clone())],
        Value::Array(parts) => parts
            .iter()
            .map(|part| match kind(part)? {
                "input_text" => Some(ToolOutput::Text(
                    part.get("text").and_then(Value::as_str)?.to_owned(),
                )),
                "input_image" => Some(ToolOutput::ImageUrl(
                    part.get("image_url").and_then(Value::as_str)?.to_owned(),
                )),
                _ => None,
            })
            .collect::<Option<Vec<_>>>()?,
        _ => return None,
    };
    Some(ToolCallAnswer {
        output: parts,
        success: true,
    })
}

/// What identifies Codex's copy of an item Quip sent: its type, role, call
/// id and text, none of which Codex's normalizations change (CP §6.2: ids
/// are added, reasoning gains null fields, images are refitted).
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct EchoKey {
    kind: Option<String>,
    role: Option<String>,
    call_id: Option<String>,
    text: String,
}

impl EchoKey {
    /// The call id of the tool result it identifies, if any.
    pub(crate) fn call_id(&self) -> Option<&str> {
        self.call_id.as_deref()
    }
}

pub(crate) fn echo_key(item: &Value) -> EchoKey {
    let field = |name: &str| item.get(name).and_then(Value::as_str).map(str::to_owned);
    let text = match item.get("content").or_else(|| item.get("output")) {
        Some(Value::String(text)) => text.clone(),
        Some(Value::Array(parts)) => parts
            .iter()
            .filter_map(|part| part.get("text").and_then(Value::as_str))
            .collect::<Vec<_>>()
            .join("\n"),
        _ => String::new(),
    };
    EchoKey {
        kind: field("type"),
        role: field("role"),
        call_id: field("call_id"),
        text,
    }
}

/// What the model sees of an output item: its kind and content, without the
/// ids, statuses, annotations and null fields that Codex and Quip's replay
/// add or leave out. A call's arguments compare as JSON, since Quip replays
/// them re-serialized. Comparing Codex's raw output items with Quip's
/// projection of the same response tells whether a continued thread holds
/// what a fresh one would be sent (CP §5.2).
pub(crate) fn model_view(item: &Value) -> Value {
    let text = |name: &str| item.get(name).and_then(Value::as_str);
    match kind(item) {
        Some("message") => {
            let content = item
                .get("content")
                .and_then(Value::as_array)
                .map(|parts| {
                    parts
                        .iter()
                        .filter_map(|part| part.get("text").and_then(Value::as_str))
                        .collect::<String>()
                })
                .unwrap_or_default();
            json!({"type": "message", "role": text("role"), "phase": text("phase"),
                   "text": content})
        }
        Some("function_call") => {
            let arguments = text("arguments")
                .map(|raw| serde_json::from_str::<Value>(raw).unwrap_or_else(|_| json!(raw)));
            json!({"type": "function_call", "call_id": text("call_id"),
                   "namespace": text("namespace"), "name": text("name"),
                   "arguments": arguments})
        }
        Some("reasoning") => {
            let summary: Vec<&str> = item
                .get("summary")
                .and_then(Value::as_array)
                .map(|parts| {
                    parts
                        .iter()
                        .filter_map(|part| part.get("text").and_then(Value::as_str))
                        .collect()
                })
                .unwrap_or_default();
            json!({"type": "reasoning", "summary": summary,
                   "encrypted_content": text("encrypted_content"),
                   "content": item.get("content").filter(|content| !content.is_null())})
        }
        _ => {
            let mut item = item.clone();
            if let Some(object) = item.as_object_mut() {
                object.remove("id");
                object.remove("status");
            }
            item
        }
    }
}

/// The sessions of one pipe: parked ones by chat key, and the keys whose
/// session a running step holds.
#[derive(Debug, Default)]
pub(crate) struct Pool {
    parked: HashMap<String, Session>,
    busy: HashSet<String>,
}

impl Pool {
    /// Session threads that are live: parked, or held by a running step.
    pub(crate) fn live(&self) -> usize {
        self.parked.len() + self.busy.len()
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.live() == 0
    }

    /// Takes `key`'s session for a step, marking the key busy. `None` when
    /// another step holds it: steps of one chat are sequential, so the
    /// second runs on a thread of its own.
    pub(crate) fn checkout(&mut self, key: &str) -> Option<Option<Session>> {
        if !self.busy.insert(key.to_owned()) {
            return None;
        }
        Some(self.parked.remove(key))
    }

    pub(crate) fn unbusy(&mut self, key: &str) {
        self.busy.remove(key);
    }

    /// Parks `key`'s session, then evicts sessions while more than `max`
    /// live. Returns the evicted ones, for release.
    pub(crate) fn park(&mut self, key: &str, session: Session, max: usize) -> Vec<Session> {
        self.busy.remove(key);
        if let Some(old) = self.parked.insert(key.to_owned(), session) {
            // Not reached while steps of one chat are sequential.
            return std::iter::once(old).chain(self.evict_over(max)).collect();
        }
        self.evict_over(max)
    }

    /// Makes room for one more session thread under `max`, evicting parked
    /// ones, and says whether there is room: a step that finds every live
    /// thread busy runs on a thread released when it ends (CP §5.5).
    pub(crate) fn make_room(&mut self, max: usize) -> (bool, Vec<Session>) {
        let evicted = self.evict_over(max);
        (self.live() <= max, evicted)
    }

    /// The least recently used idle sessions go first, then the held ones,
    /// oldest first (CP §5.4).
    fn evict_over(&mut self, max: usize) -> Vec<Session> {
        let mut evicted = Vec::new();
        while self.live() > max {
            let Some(key) = self
                .parked
                .iter()
                .min_by_key(|(_, session)| {
                    (
                        matches!(session.turn, TurnState::Held { .. }),
                        session.last_used,
                    )
                })
                .map(|(key, _)| key.clone())
            else {
                break;
            };
            evicted.extend(self.parked.remove(&key));
        }
        evicted
    }

    /// Takes the sessions unused for `ttl` or longer.
    pub(crate) fn expired(&mut self, now: Instant, ttl: Duration) -> Vec<Session> {
        let keys: Vec<String> = self
            .parked
            .iter()
            .filter(|(_, session)| session.last_used + ttl <= now)
            .map(|(key, _)| key.clone())
            .collect();
        keys.iter()
            .filter_map(|key| self.parked.remove(key))
            .collect()
    }

    /// Takes the sessions started on a connection before `epoch`: that
    /// connection is gone, and so are they (CP §5.2).
    pub(crate) fn before(&mut self, epoch: u64) -> Vec<Session> {
        let keys: Vec<String> = self
            .parked
            .iter()
            .filter(|(_, session)| session.epoch < epoch)
            .map(|(key, _)| key.clone())
            .collect();
        keys.iter()
            .filter_map(|key| self.parked.remove(key))
            .collect()
    }

    /// When the next parked session expires.
    pub(crate) fn next_expiry(&self, ttl: Duration) -> Option<Instant> {
        self.parked
            .values()
            .map(|session| session.last_used + ttl)
            .min()
    }

    /// Takes every parked session.
    pub(crate) fn drain(&mut self) -> Vec<Session> {
        self.parked.drain().map(|(_, session)| session).collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use quip_codex_pipe::RequestId;

    fn user(text: &str) -> Value {
        json!({"type": "message", "role": "user", "content": [{"type": "input_text", "text": text}]})
    }

    fn developer(text: &str) -> Value {
        json!({"type": "message", "role": "developer",
               "content": [{"type": "input_text", "text": text}]})
    }

    fn assistant(text: &str) -> Value {
        json!({"type": "message", "role": "assistant",
               "content": [{"type": "output_text", "text": text}]})
    }

    fn call(id: &str) -> Value {
        json!({"type": "function_call", "call_id": id, "name": "read", "namespace": "quip",
               "arguments": "{\"n\":1}"})
    }

    fn output(id: &str, text: &str) -> Value {
        json!({"type": "function_call_output", "call_id": id, "output": text})
    }

    fn held(ids: &[&str]) -> TurnState {
        TurnState::Held {
            turn_id: TurnId::new("turn-1"),
            calls: ids
                .iter()
                .enumerate()
                .map(|(n, id)| HeldCall {
                    call_id: (*id).into(),
                    request_id: RequestId::Integer(n as i64),
                    turn_id: TurnId::new("turn-1"),
                })
                .collect(),
        }
    }

    fn text_answer(text: &str) -> ToolCallAnswer {
        ToolCallAnswer {
            output: vec![ToolOutput::Text(text.into())],
            success: true,
        }
    }

    /// Every row of CP §5.2's table, and what makes each one go fresh.
    #[test]
    fn a_session_continues_only_on_a_pure_append() {
        let mirror = vec![user("hi"), assistant("hello")];
        let idle = TurnState::Idle;
        let more = [mirror.clone(), vec![user("again")]].concat();
        assert_eq!(
            plan(&mirror, &idle, &more),
            Plan::Inject(vec![user("again")])
        );
        let notes = [mirror.clone(), vec![developer("note"), user("again")]].concat();
        assert_eq!(
            plan(&mirror, &idle, &notes),
            Plan::Inject(vec![developer("note"), user("again")])
        );
        // An edit, a rewind, compaction or a branch switch: not an append.
        for diverged in [
            vec![user("hi")],
            vec![user("edited"), assistant("hello"), user("again")],
            vec![assistant("summary"), user("again")],
            vec![],
        ] {
            assert!(
                matches!(plan(&mirror, &idle, &diverged), Plan::Fresh(_)),
                "{diverged:?}"
            );
        }
        assert!(matches!(plan(&mirror, &idle, &mirror), Plan::Fresh(_)));
        let with_output = [mirror.clone(), vec![output("c", "x")]].concat();
        assert!(matches!(plan(&mirror, &idle, &with_output), Plan::Fresh(_)));
        let with_call = [mirror.clone(), vec![call("c"), output("c", "x")]].concat();
        assert!(matches!(plan(&mirror, &idle, &with_call), Plan::Fresh(_)));

        let mirror = vec![user("look"), call("c1"), call("c2")];
        let two = held(&["c1", "c2"]);
        let answered = [
            mirror.clone(),
            vec![output("c1", "one"), output("c2", "two")],
        ]
        .concat();
        let Plan::Answer { steering, answers } = plan(&mirror, &two, &answered) else {
            panic!("held calls answered in order continue");
        };
        assert!(steering.is_empty());
        let answered_calls: Vec<(&str, &ToolCallAnswer)> = answers
            .iter()
            .map(|(call, answer)| (call.call_id.as_str(), answer))
            .collect();
        assert_eq!(
            answered_calls,
            [("c1", &text_answer("one")), ("c2", &text_answer("two"))]
        );
        // Steering: queued messages after the outputs.
        let steered = [answered.clone(), vec![user("also this"), developer("note")]].concat();
        let Plan::Answer { steering, .. } = plan(&mirror, &two, &steered) else {
            panic!("steering continues");
        };
        assert_eq!(steering, [user("also this"), developer("note")]);
        for diverged in [
            // Out of order, missing one, another call's output, an assistant
            // message or another call after the outputs, a message before.
            [
                mirror.clone(),
                vec![output("c2", "two"), output("c1", "one")],
            ]
            .concat(),
            [mirror.clone(), vec![output("c1", "one")]].concat(),
            [
                mirror.clone(),
                vec![output("c1", "one"), output("c3", "three")],
            ]
            .concat(),
            [answered.clone(), vec![assistant("more")]].concat(),
            [answered.clone(), vec![call("c4")]].concat(),
            [
                mirror.clone(),
                vec![user("early"), output("c1", "one"), output("c2", "two")],
            ]
            .concat(),
            mirror.clone(),
        ] {
            assert!(
                matches!(plan(&mirror, &two, &diverged), Plan::Fresh(_)),
                "{diverged:?}"
            );
        }
    }

    #[test]
    fn outputs_with_images_become_text_and_image_parts() {
        let image = json!({"type": "function_call_output", "call_id": "c", "output": [
            {"type": "input_text", "text": "see"},
            {"type": "input_image", "image_url": "data:image/png;base64,AA", "detail": "auto"}]});
        assert_eq!(
            answer(&image),
            Some(ToolCallAnswer {
                output: vec![
                    ToolOutput::Text("see".into()),
                    ToolOutput::ImageUrl("data:image/png;base64,AA".into()),
                ],
                success: true,
            })
        );
        let odd = json!({"type": "function_call_output", "call_id": "c",
                         "output": [{"type": "input_file", "file_id": "f"}]});
        assert_eq!(answer(&odd), None);
        let mirror = vec![call("c")];
        let items = [mirror.clone(), vec![odd]].concat();
        assert!(matches!(
            plan(&mirror, &held(&["c"]), &items),
            Plan::Fresh(_)
        ));
    }

    /// Codex's raw items and Quip's replay of them differ in ids, statuses,
    /// annotations, null fields and argument spacing, which the model
    /// doesn't see; text, calls and sealed reasoning must agree.
    #[test]
    fn model_views_ignore_what_the_model_never_sees() {
        let raw = json!({"type": "message", "id": "msg_1", "role": "assistant",
                         "status": "completed", "phase": "final_answer",
                         "content": [{"type": "output_text", "text": "Done.", "annotations": []}]});
        let replay = json!({"type": "message", "role": "assistant",
                            "content": [{"type": "output_text", "text": "Done."}],
                            "phase": "final_answer"});
        assert_eq!(model_view(&raw), model_view(&replay));
        let mut other_phase = replay.clone();
        other_phase["phase"] = json!("commentary");
        assert_ne!(model_view(&raw), model_view(&other_phase));

        let raw = json!({"type": "function_call", "id": "fc_1", "status": "completed",
                         "call_id": "c", "name": "read", "namespace": "quip",
                         "arguments": "{\"n\": 1, \"m\": [2]}"});
        let replay = json!({"type": "function_call", "call_id": "c", "name": "read",
                            "namespace": "quip", "arguments": "{\"m\":[2],\"n\":1}"});
        assert_eq!(model_view(&raw), model_view(&replay));
        let mut other_name = replay.clone();
        other_name["name"] = json!("write");
        assert_ne!(model_view(&raw), model_view(&other_name));

        let raw = json!({"type": "reasoning", "id": "rs_1", "content": null,
                         "summary": [{"type": "summary_text", "text": "Plan"}],
                         "encrypted_content": "gAAAA"});
        let replay = json!({"type": "reasoning", "id": "rs_1",
                            "summary": [{"type": "summary_text", "text": "Plan"}],
                            "encrypted_content": "gAAAA"});
        assert_eq!(model_view(&raw), model_view(&replay));
        let mut raw_text = raw.clone();
        raw_text["content"] = json!([{"type": "reasoning_text", "text": "thought"}]);
        assert_ne!(model_view(&raw_text), model_view(&replay));
    }

    #[test]
    fn echo_keys_ignore_codex_normalizations() {
        let sent = json!({"type": "message", "role": "user",
                          "content": [{"type": "input_text", "text": "hi"},
                                      {"type": "input_image", "image_url": "data:image/png;base64,AA", "detail": "high"}]});
        let echo = json!({"type": "message", "id": "msg_x", "role": "user",
                          "content": [{"type": "input_text", "text": "hi"},
                                      {"type": "input_image", "image_url": "data:image/png;base64,BB"}]});
        assert_eq!(echo_key(&sent), echo_key(&echo));
        let agents = json!({"type": "message", "role": "user",
                            "content": [{"type": "input_text", "text": "# AGENTS.md instructions"}]});
        assert_ne!(echo_key(&sent), echo_key(&agents));
        let first = output("call_1", "ok");
        let second = json!({"type": "function_call_output", "call_id": "call_2", "output": "ok",
                            "id": "fco_x"});
        assert_ne!(echo_key(&first), echo_key(&second));
        assert_ne!(echo_key(&first), echo_key(&output("call_1", "other")));
        let reasoning = json!({"type": "reasoning", "summary": []});
        let normalized = json!({"type": "reasoning", "summary": [], "content": null,
                                "encrypted_content": null, "id": "rs_x"});
        assert_eq!(echo_key(&reasoning), echo_key(&normalized));
    }
}
