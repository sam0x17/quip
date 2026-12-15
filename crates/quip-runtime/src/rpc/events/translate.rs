//! The translation of one chat's journal events and run previews into
//! session event records. It reads nothing itself: the hydrator reads what
//! an event leaves out before the event arrives here.
//!
//! Turns follow the journal:
//!
//! - A run that starts, or starts again at a higher epoch or after a
//!   scheduled retry, writes `agent_start` and `turn_start`.
//! - After a `turn_end`, the next user message, new stream or reply opens a
//!   turn with `turn_start`.
//! - A run that stops working closes an open message as `aborted` and an
//!   open turn with the tool results so far, then writes `agent_end`, and
//!   `agent_settled` unless a scheduled retry or an active goal will go on.
//!   It is `aborted` when it stopped short of completing after the user
//!   asked it to pause, as a tool the pause cut short leaves it blocked.
//!
//! A stream's records come from previews: `message_start` when a generating
//! stream begins, then `message_update` deltas taken exactly from the
//! previews' byte offsets. A stream that lost bytes between two previews
//! writes `resync {reason: "stream_gap"}` and continues from the newer
//! preview. The reply's journal node then writes each block's end with its
//! stored content and `message_end`; a stream it finished takes no more
//! previews. Records that come from a journal event carry its `seq`.
//!
//! While the live run waits before its model request, a `run_wait` record
//! names each change of what it waits for, as its previews say, and
//! `wait: null` when that ends before the reply streams.
//!
//! Each one-time notice of a provider transport that the run's previews
//! carry, such as the Codex pipe's or the Claude session's first-use
//! notice, is a `notice {level: "warning", text}` record, written once per
//! run attempt however many previews carry it.
//!
//! A compaction this process started writes `compaction_start` and
//! `compaction_end` with reason `manual`: the start when the job starts,
//! the end with its checkpoint node, or when the job ends without one.
//! Other checkpoints write reason `threshold`.

use crate::rpc::{
    hydrate::{Binding, Hydrated},
    shape::{self, Bodies, Shaper},
};
use quip_types::{
    BranchId, ChatModel, ContentBlock, ConversationNode, DisplayProfile, Event, EventSequence,
    GoalId, GoalSlot, GoalStatusKind, JournalEvent, Message, ModelRetryStatus, NodeId, NodePayload,
    QueuedInputKind, Role, Run, RunId, RunLease, RunState, SessionId, ThinkingLevel, TimestampMs,
    ToolInvocation, ToolState, TurnPhase, TurnPreview, TurnWait,
    rpc::{NoticeLevel, RPC_AGENT_END_MESSAGES_BYTES, Resync, ResyncReason, RpcEvent},
};
use serde_json::{Map, Value, json};
use std::collections::{HashMap, HashSet, VecDeque};

/// Finished or passed-over streams remembered, so their late previews are
/// ignored.
const FINISHED_STREAMS: usize = 32;

/// Which records a client chose to receive.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Family {
    /// A session event, which `subscribe {sessionEvents: false}` leaves out.
    Session,
    /// A record only Quip writes, which is always written.
    Quip,
}

/// One record the translator wrote.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Out {
    pub family: Family,
    /// The journal event it comes from; `None` for a record from a preview.
    pub seq: Option<EventSequence>,
    pub record: Value,
}

/// A change in a compaction this process runs.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Manual {
    /// The job started; its checkpoint will be the node `NodeId`.
    Started(NodeId),
    /// The job ended without a checkpoint: cancelled when `aborted`, else
    /// failed with `error`.
    Ended {
        node: NodeId,
        aborted: bool,
        error: Option<String>,
    },
}

/// The compactions this process started whose ends are not written yet, by
/// their checkpoints' nodes. Each `compact` writes its own start and end,
/// even while another runs.
#[derive(Default)]
pub(crate) struct ManualCompaction {
    nodes: HashSet<NodeId>,
}

impl ManualCompaction {
    /// The records a change writes: `compaction_start` when a job starts,
    /// and `compaction_end` when a job it follows ends without a checkpoint.
    pub fn change(&mut self, change: Manual) -> Vec<Out> {
        let record = |fields: Value| Out {
            family: Family::Session,
            seq: None,
            record: fields,
        };
        match change {
            Manual::Started(node) => {
                self.nodes.insert(node);
                vec![record(
                    json!({"type": "compaction_start", "reason": "manual"}),
                )]
            }
            // A job whose checkpoint already ended it writes nothing more.
            Manual::Ended { node, .. } if !self.nodes.contains(&node) => Vec::new(),
            Manual::Ended {
                node,
                aborted,
                error,
            } => {
                self.nodes.remove(&node);
                let mut end = json!({
                    "type": "compaction_end",
                    "reason": "manual",
                    "aborted": aborted,
                    "willRetry": false,
                });
                if let Some(error) = error.filter(|_| !aborted) {
                    end["errorMessage"] = format!("Compaction failed: {error}").into();
                }
                vec![record(end)]
            }
        }
    }

    /// Whether `node` is the checkpoint of a job it follows.
    fn ends_with(&self, node: NodeId) -> bool {
        self.nodes.contains(&node)
    }
}

struct RunTrack {
    id: RunId,
    retry_attempt: Option<u32>,
    epoch: u64,
    state: RunState,
}

#[derive(Default)]
struct ToolTrack {
    started_at: Option<TimestampMs>,
    ended: bool,
}

