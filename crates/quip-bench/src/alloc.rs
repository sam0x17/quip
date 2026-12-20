//! Allocation probes (performance design 4.8): the live bytes a client
//! holds while it attaches and renders, so that "no full-transcript
//! allocation" is a measured result (budgets B4, B4a and B4t).
//!
//! `quip-perf __alloc-probe` counts every allocation of its own process with
//! [`cap`]'s allocator, which keeps the bytes allocated now, the most ever
//! allocated at once and the total ever allocated, and runs one
//! [`Scenario`] on a current-thread runtime: the headless terminal client of
//! `quip_tui::bench` against a `quip-perf __daemon` in another process, so
//! only the client is counted. Each scenario reads the counters at both ends
//! of a [`Window`]. The allocator keeps a peak for the whole process and
//! cannot reset it, so a window's peak is known only when the window raised
//! it; otherwise setup (the runtime, the connection, an earlier attach)
//! masks the window and the probe fails rather than pass.
//!
//! [`run_probe`] starts the probe process for a scenario and reads its
//! [`Measurement`]; [`check_scaling`] compares a short history's with a long
//! one's.

use crate::{
    Error,
    daemon::{DaemonProcess, harness_command},
    fixtures::Fixture,
    guard::Guard,
    synth::{SplitMix64, corpus},
};
use quip_agent::{bridge::RequestOptions, executor::load_context};
use quip_runtime::{Client, RuntimePaths};
use quip_test_support::dirs::RuntimeDirs;
use quip_tui::bench::{HeadlessChat, Hooks, Marks, attach_headless, open_headless};
use quip_types::{
    BranchId, ClientAction, Command, CommandRequest, Message, NodeId, NodePayload, Role, Run,
    RunId, RunLease, RunState, ServerResult, SessionExportFormat, SessionId, TurnPhase,
    TurnPreview,
};
use serde::{Deserialize, Serialize};
use std::{
    fmt,
    path::{Path, PathBuf},
    str::FromStr,
    time::{Duration, Instant},
};

/// How much more a long history's client may hold than a short one's
/// (B4, B4a): 1 MiB.
pub const SCALING_ALLOWANCE: u64 = 1024 * 1024;

/// How many more bytes of history nodes a long history's client may
/// receive in a window than a short one's: 1 KiB, as B4i allows a response.
pub const HISTORY_ALLOWANCE: u64 = 1024;

/// The terminal a probe draws on.
pub const SIZE: (u16, u16) = (120, 40);

/// The width `render_resize` narrows the terminal to. Narrower rows wrap
/// into more of them, so the frame holds more than the attach did.
pub const RESIZED_WIDTH: u16 = 80;

/// Preview updates in `render_preview`.
pub const PREVIEW_UPDATES: usize = 2_000;

/// The text `render_append` ends its appended answer with.
pub const APPEND_MARKER: &str = "⟦quip-perf-appended⟧";

/// How long a probe waits for a frame or for its client to settle.
const LIMIT: Duration = Duration::from_secs(60);

/// How long a client must go without an update to have settled: two of the
/// worker's 250 ms polls.
const QUIET: Duration = Duration::from_millis(500);

/// An allocator's counters.
pub trait Counters {
    /// Bytes allocated now.
    fn allocated(&self) -> usize;
    /// The most bytes ever allocated at once.
    fn max_allocated(&self) -> usize;
    /// Bytes ever allocated; a reallocation counts its whole new size.
    fn total_allocated(&self) -> usize;
}

impl<H> Counters for cap::Cap<H> {
    fn allocated(&self) -> usize {
        cap::Cap::allocated(self)
    }

    fn max_allocated(&self) -> usize {
        cap::Cap::max_allocated(self)
    }

    fn total_allocated(&self) -> usize {
        cap::Cap::total_allocated(self)
    }
}

/// The counters at one moment.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Reading {
    pub allocated: u64,
    pub max_allocated: u64,
    pub total_allocated: u64,
}

impl Reading {
    pub fn take(counters: &dyn Counters) -> Self {
        // The peak last: it is never below what was allocated before it.
        let allocated = counters.allocated() as u64;
        let total_allocated = counters.total_allocated() as u64;
        let max_allocated = counters.max_allocated() as u64;
        Self {
            allocated,
            max_allocated,
            total_allocated,
        }
    }
}

/// The counters at both ends of a measured stretch.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Window {
    pub start: Reading,
    pub end: Reading,
}

impl Window {
    /// The window's peak live bytes: the process's peak at its end, when
    /// the window raised it. `None` when an earlier peak masks the window.
    pub fn peak(&self) -> Option<u64> {
        (self.end.max_allocated > self.start.max_allocated).then_some(self.end.max_allocated)
    }

