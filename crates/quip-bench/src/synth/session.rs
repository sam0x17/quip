//! One session's history: a prefix of turns and an optional shared tail.

use super::{
    MAX_WINDOW_IMAGES, MODEL_CONTEXT_TOKENS, TAIL_IMAGE_CAP, TAIL_NODES, TAIL_TOKENS,
    clock::IdClock,
    context_tokens,
    corpus::{self, Extras},
    max_window_image_bytes,
    mix::Mix,
    node_tokens, png,
    rng::SplitMix64,
    sink::{BlobSpec, CwdRef, Event, ForkSpec, NodeSpec, SessionSpec},
    system::initial_patch,
};
use crate::Error;
use quip_types::{
    BlobRef, BranchId, ContentBlock, ImportedMetadata, MAX_TEXT_BLOB_PREVIEW_BYTES, Message,
    NodeId, NodePayload, Role, RunId, SessionId, TextBlobKind, TimestampMs, TokenUsage,
    UserShellResult,
};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

/// Compaction keeps the newest whole tool groups (a turn's prompt, or an
/// assistant message with its tool results) that fit in this many tokens, or
/// the newest group alone when it is larger, like Quip's default policy
/// (`keep_recent_tokens`).
pub(crate) const KEEP_RECENT_TOKENS: u64 = 16_384;
/// A checkpoint waits until the window holds at least this many eighths of
/// its threshold, so it always summarizes most of the window.
const CHECKPOINT_FLOOR_EIGHTHS: u64 = 7;
/// A closing turn needs room for a short prompt and answer.
const CLOSING_RESERVE: u64 = 120;
/// How far a session sized in nodes and tokens may run ahead of its share
/// of the tokens.
const TOKEN_SLACK: u64 = 3_000;
/// Turns drawn again in a row before one is accepted anyway.
const MAX_REDRAWS: usize = 64;
/// The longest compaction summary.
const MAX_SUMMARY_TOKENS: u64 = 1_500;
pub(crate) const MODEL: &str = "synthetic-qwen4";

/// Stream salts, so each part of a session draws from its own sequence.
const CLOCK: u64 = 1;
const CONTENT: u64 = 2;

/// Where a history writes its events.
pub(crate) trait Events {
    fn push(&mut self, event: Event) -> Result<(), Error>;
}

impl Events for Vec<Event> {
    fn push(&mut self, event: Event) -> Result<(), Error> {
        Vec::push(self, event);
        Ok(())
    }
}

/// Where compaction checkpoints go. A checkpoint goes before a turn that
/// would take the active window to the threshold, once the window holds at
/// least seven eighths of it; a turn that would reach the threshold from a
/// smaller window is drawn again, so the window stays below the threshold.
#[derive(Clone, Copy, Debug)]
pub(crate) enum Checkpoints {
    None,
    /// One compaction as the active window nears this many tokens.
    Once(u64),
    /// A compaction each time the active window nears this many tokens.
    Every(u64),
}

/// What [`Segment::checkpoint_due`] decides about the next turn.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Due {
    /// The turn fits below the threshold, or no checkpoint applies.
    No,
    /// A checkpoint goes before the turn.
    Now,
    /// The turn would reach the threshold from a window too small to
    /// summarize, so another turn is drawn instead.
    Early,
}

/// How long a session is, including its tail.
#[derive(Clone, Copy, Debug)]
pub(crate) enum Length {
    Tokens(u64),
    /// Exactly this many nodes, and this many tokens when given.
    Nodes(usize, Option<u64>),
}

#[derive(Clone, Debug)]
pub(crate) struct TailPlan {
    pub seed: u64,
    pub marker: String,
    pub start: TimestampMs,
}

#[derive(Clone, Debug)]
pub(crate) struct SessionPlan {
    pub name: String,
    pub cwd: CwdRef,
    pub parent: Option<SessionId>,
    pub environment: bool,
    pub start: TimestampMs,
    pub rng: SplitMix64,
    pub mix: Mix,
    pub length: Length,
    pub checkpoints: Checkpoints,
    pub tail: Option<TailPlan>,
    /// The marker of a session without a tail, in its last answer.
    pub marker: Option<String>,
}