/// A run between `agent_start` and `agent_end`.
struct Agent {
    run_id: RunId,
    turn: Option<Turn>,
    /// The messages `agent_end` lists, within its byte limit.
    messages: Vec<Value>,
    bytes: usize,
    omitted: usize,
    tools: HashMap<String, ToolTrack>,
    /// What the last `run_wait` record said the run waits for. `agent_end`
    /// ends a wait without one.
    wait: Option<TurnWait>,
}

/// A turn between `turn_start` and `turn_end`.
#[derive(Default)]
struct Turn {
    /// The reply the turn ends with.
    message: Option<Value>,
    /// The reply's tool calls whose results have not arrived.
    pending: Vec<String>,
    results: Vec<Value>,
    stream: Option<Stream>,
}

/// A reply streaming from previews.
struct Stream {
    id: String,
    cache_apart: bool,
    blocks: Vec<Block>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum BlockKind {
    Thinking,
    Text,
    /// A tool call by the model's index.
    Tool(u32),
}

/// One content block of a streaming reply, in `contentIndex` order.
struct Block {
    kind: BlockKind,
    /// The byte of the block's stream text its deltas have reached.
    end: u64,
    /// What the deltas wrote, for a reply cut short without its node.
    text: String,
    id: String,
    name: String,
    /// Whether the node has ended it.
    claimed: bool,
}

pub(crate) struct Translator {
    session_id: SessionId,
    /// The chat's selected branch, whose nodes and queue it shows.
    branch_id: BranchId,
    models: Vec<ChatModel>,
    display: Option<DisplayProfile>,
    /// Tool names by call ID, which tool results do not repeat.
    tool_names: HashMap<String, String>,
    run: Option<RunTrack>,
    agent: Option<Agent>,
    /// An `agent_end` was written without `agent_settled`.
    unsettled: bool,
    /// The last `agent_end` said `willRetry`.
    retrying: bool,
    goal: Option<GoalId>,
    /// The chat's goal will start another run when this one completes.
    goal_continues: bool,
    /// A `compaction_start` was written without `compaction_end`.
    compacting: bool,
    /// The compaction this process started.
    manual: ManualCompaction,
    /// A new stream may begin: something the executor answers was appended
    /// since the last reply. A preview of an unknown stream that arrives
    /// otherwise is a late preview of a reply already shown.
    expect_stream: bool,
    finished: VecDeque<String>,
    out: Vec<Out>,
    /// The journal event being translated.
    seq: Option<EventSequence>,
    /// The journal cursor events continue from, for resync records.
    cursor: EventSequence,
    /// The provider notices written for a run attempt, each once however
    /// many of its previews carry it (CP §3.4).
    notices: (Option<RunLease>, Vec<String>),
}

fn live_retry(run: &Run) -> Option<u32> {
    run.model_retry
        .as_ref()
        .filter(|retry| retry.is_live())
        .map(|retry| retry.attempt)
}

fn retry_scheduled(run: &Run) -> bool {
    run.state == RunState::Waiting
        && run
            .model_retry
            .as_ref()
            .is_some_and(|retry| matches!(retry.status, ModelRetryStatus::Scheduled { .. }))
}

fn working(state: RunState) -> bool {
    matches!(state, RunState::Running | RunState::Waiting)
}

fn goal_goes_on(status: GoalStatusKind) -> bool {
    matches!(status, GoalStatusKind::Running | GoalStatusKind::Waiting)
}

fn thinking(display: &DisplayProfile) -> ThinkingLevel {
    ThinkingLevel::parse(&display.thinking).unwrap_or(ThinkingLevel::Off)
}

fn now_ms() -> TimestampMs {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_millis() as TimestampMs)
}

/// The text `tail` adds to a block whose deltas reached byte `end`, where
/// `tail` holds the stream's bytes from `offset`. `lost` counts bytes that
/// fell between the two.
pub(crate) struct Delta<'a> {
    pub text: &'a str,
    pub lost: u64,
}

pub(crate) fn delta<'a>(end: &mut u64, offset: u64, tail: &'a str) -> Delta<'a> {
    let stop = offset.saturating_add(tail.len() as u64);
    if *end >= offset {
        let from = (*end - offset) as usize;
        if from >= tail.len() || !tail.is_char_boundary(from) {
            *end = (*end).max(stop);
            return Delta { text: "", lost: 0 };
        }
        *end = stop;
        return Delta {
            text: &tail[from..],
            lost: 0,
        };
    }
    let lost = offset - *end;
    *end = stop;
    Delta { text: tail, lost }
}

impl Translator {
    /// A translator for the chat `binding` read, at journal cursor `cursor`.
    /// A run already working gets `agent_start` and `turn_start` at once, so
    /// a client that binds part way through a run still sees it open.
    pub fn bind(binding: Binding, cursor: EventSequence) -> (Self, Vec<Out>) {
        let Binding {
            session,
            run,
            goal,
            models,
        } = binding;
        let mut translator = Self {
            session_id: session.id,
            branch_id: session.active_branch,
            models: models.models,
            display: Some(models.display),
            tool_names: HashMap::new(),
            run: None,
            agent: None,
            unsettled: false,
            retrying: false,
            goal: None,
            goal_continues: goal.is_some_and(|goal| goal_goes_on(goal.status)),
            compacting: false,
            manual: ManualCompaction::default(),
            expect_stream: false,
            finished: VecDeque::new(),
            out: Vec::new(),
            seq: None,
            cursor,
            notices: (None, Vec::new()),
        };
        if let Some(run) = run {
            translator.run = Some(RunTrack {
                id: run.id,
                retry_attempt: live_retry(&run),
                epoch: run.epoch,
                state: run.state,
            });
            if working(run.state) && !retry_scheduled(&run) {
                translator.open_agent(run.id);
            }
        }
        let out = std::mem::take(&mut translator.out);
        (translator, out)
    }