    /// Bytes allocated during the window.
    pub fn total(&self) -> u64 {
        self.end
            .total_allocated
            .saturating_sub(self.start.total_allocated)
    }

    /// Bytes the window left allocated, or freed when negative.
    pub fn retained(&self) -> i64 {
        self.end.allocated as i64 - self.start.allocated as i64
    }
}

/// What a probe measures.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Scenario {
    /// From just before the client's worker binds the chat until the first
    /// frame that shows the tail marker (B4).
    Attach,
    /// After the attach settles, an answer is committed through the daemon;
    /// until the frame that shows it (B4a).
    RenderAppend,
    /// After the attach settles, the frame after the terminal narrows to
    /// [`RESIZED_WIDTH`] columns (B4a).
    RenderResize,
    /// After the attach settles, [`PREVIEW_UPDATES`] previews of a streamed
    /// answer, each built as it arrives and drawn (B4a).
    RenderPreview,
    /// After the attach settles, `/tree` until its first page is drawn.
    TreeOpen,
    /// `quip resume` with no chat: until the picker lists the chats.
    PickerOpen,
    /// The chat's JSONL export rendered as HTML without a daemon, as
    /// `quip --export` does with a file (peak only).
    ExportHtml,
    /// The executor's context load of the chat, over the daemon's journal
    /// worker in this process, on a state copy no daemon serves (peak
    /// only; its work grows with the active context by design).
    LoadContext,
}

impl Scenario {
    pub const ALL: [Scenario; 8] = [
        Scenario::Attach,
        Scenario::RenderAppend,
        Scenario::RenderResize,
        Scenario::RenderPreview,
        Scenario::TreeOpen,
        Scenario::PickerOpen,
        Scenario::ExportHtml,
        Scenario::LoadContext,
    ];

    pub fn name(self) -> &'static str {
        match self {
            Scenario::Attach => "attach",
            Scenario::RenderAppend => "render_append",
            Scenario::RenderResize => "render_resize",
            Scenario::RenderPreview => "render_preview",
            Scenario::TreeOpen => "tree_open",
            Scenario::PickerOpen => "picker_open",
            Scenario::ExportHtml => "export_html",
            Scenario::LoadContext => "load_context",
        }
    }

    /// Whether the scenario needs a daemon serving the state directory;
    /// `load_context` needs a copy that none serves.
    pub fn needs_daemon(self) -> bool {
        self != Scenario::LoadContext
    }
}

impl fmt::Display for Scenario {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.name())
    }
}

impl FromStr for Scenario {
    type Err = Error;

    fn from_str(name: &str) -> Result<Self, Error> {
        Scenario::ALL
            .into_iter()
            .find(|scenario| scenario.name() == name)
            .ok_or_else(|| Error::Generation(format!("no allocation scenario {name:?}")))
    }
}

/// One probe's result, as `quip-perf __alloc-probe` prints it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Measurement {
    pub scenario: Scenario,
    pub window: Window,
    /// [`Window::peak`]; absent when the window was masked.
    pub peak: Option<u64>,
    /// [`Window::total`].
    pub total: u64,
    pub masked: bool,
    /// Frames drawn in the window.
    pub frames: u64,
    /// History nodes the client's worker delivered in the window.
    #[serde(default)]
    pub nodes: u64,
    /// Those nodes' size as JSON.
    #[serde(default)]
    pub node_bytes: u64,
    /// How long the window lasted.
    pub elapsed_us: u64,
}

impl Measurement {
    fn new(scenario: Scenario, window: Window, frames: u64, elapsed: Duration) -> Self {
        Self {
            scenario,
            window,
            peak: window.peak(),
            total: window.total(),
            masked: window.peak().is_none(),
            frames,
            nodes: 0,
            node_bytes: 0,
            elapsed_us: elapsed.as_micros().min(u128::from(u64::MAX)) as u64,
        }
    }

    /// A window whose frames `marks` describes, with what it delivered.
    fn waited(scenario: Scenario, window: Window, marks: &Marks, elapsed: Duration) -> Self {
        Self {
            nodes: marks.nodes,
            node_bytes: marks.node_bytes,
            ..Self::new(scenario, window, marks.frames, elapsed)
        }
    }
}