#[derive(Clone, Debug)]
pub(crate) struct SessionOutcome {
    pub id: SessionId,
    pub branch: BranchId,
    pub head: NodeId,
    pub nodes: usize,
    pub tokens: u64,
    pub active: u64,
    pub images: usize,
    /// The clock after the last node, for events that follow the session.
    pub end: TimestampMs,
}

/// A generated tail, before it is attached to a session.
pub(crate) struct Tail {
    events: Vec<Event>,
    nodes: usize,
    tokens: u64,
    context: u64,
    images: usize,
    last: NodeId,
    end: TimestampMs,
}

/// Generates the nodes of a tail with placeholder session and branch IDs and
/// no parent for its first node. Nothing in it depends on the session it is
/// attached to, so every profile carries the same bytes. Its assistant
/// messages report prompts of the system patch and the tail so far, which is
/// exact for the `tail` profile and understates the window after a longer
/// prefix.
pub(crate) fn tail(plan: &TailPlan) -> Tail {
    let base = SplitMix64::new(plan.seed);
    let mut segment = Segment::new(
        base.derive(CONTENT),
        IdClock::new(plan.start, base.derive(CLOCK)),
        Mix::light(),
        SessionId(uuid::Uuid::nil()),
        BranchId(uuid::Uuid::nil()),
        TAIL_IMAGE_CAP,
        Checkpoints::None,
    );
    segment.usage_base = context_tokens(&NodePayload::SystemPatch(initial_patch()));
    let mut events = Vec::new();
    segment
        .run_nodes(
            TAIL_NODES,
            Some(TAIL_TOKENS),
            Some(&plan.marker),
            &mut events,
        )
        .expect("a buffer accepts every event");
    Tail {
        nodes: segment.nodes,
        tokens: segment.tokens,
        context: segment.context,
        images: segment.images,
        last: segment.head.expect("a tail has nodes"),
        end: segment.clock.now(),
        events,
    }
}

pub(crate) fn session(
    plan: SessionPlan,
    shared_tail: Option<&Tail>,
    out: &mut dyn Events,
) -> Result<SessionOutcome, Error> {
    let mut clock = IdClock::new(plan.start, plan.rng.derive(CLOCK));
    let id = SessionId(clock.uuid());
    let branch = BranchId(clock.uuid());
    out.push(Event::Session(SessionSpec {
        id,
        branch_id: branch,
        parent_id: plan.parent,
        cwd: plan.cwd,
        name: plan.name.clone(),
        environment: plan.environment,
        at: clock.now(),
    }))?;
    let owned_tail;
    let attached = match (&plan.tail, shared_tail) {
        (None, _) => None,
        (Some(_), Some(shared)) => Some(shared),
        (Some(tail_plan), None) => {
            owned_tail = tail(tail_plan);
            Some(&owned_tail)
        }
    };
    let tail = attached;
    let image_cap = MAX_WINDOW_IMAGES - tail.map_or(0, |tail| tail.images);
    let mut prefix = Segment::new(
        plan.rng.derive(CONTENT),
        clock,
        plan.mix.clone(),
        id,
        branch,
        image_cap,
        plan.checkpoints,
    );
    let mut system = Turn::default();
    prefix.node(&mut system, NodePayload::SystemPatch(initial_patch()));
    prefix.system_tokens = system.context;
    prefix.commit(system, out)?;
    prefix.window_cuts.clear();
    prefix.turns_since_checkpoint = 0;
    let marker = if tail.is_some() {
        None
    } else {
        plan.marker.as_deref()
    };
    match plan.length {
        Length::Tokens(total) => {
            let target = total.saturating_sub(tail.map_or(0, |tail| tail.tokens));
            if target > prefix.tokens || marker.is_some() {
                prefix.run_tokens(target, marker, out)?;
            }
        }
        Length::Nodes(nodes, tokens) => prefix.run_nodes(nodes, tokens, marker, out)?,
    }
    let mut outcome = SessionOutcome {
        id,
        branch,
        head: prefix.head.expect("the system patch is a node"),
        nodes: prefix.nodes,
        tokens: prefix.tokens,
        active: prefix.context,
        images: prefix.images,
        end: prefix.clock.now(),
    };
    if let Some(tail) = tail {
        let start = plan
            .tail
            .as_ref()
            .map(|tail| tail.start)
            .unwrap_or_default();
        if outcome.end >= start {
            return Err(Error::Generation(format!(
                "the prefix of {} ends after its tail starts",
                plan.name
            )));
        }
        let mut first = true;
        for event in &tail.events {
            let mut event = event.clone();
            if let Event::Node(node) = &mut event {
                node.session_id = id;
                node.branch_id = branch;
                if first {
                    node.parent = Some(outcome.head);
                    first = false;
                }
            }
            out.push(event)?;
        }
        outcome.head = tail.last;
        outcome.nodes += tail.nodes;
        outcome.tokens += tail.tokens;
        outcome.active += tail.context;
        outcome.images += tail.images;
        outcome.end = tail.end;
    }
    Ok(outcome)
}