    /// Follows the compactions this process started before the translator
    /// was made.
    pub fn adopt(&mut self, manual: ManualCompaction) {
        self.manual = manual;
    }

    /// Follows a change in a compaction this process runs.
    pub fn manual(&mut self, change: Manual) -> Vec<Out> {
        self.manual.change(change)
    }

    /// Forgets the runs it followed, as after the stream rewinds: session
    /// events resume at the next run that starts. A compaction this process
    /// runs is still followed.
    pub fn detach(&mut self) {
        self.run = None;
        self.agent = None;
        self.unsettled = false;
        self.retrying = false;
        self.compacting = false;
        self.expect_stream = false;
        self.finished.clear();
    }

    /// The run whose previews matter: the one between `agent_start` and
    /// `agent_end`.
    pub fn live_run(&self) -> Option<RunId> {
        self.agent.as_ref().map(|agent| agent.run_id)
    }

    /// Whether a reply is streaming from previews.
    pub fn streaming(&self) -> bool {
        self.stream().is_some()
    }

    /// Translates one of the chat's journal events.
    pub fn event(&mut self, event: &JournalEvent, hydrated: Hydrated) -> Vec<Out> {
        if event.session_id != self.session_id {
            return Vec::new();
        }
        self.seq = Some(event.sequence);
        self.cursor = event.sequence;
        let Hydrated {
            bodies,
            queue,
            models,
        } = hydrated;
        let bodies = Bodies::inline(bodies);
        match &event.event {
            Event::RunChanged(run) if run.session_id == self.session_id => self.run_changed(run),
            Event::NodeAppended { node, .. }
                if node.branch_id == self.branch_id || self.manual.ends_with(node.id) =>
            {
                self.node(node, &bodies);
            }
            Event::ToolChanged(tool) => self.tool(tool, event.recorded_at, &bodies),
            Event::InputQueueChanged { branch_id } if *branch_id == self.branch_id => {
                if let Some(queue) = queue {
                    let (steering, follow_up): (Vec<_>, Vec<_>) = queue
                        .into_iter()
                        .partition(|input| input.kind == QueuedInputKind::Steering);
                    let previews = |inputs: Vec<quip_types::QueuedInputPreview>| -> Vec<String> {
                        inputs.into_iter().map(|input| input.preview).collect()
                    };
                    self.session(
                        "queue_update",
                        json!({"steering": previews(steering), "followUp": previews(follow_up)}),
                    );
                }
            }
            Event::SessionRenamed { name, .. } => {
                // An absent name means the chat has none.
                let fields = if name.is_empty() {
                    json!({})
                } else {
                    json!({ "name": name })
                };
                self.session("session_info_changed", fields);
            }
            Event::SessionArchived { .. } => {
                let seq = event.sequence;
                self.quip(RpcEvent::SessionArchived { seq });
            }
            Event::SessionUnarchived { .. } => {
                let seq = event.sequence;
                self.quip(RpcEvent::SessionUnarchived { seq });
            }
            Event::ChatModelsChanged { .. } => {
                if let Some(state) = models {
                    self.models_changed(state.models, state.display);
                }
            }
            Event::BranchSelected { branch_id, .. } if *branch_id != self.branch_id => {
                let seq = event.sequence;
                self.quip(RpcEvent::BranchChanged {
                    seq,
                    branch_id: *branch_id,
                });
                if self.streaming() {
                    self.resync(ResyncReason::BranchChanged);
                    if let Some(turn) = self.agent.as_mut().and_then(|agent| agent.turn.as_mut()) {
                        turn.stream = None;
                    }
                }
                self.branch_id = *branch_id;
            }
            Event::GoalChanged(revision) if revision.goal.session_id == self.session_id => {
                let goal = &revision.goal;
                let status = goal.checkpoint.status;
                self.quip(RpcEvent::GoalChanged {
                    seq: event.sequence,
                    goal: goal.id,
                    status,
                });
                match goal.slot {
                    GoalSlot::Active => {
                        self.goal = Some(goal.id);
                        self.goal_continues = goal_goes_on(status);
                    }
                    // A goal that ends is the active one, whose ID the
                    // binding's goal card does not give.
                    GoalSlot::History if self.goal.is_none_or(|active| active == goal.id) => {
                        self.goal = None;
                        self.goal_continues = false;
                    }
                    _ => {}
                }
                // The last run ended while the goal still went on; now it
                // will not start another.
                if !self.goal_continues && self.unsettled && self.agent.is_none() && !self.retrying
                {
                    self.settle(false);
                }
            }
            _ => {}
        }
        std::mem::take(&mut self.out)
    }

