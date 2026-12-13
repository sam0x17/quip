//! Deterministic synthetic histories.
//!
//! [`generate`] writes a profile's sessions, nodes, blobs, forks, mail and
//! archives to a [`Sink`] in a fixed order. Everything is drawn from
//! [`SplitMix64`] streams seeded by the profile seed (or [`TAIL_SEED`] for the
//! shared tail) with integer arithmetic, and IDs are UUIDv7 values from a
//! deterministic clock, so a profile and seed produce the same bytes on every
//! platform and compiler. The [`Summary`] digest is SHA-256 over the JSON of
//! every event, without timestamps; any change to the generator or to the
//! serialization of a payload changes it. A second digest covers the
//! timestamps alone.
//!
//! Every history profile is a prefix drawn from the profile seed followed by
//! the same 320-node tail, whose last answer carries [`tail_marker`].

mod clock;
pub(crate) mod corpus;
mod mix;
mod png;
mod rng;
pub(crate) mod session;
mod sink;
mod store_sink;
mod system;

pub use clock::{EPOCH_MS, IdClock, NEWER_EPOCH_MS, NODE_STEP_MS, TAIL_EPOCH_MS};
pub use corpus::PROJECT_FILES;
pub use mix::{Bytes, Mix};
pub use png::{IMAGE_SIDE, minimum_bytes as minimum_png_bytes, png};
pub use rng::SplitMix64;
pub use sink::{
    ArchiveSpec, AssistantScript, BlobSpec, CwdRef, Event, ForkSpec, MailSpec, MemorySink,
    NodeSpec, NullSink, ScriptedCall, SessionSpec, Sink, SseScriptSink, token_pieces,
};
pub use store_sink::{Locations, SINK_VERSION, SNAPSHOT_PATH, StoreSink};
pub use system::initial_patch;

use crate::Error;
use quip_models::vision::{ImageDimensions, ImageTokenProfile};
use quip_types::{
    AgentMail, BranchId, ContentBlock, ImportedMetadata, MailId, MailKind, NodeId, NodePayload,
    SessionId, SystemPatch,
};
use serde::{Deserialize, Serialize};
use session::{Checkpoints, Events, Length, SessionPlan, TailPlan};
use sha2::{Digest, Sha256};
use std::{fmt, str::FromStr};

/// Changes whenever generated content changes on purpose.
pub const SYNTH_VERSION: u32 = 3;
/// Seed of the tail every history profile ends with.
pub const TAIL_SEED: u64 = 0x5eed_7a11;
/// Nodes in the shared tail: more than the terminal's 200-node window and
/// than one 100-node history page.
pub const TAIL_NODES: usize = 320;
/// Nominal tokens of the shared tail.
pub const TAIL_TOKENS: u64 = 25_000;
/// Images per active context window, below the request limit of 16.
pub const MAX_WINDOW_IMAGES: usize = 12;
/// Images in the shared tail, which every window that reaches it includes.
pub const TAIL_IMAGE_CAP: usize = 2;
/// Nodes in the `tiny` profile.
pub const TINY_NODES: usize = 120;
/// The default seed of every profile.
pub const DEFAULT_SEED: u64 = 1;
/// The context window of the synthetic model, the one `long-active` is sized
/// for. No assistant message reports a larger prompt.
pub const MODEL_CONTEXT_TOKENS: u64 = 1_048_576;

/// 75% of the request's total image budget.
pub fn max_window_image_bytes() -> u64 {
    quip_agent::bridge::RequestOptions::default().max_total_image_bytes as u64 * 3 / 4
}

/// The marker in the last answer of the shared tail.
pub fn tail_marker() -> String {
    format!("⟦quip-tail-{SYNTH_VERSION}⟧")
}

/// The marker in the last answer of session `index` of a host profile, other
/// than its target.
pub fn other_marker(index: u32) -> String {
    format!("⟦quip-other-{index}⟧")
}

/// The marker in the last answer of the `tiny` profile, which has no tail.
pub fn tiny_marker() -> String {
    format!("⟦quip-tiny-{SYNTH_VERSION}⟧")
}

/// Content bytes divided by four, rounded up.
pub fn nominal_tokens(text: &str) -> u64 {
    (text.len() as u64).div_ceil(4)
}

/// What one generated image costs on an endpoint whose image settings Quip
/// does not control.
pub fn image_tokens() -> u64 {
    ImageTokenProfile::Qwen4Conservative.image_tokens(Some(ImageDimensions {
        width: IMAGE_SIDE,
        height: IMAGE_SIDE,
    }))
}