/// Nodes generated for one user turn, committed together or discarded.
#[derive(Default)]
struct Turn {
    events: Vec<Event>,
    /// Nodes on the session's original branch.
    nodes: usize,
    tokens: u64,
    context: u64,
    /// Offset within the turn and size of each image.
    images: Vec<(usize, u64)>,
    /// Where tool groups start after the turn's first node.
    cuts: Vec<Cut>,
    first: Option<NodeId>,
    last: Option<NodeId>,
}

/// Where a compaction may start keeping nodes: a turn's first node or an
/// assistant message, which starts a tool group.
struct Cut {
    /// Main-path index; within a [`Turn`], the offset from its first node.
    position: usize,
    id: NodeId,
    /// Window tokens before the node; within a [`Turn`], the turn's tokens
    /// before it.
    context_before: u64,
}

struct Closing<'a> {
    nodes: Option<usize>,
    tokens: Option<u64>,
    marker: Option<&'a str>,
}

struct Segment {
    rng: SplitMix64,
    clock: IdClock,
    mix: Mix,
    session: SessionId,
    branch: BranchId,
    head: Option<NodeId>,
    /// Main-path index of the next node; also the branch's context revision.
    position: usize,
    nodes: usize,
    tokens: u64,
    /// Tokens of the active context window.
    context: u64,
    /// Window tokens before the segment's first node that assistant
    /// messages count in their prompts.
    usage_base: u64,
    system_tokens: u64,
    window_images: Vec<(usize, u64)>,
    window_cuts: Vec<Cut>,
    image_cap: usize,
    user_turns: u64,
    images: usize,
    checkpoints: Checkpoints,
    compactions: usize,
    turns_since_checkpoint: usize,
}

impl Segment {
    fn new(
        rng: SplitMix64,
        clock: IdClock,
        mix: Mix,
        session: SessionId,
        branch: BranchId,
        image_cap: usize,
        checkpoints: Checkpoints,
    ) -> Self {
        Self {
            rng,
            clock,
            mix,
            session,
            branch,
            head: None,
            position: 0,
            nodes: 0,
            tokens: 0,
            context: 0,
            usage_base: 0,
            system_tokens: 0,
            window_images: Vec::new(),
            window_cuts: Vec::new(),
            image_cap,
            user_turns: 0,
            images: 0,
            checkpoints,
            compactions: 0,
            turns_since_checkpoint: 0,
        }
    }

    /// Turns until `target` tokens, ending with a closing turn that lands on
    /// it. Checkpoints go where [`Checkpoints`] says, so the window stays
    /// below the checkpoint threshold.
    fn run_tokens(
        &mut self,
        target: u64,
        marker: Option<&str>,
        out: &mut dyn Events,
    ) -> Result<(), Error> {
        let mut redraws = 0;
        loop {
            let turn = self.turn(None);
            let closing = self.tokens + turn.tokens + CLOSING_RESERVE > target;
            let size = if closing {
                target.saturating_sub(self.tokens)
            } else {
                turn.context
            };
            // The summary must still leave room for the closing turn.
            let room = target.saturating_sub(self.tokens) >= MAX_SUMMARY_TOKENS + CLOSING_RESERVE;
            // A turn that is not committed is discarded: its nodes already
            // name the old head.
            match self.checkpoint_due(size) {
                Due::Now if room => {
                    self.checkpoint(out)?;
                    redraws = 0;
                    continue;
                }
                Due::Early if redraws < MAX_REDRAWS => {
                    redraws += 1;
                    continue;
                }
                _ => {}
            }
            redraws = 0;
            if closing {
                break;
            }
            self.commit(turn, out)?;
        }
        let closing = self.turn(Some(Closing {
            nodes: None,
            tokens: Some(target.saturating_sub(self.tokens)),
            marker,
        }));
        self.commit(closing, out)
    }

