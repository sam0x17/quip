//! The event stream: one task that long-polls the bound chat's journal and
//! its live run's previews on a daemon connection of its own, and writes the
//! records they translate to.
//!
//! The pump asks only for as many events as the event queue has room for,
//! so a host that stops reading stops the pump and leaves the cursor behind;
//! nothing is dropped, because the journal keeps every event. Each page is
//! followed by a cursor marker, which tells responses that wait for their
//! command's events when those are written.
//!
//! The pump reads what an event leaves out through the hydrator before the
//! translator sees it, and writes `journal_event` records first when a
//! client asked for them. A record larger than the record limit is written
//! without its content and followed by `resync {reason: "record_omitted"}`.
//!
//! A lost daemon connection writes `connection_state {state: "lost"}`, with
//! `daemon` naming what the daemon's user service is doing when its records
//! say (`updating`, `restarting`, `starting` or `stopped`), and again each
//! time that changes. The pump connects again with backoff and continues
//! from its cursor, writing `connection_state {state: "restored"}`, and
//! `resync {reason:
//! "reconnected"}` when a reply was streaming. An ephemeral chat gone with
//! its daemon writes `resync {reason: "session_lost"}` and stops the stream
//! until another chat is bound. A daemon that comes back speaking another
//! protocol ends the process.
//!
//! When the process binds another chat, the pump drops what it knew of the
//! last one, writes `resync {reason: "session_changed"}` and `session_bound`,
//! and streams the new chat from its head.
//!
//! `compact` tells the pump when the compaction it runs starts and ends
//! without a checkpoint, so the stream writes its records with reason
//! `manual`.
//!
//! The pump publishes each run state it translates, with the event that
//! brought it, so `abort` can wait until the run it paused stops working
//! and its records are queued without holding a daemon connection.

pub(super) mod translate;

pub(crate) use translate::{Delta, Manual, delta};

use super::{
    RpcTuning, daemon_error,
    hydrate::{self, Daemon, Wants},
    output::{Mark, Output},
    pool::Pool,
    session_unavailable, unexpected,
};
use crate::{Client, daemon_state::daemon_transition};
use quip_types::{
    ClientAction, Event, EventSequence, EventWait, PreviewCursor, PreviewWatch, RunId, RunState,
    ServerResult,
    rpc::{
        ConnectionState, DaemonActivity, RPC_EVENT_PAGE_LIMIT, RPC_EVENT_WAIT_MS, Resync,
        ResyncReason, RpcError, RpcErrorCode, RpcEvent, RpcSession,
    },
};
use serde_json::{Value, json};
use std::{future::Future, sync::Arc, time::Duration};
use tokio::{
    sync::{mpsc, oneshot, watch},
    task::JoinHandle,
};
use translate::{Family, ManualCompaction, Out, Translator};

/// The first wait before connecting again, doubled after each failure.
const FIRST_BACKOFF: Duration = Duration::from_millis(100);
const LAST_BACKOFF: Duration = Duration::from_secs(2);

/// The keys whose values an omitted record leaves out.
const CONTENT_KEYS: [&str; 6] = [
    "message",
    "toolResults",
    "messages",
    "result",
    "args",
    "event",
];

/// The records a client receives.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Subscription {
    /// Session events: the agent, turn, message, tool, queue, compaction
    /// and chat records.
    pub session_events: bool,
    /// `journal_event` records.
    pub journal: bool,
    /// Message deltas and compaction starts from the live run's previews.
    pub previews: bool,
    /// Image bytes in events, in place of blob references.
    pub inline_images: bool,
}

impl Default for Subscription {
    fn default() -> Self {
        Self {
            session_events: true,
            journal: false,
            previews: true,
            inline_images: false,
        }
    }
}

/// A `subscribe` command's changes; what it leaves out stays as it was.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct Change {
    pub session_events: Option<bool>,
    pub journal: Option<bool>,
    pub previews: Option<bool>,
    pub inline_images: Option<bool>,
}