    /// Translates a preview of the run between `agent_start` and
    /// `agent_end`, after the journal events up to `cursor`.
    pub fn preview(&mut self, preview: &TurnPreview, cursor: EventSequence) -> Vec<Out> {
        self.seq = None;
        self.cursor = cursor;
        self.notices(preview);
        if let Some(agent) = self
            .agent
            .as_mut()
            .filter(|agent| agent.run_id == preview.lease.run_id)
        {
            // A wait a newer daemon names is not written: it has no name here.
            let wait = preview.wait.filter(|wait| {
                preview.phase == TurnPhase::WaitingForModel && *wait != TurnWait::Unknown
            });
            if agent.wait != wait {
                agent.wait = wait;
                self.quip(RpcEvent::RunWait {
                    run_id: preview.lease.run_id,
                    wait,
                });
            }
            match preview.phase {
                TurnPhase::Compacting if !self.compacting => {
                    self.compacting = true;
                    self.session("compaction_start", json!({"reason": "threshold"}));
                }
                TurnPhase::Generating => self.streamed(preview),
                _ => {}
            }
        }
        std::mem::take(&mut self.out)
    }

    /// Writes `notice` for each provider notice of the preview's run attempt
    /// not written yet. The daemon counts a notice as shown once this
    /// process has the preview, so it is written even when the page that
    /// brought the preview already ended the run.
    fn notices(&mut self, preview: &TurnPreview) {
        let (lease, shown) = &mut self.notices;
        if *lease != Some(preview.lease) {
            *lease = Some(preview.lease);
            shown.clear();
        }
        let mut fresh = Vec::new();
        for notice in &preview.notices {
            if !shown.contains(notice) {
                shown.push(notice.clone());
                fresh.push(notice.clone());
            }
        }
        for text in fresh {
            self.quip(RpcEvent::Notice {
                level: NoticeLevel::Warning,
                text,
            });
        }
    }

    fn push(&mut self, family: Family, kind: &str, fields: Value) {
        let mut record = Map::new();
        record.insert("type".into(), kind.into());
        if let Some(seq) = self.seq {
            record.insert("seq".into(), seq.into());
        }
        if let Value::Object(fields) = fields {
            record.extend(fields);
        }
        self.out.push(Out {
            family,
            seq: self.seq,
            record: record.into(),
        });
    }

    fn session(&mut self, kind: &str, fields: Value) {
        self.push(Family::Session, kind, fields);
    }

    fn quip(&mut self, event: RpcEvent) {
        self.out.push(Out {
            family: Family::Quip,
            seq: self.seq,
            record: serde_json::to_value(event).expect("records serialize"),
        });
    }

    fn resync(&mut self, reason: ResyncReason) {
        let cursor = self.cursor;
        self.quip(RpcEvent::Resync(Resync { reason, cursor }));
    }

    /// Shapes with the tool names learned so far, keeping those it learns.
    fn shape<R>(&mut self, bodies: &Bodies, shape: impl FnOnce(&mut Shaper) -> R) -> R {
        let tools = std::mem::take(&mut self.tool_names);
        let mut shaper = Shaper::new(&self.models, bodies).with_tools(tools);
        let shaped = shape(&mut shaper);
        self.tool_names = shaper.into_tools();
        shaped
    }

    fn turn(&mut self) -> Option<&mut Turn> {
        self.agent.as_mut().and_then(|agent| agent.turn.as_mut())
    }

    fn stream(&self) -> Option<&Stream> {
        self.agent
            .as_ref()
            .and_then(|agent| agent.turn.as_ref())
            .and_then(|turn| turn.stream.as_ref())
    }

    fn finish(&mut self, stream: String) {
        if !self.finished.contains(&stream) {
            if self.finished.len() == FINISHED_STREAMS {
                self.finished.pop_front();
            }
            self.finished.push_back(stream);
        }
    }

    /// Adds a message to those `agent_end` lists, while they fit its limit.
    fn remember(&mut self, message: &Value) {
        let Some(agent) = self.agent.as_mut() else {
            return;
        };
        if agent.omitted == 0 {
            let bytes = serde_json::to_vec(message).map_or(0, |json| json.len());
            if agent.bytes.saturating_add(bytes) <= RPC_AGENT_END_MESSAGES_BYTES {
                agent.bytes += bytes;
                agent.messages.push(message.clone());
                return;
            }
        }
        agent.omitted += 1;
    }

    fn open_agent(&mut self, run_id: RunId) {
        self.agent = Some(Agent {
            run_id,
            turn: None,
            messages: Vec::new(),
            bytes: 0,
            omitted: 0,
            tools: HashMap::new(),
            wait: None,
        });
        self.unsettled = true;
        self.retrying = false;
        self.expect_stream = true;
        self.session("agent_start", json!({}));
        self.open_turn();
    }

    fn open_turn(&mut self) {
        let Some(agent) = self.agent.as_mut() else {
            return;
        };
        if agent.turn.is_none() {
            agent.turn = Some(Turn::default());
            self.session("turn_start", json!({}));
        }
    }

    /// Ends the open turn with its reply and the tool results so far. A
    /// streaming reply ends `aborted` with what its deltas wrote; a turn with
    /// no reply gets an empty one, `aborted`, as a request stopped before its
    /// answer leaves.
    fn close_turn(&mut self) {
        let Some(mut turn) = self.agent.as_mut().and_then(|agent| agent.turn.take()) else {
            return;
        };
        if let Some(stream) = turn.stream.take() {
            turn.message = Some(self.cut_short(stream));
        }
        let message = match turn.message {
            Some(message) => message,
            None => {
                let mut message = self.pending_now();
                message["stopReason"] = "aborted".into();
                self.session("message_start", json!({ "message": message.clone() }));
                self.session("message_end", json!({ "message": message.clone() }));
                self.remember(&message);
                message
            }
        };
        self.session(
            "turn_end",
            json!({"message": message, "toolResults": turn.results}),
        );
    }