    /// Turns until exactly `target` nodes. With a token target, a turn that
    /// would run ahead of a proportional share of it by more than a slack
    /// that shrinks from [`TOKEN_SLACK`] to zero, or leave no room for the
    /// closing turn, is discarded and drawn again, so the closing answer
    /// lands on the target.
    fn run_nodes(
        &mut self,
        target: usize,
        tokens: Option<u64>,
        marker: Option<&str>,
        out: &mut dyn Events,
    ) -> Result<(), Error> {
        assert!(
            target >= self.nodes + 2,
            "a session needs room for one turn"
        );
        let mut redraws = 0;
        loop {
            let turn = self.turn(None);
            if self.nodes + turn.nodes + 2 > target {
                break;
            }
            if let Some(budget) = tokens {
                let after = self.tokens + turn.tokens;
                let nodes = (self.nodes + turn.nodes) as u64;
                let share = budget * nodes / target as u64;
                // The slack shrinks to nothing at the end, so the remaining
                // nodes keep their share.
                let slack = TOKEN_SLACK * (target as u64 - nodes) / target as u64;
                let over = after + CLOSING_RESERVE > budget || after > share + slack;
                if over && redraws < MAX_REDRAWS {
                    redraws += 1;
                    continue;
                }
            }
            redraws = 0;
            self.commit(turn, out)?;
        }
        let closing = self.turn(Some(Closing {
            nodes: Some(target - self.nodes),
            tokens: tokens.map(|tokens| tokens.saturating_sub(self.tokens)),
            marker,
        }));
        self.commit(closing, out)
    }

    /// Whether adding `tokens` to the window calls for a checkpoint first.
    /// Never twice in a row, and only when part of the window can be
    /// summarized, so a turn larger than the threshold cannot loop.
    fn checkpoint_due(&self, tokens: u64) -> Due {
        let threshold = match self.checkpoints {
            Checkpoints::None => return Due::No,
            Checkpoints::Once(_) if self.compactions > 0 => return Due::No,
            Checkpoints::Once(tokens) | Checkpoints::Every(tokens) => tokens,
        };
        if self.context + tokens < threshold {
            Due::No
        } else if self.context < threshold / 8 * CHECKPOINT_FLOOR_EIGHTHS {
            Due::Early
        } else if self.turns_since_checkpoint > 0 && self.window_cuts.len() > 1 {
            Due::Now
        } else {
            Due::No
        }
    }

    /// A compaction node that summarizes the oldest part of the window.
    fn checkpoint(&mut self, out: &mut dyn Events) -> Result<(), Error> {
        // Keep the newest groups that fit in KEEP_RECENT_TOKENS, or the newest
        // group alone when it is larger, but never from the window's start.
        let mut kept = self.window_cuts.len() - 1;
        while kept > 1
            && self.context - self.window_cuts[kept - 1].context_before <= KEEP_RECENT_TOKENS
        {
            kept -= 1;
        }
        let mark = &self.window_cuts[kept];
        let (first_kept, kept_from, kept_tokens) =
            (mark.id, mark.position, self.context - mark.context_before);
        let bytes = self.rng.range_usize(1_500, MAX_SUMMARY_TOKENS as usize * 4);
        let summary = corpus::summary(&mut self.rng, bytes);
        let mut turn = Turn::default();
        self.node(
            &mut turn,
            NodePayload::Compaction {
                summary,
                first_kept: Some(first_kept),
                source_revision: self.position as u64,
                system_checkpoint: initial_patch(),
                controller_notes: None,
            },
        );
        let summary_tokens = turn.context;
        self.commit(turn, out)?;
        // A later checkpoint never keeps from this node.
        self.window_cuts.pop();
        self.context = self.system_tokens + summary_tokens + kept_tokens;
        self.window_images
            .retain(|(position, _)| *position >= kept_from);
        let base = self.window_cuts[kept].context_before;
        self.window_cuts.drain(..kept);
        for mark in &mut self.window_cuts {
            mark.context_before = mark.context_before - base + self.system_tokens + summary_tokens;
        }
        self.compactions += 1;
        self.turns_since_checkpoint = 0;
        Ok(())
    }