impl Subscription {
    fn apply(&mut self, change: Change) {
        let Change {
            session_events,
            journal,
            previews,
            inline_images,
        } = change;
        self.session_events = session_events.unwrap_or(self.session_events);
        self.journal = journal.unwrap_or(self.journal);
        self.previews = previews.unwrap_or(self.previews);
        self.inline_images = inline_images.unwrap_or(self.inline_images);
    }

    fn watches_previews(&self) -> bool {
        self.session_events && self.previews
    }
}

enum Control {
    Subscribe {
        change: Change,
        /// The binding whose cursor `after` is.
        generation: u64,
        after: Option<EventSequence>,
        reply: oneshot::Sender<Result<EventSequence, RpcError>>,
    },
    /// Stream another chat from its head.
    Bind {
        pool: Arc<Pool>,
        session: RpcSession,
        reply: oneshot::Sender<()>,
    },
    /// A compaction this process runs in the `generation`th binding.
    Compaction {
        generation: u64,
        change: Manual,
        reply: oneshot::Sender<()>,
    },
}

/// The last run state the stream translated for the bound chat.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct RunSeen {
    /// The binding whose chat it belongs to.
    pub generation: u64,
    /// The journal event that brought it, or the binding's cursor when the
    /// stream has translated no run change of the chat since it was bound.
    pub seq: EventSequence,
    /// The run and its state.
    pub run: Option<(RunId, RunState)>,
}

/// The handle commands reach the pump through.
pub(crate) struct EventStream {
    control: mpsc::Sender<Control>,
    failed: watch::Receiver<bool>,
    runs: watch::Receiver<RunSeen>,
}

impl EventStream {
    /// Starts the pump at journal cursor `cursor` of the chat `pool` binds.
    pub fn start(
        pool: Arc<Pool>,
        output: Output,
        tuning: RpcTuning,
        cursor: EventSequence,
    ) -> (Self, JoinHandle<()>) {
        let (control, controls) = mpsc::channel(8);
        let (failing, failed) = watch::channel(false);
        let (seen, runs) = watch::channel(RunSeen {
            generation: pool.binding.generation,
            seq: cursor,
            run: None,
        });
        let pump = Pump {
            generation: pool.binding.generation,
            pool,
            output,
            tuning,
            controls,
            failing,
            seen,
            subscription: Subscription::default(),
            cursor,
            translator: None,
            connection: None,
            activity: (None, None),
            watch: None,
            lost: false,
            parked: None,
            manual: ManualCompaction::default(),
        };
        let stream = Self {
            control,
            failed,
            runs,
        };
        (stream, tokio::spawn(pump.run()))
    }

    /// A handle with no pump, for tests of the command loop.
    #[cfg(test)]
    pub fn idle() -> Self {
        let (control, _) = mpsc::channel(1);
        let (_, failed) = watch::channel(false);
        let (_, runs) = watch::channel(RunSeen::default());
        Self {
            control,
            failed,
            runs,
        }
    }

    /// The run states the stream translates, newest first: each change
    /// replaces the last.
    pub fn runs(&self) -> watch::Receiver<RunSeen> {
        self.runs.clone()
    }

    /// Applies `change`, and with `after`, a journal cursor of the
    /// `generation`th binding, rewinds the stream to it. Returns the cursor
    /// the stream continues from.
    pub async fn subscribe(
        &self,
        change: Change,
        generation: u64,
        after: Option<EventSequence>,
    ) -> Result<EventSequence, RpcError> {
        let (reply, answer) = oneshot::channel();
        self.control
            .send(Control::Subscribe {
                change,
                generation,
                after,
                reply,
            })
            .await
            .map_err(|_| stopped())?;
        answer.await.map_err(|_| stopped())?
    }

    /// Streams the chat `pool` binds from the cursor it was bound at, once
    /// the stream's `resync` and `session_bound` records are queued, with a
    /// marker at that cursor.
    pub async fn bind(&self, pool: Arc<Pool>, session: RpcSession) -> Result<(), RpcError> {
        let (reply, answer) = oneshot::channel();
        self.control
            .send(Control::Bind {
                pool,
                session,
                reply,
            })
            .await
            .map_err(|_| stopped())?;
        answer.await.map_err(|_| stopped())
    }