fn block_tokens(block: &ContentBlock) -> u64 {
    match block {
        ContentBlock::Text { text, .. } | ContentBlock::Thinking { text, .. } => {
            nominal_tokens(text)
        }
        ContentBlock::TextBlob { source, .. }
        | ContentBlock::Resource { source, .. }
        | ContentBlock::Skill { source, .. } => source.byte_length.div_ceil(4),
        ContentBlock::Image { .. } => image_tokens(),
        ContentBlock::ToolCall { arguments, .. } => nominal_tokens(&arguments.to_string()),
    }
}

fn patch_tokens(patch: &SystemPatch) -> u64 {
    let sections: u64 = patch
        .sections
        .iter()
        .filter_map(|(_, text)| text.as_ref())
        .map(|text| match text.as_inline() {
            Some(text) => nominal_tokens(text),
            None => text.byte_length().div_ceil(4),
        })
        .sum();
    let tools: u64 = patch
        .tools_added
        .iter()
        .map(|tool| nominal_tokens(&serde_json::to_string(tool).unwrap_or_default()))
        .sum();
    patch.text.as_deref().map_or(0, nominal_tokens) + sections + tools
}

/// Nominal tokens of a node's content: text and arguments by their bytes,
/// blobs by their full length, images by [`image_tokens`].
pub fn node_tokens(payload: &NodePayload) -> u64 {
    match payload {
        NodePayload::Message(message) => message.content.iter().map(block_tokens).sum(),
        NodePayload::InterruptedAssistant { content, .. }
        | NodePayload::CustomMessage { content, .. } => content.iter().map(block_tokens).sum(),
        NodePayload::UserShell(shell) => {
            nominal_tokens(&shell.command) + nominal_tokens(&shell.output)
        }
        NodePayload::SystemPatch(patch) => patch_tokens(patch),
        NodePayload::Compaction { summary, .. } => nominal_tokens(summary),
        NodePayload::BranchSummary { summary, .. } => nominal_tokens(summary),
        NodePayload::ImportedMetadata(ImportedMetadata::Label { label, .. }) => {
            label.as_deref().map_or(0, nominal_tokens)
        }
        _ => 0,
    }
}

/// The part of [`node_tokens`] that enters model context: interrupted output
/// and excluded shell records do not.
pub fn context_tokens(payload: &NodePayload) -> u64 {
    match payload {
        NodePayload::InterruptedAssistant { .. } | NodePayload::ImportedMetadata(_) => 0,
        payload if payload.is_excluded_user_shell() => 0,
        payload => node_tokens(payload),
    }
}

/// A generated history shape (performance design 4.3.3).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Profile {
    /// The shared 320-node tail alone (about 25K tokens).
    Tail,
    /// One session of 120 nodes and 20K tokens.
    Tiny,
    /// 125K tokens: a 100K-token prefix and the tail.
    Small,
    /// 250K tokens with one compaction checkpoint as the window nears 112K.
    Medium,
    /// 1M tokens with a checkpoint each time the window nears 200K; the
    /// active context stays within 250K.
    Long,
    /// 900K tokens with no checkpoint, below the automatic compaction trigger
    /// of a 1,048,576-token window.
    LongActive,
    /// N tokens of active context with no checkpoint.
    Active(u64),
    /// 10M tokens shaped like a long-running goal, with two child sessions
    /// that exchange mail with it.
    Xl,
    /// 4,096 listed sessions and 64 archived ones around one `long` target.
    HostHeavy,
    /// N listed sessions: a `long` target in the fixture directory, small
    /// sessions older than it there and small sessions newer than it in
    /// other directories.
    Host(u32),
}

impl Profile {
    /// Smallest `active@N`: the tail and one closing turn.
    pub const MIN_ACTIVE: u64 = 32_000;
    pub const MAX_ACTIVE: u64 = 10_000_000;
    /// Sessions of the smallest and largest `host@N`.
    pub const MIN_HOST: u32 = 2;
    pub const MAX_HOST: u32 = 4_096;

    /// Every fixed profile, smallest first.
    pub const FIXED: [Profile; 8] = [
        Profile::Tail,
        Profile::Tiny,
        Profile::Small,
        Profile::Medium,
        Profile::Long,
        Profile::LongActive,
        Profile::Xl,
        Profile::HostHeavy,
    ];