    /// The message a stream starts with, on the chat's model.
    fn pending_now(&mut self) -> Value {
        let model = self.display.as_ref().map(|display| display.model.clone());
        self.shape(&Bodies::references(), |shaper| {
            shaper.pending(model.as_deref(), now_ms())
        })
    }

    /// Ends a stream the journal never finished with what its deltas wrote.
    fn cut_short(&mut self, stream: Stream) -> Value {
        self.finish(stream.id.clone());
        let mut message = self.pending_now();
        let content: Vec<Value> = stream
            .blocks
            .iter()
            .map(|block| match block.kind {
                BlockKind::Thinking => json!({"type": "thinking", "thinking": block.text}),
                BlockKind::Text => json!({"type": "text", "text": block.text}),
                BlockKind::Tool(_) => json!({
                    "type": "toolCall", "id": block.id, "name": block.name, "arguments": {}
                }),
            })
            .collect();
        message["content"] = content.into();
        message["stopReason"] = "aborted".into();
        self.session("message_end", json!({ "message": message.clone() }));
        self.remember(&message);
        message
    }

    /// Writes `agent_end`, then `agent_settled` unless a retry is scheduled
    /// or the goal will start another run.
    fn end_agent(&mut self, will_retry: bool, goal_continues: bool, aborted: bool) {
        let Some(agent) = self.agent.take() else {
            return;
        };
        if self.compacting {
            self.compacting = false;
            self.session(
                "compaction_end",
                json!({"reason": "threshold", "aborted": true, "willRetry": false}),
            );
        }
        let goes_on = goal_continues && !aborted && !will_retry;
        let mut fields = json!({"messages": agent.messages, "willRetry": will_retry});
        if agent.omitted > 0 {
            fields["messagesOmitted"] = agent.omitted.into();
        }
        if goes_on {
            fields["goalContinues"] = true.into();
        }
        self.session("agent_end", fields);
        self.retrying = will_retry;
        if !will_retry && !goes_on {
            self.settle(aborted);
        }
    }

    fn settle(&mut self, aborted: bool) {
        self.unsettled = false;
        self.session("agent_settled", json!({ "aborted": aborted }));
    }

    fn run_changed(&mut self, run: &Run) {
        if self
            .run
            .as_ref()
            .is_some_and(|track| track.id == run.id && run.epoch < track.epoch)
        {
            // An older state of the run than the one read at binding.
            return;
        }
        if working(run.state) {
            // A working run's branch is the selected one: the daemon selects
            // no other while a run works and takes no node from a run whose
            // branch is not selected. After a rewind, the branch selected
            // since may not be the replayed run's.
            self.branch_id = run.branch_id;
        }
        let was = self
            .run
            .replace(RunTrack {
                id: run.id,
                retry_attempt: live_retry(run),
                epoch: run.epoch,
                state: run.state,
            })
            .filter(|track| track.id == run.id);
        // Several run snapshots can describe the same attempt. Only its
        // transition out of a live retry closes the retry in the stream.
        if let Some(attempt) = was.as_ref().and_then(|track| track.retry_attempt) {
            match &run.model_retry {
                None => self.session(
                    "auto_retry_end",
                    json!({"success": true, "attempt": attempt}),
                ),
                Some(retry) if !retry.is_live() => {
                    let error = match retry.status {
                        ModelRetryStatus::Cancelled => "Retry cancelled",
                        ModelRetryStatus::Interrupted => "Retry interrupted",
                        _ => &retry.error,
                    };
                    self.session(
                        "auto_retry_end",
                        json!({"success": false, "attempt": attempt, "finalError": error}),
                    );
                }
                _ => {}
            }
        }
        let was = was.map(|track| (track.state, track.epoch));
        let ours = self.live_run() == Some(run.id);
        match run.state {
            RunState::Running => {
                if self.agent.is_some() && !ours {
                    // Another run began before this one's end reached us.
                    self.close_turn();
                    self.end_agent(false, false, false);
                }
                if self.agent.is_none() {
                    // A pause request on a run that began before the stream
                    // did is not where the run starts.
                    if !run.pause_requested {
                        self.open_agent(run.id);
                    }
                } else if was == Some((RunState::Waiting, run.epoch)) {
                    self.quip(RpcEvent::RunState {
                        seq: self.seq.unwrap_or(self.cursor),
                        run_id: run.id,
                        state: RunState::Running,
                    });
                }
            }
            RunState::Waiting if retry_scheduled(run) => {
                if ours {
                    self.close_turn();
                    self.end_agent(true, false, false);
                    if let Some(retry) = &run.model_retry
                        && let ModelRetryStatus::Scheduled { delay_ms, .. } = retry.status
                    {
                        self.session(
                            "auto_retry_start",
                            json!({
                                "attempt": retry.attempt,
                                "maxAttempts": retry.max_attempts,
                                "delayMs": delay_ms,
                                "errorMessage": retry.error,
                            }),
                        );
                    }
                }
            }
            RunState::Waiting => {
                if ours && was.map(|(state, _)| state) != Some(RunState::Waiting) {
                    self.quip(RpcEvent::RunState {
                        seq: self.seq.unwrap_or(self.cursor),
                        run_id: run.id,
                        state: RunState::Waiting,
                    });
                }
            }
            state => {
                // The user asked it to stop, and it stopped before it
                // finished: paused, or blocked by a tool the stop cut short.
                let aborted = state != RunState::Completed && run.pause_requested;
                let continues = state == RunState::Completed && self.goal_continues;
                if ours {
                    self.close_turn();
                    self.end_agent(false, continues, aborted);
                } else if self.retrying && self.unsettled {
                    // A scheduled retry ended without another attempt.
                    self.retrying = false;
                    self.session("agent_end", json!({"messages": [], "willRetry": false}));
                    if continues && !aborted {
                        self.unsettled = true;
                    } else {
                        self.settle(aborted);
                    }
                }
            }
        }
    }