    /// Tells the stream about a compaction this process runs in the
    /// `generation`th binding, and returns once the records it writes are
    /// queued. A stream that stopped is not told.
    pub async fn compaction(&self, generation: u64, change: Manual) {
        let (reply, answer) = oneshot::channel();
        let control = Control::Compaction {
            generation,
            change,
            reply,
        };
        if self.control.send(control).await.is_ok() {
            let _ = answer.await;
        }
    }

    /// Resolves once the daemon came back speaking another protocol.
    pub async fn failed(&self) {
        let mut failed = self.failed.clone();
        if failed.wait_for(|failed| *failed).await.is_err() {
            std::future::pending::<()>().await;
        }
    }
}

fn stopped() -> RpcError {
    RpcError::new(RpcErrorCode::Internal, "the event stream stopped")
}

/// The pump's daemon connection.
struct Connection {
    client: Client,
    limit: Duration,
}

impl Daemon for Connection {
    fn request(
        &mut self,
        action: ClientAction,
    ) -> impl Future<Output = Result<ServerResult, RpcError>> + Send {
        timed(&mut self.client, self.limit, action)
    }
}

async fn timed(
    client: &mut Client,
    limit: Duration,
    action: ClientAction,
) -> Result<ServerResult, RpcError> {
    match tokio::time::timeout(limit, client.request(action)).await {
        Err(_) => Err(RpcError::new(
            RpcErrorCode::DaemonTimeout,
            "the quip daemon did not answer in time",
        )),
        Ok(result) => result.map_err(daemon_error),
    }
}

/// Why a step of the pump stopped.
enum Stop {
    /// A control arrived during the long poll, which was dropped.
    Control(Control),
    Failed(RpcError),
}

impl From<RpcError> for Stop {
    fn from(error: RpcError) -> Self {
        Self::Failed(error)
    }
}

/// The live run's previews the pump follows.
struct Watch {
    run_id: RunId,
    after: Option<PreviewCursor>,
}

struct Pump {
    /// The binding the pool reaches, which every marker names.
    generation: u64,
    pool: Arc<Pool>,
    output: Output,
    tuning: RpcTuning,
    controls: mpsc::Receiver<Control>,
    failing: watch::Sender<bool>,
    /// The last run state translated.
    seen: watch::Sender<RunSeen>,
    subscription: Subscription,
    /// The journal cursor every event of the chat up to which is
    /// translated, at most the chat's head.
    cursor: EventSequence,
    /// The chat's translator, once its state is read.
    translator: Option<Translator>,
    connection: Option<Connection>,
    watch: Option<Watch>,
    /// `connection_state {state: "lost"}` was written without a restore.
    lost: bool,
    /// What the daemon's user service was doing, as the last lost record
    /// said: a change writes another.
    activity: (Option<DaemonActivity>, Option<String>),
    /// Why the stream stopped, until another chat is bound.
    parked: Option<RpcError>,
    /// The compactions this process runs, until the translator is made.
    manual: ManualCompaction,
}

impl Pump {
    async fn run(mut self) {
        let mut backoff = FIRST_BACKOFF;
        loop {
            if self.parked.is_some() {
                match self.controls.recv().await {
                    Some(control) => self.control(control).await,
                    None => return,
                }
                backoff = FIRST_BACKOFF;
                continue;
            }
            let room = tokio::select! {
                biased;
                control = self.controls.recv() => match control {
                    Some(control) => {
                        self.control(control).await;
                        continue;
                    }
                    None => return,
                },
                room = self.output.event_room() => room,
            };
            let error = match self.step(room).await {
                Ok(()) => {
                    backoff = FIRST_BACKOFF;
                    continue;
                }
                Err(Stop::Control(control)) => {
                    self.control(control).await;
                    continue;
                }
                Err(Stop::Failed(error)) => error,
            };
            match error.code {
                RpcErrorCode::DaemonIncompatible => {
                    self.connection = None;
                    self.lose().await;
                    self.failing.send_replace(true);
                    self.parked = Some(error);
                    continue;
                }
                RpcErrorCode::SessionUnavailable => {
                    self.connection = None;
                    self.quip(RpcEvent::Resync(Resync {
                        reason: ResyncReason::SessionLost,
                        cursor: self.cursor,
                    }))
                    .await;
                    self.parked = Some(session_unavailable());
                    continue;
                }
                RpcErrorCode::DaemonUnavailable | RpcErrorCode::DaemonTimeout => {
                    self.connection = None;
                    self.lose().await;
                }
                // A daemon preparing a shutdown, or a read that may pass.
                _ => self.connection = None,
            }
            let wait = tokio::time::sleep(backoff);
            backoff = (backoff * 2).min(LAST_BACKOFF);
            tokio::pin!(wait);
            loop {
                tokio::select! {
                    biased;
                    control = self.controls.recv() => match control {
                        Some(control) => self.control(control).await,
                        None => return,
                    },
                    () = &mut wait => break,
                }
            }
        }
    }