    /// Total nominal tokens of the target session, where the profile sets one.
    pub fn target_tokens(self) -> Option<u64> {
        match self {
            Profile::Tail | Profile::HostHeavy | Profile::Host(_) => None,
            Profile::Tiny => Some(20_000),
            Profile::Small => Some(125_000),
            Profile::Medium => Some(250_000),
            Profile::Long => Some(1_000_000),
            Profile::LongActive => Some(900_000),
            Profile::Active(tokens) => Some(tokens),
            Profile::Xl => Some(10_000_000),
        }
    }

    /// Whether the target session ends with the shared tail.
    pub fn has_tail(self) -> bool {
        self != Profile::Tiny
    }
}

impl fmt::Display for Profile {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Profile::Tail => f.write_str("tail"),
            Profile::Tiny => f.write_str("tiny"),
            Profile::Small => f.write_str("small"),
            Profile::Medium => f.write_str("medium"),
            Profile::Long => f.write_str("long"),
            Profile::LongActive => f.write_str("long-active"),
            Profile::Active(tokens) => write!(f, "active@{tokens}"),
            Profile::Xl => f.write_str("xl"),
            Profile::HostHeavy => f.write_str("host-heavy"),
            Profile::Host(sessions) => write!(f, "host@{sessions}"),
        }
    }
}

impl FromStr for Profile {
    type Err = Error;

    fn from_str(value: &str) -> Result<Self, Error> {
        if let Some(tokens) = value.strip_prefix("active@") {
            let tokens: u64 = tokens
                .parse()
                .map_err(|_| Error::Generation(format!("invalid profile {value:?}")))?;
            if !(Self::MIN_ACTIVE..=Self::MAX_ACTIVE).contains(&tokens) {
                return Err(Error::Generation(format!(
                    "active@N needs N from {} to {}",
                    Self::MIN_ACTIVE,
                    Self::MAX_ACTIVE
                )));
            }
            return Ok(Profile::Active(tokens));
        }
        if let Some(sessions) = value.strip_prefix("host@") {
            let sessions: u32 = sessions
                .parse()
                .map_err(|_| Error::Generation(format!("invalid profile {value:?}")))?;
            if !(Self::MIN_HOST..=Self::MAX_HOST).contains(&sessions) {
                return Err(Error::Generation(format!(
                    "host@N needs N from {} to {}",
                    Self::MIN_HOST,
                    Self::MAX_HOST
                )));
            }
            return Ok(Profile::Host(sessions));
        }
        Self::FIXED
            .into_iter()
            .find(|profile| profile.to_string() == value)
            .ok_or_else(|| Error::Generation(format!("unknown profile {value:?}")))
    }
}

/// The session a scenario attaches to.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Target {
    pub session_id: SessionId,
    pub branch_id: BranchId,
    pub head: NodeId,
    pub marker: String,
    /// Nodes on the session's original branch.
    pub nodes: usize,
    pub nominal_tokens: u64,
    /// Tokens of the context window after the last checkpoint.
    pub active_tokens: u64,
    pub images: usize,
}

/// Counts over everything a profile generated.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Stats {
    pub sessions: usize,
    pub archived: usize,
    pub nodes: usize,
    pub blobs: usize,
    pub blob_bytes: u64,
    pub images: usize,
    pub forks: usize,
    pub mail: usize,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Summary {
    pub profile: String,
    pub seed: u64,
    pub synth_version: u32,
    /// Lower-case SHA-256 of the event stream.
    pub digest: String,
    /// Lower-case SHA-256 of the events' timestamps, which `digest` leaves
    /// out; a fixture stores them as creation and command times.
    pub times: String,
    pub target: Target,
    pub stats: Stats,
}

/// Hashes and counts events on their way to the sink.
struct Output<'a> {
    sink: &'a mut dyn Sink,
    hasher: Sha256,
    times: Sha256,
    stats: Stats,
}

impl Events for Output<'_> {
    fn push(&mut self, event: Event) -> Result<(), Error> {
        let line = serde_json::to_vec(&event)?;
        self.hasher.update(&line);
        self.hasher.update(b"\n");
        if let Some(at) = event.at() {
            self.times.update(at.to_le_bytes());
        }
        match &event {
            Event::Session(_) => self.stats.sessions += 1,
            Event::Blob(blob) => {
                self.stats.blobs += 1;
                self.stats.blob_bytes += blob.reference.byte_length;
                if blob.reference.media_type.starts_with("image/") {
                    self.stats.images += 1;
                }
            }
            Event::Node(_) => self.stats.nodes += 1,
            Event::Fork(_) => self.stats.forks += 1,
            Event::Mail(_) => self.stats.mail += 1,
            Event::Archive(_) => self.stats.archived += 1,
        }
        sink::deliver(self.sink, &event)
    }
}