    fn node(&mut self, node: &ConversationNode, bodies: &Bodies) {
        let at = node.created_at;
        match &node.payload {
            NodePayload::Message(message) => match message.role {
                Role::User => self.user(message, at, bodies),
                Role::Assistant => self.reply(message, at, bodies),
                Role::Tool => self.tool_result(message, at, bodies),
                Role::System => self.expect_stream = true,
            },
            NodePayload::InterruptedAssistant {
                content,
                model,
                usage,
                reason,
                failure,
                ..
            } => {
                self.expect_stream = false;
                if self.agent.is_none() {
                    return;
                }
                self.open_turn();
                let stream = self.turn().and_then(|turn| turn.stream.take());
                if stream.is_none() {
                    let pending = self.shape(bodies, |shaper| shaper.pending(model.as_deref(), at));
                    self.session("message_start", json!({ "message": pending }));
                }
                if let Some(stream) = stream {
                    self.finish(stream.id);
                }
                let message = self.shape(bodies, |shaper| {
                    shaper.interrupted(
                        content,
                        model.as_deref(),
                        usage.as_ref(),
                        reason,
                        failure.as_ref(),
                        at,
                    )
                });
                self.session("message_end", json!({ "message": message.clone() }));
                self.remember(&message);
                if let Some(turn) = self.turn() {
                    turn.message = Some(message);
                }
                self.close_turn();
            }
            NodePayload::Compaction {
                summary,
                first_kept,
                ..
            } => {
                self.expect_stream = true;
                // The job's start was written when it started.
                let reason = if self.manual.nodes.remove(&node.id) {
                    "manual"
                } else {
                    if !self.compacting {
                        self.session("compaction_start", json!({"reason": "threshold"}));
                    }
                    self.compacting = false;
                    "threshold"
                };
                // A compaction that keeps nothing names itself, as entries do.
                let first_kept = first_kept.unwrap_or(node.id).to_string();
                self.session(
                    "compaction_end",
                    json!({
                        "reason": reason,
                        "result": {"summary": summary, "firstKeptEntryId": first_kept},
                        "aborted": false,
                        "willRetry": false,
                    }),
                );
            }
            NodePayload::UserShell(_) => {}
            _ => self.expect_stream = true,
        }
    }

    fn user(&mut self, message: &Message, at: TimestampMs, bodies: &Bodies) {
        self.expect_stream = true;
        if self.agent.is_none() {
            return;
        }
        self.open_turn();
        let message = self.shape(bodies, |shaper| shaper.message(message, at));
        self.session("message_start", json!({ "message": message.clone() }));
        self.session("message_end", json!({ "message": message.clone() }));
        self.remember(&message);
    }

    fn reply(&mut self, reply: &Message, at: TimestampMs, bodies: &Bodies) {
        self.expect_stream = false;
        if self.agent.is_none() {
            return;
        }
        self.open_turn();
        let stream = self.turn().and_then(|turn| turn.stream.take());
        match &stream {
            // The reply finishes its stream; later previews of it are late.
            Some(stream) => self.finish(stream.id.clone()),
            None => {
                let pending =
                    self.shape(bodies, |shaper| shaper.pending(reply.model.as_deref(), at));
                self.session("message_start", json!({ "message": pending }));
            }
        }
        let message = self.shape(bodies, |shaper| shaper.message(reply, at));
        self.block_ends(
            stream.map(|stream| stream.blocks).unwrap_or_default(),
            &message,
        );
        self.session("message_end", json!({ "message": message.clone() }));
        self.remember(&message);
        let calls: Vec<String> = reply
            .content
            .iter()
            .filter_map(|block| match block {
                ContentBlock::ToolCall { call_id, .. } => Some(call_id.clone()),
                _ => None,
            })
            .collect();
        let Some(turn) = self.turn() else {
            return;
        };
        turn.message = Some(message);
        if calls.is_empty() {
            self.close_turn();
        } else {
            turn.pending = calls;
        }
    }