    fn commit(&mut self, turn: Turn, out: &mut dyn Events) -> Result<(), Error> {
        self.turns_since_checkpoint += 1;
        if let Some(first) = turn.first {
            self.window_cuts.push(Cut {
                position: self.position,
                id: first,
                context_before: self.context,
            });
        }
        for cut in turn.cuts {
            self.window_cuts.push(Cut {
                position: self.position + cut.position,
                id: cut.id,
                context_before: self.context + cut.context_before,
            });
        }
        for (offset, bytes) in &turn.images {
            self.window_images.push((self.position + offset, *bytes));
        }
        self.images += turn.images.len();
        self.position += turn.nodes;
        self.nodes += turn.nodes;
        self.tokens += turn.tokens;
        self.context += turn.context;
        if turn.last.is_some() {
            self.head = turn.last;
        }
        for event in turn.events {
            out.push(event)?;
        }
        Ok(())
    }

    /// Appends a node to a branch other than the session's original one.
    fn side_node(
        &mut self,
        turn: &mut Turn,
        branch: BranchId,
        parent: NodeId,
        payload: NodePayload,
    ) -> NodeId {
        let at = self.clock.tick();
        let id = NodeId(self.clock.uuid());
        turn.events.push(Event::Node(Box::new(NodeSpec {
            session_id: self.session,
            branch_id: branch,
            id,
            parent: Some(parent),
            payload,
            at,
        })));
        id
    }

    /// Appends a node to the session's original branch.
    fn node(&mut self, turn: &mut Turn, payload: NodePayload) -> NodeId {
        let at = self.clock.tick();
        let id = NodeId(self.clock.uuid());
        turn.tokens += node_tokens(&payload);
        turn.context += context_tokens(&payload);
        turn.events.push(Event::Node(Box::new(NodeSpec {
            session_id: self.session,
            branch_id: self.branch,
            id,
            parent: turn.last.or(self.head),
            payload,
            at,
        })));
        turn.nodes += 1;
        turn.first.get_or_insert(id);
        turn.last = Some(id);
        id
    }

    fn blob(&mut self, turn: &mut Turn, bytes: Vec<u8>, media_type: &str) -> BlobRef {
        let reference = BlobRef {
            sha256: Sha256::digest(&bytes)
                .iter()
                .map(|byte| format!("{byte:02x}"))
                .collect(),
            byte_length: bytes.len() as u64,
            media_type: media_type.into(),
        };
        turn.events.push(Event::Blob(BlobSpec {
            reference: reference.clone(),
            bytes,
        }));
        reference
    }