/// Generates `profile` from `seed` into `sink`.
pub fn generate(profile: Profile, seed: u64, sink: &mut dyn Sink) -> Result<Summary, Error> {
    let mut out = Output {
        sink,
        hasher: Sha256::new(),
        times: Sha256::new(),
        stats: Stats::default(),
    };
    let base = SplitMix64::new(seed);
    let shared = TailPlan {
        seed: TAIL_SEED,
        marker: tail_marker(),
        start: TAIL_EPOCH_MS,
    };
    let target = match profile {
        Profile::HostHeavy => host_heavy(&base, &shared, &mut out)?,
        Profile::Host(sessions) => host(sessions, &base, &shared, &mut out)?,
        Profile::Xl => {
            let plan = target_plan(profile, &base, &shared);
            let root = session::session(plan, None, &mut out)?;
            for index in 0..2 {
                child(&base, index, root.id, &mut out)?;
            }
            target_of(&root, tail_marker())
        }
        profile => {
            let plan = target_plan(profile, &base, &shared);
            let marker = plan.marker.clone().unwrap_or_else(|| shared.marker.clone());
            target_of(&session::session(plan, None, &mut out)?, marker)
        }
    };
    Ok(Summary {
        profile: profile.to_string(),
        seed,
        synth_version: SYNTH_VERSION,
        digest: hex(&out.hasher.finalize()),
        times: hex(&out.times.finalize()),
        target,
        stats: out.stats,
    })
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

/// [`generate`] into a [`NullSink`], for the digest and counts alone.
pub fn summarize(profile: Profile, seed: u64) -> Result<Summary, Error> {
    generate(profile, seed, &mut NullSink)
}

fn target_of(outcome: &session::SessionOutcome, marker: String) -> Target {
    Target {
        session_id: outcome.id,
        branch_id: outcome.branch,
        head: outcome.head,
        marker,
        nodes: outcome.nodes,
        nominal_tokens: outcome.tokens,
        active_tokens: outcome.active,
        images: outcome.images,
    }
}

/// The target session of every profile except `host-heavy`, which wraps one.
fn target_plan(profile: Profile, base: &SplitMix64, shared: &TailPlan) -> SessionPlan {
    let tail = Some(shared.clone());
    let (mix, checkpoints) = match profile {
        Profile::Medium => (Mix::standard(), Checkpoints::Once(112_000)),
        Profile::Long | Profile::HostHeavy | Profile::Host(_) => {
            (Mix::standard(), Checkpoints::Every(200_000))
        }
        Profile::Xl => (Mix::goal(), Checkpoints::Every(200_000)),
        Profile::Tiny => (Mix::tiny(), Checkpoints::None),
        _ => (Mix::standard(), Checkpoints::None),
    };
    let tokens = match profile {
        Profile::Tail => 0,
        Profile::HostHeavy | Profile::Host(_) => 1_000_000,
        profile => profile
            .target_tokens()
            .expect("history profiles set a size"),
    };
    SessionPlan {
        name: format!("Synthetic {profile} chat"),
        cwd: CwdRef::Fixture,
        parent: None,
        environment: true,
        start: EPOCH_MS,
        rng: base.derive(0),
        mix,
        length: if profile == Profile::Tiny {
            Length::Nodes(TINY_NODES, Some(tokens))
        } else {
            Length::Tokens(tokens)
        },
        checkpoints,
        tail: if profile == Profile::Tiny { None } else { tail },
        marker: (profile == Profile::Tiny).then(tiny_marker),
    }
}

const HOUR_MS: u64 = 60 * 60 * 1_000;
/// Other sessions' tails start this long after their prefix.
const OTHER_TAIL_OFFSET_MS: u64 = 12 * HOUR_MS;

/// Role salts for the streams of `host-heavy` sessions.
const ARCHIVED: u64 = 1 << 32;
const OLDER: u64 = 2 << 32;
const MEDIUM: u64 = 3 << 32;
const LONG_ACTIVE: u64 = 4 << 32;
const CHILD: u64 = 5 << 32;
const NEWER: u64 = 6 << 32;
const XL_CHILD: u64 = 7 << 32;

/// Sessions of 4 to 40 nodes in the light mix.
fn small_plan(
    base: &SplitMix64,
    salt: u64,
    index: u32,
    marker_index: u32,
    cwd: CwdRef,
    start: u64,
) -> SessionPlan {
    let mut rng = base.derive(salt | u64::from(index));
    let nodes = rng.range_usize(4, 40);
    SessionPlan {
        name: format!("Synthetic chat {marker_index}"),
        cwd,
        parent: None,
        environment: false,
        start,
        rng,
        mix: Mix::light(),
        length: Length::Nodes(nodes, None),
        checkpoints: Checkpoints::None,
        tail: None,
        marker: Some(other_marker(marker_index)),
    }
}

/// Layout, newest last: 46 older small sessions, 16 `medium` and one
/// `long-active` session in the fixture directory; the `long` target, whose
/// tail is the shared one; then, newer than the target, 32 child sessions of
/// the medium ones and 64 archived sessions in the fixture directory, and
/// 4,000 small sessions in other directories. Archived sessions are written
/// first so the archive schema step backs up a nearly empty journal.
fn host_heavy(base: &SplitMix64, shared: &TailPlan, out: &mut Output<'_>) -> Result<Target, Error> {
    const OLDER_SMALL: u32 = 46;
    const MEDIUM_SESSIONS: u32 = 16;
    const CHILDREN: u32 = 32;
    const ARCHIVED_SESSIONS: u32 = 64;
    const NEWER_SMALL: u32 = 4_000;
    let mut marker = 0;
    let mut next_marker = || {
        marker += 1;
        marker
    };
    for index in 0..ARCHIVED_SESSIONS {
        let start = NEWER_EPOCH_MS + u64::from(index) * 10 * 60 * 1_000;
        let plan = small_plan(base, ARCHIVED, index, next_marker(), CwdRef::Fixture, start);
        let outcome = session::session(plan, None, out)?;
        out.push(Event::Archive(ArchiveSpec {
            session_id: outcome.id,
            at: outcome.end + 1_000,
        }))?;
    }
    for index in 0..OLDER_SMALL {
        let start = EPOCH_MS + u64::from(index + 1) * HOUR_MS;
        let plan = small_plan(base, OLDER, index, next_marker(), CwdRef::Fixture, start);
        session::session(plan, None, out)?;
    }
    let mut mediums = Vec::new();
    for index in 0..MEDIUM_SESSIONS {
        let start = EPOCH_MS + 2 * 24 * HOUR_MS + u64::from(index) * 12 * HOUR_MS;
        let number = next_marker();
        let mut rng = base.derive(MEDIUM | u64::from(index));
        let plan = SessionPlan {
            name: format!("Synthetic medium chat {number}"),
            cwd: CwdRef::Fixture,
            parent: None,
            environment: false,
            start,
            tail: Some(TailPlan {
                seed: rng.next_u64(),
                marker: other_marker(number),
                start: start + OTHER_TAIL_OFFSET_MS,
            }),
            rng,
            mix: Mix::standard(),
            length: Length::Tokens(250_000),
            checkpoints: Checkpoints::Once(112_000),
            marker: None,
        };
        mediums.push(session::session(plan, None, out)?.id);
    }
    let number = next_marker();
    let start = EPOCH_MS + 20 * 24 * HOUR_MS;
    let mut rng = base.derive(LONG_ACTIVE);
    let plan = SessionPlan {
        name: format!("Synthetic long-active chat {number}"),
        cwd: CwdRef::Fixture,
        parent: None,
        environment: true,
        start,
        tail: Some(TailPlan {
            seed: rng.next_u64(),
            marker: other_marker(number),
            start: start + OTHER_TAIL_OFFSET_MS,
        }),
        rng,
        mix: Mix::standard(),
        length: Length::Tokens(900_000),
        checkpoints: Checkpoints::None,
        marker: None,
    };
    session::session(plan, None, out)?;
    let target = session::session(target_plan(Profile::HostHeavy, base, shared), None, out)?;
    for index in 0..CHILDREN {
        let start = NEWER_EPOCH_MS + 2 * HOUR_MS + u64::from(index) * 10 * 60 * 1_000;
        let parent = mediums[(index / 2) as usize];
        let mut plan = small_plan(base, CHILD, index, next_marker(), CwdRef::Fixture, start);
        plan.parent = Some(parent);
        plan.name = format!("Synthetic child chat {}", index + 1);
        let child = session::session(plan, None, out)?;
        mail_pair(
            base.derive(CHILD | 1 << 31 | u64::from(index)),
            parent,
            &child,
            out,
        )?;
    }
    for index in 0..NEWER_SMALL {
        let start = NEWER_EPOCH_MS + 24 * HOUR_MS + u64::from(index) * 5 * 60 * 1_000;
        let plan = small_plan(
            base,
            NEWER,
            index,
            next_marker(),
            CwdRef::Elsewhere(index),
            start,
        );
        session::session(plan, None, out)?;
    }
    Ok(target_of(&target, shared.marker.clone()))
}

/// `host@N`, newest last: `(N - 1) / 2` small sessions in the fixture
/// directory, ten minutes apart; the `long` target, whose tail is the shared
/// one and which is therefore the newest chat in the fixture directory; then
/// the other small sessions in other directories, newer than the target, so
/// `quip continue` passes them on its way to the target. Small sessions are
/// named `Synthetic chat <k>` with the marker `⟦quip-other-<k>⟧`, numbered
/// from the oldest.
fn host(
    sessions: u32,
    base: &SplitMix64,
    shared: &TailPlan,
    out: &mut Output<'_>,
) -> Result<Target, Error> {
    let others = sessions - 1;
    let older = others / 2;
    for index in 0..older {
        let start = EPOCH_MS + u64::from(index + 1) * 10 * 60 * 1_000;
        let plan = small_plan(base, OLDER, index, index + 1, CwdRef::Fixture, start);
        session::session(plan, None, out)?;
    }
    let target = session::session(
        target_plan(Profile::Host(sessions), base, shared),
        None,
        out,
    )?;
    for index in 0..others - older {
        let start = NEWER_EPOCH_MS + 24 * HOUR_MS + u64::from(index) * 5 * 60 * 1_000;
        let plan = small_plan(
            base,
            NEWER,
            index,
            older + index + 1,
            CwdRef::Elsewhere(index),
            start,
        );
        session::session(plan, None, out)?;
    }
    Ok(target_of(&target, shared.marker.clone()))
}

/// A child session of `parent` for `xl`, with a question and its answer.
fn child(
    base: &SplitMix64,
    index: u32,
    parent: SessionId,
    out: &mut Output<'_>,
) -> Result<(), Error> {
    let mut rng = base.derive(XL_CHILD | u64::from(index));
    let nodes = rng.range_usize(40, 80);
    let plan = SessionPlan {
        name: format!("Synthetic xl child {}", index + 1),
        cwd: CwdRef::Fixture,
        parent: Some(parent),
        environment: false,
        start: EPOCH_MS + u64::from(index + 1) * 2 * HOUR_MS,
        rng,
        mix: Mix::light(),
        length: Length::Nodes(nodes, None),
        checkpoints: Checkpoints::None,
        tail: None,
        marker: Some(format!("⟦quip-xl-child-{}⟧", index + 1)),
    };
    let child = session::session(plan, None, out)?;
    mail_pair(
        base.derive(XL_CHILD | 1 << 31 | u64::from(index)),
        parent,
        &child,
        out,
    )
}

/// A question from the parent when the child starts and the child's answer
/// after its last node, through plain mailbox commands.
fn mail_pair(
    rng: SplitMix64,
    parent: SessionId,
    child: &session::SessionOutcome,
    out: &mut Output<'_>,
) -> Result<(), Error> {
    let mut clock = IdClock::new(child.end, rng.derive(1));
    let mut text = rng.derive(2);
    let question = MailId(clock.uuid());
    let size = text.range_usize(100, 1_000);
    out.push(Event::Mail(MailSpec {
        mail: AgentMail {
            id: question,
            from: parent,
            to: child.id,
            reply_to: None,
            kind: MailKind::Question,
            body: corpus::prose(&mut text, size),
            attachments: Vec::new(),
        },
        at: clock.tick(),
    }))?;
    let size = text.range_usize(100, 1_000);
    let answer = MailId(clock.uuid());
    out.push(Event::Mail(MailSpec {
        mail: AgentMail {
            id: answer,
            from: child.id,
            to: parent,
            reply_to: Some(question),
            kind: MailKind::Answer,
            body: corpus::prose(&mut text, size),
            attachments: Vec::new(),
        },
        at: clock.tick(),
    }))
}