    /// Writes `connection_state {state: "lost"}` with what the daemon's
    /// user service is doing, once, and again each time that changes.
    async fn lose(&mut self) {
        let activity = daemon_transition(&self.pool.paths).rpc_activity();
        if !self.lost || activity != self.activity {
            self.lost = true;
            self.activity.clone_from(&activity);
            let (daemon, revision) = activity;
            self.quip(RpcEvent::ConnectionState {
                state: ConnectionState::Lost,
                daemon_pid: None,
                daemon,
                revision,
            })
            .await;
        }
    }

    async fn control(&mut self, control: Control) {
        let (change, generation, after, reply) = match control {
            Control::Subscribe {
                change,
                generation,
                after,
                reply,
            } => (change, generation, after, reply),
            Control::Bind {
                pool,
                session,
                reply,
            } => {
                self.bind(pool, session).await;
                let _ = reply.send(());
                return;
            }
            Control::Compaction {
                generation,
                change,
                reply,
            } => {
                // A job in a chat no longer bound writes nothing.
                if generation == self.generation {
                    let out = match self.translator.as_mut() {
                        Some(translator) => translator.manual(change),
                        None => self.manual.change(change),
                    };
                    self.emit(out).await;
                }
                let _ = reply.send(());
                return;
            }
        };
        if let Some(error) = &self.parked {
            let _ = reply.send(Err(error.clone()));
            return;
        }
        if after.is_some() && generation != self.generation {
            let _ = reply.send(Err(RpcError::new(
                RpcErrorCode::Conflict,
                "Another chat was bound while subscribe ran; send it again",
            )));
            return;
        }
        self.subscription.apply(change);
        if let Some(after) = after {
            self.quip(RpcEvent::Resync(Resync {
                reason: ResyncReason::Replay,
                cursor: after,
            }))
            .await;
            if let Some(translator) = self.translator.as_mut() {
                translator.detach();
            }
            self.cursor = after;
            self.watch = None;
        }
        let _ = reply.send(Ok(self.cursor));
    }

    /// Forgets the chat streamed so far and streams the one `pool` binds
    /// from its head, after `resync` and `session_bound` records.
    async fn bind(&mut self, pool: Arc<Pool>, session: RpcSession) {
        self.generation = pool.binding.generation;
        self.cursor = pool.binding.cursor();
        self.pool = pool;
        self.connection = None;
        self.translator = None;
        self.manual = ManualCompaction::default();
        self.watch = None;
        // A daemon that came back speaking another protocol still ends the
        // process.
        if self
            .parked
            .as_ref()
            .is_some_and(|error| error.code == RpcErrorCode::SessionUnavailable)
        {
            self.parked = None;
        }
        self.quip(RpcEvent::Resync(Resync {
            reason: ResyncReason::SessionChanged,
            cursor: self.cursor,
        }))
        .await;
        self.quip(RpcEvent::SessionBound { session }).await;
        self.output.mark(Mark::new(self.generation, self.cursor));
        self.seen.send_replace(RunSeen {
            generation: self.generation,
            seq: self.cursor,
            run: None,
        });
    }