    fn turn(&mut self, closing: Option<Closing>) -> Turn {
        let mut turn = Turn::default();
        let head = self.head;
        match closing {
            None => {
                let steps = self
                    .rng
                    .range_usize(self.mix.tool_steps.0, self.mix.tool_steps.1);
                let calls: Vec<usize> = (0..steps)
                    .map(|_| self.rng.range_usize(self.mix.calls.0, self.mix.calls.1))
                    .collect();
                // Rare-node rates are shares of nodes, so a turn's chance
                // grows with its size.
                let nodes = 2 + calls.iter().map(|calls| calls + 1).sum::<usize>();
                let rate = |per_mille: u32| per_mille.saturating_mul(nodes as u32);
                if self.rng.chance(rate(self.mix.user_shell)) {
                    self.user_shell(&mut turn);
                }
                let user = self.prompt(&mut turn, false);
                for calls in calls {
                    self.tool_step(&mut turn, calls);
                }
                if self.rng.chance(rate(self.mix.interrupted)) {
                    self.interrupted(&mut turn);
                } else {
                    let lines = self
                        .rng
                        .range_usize(self.mix.answer_lines.0, self.mix.answer_lines.1);
                    let text = corpus::answer(&mut self.rng, lines);
                    self.answer(&mut turn, text, true);
                }
                if self.rng.chance(rate(self.mix.label)) {
                    let label = format!(
                        "{} {}",
                        corpus::word(&mut self.rng),
                        corpus::identifier(&mut self.rng)
                    );
                    self.node(
                        &mut turn,
                        NodePayload::ImportedMetadata(ImportedMetadata::Label {
                            target: user,
                            label: Some(label),
                        }),
                    );
                }
                if self.rng.chance(rate(self.mix.custom)) {
                    let text = corpus::sentence(&mut self.rng);
                    self.node(
                        &mut turn,
                        NodePayload::CustomMessage {
                            kind: "note".into(),
                            content: vec![ContentBlock::text(text)],
                            display: true,
                        },
                    );
                }
                if let Some(from) = head
                    && self.rng.chance(self.mix.fork)
                {
                    self.fork(&mut turn, from);
                }
            }
            Some(closing) => {
                let mut steps = closing.nodes.map_or(0, |nodes| nodes - 2);
                if steps == 1 {
                    // Tool steps take two to five nodes, so the odd one out is
                    // a shell command the user ran first.
                    self.user_shell(&mut turn);
                    steps = 0;
                }
                self.prompt(&mut turn, true);
                while steps > 0 {
                    let part = if steps <= 5 {
                        steps
                    } else if steps - 5 >= 2 {
                        5
                    } else {
                        4
                    };
                    self.tool_step(&mut turn, part - 1);
                    steps -= part;
                }
                let marker = closing.marker.map(|marker| format!("\n\n{marker}"));
                let marker = marker.unwrap_or_default();
                let bytes = closing
                    .tokens
                    .map_or(400, |tokens| tokens.saturating_sub(turn.tokens) * 4)
                    .saturating_sub(marker.len() as u64)
                    .max(40);
                let text = corpus::prose(&mut self.rng, bytes as usize) + &marker;
                self.answer(&mut turn, text, false);
            }
        }
        turn
    }

    fn prompt(&mut self, turn: &mut Turn, closing: bool) -> NodeId {
        let mut content = Vec::new();
        if closing {
            let bytes = self.rng.range_usize(40, 120);
            content.push(ContentBlock::text(corpus::prose(&mut self.rng, bytes)));
        } else {
            let mix = &self.mix;
            let extras = Extras {
                cjk: self.rng.chance(mix.cjk),
                emoji: self.rng.chance(mix.emoji),
                combining: self.rng.chance(mix.combining),
                long_line: self.rng.chance(mix.long_line),
            };
            let bytes = self.rng.range(mix.prompt.low, mix.prompt.high) as usize;
            content.push(ContentBlock::text(corpus::prompt(
                &mut self.rng,
                bytes,
                extras,
            )));
            if self.mix.paste_size.high > 0 && self.rng.chance(self.mix.paste) {
                let size = self
                    .rng
                    .range(self.mix.paste_size.low, self.mix.paste_size.high);
                let body = if self.rng.chance(500) {
                    corpus::code(&mut self.rng, size as usize)
                } else {
                    corpus::cargo_log(&mut self.rng, size as usize)
                };
                content.push(self.text_blob(turn, body, TextBlobKind::Text));
            }
            self.user_turns += 1;
            let stride = u64::from(self.mix.image_stride);
            if stride > 0 && self.user_turns.is_multiple_of(stride) {
                let size = self
                    .rng
                    .range(self.mix.image_size.low, self.mix.image_size.high);
                let used: u64 = self.window_images.iter().map(|(_, bytes)| bytes).sum();
                if self.window_images.len() + turn.images.len() < self.image_cap
                    && used + size <= max_window_image_bytes()
                {
                    let image = png::png(size as usize, &mut self.rng);
                    let source = self.blob(turn, image, "image/png");
                    turn.images.push((turn.nodes, size));
                    content.push(ContentBlock::Image { source });
                }
            }
        }
        self.node(
            turn,
            NodePayload::Message(Message {
                role: Role::User,
                content,
                tool_call_id: None,
                model: None,
                usage: None,
            }),
        )
    }

    fn text_blob(&mut self, turn: &mut Turn, body: String, kind: TextBlobKind) -> ContentBlock {
        let preview = corpus::fit(body.clone(), MAX_TEXT_BLOB_PREVIEW_BYTES);
        let source = self.blob(turn, body.into_bytes(), "text/plain");
        ContentBlock::TextBlob {
            source,
            preview,
            kind,
            seal: None,
            item: None,
        }
    }