/// Checks that `long`, the same scenario on a longer history that ends with
/// the same tail, held at most [`SCALING_ALLOWANCE`] more than `short`, and
/// that its client received no more history: no more nodes, and at most
/// [`HISTORY_ALLOWANCE`] more bytes of them. The shared tail is longer than
/// any page the client reads, so a client that reads only what it shows
/// receives the same nodes from both; one that reads the whole history
/// receives more from the longer one, however little memory that costs.
pub fn check_scaling(short: &Measurement, long: &Measurement) -> Result<(), String> {
    check_history(short, long)?;
    let scenario = short.scenario;
    let (Some(short_peak), Some(long_peak)) = (short.peak, long.peak) else {
        return Err(format!("{scenario}: a window was masked by its setup"));
    };
    if long_peak > short_peak + SCALING_ALLOWANCE {
        return Err(format!(
            "{scenario}: the longer history's client peaked at {long_peak} bytes, \
             more than {short_peak} + {SCALING_ALLOWANCE}"
        ));
    }
    Ok(())
}

/// The history half of [`check_scaling`]: that `long`, the same scenario on
/// a longer history, received no more nodes than `short` and at most
/// [`HISTORY_ALLOWANCE`] more bytes of them.
pub fn check_history(short: &Measurement, long: &Measurement) -> Result<(), String> {
    let scenario = short.scenario;
    if long.scenario != scenario {
        return Err(format!(
            "compared {scenario} with {}, another scenario",
            long.scenario
        ));
    }
    if long.nodes > short.nodes || long.node_bytes > short.node_bytes + HISTORY_ALLOWANCE {
        return Err(format!(
            "{scenario}: the longer history's client received {} nodes ({} bytes), \
             the shorter one's {} ({} bytes)",
            long.nodes, long.node_bytes, short.nodes, short.node_bytes
        ));
    }
    Ok(())
}

/// What a probe runs against.
#[derive(Clone, Debug)]
pub struct ProbeOptions {
    /// The daemon's state and config directories, or for `load_context` a
    /// state copy no daemon serves.
    pub paths: RuntimePaths,
    /// The chat to attach to.
    pub session: SessionId,
    /// The text that shows the chat's newest answer is on screen.
    pub marker: String,
    /// The terminal size; [`SIZE`] by default.
    pub size: (u16, u16),
    /// For `export_html`, the chat's JSONL export. Without it the probe
    /// exports the chat itself before its window, and the transfer's buffers
    /// may mask the window.
    pub input: Option<PathBuf>,
}

impl ProbeOptions {
    pub fn new(paths: RuntimePaths, session: SessionId, marker: impl Into<String>) -> Self {
        Self {
            paths,
            session,
            marker: marker.into(),
            size: SIZE,
            input: None,
        }
    }
}

/// Runs `scenario` in this process, counting with `counters`, which must be
/// this process's global allocator.
pub fn probe(
    counters: &dyn Counters,
    scenario: Scenario,
    options: &ProbeOptions,
) -> Result<Measurement, Error> {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    runtime.block_on(async {
        match scenario {
            Scenario::Attach => attach(counters, options).await,
            Scenario::PickerOpen => picker_open(counters, options).await,
            Scenario::RenderAppend
            | Scenario::RenderResize
            | Scenario::RenderPreview
            | Scenario::TreeOpen => after_attach(counters, scenario, options).await,
            Scenario::ExportHtml => export_html(counters, options).await,
            Scenario::LoadContext => load(counters, options).await,
        }
    })
}

/// Brackets frames: optionally opens when the worker starts, and closes on
/// the first frame `done` accepts.
struct Bracket<'a, F> {
    counters: &'a dyn Counters,
    start: Option<(Reading, Instant)>,
    open_with_worker: bool,
    end: Option<(Reading, Instant)>,
    done: F,
}

impl<'a, F: FnMut(&HeadlessChat) -> bool> Bracket<'a, F> {
    /// Opens when the worker starts.
    fn at_worker(counters: &'a dyn Counters, done: F) -> Self {
        Self {
            counters,
            start: None,
            open_with_worker: true,
            end: None,
            done,
        }
    }

    /// Opens now.
    fn now(counters: &'a dyn Counters, done: F) -> Self {
        Self {
            counters,
            start: Some((Reading::take(counters), Instant::now())),
            open_with_worker: false,
            end: None,
            done,
        }
    }

    /// Never opens: setup before a window.
    fn setup(counters: &'a dyn Counters, done: F) -> Self {
        Self {
            counters,
            start: None,
            open_with_worker: false,
            end: None,
            done,
        }
    }

    fn window(&self) -> Result<(Window, Duration), Error> {
        match (self.start, self.end) {
            (Some((start, opened)), Some((end, closed))) => {
                Ok((Window { start, end }, closed.duration_since(opened)))
            }
            _ => Err(Error::Fixture("the probe window never closed".into())),
        }
    }
}