    /// Opens the connection when there is none, and reads the chat's state
    /// for the translator when it has none.
    async fn connect(&mut self) -> Result<(), RpcError> {
        if self.connection.is_none() {
            let (client, daemon_pid) = self.pool.event_connection().await?;
            self.connection = Some(Connection {
                client,
                limit: self.tuning.request,
            });
            if self.lost {
                self.lost = false;
                self.activity = (None, None);
                self.quip(RpcEvent::ConnectionState {
                    state: ConnectionState::Restored,
                    daemon_pid: Some(daemon_pid),
                    daemon: None,
                    revision: None,
                })
                .await;
                if self.translator.as_ref().is_some_and(Translator::streaming) {
                    self.quip(RpcEvent::Resync(Resync {
                        reason: ResyncReason::Reconnected,
                        cursor: self.cursor,
                    }))
                    .await;
                }
            }
            // A snapshot of another daemon's run means nothing to this one.
            if let Some(watch) = self.watch.as_mut() {
                watch.after = None;
            }
        }
        if self.translator.is_none() {
            let connection = self.connection.as_mut().expect("connected above");
            let binding = hydrate::binding(connection, self.pool.binding.session_id).await?;
            let (mut translator, out) = Translator::bind(binding, self.cursor);
            translator.adopt(std::mem::take(&mut self.manual));
            self.translator = Some(translator);
            self.emit(out).await;
        }
        Ok(())
    }

    /// Waits for one page of events and the live run's newest preview,
    /// writes their records and marks the cursor they reach.
    async fn step(&mut self, room: usize) -> Result<(), Stop> {
        self.connect().await?;
        let live = self
            .translator
            .as_ref()
            .and_then(Translator::live_run)
            .filter(|_| self.subscription.watches_previews());
        if self.watch.as_ref().map(|watch| watch.run_id) != live {
            self.watch = live.map(|run_id| Watch {
                run_id,
                after: None,
            });
        }
        let action = ClientAction::WaitEvents {
            session_id: self.pool.binding.session_id,
            after: self.cursor,
            limit: (room.min(RPC_EVENT_PAGE_LIMIT as usize) as u32).max(1),
            preview: self.watch.as_ref().map(|watch| PreviewWatch {
                run_id: watch.run_id,
                after: watch.after.clone(),
            }),
            wait_ms: RPC_EVENT_WAIT_MS,
        };
        let limit = self.tuning.request + Duration::from_millis(RPC_EVENT_WAIT_MS.into());
        let connection = self.connection.as_mut().expect("connected above");
        let answer = tokio::select! {
            biased;
            control = self.controls.recv() => Err(control),
            answer = timed(&mut connection.client, limit, action) => Ok(answer),
        };
        let answer = match answer {
            Ok(answer) => answer,
            Err(control) => {
                // The connection still owes the dropped wait's answer.
                self.connection = None;
                return match control {
                    Some(control) => Err(Stop::Control(control)),
                    None => Ok(()),
                };
            }
        };
        let wait = match answer {
            Ok(ServerResult::EventWait(wait)) => *wait,
            Ok(_) => return Err(unexpected("event").into()),
            // An older daemon that does not know the wait.
            Err(error) if error.code == RpcErrorCode::InvalidRequest => {
                return Err(super::incompatible().into());
            }
            Err(error) => return Err(error.into()),
        };
        self.page(wait).await?;
        Ok(())
    }