    /// Writes the end of each block of a finished reply with its stored
    /// content, at the index its deltas used. A block no preview streamed
    /// gets a start first, at the next index.
    fn block_ends(&mut self, mut blocks: Vec<Block>, message: &Value) {
        let usage = message["usage"].clone();
        let content = message["content"].as_array().cloned().unwrap_or_default();
        let mut next = blocks.len();
        for part in &content {
            let (kind, id) = match part["type"].as_str() {
                Some("thinking") => (BlockKind::Thinking, ""),
                Some("text") => (BlockKind::Text, ""),
                Some("toolCall") => (BlockKind::Tool(0), part["id"].as_str().unwrap_or_default()),
                _ => continue,
            };
            let streamed = blocks
                .iter()
                .position(|block| {
                    !block.claimed
                        && match (block.kind, kind) {
                            (BlockKind::Tool(_), BlockKind::Tool(_)) => block.id == id,
                            (streamed, kind) => streamed == kind,
                        }
                })
                .or_else(|| {
                    // A tool call's streamed ID may be cut short; take the
                    // first unclaimed call.
                    matches!(kind, BlockKind::Tool(_))
                        .then(|| {
                            blocks.iter().position(|block| {
                                !block.claimed && matches!(block.kind, BlockKind::Tool(_))
                            })
                        })
                        .flatten()
                });
            let index = match streamed {
                Some(index) => {
                    blocks[index].claimed = true;
                    index
                }
                None => {
                    let index = next;
                    next += 1;
                    let start = match kind {
                        BlockKind::Thinking => {
                            json!({"type": "thinking_start", "contentIndex": index})
                        }
                        BlockKind::Text => json!({"type": "text_start", "contentIndex": index}),
                        BlockKind::Tool(_) => json!({
                            "type": "toolcall_start", "contentIndex": index,
                            "id": part["id"], "toolName": part["name"],
                        }),
                    };
                    self.session(
                        "message_update",
                        json!({"usage": usage.clone(), "assistantMessageEvent": start}),
                    );
                    index
                }
            };
            let end = match kind {
                BlockKind::Thinking => json!({
                    "type": "thinking_end", "contentIndex": index, "content": part["thinking"]
                }),
                BlockKind::Text => json!({
                    "type": "text_end", "contentIndex": index, "content": part["text"]
                }),
                BlockKind::Tool(_) => json!({
                    "type": "toolcall_end", "contentIndex": index, "toolCall": part
                }),
            };
            self.session(
                "message_update",
                json!({"usage": usage.clone(), "assistantMessageEvent": end}),
            );
        }
    }

    fn tool_result(&mut self, message: &Message, at: TimestampMs, bodies: &Bodies) {
        if self.agent.is_none() {
            return;
        }
        let shaped = self.shape(bodies, |shaper| shaper.message(message, at));
        self.session("message_start", json!({ "message": shaped.clone() }));
        self.session("message_end", json!({ "message": shaped.clone() }));
        self.remember(&shaped);
        let call = message.tool_call_id.clone().unwrap_or_default();
        if let Some(turn) = self.turn() {
            turn.results.push(shaped);
            self.call_done(&call);
        }
    }

    /// A call of the open turn's reply has its result, or never will. The
    /// last one ends the turn.
    fn call_done(&mut self, call: &str) {
        let Some(turn) = self.turn() else {
            return;
        };
        let before = turn.pending.len();
        turn.pending.retain(|pending| pending != call);
        if before > 0 && turn.pending.is_empty() && turn.message.is_some() {
            self.close_turn();
            self.expect_stream = true;
        }
    }

    fn tool(&mut self, tool: &ToolInvocation, at: TimestampMs, bodies: &Bodies) {
        let Some(agent) = self.agent.as_mut() else {
            return;
        };
        if agent.run_id != tool.run_id {
            return;
        }
        let track = agent.tools.entry(tool.call_id.clone()).or_default();
        if track.ended {
            return;
        }
        let started = track.started_at;
        match tool.state {
            ToolState::Prepared => return,
            ToolState::Started if started.is_some() => return,
            ToolState::Started => track.started_at = Some(at),
            ToolState::Settled | ToolState::OutcomeUnknown => track.ended = true,
        }
        self.tool_names
            .insert(tool.call_id.clone(), tool.name.clone());
        if started.is_none() {
            self.session(
                "tool_execution_start",
                json!({"toolCallId": tool.call_id, "toolName": tool.name, "args": tool.arguments}),
            );
        }
        if tool.state == ToolState::Started {
            return;
        }
        let unknown = tool.state == ToolState::OutcomeUnknown;
        let (content, details, is_error) = match (&tool.outcome, unknown) {
            (Some(outcome), false) => (
                self.shape(bodies, |shaper| shaper.content(&outcome.content)),
                if outcome.structured_content.is_null() {
                    json!({})
                } else {
                    outcome.structured_content.clone()
                },
                outcome.is_error,
            ),
            _ => (json!([]), json!({}), true),
        };
        let mut fields = json!({
            "toolCallId": tool.call_id,
            "toolName": tool.name,
            "result": {"content": content, "details": details},
            "isError": is_error,
        });
        if let Some(started) = started {
            fields["durationMs"] = at.saturating_sub(started).into();
        }
        if unknown {
            fields["outcome"] = "unknown".into();
        }
        self.session("tool_execution_end", fields);
        if unknown {
            self.call_done(&tool.call_id);
        }
    }

    fn models_changed(&mut self, models: Vec<ChatModel>, display: DisplayProfile) {
        self.models = models;
        let old = self.display.replace(display.clone());
        if old.as_ref().map(|old| &old.model) != Some(&display.model) {
            let model = self
                .models
                .iter()
                .find(|model| model.id == display.model)
                .map_or(Value::Null, shape::model);
            self.quip(RpcEvent::ModelChanged {
                seq: self.seq.unwrap_or(self.cursor),
                model,
            });
        }
        let level = thinking(&display);
        if old.as_ref().map(thinking) != Some(level) {
            self.session("thinking_level_changed", json!({"level": level.as_str()}));
        }
    }