impl<F: FnMut(&HeadlessChat) -> bool> Hooks for Bracket<'_, F> {
    fn before_worker(&mut self) {
        if self.open_with_worker {
            self.start = Some((Reading::take(self.counters), Instant::now()));
        }
    }

    fn after_frame(&mut self, chat: &HeadlessChat) -> bool {
        if !(self.done)(chat) {
            return false;
        }
        if self.start.is_some() {
            self.end = Some((Reading::take(self.counters), Instant::now()));
        }
        true
    }
}

fn tui_error(error: quip_tui::TuiError) -> Error {
    Error::Fixture(format!("headless client: {error}"))
}

async fn attach(counters: &dyn Counters, options: &ProbeOptions) -> Result<Measurement, Error> {
    let marker = options.marker.as_str();
    let mut hooks = Bracket::at_worker(counters, |chat| chat.screen_contains(marker));
    let (width, height) = options.size;
    let (_chat, marks) = attach_headless(
        options.paths.clone(),
        options.session,
        width,
        height,
        &mut hooks,
        LIMIT,
    )
    .await
    .map_err(tui_error)?;
    let (window, elapsed) = hooks.window()?;
    Ok(Measurement::waited(
        Scenario::Attach,
        window,
        &marks,
        elapsed,
    ))
}

async fn picker_open(
    counters: &dyn Counters,
    options: &ProbeOptions,
) -> Result<Measurement, Error> {
    let mut hooks = Bracket::at_worker(counters, HeadlessChat::picker_shown);
    let (width, height) = options.size;
    let (_chat, marks) = open_headless(
        options.paths.clone(),
        quip_tui::LaunchMode::Resume {
            session: None,
            initial_prompt: None,
        },
        width,
        height,
        &mut hooks,
        LIMIT,
    )
    .await
    .map_err(tui_error)?;
    let (window, elapsed) = hooks.window()?;
    Ok(Measurement::waited(
        Scenario::PickerOpen,
        window,
        &marks,
        elapsed,
    ))
}

/// Attaches and settles outside the window, then measures `scenario`.
async fn after_attach(
    counters: &dyn Counters,
    scenario: Scenario,
    options: &ProbeOptions,
) -> Result<Measurement, Error> {
    let marker = options.marker.as_str();
    let mut setup = Bracket::setup(counters, |chat| chat.screen_contains(marker));
    let (width, height) = options.size;
    let (mut chat, _) = attach_headless(
        options.paths.clone(),
        options.session,
        width,
        height,
        &mut setup,
        LIMIT,
    )
    .await
    .map_err(tui_error)?;
    chat.settle(QUIET, LIMIT).await.map_err(tui_error)?;
    match scenario {
        Scenario::RenderAppend => {
            // Committed before the window, on a thread of its own: this
            // runtime, and so the client's worker, waits meanwhile.
            let paths = options.paths.clone();
            let session = options.session;
            std::thread::spawn(move || append_answer(&paths, session))
                .join()
                .map_err(|_| Error::Fixture("the append thread panicked".into()))??;
            let mut hooks = Bracket::now(counters, |chat| chat.screen_contains(APPEND_MARKER));
            let marks = chat.wait(&mut hooks, LIMIT).await.map_err(tui_error)?;
            let (window, elapsed) = hooks.window()?;
            Ok(Measurement::waited(scenario, window, &marks, elapsed))
        }
        Scenario::RenderResize => {
            let start = (Reading::take(counters), Instant::now());
            chat.resize(RESIZED_WIDTH, height);
            chat.draw();
            let window = Window {
                start: start.0,
                end: Reading::take(counters),
            };
            Ok(Measurement::new(scenario, window, 1, start.1.elapsed()))
        }
        Scenario::RenderPreview => {
            let run = Run {
                id: RunId::new(),
                session_id: options.session,
                branch_id: active_branch(&options.paths, options.session).await?,
                epoch: 1,
                state: RunState::Running,
                reason: None,
                pause_requested: false,
                pause_reason: None,
                final_response: None,
                attempt_started_at: None,
                model_retry: None,
            };
            chat.set_run(Some(run.clone()));
            chat.draw();
            let stream = PreviewStream::new();
            let start = (Reading::take(counters), Instant::now());
            for update in 1..=PREVIEW_UPDATES {
                // Built as it arrives, as a decoded response is: only the
                // update the client is drawing is alive.
                let streamed = stream.update(update);
                chat.preview(TurnPreview {
                    steerable: true,
                    settled_tools: None,
                    cache_apart: None,
                    lease: RunLease {
                        run_id: run.id,
                        epoch: run.epoch,
                    },
                    stream_id: "quip-perf".into(),
                    revision: update as u64,
                    phase: TurnPhase::Generating,
                    text: streamed.text,
                    thinking: streamed.thinking,
                    tools: Vec::new(),
                    usage: Default::default(),
                    truncated: streamed.text_offset != 0 || streamed.thinking_offset != 0,
                    notices: Vec::new(),
                    text_offset: streamed.text_offset,
                    thinking_offset: streamed.thinking_offset,
                    settings_keys: None,
                    summarized_bytes: None,
                    prefill: None,
                    wait: None,
                });
                chat.draw();
            }
            let window = Window {
                start: start.0,
                end: Reading::take(counters),
            };
            Ok(Measurement::new(
                scenario,
                window,
                PREVIEW_UPDATES as u64,
                start.1.elapsed(),
            ))
        }
        Scenario::TreeOpen => {
            let mut hooks = Bracket::now(counters, HeadlessChat::tree_shown);
            chat.request_tree();
            let marks = chat.wait(&mut hooks, LIMIT).await.map_err(tui_error)?;
            let (window, elapsed) = hooks.window()?;
            Ok(Measurement::waited(scenario, window, &marks, elapsed))
        }
        _ => unreachable!("{scenario} does not follow an attach"),
    }
}