    fn reasoning(&mut self, turn: &mut Turn) -> ContentBlock {
        let mix = &self.mix;
        if mix.thinking_blob_size.high > 0 && self.rng.chance(mix.thinking_blob) {
            let size = self
                .rng
                .range(mix.thinking_blob_size.low, mix.thinking_blob_size.high);
            let body = corpus::prose(&mut self.rng, size as usize);
            self.text_blob(turn, body, TextBlobKind::Thinking)
        } else {
            let size = self.rng.range(mix.reasoning.low, mix.reasoning.high);
            ContentBlock::Thinking {
                text: corpus::prose(&mut self.rng, size as usize),
                seal: None,
            }
        }
    }

    /// What a model would report for a message: its prompt is the active
    /// window so far, up to the model's window.
    fn usage(&self, turn: &Turn, content: &[ContentBlock]) -> TokenUsage {
        let payload = NodePayload::Message(Message {
            role: Role::Assistant,
            content: content.to_vec(),
            tool_call_id: None,
            model: None,
            usage: None,
        });
        TokenUsage {
            input: (self.usage_base + self.context + turn.context).min(MODEL_CONTEXT_TOKENS),
            output: node_tokens(&payload),
            cache_read: 0,
            cache_write: 0,
            generation: None,
        }
    }

    fn assistant(&mut self, turn: &mut Turn, content: Vec<ContentBlock>) -> NodeId {
        let usage = self.usage(turn, &content);
        let (position, context_before) = (turn.nodes, turn.context);
        let id = self.node(
            turn,
            NodePayload::Message(Message {
                role: Role::Assistant,
                content,
                tool_call_id: None,
                model: Some(MODEL.into()),
                usage: Some(usage),
            }),
        );
        if position > 0 {
            turn.cuts.push(Cut {
                position,
                id,
                context_before,
            });
        }
        id
    }

    fn answer(&mut self, turn: &mut Turn, text: String, reasoning: bool) {
        let mut content = Vec::new();
        if reasoning {
            content.push(self.reasoning(turn));
        }
        content.push(ContentBlock::text(text));
        self.assistant(turn, content);
    }

    fn tool_step(&mut self, turn: &mut Turn, calls: usize) {
        let mut content = vec![self.reasoning(turn)];
        if self.rng.chance(500) {
            content.push(ContentBlock::text(corpus::sentence(&mut self.rng)));
        }
        let mut planned = Vec::with_capacity(calls);
        for _ in 0..calls {
            let (name, arguments) = self.tool_call();
            let call_id = format!("call_{}", self.rng.hex(8));
            content.push(ContentBlock::ToolCall {
                call_id: call_id.clone(),
                name: name.into(),
                arguments,
                item: None,
            });
            planned.push((call_id, name));
        }
        self.assistant(turn, content);
        for (call_id, name) in planned {
            let content = self.tool_result(turn, name);
            self.node(
                turn,
                NodePayload::Message(Message {
                    role: Role::Tool,
                    content,
                    tool_call_id: Some(call_id),
                    model: None,
                    usage: None,
                }),
            );
        }
    }

    fn tool_call(&mut self) -> (&'static str, Value) {
        let rng = &mut self.rng;
        match rng.weighted(&[40, 25, 15, 5, 5, 5, 5]) {
            0 => {
                let path = corpus::project_file(rng);
                (
                    "read",
                    json!({"path": path, "offset": rng.range(1, 400), "limit": rng.range(50, 400)}),
                )
            }
            1 => {
                let command = match rng.below(4) {
                    0 => format!("cargo test -p {}", corpus::word(rng)),
                    1 => "cargo build --locked".to_owned(),
                    2 => format!("git diff -- {}", corpus::project_file(rng)),
                    _ => format!("grep -rn {} src", corpus::identifier(rng)),
                };
                ("bash", json!({"command": command, "timeout": 120}))
            }
            2 => {
                let path = corpus::project_file(rng);
                let name = corpus::identifier(rng);
                (
                    "edit",
                    json!({"path": path, "edits": [{
                        "oldText": format!("let value = {name}(input);"),
                        "newText": format!("let value = {name}(input)?;"),
                    }]}),
                )
            }
            3 => (
                "grep",
                json!({"pattern": corpus::identifier(rng), "path": "src"}),
            ),
            4 => ("find", json!({"pattern": "*.rs", "path": "."})),
            5 => ("ls", json!({"path": "src"})),
            _ => {
                let size = rng.range_usize(200, 3_000);
                (
                    "write",
                    json!({"path": "scratch/notes.md", "content": corpus::prose(rng, size)}),
                )
            }
        }
    }