    async fn page(&mut self, wait: EventWait) -> Result<(), RpcError> {
        let EventWait {
            events,
            head,
            session_head,
            preview,
            ..
        } = wait;
        // A page reads the queue and the models once, after their last
        // change in it.
        let last_queue = events
            .iter()
            .rposition(|event| matches!(event.event, Event::InputQueueChanged { .. }));
        let last_models = events
            .iter()
            .rposition(|event| matches!(event.event, Event::ChatModelsChanged { .. }));
        for (index, event) in events.iter().enumerate() {
            let translator = self.translator.as_ref().expect("bound before the wait");
            let session = self.subscription.session_events;
            let wants = Wants {
                // Messages and tool results show only while a run is live.
                text: session && translator.live_run().is_some(),
                images: session && self.subscription.inline_images,
                queue: session && last_queue == Some(index),
                models: last_models == Some(index),
            };
            let connection = self.connection.as_mut().expect("connected before the wait");
            let hydrated = match hydrate::event(connection, event, wants).await {
                Ok(hydrated) => hydrated,
                Err(error) if connection_failed(&error) => return Err(error),
                // A read the daemon refuses, as of a blob it no longer has,
                // leaves the records with references and previews.
                Err(_) => hydrate::Hydrated::default(),
            };
            if self.subscription.journal {
                let record = RpcEvent::JournalEvent {
                    seq: event.sequence,
                    event: Box::new(event.clone()),
                };
                let record = serde_json::to_value(record).expect("records serialize");
                self.write(record, Some(event.sequence)).await;
            }
            let out = self
                .translator
                .as_mut()
                .expect("bound before the wait")
                .event(event, hydrated);
            self.emit(out).await;
            self.cursor = event.sequence;
            if let Event::RunChanged(run) = &event.event
                && run.session_id == self.pool.binding.session_id
            {
                self.seen.send_replace(RunSeen {
                    generation: self.generation,
                    seq: event.sequence,
                    run: Some((run.id, run.state)),
                });
            }
        }
        let reached = events.last().map_or(self.cursor, |event| event.sequence);
        // The cursor stays within the chat's journal, so every cursor the
        // process reports can rewind the stream. No event of the chat lies
        // between its head and the journal's, so a page that reaches the
        // chat's head lets responses waiting for any event up to the
        // journal's head go.
        let written = if reached >= session_head {
            self.cursor = self.cursor.max(session_head);
            self.cursor.max(head)
        } else {
            self.cursor
        };
        self.pool.binding.advance(self.cursor);
        if let Some(preview) = preview
            && let Some(watch) = self.watch.as_mut()
            && watch.run_id == preview.lease.run_id
        {
            watch.after = Some(PreviewCursor {
                stream_id: preview.stream_id.clone(),
                revision: preview.revision,
            });
            let out = self
                .translator
                .as_mut()
                .expect("bound before the wait")
                .preview(&preview, self.cursor);
            self.emit(out).await;
        }
        self.output.mark(Mark::new(self.generation, written));
        Ok(())
    }

    async fn quip(&self, event: RpcEvent) {
        let record = serde_json::to_value(event).expect("records serialize");
        self.write(record, None).await;
    }

    async fn emit(&self, out: Vec<Out>) {
        for Out {
            family,
            seq,
            record,
        } in out
        {
            if family == Family::Session && !self.subscription.session_events {
                continue;
            }
            self.write(record, seq).await;
        }
    }

    /// Writes a record, or, when it is larger than the record limit, the
    /// record without its content and a `resync` that names it.
    async fn write(&self, record: Value, seq: Option<EventSequence>) {
        let (line, omitted) = fit(record, self.output.max_record());
        if let Some(line) = line {
            self.output.event(line).await;
        }
        if omitted {
            let resync = RpcEvent::Resync(Resync {
                reason: ResyncReason::RecordOmitted {
                    seq: seq.unwrap_or(self.cursor),
                },
                cursor: self.cursor,
            });
            let line = serde_json::to_vec(&resync).expect("records serialize");
            self.output.event(line).await;
        }
    }
}

/// Whether a failed read means the connection or the chat is gone.
fn connection_failed(error: &RpcError) -> bool {
    matches!(
        error.code,
        RpcErrorCode::DaemonUnavailable
            | RpcErrorCode::DaemonTimeout
            | RpcErrorCode::DaemonIncompatible
            | RpcErrorCode::SessionUnavailable
    )
}