/// The streamed answer of `render_preview`: for each update, the newest
/// 16 KiB of its text and of its reasoning, as the executor publishes them.
/// Reasoning streams through the first quarter of the updates, then text.
struct PreviewStream {
    /// Everything the answer streams, 64 bytes an update.
    source: String,
}

/// One update of a [`PreviewStream`]: the tails of its text and reasoning,
/// and how many bytes each tail leaves out at its front.
struct Streamed {
    text: String,
    thinking: String,
    text_offset: u64,
    thinking_offset: u64,
}

impl PreviewStream {
    const TAIL: usize = 16 * 1024;
    const STEP: usize = 64;

    fn new() -> Self {
        Self {
            source: corpus::prose(
                &mut SplitMix64::new(0x9e_71_ee),
                PREVIEW_UPDATES * Self::STEP,
            ),
        }
    }

    /// Update `update` (from 1): its text and its reasoning.
    fn update(&self, update: usize) -> Streamed {
        let source = self.source.as_str();
        let cut = |end: usize| {
            let mut end = end.min(source.len());
            while !source.is_char_boundary(end) {
                end -= 1;
            }
            end
        };
        let tail = |text: &str| -> String {
            let mut from = text.len().saturating_sub(Self::TAIL);
            while !text.is_char_boundary(from) {
                from += 1;
            }
            text[from..].to_owned()
        };
        let thinking_end = cut(update.min(PREVIEW_UPDATES / 4) * Self::STEP);
        let text_end = cut(update * Self::STEP).max(thinking_end);
        let text = tail(&source[thinking_end..text_end]);
        let thinking = tail(&source[..thinking_end]);
        Streamed {
            text_offset: (text_end - thinking_end - text.len()) as u64,
            thinking_offset: (thinking_end - thinking.len()) as u64,
            text,
            thinking,
        }
    }
}

async fn active_branch(paths: &RuntimePaths, session_id: SessionId) -> Result<BranchId, Error> {
    let mut client = Client::connect(paths).await?;
    match client
        .request(ClientAction::GetSession { session_id })
        .await?
    {
        ServerResult::Session(session) => Ok(session.active_branch),
        other => Err(Error::Fixture(format!("GetSession answered {other:?}"))),
    }
}

/// The answer `render_append` commits: about 12 KiB in short lines, within
/// the 16 KiB a transcript entry previews, ending with [`APPEND_MARKER`].
pub fn appended_answer() -> String {
    let mut text = String::new();
    let mut line = 0;
    while text.len() < 12 * 1024 {
        line += 1;
        text.push_str(&format!("- Step {line}: checked the parser's output.\n"));
    }
    text.push('\n');
    text.push_str(APPEND_MARKER);
    text
}