    fn tool_result(&mut self, turn: &mut Turn, name: &str) -> Vec<ContentBlock> {
        let mix = self.mix.clone();
        if mix.result_blob_size.high > 0 && self.rng.chance(mix.result_blob) {
            let size = self
                .rng
                .range(mix.result_blob_size.low, mix.result_blob_size.high)
                as usize;
            let body = corpus::cargo_log(&mut self.rng, size);
            return vec![self.text_blob(turn, body, TextBlobKind::Text)];
        }
        let size = self.rng.log_range(mix.result.low, mix.result.high) as usize;
        if self.rng.chance(mix.tool_error) {
            let message = corpus::prose(&mut self.rng, size.min(400));
            return vec![
                ContentBlock::text("Tool reported an error:\n"),
                ContentBlock::text(message),
            ];
        }
        let rng = &mut self.rng;
        let text = match name {
            "read" => corpus::code(rng, size),
            "bash" => corpus::cargo_log(rng, size),
            "edit" => {
                let diff = corpus::diff(rng, size.min(4_096));
                format!(
                    "Edited {}: 1 replacement.\n{diff}",
                    corpus::project_file(rng)
                )
            }
            "grep" => corpus::grep_lines(rng, size),
            "find" | "ls" => corpus::listing(rng, size),
            _ => format!("Wrote {} bytes to scratch/notes.md.", rng.range(200, 3_000)),
        };
        vec![ContentBlock::text(text)]
    }

    fn interrupted(&mut self, turn: &mut Turn) {
        let run_id = RunId(self.clock.uuid());
        let reasoning = self.rng.range_usize(40, 400);
        let partial = self.rng.range_usize(20, 600);
        let content = vec![
            ContentBlock::Thinking {
                text: corpus::prose(&mut self.rng, reasoning),
                seal: None,
            },
            ContentBlock::text(corpus::prose(&mut self.rng, partial)),
        ];
        let usage = self.usage(turn, &content);
        self.node(
            turn,
            NodePayload::InterruptedAssistant {
                run_id,
                content,
                model: Some(MODEL.into()),
                usage: Some(usage),
                reason: "interrupted by the user".into(),
                partial_response: Value::Null,
                failure: None,
            },
        );
    }

    fn user_shell(&mut self, turn: &mut Turn) {
        let size = self.rng.range_usize(100, 2_000);
        let failed = self.rng.chance(200);
        let excluded = self.rng.chance(250);
        let output = corpus::cargo_log(&mut self.rng, size);
        self.node(
            turn,
            NodePayload::UserShell(UserShellResult {
                command: "cargo test --locked".into(),
                output,
                exit_code: Some(i32::from(failed)),
                cancelled: false,
                exclude_from_context: excluded,
                truncated: false,
            }),
        );
    }

    /// An abandoned side branch of 2 to 6 nodes that starts after `from`.
    fn fork(&mut self, turn: &mut Turn, from: NodeId) {
        let at = self.clock.tick();
        let branch = BranchId(self.clock.uuid());
        turn.events.push(Event::Fork(ForkSpec {
            session_id: self.session,
            branch_id: branch,
            from,
            at,
        }));
        let mut parent = from;
        for index in 0..self.rng.range_usize(2, 6) {
            let bytes = self.rng.range_usize(60, 600);
            let text = corpus::prose(&mut self.rng, bytes);
            let message = if index % 2 == 0 {
                Message::text(Role::User, text)
            } else {
                Message {
                    model: Some(MODEL.into()),
                    ..Message::text(Role::Assistant, text)
                }
            };
            parent = self.side_node(turn, branch, parent, NodePayload::Message(message));
        }
    }
}