/// A record's JSON text within `max` bytes, and whether its content was
/// left out to fit: each content key's value becomes `{"type": "omitted",
/// "bytes": N}`. A record that still does not fit is not written.
fn fit(mut record: Value, max: usize) -> (Option<Vec<u8>>, bool) {
    let line = serde_json::to_vec(&record).expect("records serialize");
    if line.len() <= max {
        return (Some(line), false);
    }
    if let Value::Object(fields) = &mut record {
        for key in CONTENT_KEYS {
            if let Some(value) = fields.get_mut(key) {
                let bytes = serde_json::to_vec(value).map_or(0, |json| json.len());
                *value = json!({"type": "omitted", "bytes": bytes});
            }
        }
    }
    let line = serde_json::to_vec(&record).expect("records serialize");
    ((line.len() <= max).then_some(line), true)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_record_over_the_limit_keeps_its_kind_and_sequence_without_its_content() {
        let record = json!({
            "type": "message_end",
            "seq": 7,
            "message": {"role": "user", "content": [{"type": "text", "text": "x".repeat(500)}]},
        });
        let (line, omitted) = fit(record.clone(), 1000);
        assert!(!omitted);
        assert_eq!(
            serde_json::from_slice::<Value>(&line.unwrap()).unwrap(),
            record
        );
        let (line, omitted) = fit(record.clone(), 200);
        assert!(omitted);
        let bytes = serde_json::to_vec(&record["message"]).unwrap().len();
        assert_eq!(
            serde_json::from_slice::<Value>(&line.unwrap()).unwrap(),
            json!({"type": "message_end", "seq": 7, "message": {"type": "omitted", "bytes": bytes}})
        );
        let (line, omitted) = fit(record, 20);
        assert!(omitted);
        assert_eq!(line, None, "a record that cannot fit is left out whole");
    }

    #[test]
    fn a_subscription_change_keeps_what_it_leaves_out() {
        let mut subscription = Subscription::default();
        subscription.apply(Change {
            journal: Some(true),
            ..Change::default()
        });
        assert_eq!(
            subscription,
            Subscription {
                journal: true,
                ..Subscription::default()
            }
        );
        subscription.apply(Change {
            session_events: Some(false),
            inline_images: Some(true),
            ..Change::default()
        });
        assert!(subscription.journal && subscription.inline_images);
        assert!(!subscription.watches_previews());
    }

    use crate::rpc::{
        output::OutputLimits,
        pool::{self, Binding},
        test_daemon::{Fixture, fixture},
    };
    use quip_types::{JournalEvent, SessionId};
    use std::sync::atomic::Ordering;
    use tokio::io::{AsyncBufReadExt, BufReader, DuplexStream, Lines};

    const LIMIT: Duration = Duration::from_secs(5);

    /// A pump for a saved chat on the fake daemon, writing records of at most
    /// `max_record` bytes, and the host's end of its stdout.
    async fn pump(
        fixture: &Fixture,
        max_record: usize,
    ) -> (EventStream, JoinHandle<()>, Lines<BufReader<DuplexStream>>) {
        let limits = OutputLimits {
            max_record,
            ..OutputLimits::default()
        };
        pump_with(fixture, limits, 64 * 1024).await
    }

    /// A pump writing within `limits` to a stdout pipe of `stdout_bytes`.
    async fn pump_with(
        fixture: &Fixture,
        limits: OutputLimits,
        stdout_bytes: usize,
    ) -> (EventStream, JoinHandle<()>, Lines<BufReader<DuplexStream>>) {
        let (control, pid) = pool::handshake(&fixture.paths, LIMIT).await.unwrap();
        let tuning = RpcTuning::default();
        let binding = Binding::saved(SessionId::new(), pid, 0);
        let pool = Pool::new(fixture.paths.clone(), tuning, binding, control);
        let (rpc_stdout, stdout) = tokio::io::duplex(stdout_bytes);
        let (output, _writer) =
            Output::start(rpc_stdout, b"{\"type\":\"rpc_ready\"}".to_vec(), limits, 0);
        let (events, task) = EventStream::start(pool, output, tuning, 0);
        let mut lines = BufReader::new(stdout).lines();
        let ready = lines.next_line().await.unwrap().unwrap();
        assert_eq!(ready, "{\"type\":\"rpc_ready\"}");
        (events, task, lines)
    }

    async fn next(lines: &mut Lines<BufReader<DuplexStream>>) -> Value {
        let line = tokio::time::timeout(LIMIT, lines.next_line())
            .await
            .expect("a record within the limit")
            .unwrap()
            .expect("stdout is open");
        serde_json::from_str(&line).unwrap()
    }

    #[tokio::test]
    async fn an_event_over_the_record_limit_is_written_without_its_content_and_named_by_a_resync() {
        let fixture = fixture();
        let (events, task, mut stdout) = pump(&fixture, 1024).await;
        let journal = Change {
            journal: Some(true),
            ..Change::default()
        };
        assert_eq!(events.subscribe(journal, 0, None).await.unwrap(), 0);
        let event = |sequence, name: String| JournalEvent {
            version: 1,
            sequence,
            recorded_at: 0,
            session_id: SessionId::new(),
            event: Event::SessionRenamed {
                name,
                metadata_revision: sequence,
            },
        };
        let big = event(1, "x".repeat(4096));
        let bytes = serde_json::to_vec(&big).unwrap().len();
        fixture
            .daemon
            .events
            .lock()
            .unwrap()
            .extend([big, event(2, "small".into())]);
        assert_eq!(
            next(&mut stdout).await,
            json!({"type": "journal_event", "seq": 1, "event": {"type": "omitted", "bytes": bytes}})
        );
        assert_eq!(
            next(&mut stdout).await,
            json!({"type": "resync", "reason": "record_omitted", "seq": 1, "cursor": 0})
        );
        // Another chat's rename shows only as a journal event.
        let small = next(&mut stdout).await;
        assert_eq!(small["seq"], 2);
        assert_eq!(small["event"]["event"]["data"]["name"], "small");
        task.abort();
    }

    #[tokio::test]
    async fn a_host_that_stops_reading_stops_the_pump_which_reads_only_what_the_queue_has_room_for()
    {
        let fixture = fixture();
        let limits = OutputLimits {
            event_records: 2,
            ..OutputLimits::default()
        };
        // A pipe smaller than one record stalls the writer.
        let (events, task, mut stdout) = pump_with(&fixture, limits, 64).await;
        let journal = Change {
            journal: Some(true),
            ..Change::default()
        };
        events.subscribe(journal, 0, None).await.unwrap();
        let session_id = SessionId::new();
        fixture
            .daemon
            .events
            .lock()
            .unwrap()
            .extend((1..=20).map(|sequence| JournalEvent {
                version: 1,
                sequence,
                recorded_at: 0,
                session_id,
                event: Event::SessionRenamed {
                    name: format!("name {sequence}"),
                    metadata_revision: sequence,
                },
            }));

        // The writer holds one record it cannot finish and the queue the
        // other; the pump waits for room without asking the daemon for more.
        let waits = || fixture.daemon.waits.lock().unwrap().clone();
        let stalled = tokio::time::timeout(LIMIT, async {
            loop {
                let before = waits();
                tokio::time::sleep(Duration::from_millis(200)).await;
                if waits() == before && before.iter().any(|(_, given)| *given > 0) {
                    break before;
                }
            }
        })
        .await
        .expect("the pump stops polling");
        let read: usize = stalled.iter().map(|(_, given)| given).sum();
        assert_eq!(read, limits.event_records, "{stalled:?}");

        // Once the host reads again, every event follows in order.
        for sequence in 1..=20 {
            let record = next(&mut stdout).await;
            assert_eq!(record["type"], "journal_event");
            assert_eq!(record["seq"], sequence);
        }
        let waits = waits();
        assert!(
            waits
                .iter()
                .all(|(asked, given)| (1..=2).contains(asked) && *given <= *asked as usize),
            "each poll asks for no more than the queue has room for: {waits:?}"
        );
        let read: usize = waits.iter().map(|(_, given)| given).sum();
        assert_eq!(read, 20, "each event is read once");
        task.abort();
    }

    #[tokio::test]
    async fn a_daemon_speaking_another_protocol_stops_the_stream_and_fails_the_process() {
        let fixture = fixture();
        fixture.daemon.incompatible.store(true, Ordering::SeqCst);
        let (events, _task, mut stdout) = pump(&fixture, 1024).await;
        assert_eq!(
            next(&mut stdout).await,
            json!({"type": "connection_state", "state": "lost"})
        );
        tokio::time::timeout(LIMIT, events.failed()).await.unwrap();
        let error = events
            .subscribe(Change::default(), 0, None)
            .await
            .unwrap_err();
        assert_eq!(error.code, RpcErrorCode::DaemonIncompatible);
    }
}