/// Commits [`appended_answer`] at the head of the chat's active branch, on
/// a connection and runtime of its own.
fn append_answer(paths: &RuntimePaths, session_id: SessionId) -> Result<(), Error> {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    runtime.block_on(async {
        let mut client = Client::connect(paths).await?;
        let session = match client
            .request(ClientAction::GetSession { session_id })
            .await?
        {
            ServerResult::Session(session) => session,
            other => return Err(Error::Fixture(format!("GetSession answered {other:?}"))),
        };
        let branch = match client
            .request(ClientAction::GetBranch {
                branch_id: session.active_branch,
            })
            .await?
        {
            ServerResult::Branch(branch) => branch,
            other => return Err(Error::Fixture(format!("GetBranch answered {other:?}"))),
        };
        let command = Command::AppendNode {
            session_id,
            branch_id: branch.id,
            expected_revision: branch.context_revision,
            id: NodeId::new(),
            payload: NodePayload::Message(Message::text(Role::Assistant, appended_answer())),
            lease: None,
            consume_mail: None,
        };
        match client
            .request(ClientAction::Execute(Box::new(CommandRequest::new(
                command,
            ))))
            .await?
        {
            ServerResult::Command(_) => Ok(()),
            other => Err(Error::Fixture(format!("AppendNode answered {other:?}"))),
        }
    })
}

async fn export_html(
    counters: &dyn Counters,
    options: &ProbeOptions,
) -> Result<Measurement, Error> {
    let directory = tempfile::Builder::new()
        .prefix("quip-perf-export-")
        .tempdir()?;
    let input = match &options.input {
        Some(input) => input.clone(),
        None => {
            let input = directory.path().join("chat.jsonl");
            export_jsonl(&options.paths, options.session, &input).await?;
            input
        }
    };
    let output = directory.path().join("chat.html");
    let start = (Reading::take(counters), Instant::now());
    let exported = quip_runtime::render_session_file(&input, &output)?;
    let window = Window {
        start: start.0,
        end: Reading::take(counters),
    };
    let elapsed = start.1.elapsed();
    drop(exported);
    Ok(Measurement::new(Scenario::ExportHtml, window, 0, elapsed))
}

/// Writes the JSONL export of `session_id` from the daemon at `paths` to
/// `path`, as `quip export` does.
pub async fn export_jsonl(
    paths: &RuntimePaths,
    session_id: SessionId,
    path: &Path,
) -> Result<(), Error> {
    let mut client = Client::connect(paths).await?;
    quip_runtime::export_session(&mut client, session_id, SessionExportFormat::Jsonl, path).await?;
    Ok(())
}

async fn load(counters: &dyn Counters, options: &ProbeOptions) -> Result<Measurement, Error> {
    let (journal, _thread) = quip_runtime::bench::journal(&options.paths.database())?;
    let session = journal.get_session(options.session).await?;
    // The journal's thread holds its own allocations; they are this
    // process's too, which is what the window counts.
    let request = RequestOptions::default();
    let start = (Reading::take(counters), Instant::now());
    let loaded = load_context(journal.as_ref(), session.active_branch, &request)
        .await
        .map_err(|error| Error::Fixture(format!("load_context: {error}")))?;
    let window = Window {
        start: start.0,
        end: Reading::take(counters),
    };
    let elapsed = start.1.elapsed();
    drop(loaded);
    Ok(Measurement::new(Scenario::LoadContext, window, 0, elapsed))
}

/// Runs `quip_perf __alloc-probe` for `scenario` in a process of its own and
/// reads its measurement. `options.paths` is a state directory a
/// [`crate::daemon::DaemonProcess`] serves, or for `load_context` a copy none
/// serves; this process checks them as the probe does ([`check_paths`])
/// before it starts anything. For `export_html` without an input, this
/// process exports the chat first, outside the probe. A masked window is
/// returned with `masked` set; any other failure is an error.
pub fn run_probe(
    quip_perf: &Path,
    scenario: Scenario,
    options: &ProbeOptions,
) -> Result<Measurement, Error> {
    check_paths(
        &Guard::from_environment()?,
        scenario,
        &options.paths.state,
        &options.paths.config,
    )?;
    let directory = tempfile::Builder::new()
        .prefix("quip-perf-probe-")
        .tempdir()?;
    let mut input = options.input.clone();
    if scenario == Scenario::ExportHtml && input.is_none() {
        let path = directory.path().join("chat.jsonl");
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?
            .block_on(export_jsonl(&options.paths, options.session, &path))?;
        input = Some(path);
    }
    let mut command = harness_command(quip_perf);
    command
        .arg("__alloc-probe")
        .arg(scenario.name())
        .arg("--state-dir")
        .arg(&options.paths.state)
        .arg("--config-dir")
        .arg(&options.paths.config)
        .arg("--session")
        .arg(options.session.to_string())
        .arg("--marker")
        .arg(&options.marker)
        .arg("--size")
        .arg(format!("{}x{}", options.size.0, options.size.1));
    if let Some(input) = &input {
        command.arg("--input").arg(input);
    }
    let output = command.output()?;
    match serde_json::from_slice::<Measurement>(&output.stdout) {
        Ok(measurement) if output.status.success() || measurement.masked => Ok(measurement),
        _ => Err(Error::Fixture(format!(
            "quip-perf __alloc-probe {scenario} exited with {}: {}{}",
            output.status,
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        ))),
    }
}