    /// Deltas from a generating preview of the live run.
    fn streamed(&mut self, preview: &TurnPreview) {
        if self.finished.contains(&preview.stream_id) {
            return;
        }
        if self.compacting {
            // Generation began again without a checkpoint.
            self.compacting = false;
            self.session(
                "compaction_end",
                json!({
                    "reason": "threshold", "aborted": false, "willRetry": false,
                    "errorMessage": "Compaction ended without a checkpoint",
                }),
            );
        }
        let open = self.stream().map(|stream| stream.id == preview.stream_id);
        if open != Some(true) {
            if !self.expect_stream {
                // A late preview of a reply the journal already finished.
                self.finish(preview.stream_id.clone());
                return;
            }
            if open == Some(false) {
                // The executor left that stream without a reply node.
                self.close_turn();
            }
            self.open_turn();
            let pending = self.pending_now();
            self.session("message_start", json!({ "message": pending }));
            self.expect_stream = false;
            // Preferences changed during a reply apply to a later request.
            let model = self.display.as_ref().map(|display| display.model.as_str());
            let cache_apart = preview
                .cache_apart
                .unwrap_or_else(|| quip_types::TokenUsage::cache_apart_for(model));
            if let Some(turn) = self.turn() {
                turn.stream = Some(Stream {
                    id: preview.stream_id.clone(),
                    cache_apart,
                    blocks: Vec::new(),
                });
            }
        }
        let usage = shape::usage(
            &preview.usage,
            self.stream().is_some_and(|stream| stream.cache_apart),
        );
        if !preview.thinking.is_empty() || preview.thinking_offset > 0 {
            self.grow(
                BlockKind::Thinking,
                preview,
                preview.thinking_offset,
                &preview.thinking,
                &usage,
            );
        }
        if !preview.text.is_empty() || preview.text_offset > 0 {
            self.grow(
                BlockKind::Text,
                preview,
                preview.text_offset,
                &preview.text,
                &usage,
            );
        }
        for tool in &preview.tools {
            let kind = BlockKind::Tool(tool.index);
            if let Some(block) = self.block(kind) {
                block.id.clone_from(&tool.call_id);
                block.name.clone_from(&tool.name);
            }
            self.grow(
                kind,
                preview,
                tool.arguments_offset,
                &tool.arguments,
                &usage,
            );
        }
    }

    fn block(&mut self, kind: BlockKind) -> Option<&mut Block> {
        self.turn()
            .and_then(|turn| turn.stream.as_mut())
            .and_then(|stream| stream.blocks.iter_mut().find(|block| block.kind == kind))
    }

    /// Writes one block's start, when new, and what its tail adds.
    fn grow(
        &mut self,
        kind: BlockKind,
        preview: &TurnPreview,
        offset: u64,
        tail: &str,
        usage: &Value,
    ) {
        let Some(stream) = self.turn().and_then(|turn| turn.stream.as_mut()) else {
            return;
        };
        let index = match stream.blocks.iter().position(|block| block.kind == kind) {
            Some(index) => index,
            None => {
                let (id, name) = match kind {
                    BlockKind::Tool(index) => preview
                        .tools
                        .iter()
                        .find(|tool| tool.index == index)
                        .map(|tool| (tool.call_id.clone(), tool.name.clone()))
                        .unwrap_or_default(),
                    _ => Default::default(),
                };
                stream.blocks.push(Block {
                    kind,
                    end: 0,
                    text: String::new(),
                    id: id.clone(),
                    name: name.clone(),
                    claimed: false,
                });
                let index = stream.blocks.len() - 1;
                let start = match kind {
                    BlockKind::Thinking => json!({"type": "thinking_start", "contentIndex": index}),
                    BlockKind::Text => json!({"type": "text_start", "contentIndex": index}),
                    BlockKind::Tool(_) => json!({
                        "type": "toolcall_start", "contentIndex": index, "id": id, "toolName": name
                    }),
                };
                self.session(
                    "message_update",
                    json!({"usage": usage.clone(), "assistantMessageEvent": start}),
                );
                index
            }
        };
        let Some(block) = self
            .turn()
            .and_then(|turn| turn.stream.as_mut())
            .map(|stream| &mut stream.blocks[index])
        else {
            return;
        };
        let Delta { text, lost } = delta(&mut block.end, offset, tail);
        block.text.push_str(text);
        let text = text.to_owned();
        if lost > 0 {
            self.resync(ResyncReason::StreamGap {
                run_id: preview.lease.run_id,
                content_index: index as u32,
                lost_bytes: lost,
            });
        }
        if text.is_empty() {
            return;
        }
        let event = match kind {
            BlockKind::Thinking => {
                json!({"type": "thinking_delta", "contentIndex": index, "delta": text})
            }
            BlockKind::Text => json!({"type": "text_delta", "contentIndex": index, "delta": text}),
            BlockKind::Tool(_) => {
                json!({"type": "toolcall_delta", "contentIndex": index, "delta": text})
            }
        };
        self.session(
            "message_update",
            json!({"usage": usage.clone(), "assistantMessageEvent": event}),
        );
    }
}

#[cfg(test)]
#[path = "translate_tests.rs"]
mod tests;