/// Runs `scenario` against a fresh copy of `fixture`: through a
/// [`DaemonProcess`] of its own on one, or for `load_context` on a copy no
/// daemon serves. Every probe starts from the fixture as built, so the
/// append of one scenario does not reach the next.
pub fn measure(
    quip_perf: &Path,
    fixture: &Fixture,
    scenario: Scenario,
) -> Result<Measurement, Error> {
    let target = &fixture.manifest.target;
    if !scenario.needs_daemon() {
        let dirs = RuntimeDirs::new("alloc");
        fixture.copy_state(&dirs.state)?;
        let paths = RuntimePaths::new(&dirs.state, &dirs.config)?;
        let options = ProbeOptions::new(paths, target.session_id, target.marker.clone());
        return run_probe(quip_perf, scenario, &options);
    }
    let daemon = DaemonProcess::start(quip_perf, fixture)?;
    let options = ProbeOptions::new(
        daemon.paths().clone(),
        target.session_id,
        target.marker.clone(),
    );
    let measurement = run_probe(quip_perf, scenario, &options)?;
    let status = daemon.stop()?;
    if !status.success() {
        return Err(Error::Fixture(format!(
            "quip-perf __daemon exited with {status} after {scenario}"
        )));
    }
    Ok(measurement)
}

/// Checks the probe's paths, outside live installations. When the scenario
/// needs a daemon, the state directory is a copy that a daemon the harness
/// started serves ([`Guard::check_served`]): `render_append` commits an
/// answer through that daemon. Otherwise it is a copy the harness prepared
/// that no daemon serves ([`Guard::check_copy`]), because the journal worker
/// writes recovery records into it.
pub fn check_paths(
    guard: &Guard,
    scenario: Scenario,
    state: &Path,
    config: &Path,
) -> Result<RuntimePaths, Error> {
    let state = if scenario.needs_daemon() {
        guard.check_served(state)?
    } else {
        guard.check_copy(state)?
    };
    let config: PathBuf = guard.check_directory(config)?;
    Ok(RuntimePaths::new(&state, &config)?)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;

    /// Counters that a test moves by hand.
    #[derive(Default)]
    struct Fake {
        allocated: Cell<usize>,
        max: Cell<usize>,
        total: Cell<usize>,
    }

    impl Fake {
        fn allocate(&self, bytes: usize) {
            self.allocated.set(self.allocated.get() + bytes);
            self.total.set(self.total.get() + bytes);
            self.max.set(self.max.get().max(self.allocated.get()));
        }

        fn free(&self, bytes: usize) {
            self.allocated.set(self.allocated.get() - bytes);
        }
    }

    impl Counters for Fake {
        fn allocated(&self) -> usize {
            self.allocated.get()
        }
        fn max_allocated(&self) -> usize {
            self.max.get()
        }
        fn total_allocated(&self) -> usize {
            self.total.get()
        }
    }

    #[test]
    fn a_window_that_raises_the_peak_reports_it() {
        let fake = Fake::default();
        fake.allocate(100);
        fake.free(60);
        let start = Reading::take(&fake);
        fake.allocate(300);
        fake.free(250);
        let window = Window {
            start,
            end: Reading::take(&fake),
        };
        assert_eq!(window.peak(), Some(340));
        assert_eq!(window.total(), 300);
        assert_eq!(window.retained(), 50);
        let measured = Measurement::new(Scenario::Attach, window, 1, Duration::from_millis(3));
        assert!(!measured.masked);
        assert_eq!((measured.peak, measured.total), (Some(340), 300));
        assert_eq!(measured.elapsed_us, 3_000);
    }

    #[test]
    fn a_window_below_the_setup_peak_is_masked() {
        let fake = Fake::default();
        // Setup peaks at 1,000 bytes and frees most of it.
        fake.allocate(1_000);
        fake.free(900);
        let start = Reading::take(&fake);
        // The window's own peak, 100 + 800, stays below it.
        fake.allocate(800);
        fake.free(800);
        let window = Window {
            start,
            end: Reading::take(&fake),
        };
        assert_eq!(window.peak(), None);
        assert_eq!(window.total(), 800);
        let measured = Measurement::new(Scenario::RenderResize, window, 1, Duration::ZERO);
        assert!(measured.masked);
        assert_eq!(measured.peak, None);
        // Exactly the setup peak is masked too: the window cannot be told
        // from setup.
        let start = Reading::take(&fake);
        fake.allocate(900);
        fake.free(900);
        let window = Window {
            start,
            end: Reading::take(&fake),
        };
        assert_eq!(window.peak(), None);
    }

    #[test]
    fn scaling_allows_one_mebibyte_and_refuses_masked_windows() {
        let measured = |peak: Option<u64>| Measurement {
            scenario: Scenario::Attach,
            window: Window::default(),
            peak,
            total: 0,
            masked: peak.is_none(),
            frames: 1,
            nodes: 100,
            node_bytes: 75_000,
            elapsed_us: 0,
        };
        let short = measured(Some(5_000_000));
        assert!(check_scaling(&short, &measured(Some(5_000_000 + SCALING_ALLOWANCE))).is_ok());
        assert!(check_scaling(&short, &measured(Some(4_000_000))).is_ok());
        let error =
            check_scaling(&short, &measured(Some(5_000_001 + SCALING_ALLOWANCE))).unwrap_err();
        assert!(error.contains("attach"), "{error}");
        assert!(check_scaling(&short, &measured(None)).is_err());
        assert!(check_scaling(&measured(None), &short).is_err());
        let other = Measurement {
            scenario: Scenario::RenderAppend,
            ..short.clone()
        };
        assert!(check_scaling(&short, &other).is_err());
    }

    #[test]
    fn scaling_refuses_a_client_that_received_more_history() {
        let short = Measurement {
            scenario: Scenario::Attach,
            window: Window::default(),
            peak: Some(5_000_000),
            total: 0,
            masked: false,
            frames: 1,
            nodes: 100,
            node_bytes: 75_000,
            elapsed_us: 0,
        };
        let long = |nodes: u64, node_bytes: u64| Measurement {
            nodes,
            node_bytes,
            ..short.clone()
        };
        assert!(check_scaling(&short, &long(100, 75_000 + HISTORY_ALLOWANCE)).is_ok());
        assert!(check_scaling(&short, &long(90, 60_000)).is_ok());
        // The same peak, but the whole history was read.
        let error = check_scaling(&short, &long(353, 669_222)).unwrap_err();
        assert!(error.contains("received 353 nodes"), "{error}");
        assert!(check_scaling(&short, &long(100, 75_001 + HISTORY_ALLOWANCE)).is_err());
        // An older record without the counts compares as zero.
        let old: Measurement = serde_json::from_value(serde_json::json!({
            "scenario": "attach",
            "window": Window::default(),
            "peak": 1,
            "total": 0,
            "masked": false,
            "frames": 1,
            "elapsed_us": 0,
        }))
        .unwrap();
        assert_eq!((old.nodes, old.node_bytes), (0, 0));
    }

    #[test]
    fn scenarios_round_trip_through_their_names() {
        for scenario in Scenario::ALL {
            assert_eq!(scenario.name().parse::<Scenario>().unwrap(), scenario);
            assert_eq!(
                serde_json::to_value(scenario).unwrap(),
                serde_json::json!(scenario.name())
            );
        }
        assert!("render".parse::<Scenario>().is_err());
        assert!(!Scenario::LoadContext.needs_daemon());
        assert!(Scenario::Attach.needs_daemon());
    }

    #[test]
    fn the_preview_stream_ends_with_16_kib_tails() {
        let stream = PreviewStream::new();
        let last = stream.update(PREVIEW_UPDATES);
        assert_eq!(last.text.len(), 16 * 1024);
        assert!(last.thinking.len() <= 16 * 1024 && !last.thinking.is_empty());
        // Each offset counts the bytes streamed before its tail: the
        // reasoning streamed for the first quarter of the updates.
        let quarter = PREVIEW_UPDATES / 4;
        let reasoning = last.thinking_offset as usize + last.thinking.len();
        assert!(last.text_offset > 0 && last.thinking_offset > 0);
        assert!(
            (quarter * PreviewStream::STEP - 3..=quarter * PreviewStream::STEP)
                .contains(&reasoning)
        );
        let first = stream.update(1);
        assert!(first.thinking.len() <= 64 && first.text.is_empty());
        assert_eq!((first.text_offset, first.thinking_offset), (0, 0));
        // Reasoning stops growing after the first quarter; text then grows.
        assert_eq!(
            stream.update(quarter).thinking,
            stream.update(quarter + 1).thinking
        );
        assert!(stream.update(quarter + 1).text.len() > stream.update(quarter).text.len());
        assert!(appended_answer().ends_with(APPEND_MARKER));
        assert!(appended_answer().len() < 16 * 1024);
    }
}
