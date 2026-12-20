//! `tui`: the terminal client's frames, through `quip_tui::bench`.
//!
//! Each case drives a [`HeadlessChat`], the client's own state and drawing
//! over ratatui's `TestBackend`, at 120x40 with no terminal and no daemon.
//! Its history is the newest page an attach reads (100 nodes) of the fixture
//! chat, with the display facts the daemon gives for its tool calls; every
//! profile shares that tail, so the cases are the same at both scales apart
//! from the draft of `editor/type_at_end_1mib`.

use super::{Case, Context, Throughput, timed};
use crate::{
    Error,
    synth::{Profile, SplitMix64, corpus},
};
use quip_store::Store;
use quip_tui::{TerminalMode, bench::HeadlessChat};
use quip_types::{
    Branch, BranchId, ContentBlock, ConversationNode, MAX_TOOL_SUMMARY_IDS, Message, NodeId,
    NodePayload, Role, Run, RunId, RunLease, RunState, Session, SessionId, ToolSummary, TurnPhase,
    TurnPreview,
};
use std::hint::black_box;

/// The terminal every case draws on.
pub(super) const SIZE: (u16, u16) = (120, 40);

/// The page an attach reads.
const PAGE: u32 = 100;

/// Windows of `frame/append_commit`, each one answer further on.
const COMMITS: usize = 64;

/// Previews of `frame/preview_stream`, cycled.
const PREVIEWS: usize = 256;

/// The size of each node of [`ChatWindow::saturated`]: above the client's
/// 16 KiB preview of a node.
const SATURATED_NODE_BYTES: usize = 17 * 1024;

/// A chat as an attach shows it: the session, its branch, the newest page
/// of history, oldest first, and the display facts of its tool calls.
#[derive(Clone)]
pub(super) struct ChatWindow {
    pub(super) session: Session,
    pub(super) branch: Branch,
    pub(super) nodes: Vec<ConversationNode>,
    pub(super) summaries: Vec<ToolSummary>,
}

impl ChatWindow {
    /// The fixture chat's window, read from a copy of its state.
    pub(super) fn load(context: &Context, name: &str) -> Result<Self, Error> {
        let fixture = context.fixture(Profile::Tail)?;
        let target = fixture.manifest.target.clone();
        let state = context.state(&fixture, name)?;
        let store = Store::open(state.join("journal.sqlite3"))?;
        let session = store.get_session(target.session_id)?;
        let branch = store.get_branch(target.branch_id)?;
        let mut nodes = store.read_branch(branch.id, None, PAGE)?;
        nodes.reverse();
        // What the client's worker asks the daemon for before it paints the
        // window.
        let mut calls = tool_calls(&nodes);
        calls.truncate(MAX_TOOL_SUMMARY_IDS);
        let (summaries, _) = store.tool_summaries(session.id, &calls)?;
        Ok(Self {
            session,
            branch,
            nodes,
            summaries,
        })
    }

    /// A client of [`SIZE`] in `layout` showing this window, one frame drawn.
    pub(super) fn chat(&self, layout: TerminalMode) -> HeadlessChat {
        let mut chat = HeadlessChat::with_layout(SIZE.0, SIZE.1, layout);
        chat.attach(
            self.session.clone(),
            self.branch.clone(),
            self.nodes.clone(),
            self.summaries.clone(),
        );
        chat.draw();
        chat
    }

    /// The same history in another chat: new IDs, the same content.
    fn copy(&self) -> Self {
        let (session_id, branch_id) = (SessionId::new(), BranchId::new());
        let mut parent = None;
        let nodes: Vec<_> = self
            .nodes
            .iter()
            .map(|node| {
                let node = ConversationNode {
                    step_ms: None,
                    id: NodeId::new(),
                    session_id,
                    branch_id,
                    parent,
                    ..node.clone()
                };
                parent = Some(node.id);
                node
            })
            .collect();
        Self {
            session: Session {
                id: session_id,
                root_id: session_id,
                active_branch: branch_id,
                ..self.session.clone()
            },
            branch: Branch {
                id: branch_id,
                session_id,
                head: parent,
                ..self.branch.clone()
            },
            nodes,
            summaries: self.summaries.clone(),
        }
    }

    /// The same chat's window at its limits: a page of [`PAGE`] nodes, each
    /// a prompt or an answer of [`SATURATED_NODE_BYTES`], so that every
    /// preview is cut at the client's 16 KiB and the rendered rows reach the
    /// client's cap of 4,096 at any width. The client shows one page at a
    /// time and follows the newest within the page's bounds, so it never
    /// holds more nodes than a page; the page's 1.7 MB stays under the
    /// daemon's 2 MiB page limit.
    pub(super) fn saturated(&self) -> Result<Self, Error> {
        let mut rng = SplitMix64::new(0x5a_7e_d0);
        let mut parent = self.nodes.first().and_then(|node| node.parent);
        let nodes = (0..PAGE as usize)
            .map(|index| {
                let message = if index % 2 == 0 {
                    let text = corpus::prompt(&mut rng, SATURATED_NODE_BYTES, Default::default());
                    Message::text(Role::User, text)
                } else {
                    let mut text = String::new();
                    while text.len() < SATURATED_NODE_BYTES {
                        text.push_str(&corpus::answer(&mut rng, 40));
                    }
                    Message::text(Role::Assistant, text)
                };
                let node = ConversationNode {
                    step_ms: None,
                    id: NodeId::new(),
                    session_id: self.session.id,
                    branch_id: self.branch.id,
                    parent,
                    payload: NodePayload::Message(message),
                    created_at: index as u64 + 1,
                };
                parent = Some(node.id);
                node
            })
            .collect::<Vec<_>>();
        let bytes = nodes
            .iter()
            .map(|node| serde_json::to_vec(node).map(|json| json.len()))
            .sum::<Result<usize, _>>()?;
        if bytes > quip_store::MAX_PAGE_BYTES {
            return Err(Error::Fixture(format!(
                "a saturated window of {bytes} bytes is more than a page can carry"
            )));
        }
        Ok(Self {
            session: self.session.clone(),
            branch: Branch {
                head: parent,
                ..self.branch.clone()
            },
            nodes,
            summaries: Vec::new(),
        })
    }

    /// The window after `answers` more answers are committed, with the
    /// display facts of the calls still in it.
    fn appended(
        &self,
        answers: &[String],
    ) -> Vec<(Branch, Vec<ConversationNode>, Vec<ToolSummary>)> {
        let mut nodes = self.nodes.clone();
        let mut branch = self.branch.clone();
        answers
            .iter()
            .map(|answer| {
                let node = ConversationNode {
                    step_ms: None,
                    id: NodeId::new(),
                    session_id: branch.session_id,
                    branch_id: branch.id,
                    parent: branch.head,
                    payload: NodePayload::Message(Message::text(Role::Assistant, answer)),
                    created_at: nodes.last().map_or(0, |node| node.created_at + 1),
                };
                branch.head = Some(node.id);
                branch.context_revision += 1;
                nodes.push(node);
                if nodes.len() > PAGE as usize {
                    nodes.remove(0);
                }
                let calls = tool_calls(&nodes);
                let summaries = self
                    .summaries
                    .iter()
                    .filter(|summary| calls.contains(&summary.call_id))
                    .cloned()
                    .collect();
                (branch.clone(), nodes.clone(), summaries)
            })
            .collect()
    }
}

/// The IDs of the tool calls that `nodes`' answers make, oldest first, as
/// the client's worker lists them to ask the daemon for their facts.
fn tool_calls(nodes: &[ConversationNode]) -> Vec<String> {
    let mut calls = Vec::new();
    for node in nodes {
        if let NodePayload::Message(message) = &node.payload
            && message.role == Role::Assistant
        {
            for block in &message.content {
                if let ContentBlock::ToolCall { call_id, .. } = block
                    && !call_id.is_empty()
                    && !calls.contains(call_id)
                {
                    calls.push(call_id.clone());
                }
            }
        }
    }
    calls
}

/// Types a character, then deletes it on the next iteration, so the draft
/// keeps its size, drawing a frame after each key.
fn type_and_delete(chat: &mut HeadlessChat, iterations: u64, typed: &mut bool) {
    for _ in 0..iterations {
        if !*typed {
            chat.type_text("x");
        } else {
            chat.backspace();
        }
        *typed = !*typed;
        chat.draw();
    }
}

pub(super) fn cases(context: &Context) -> Result<Vec<Case>, Error> {
    let window = ChatWindow::load(context, "tui")?;
    let nodes = window.nodes.len() as u64;
    let mut cases = Vec::new();

    // A key in an idle chat: the editor changes and a frame is drawn.
    let mut chat = window.chat(TerminalMode::Fullscreen);
    let mut typed = false;
    cases.push(Case::new(
        "frame/idle_key",
        Some(Throughput::Elements(1)),
        move |iterations| timed(1, || type_and_delete(&mut chat, iterations, &mut typed)),
    ));

    // A commit: the worker's new history window, one answer further on.
    let mut rng = SplitMix64::new(0xa9_9e_0d);
    let answers: Vec<_> = (0..COMMITS).map(|_| corpus::answer(&mut rng, 12)).collect();
    let windows = window.appended(&answers);
    let mut chat = window.chat(TerminalMode::Fullscreen);
    let mut next = 0;
    cases.push(Case::new(
        "frame/append_commit",
        Some(Throughput::Elements(1)),
        move |iterations| {
            timed(iterations, || {
                // Back to the first window once every `COMMITS` frames.
                let (branch, nodes, summaries) = windows[next % windows.len()].clone();
                next += 1;
                chat.history(branch, nodes, summaries);
                chat.draw();
            })
        },
    ));

    // A streamed answer: a preview and a frame for each.
    let mut chat = window.chat(TerminalMode::Fullscreen);
    let run = Run {
        id: RunId::new(),
        session_id: window.session.id,
        branch_id: window.branch.id,
        epoch: 1,
        state: RunState::Running,
        reason: None,
        pause_requested: false,
        pause_reason: None,
        final_response: None,
        attempt_started_at: None,
        model_retry: None,
    };
    let lease = RunLease {
        run_id: run.id,
        epoch: run.epoch,
    };
    chat.set_run(Some(run));
    chat.draw();
    let text = corpus::prose(&mut SplitMix64::new(0x9e_71_ee), PREVIEWS * 32);
    let texts: Vec<String> = (1..=PREVIEWS)
        .map(|preview| {
            let mut end = preview * 32;
            while !text.is_char_boundary(end) {
                end -= 1;
            }
            text[..end].to_owned()
        })
        .collect();
    let mut revision = 0;
    cases.push(Case::new(
        "frame/preview_stream",
        Some(Throughput::Elements(1)),
        move |iterations| {
            timed(iterations, || {
                let text = texts[revision as usize % texts.len()].clone();
                revision += 1;
                chat.preview(TurnPreview {
                    steerable: true,
                    settled_tools: None,
                    cache_apart: None,
                    lease,
                    stream_id: "quip-bench".into(),
                    revision,
                    phase: TurnPhase::Generating,
                    text,
                    thinking: String::new(),
                    tools: Vec::new(),
                    usage: Default::default(),
                    truncated: false,
                    notices: Vec::new(),
                    text_offset: 0,
                    thinking_offset: 0,
                    settings_keys: None,
                    summarized_bytes: None,
                    prefill: None,
                    wait: None,
                });
                chat.draw();
            })
        },
    ));

    // A resize between 120 and 100 columns, and the frame at the new width.
    let mut chat = window.chat(TerminalMode::Fullscreen);
    let mut narrow = false;
    cases.push(Case::new(
        "frame/resize",
        Some(Throughput::Elements(1)),
        move |iterations| {
            timed(iterations, || {
                narrow = !narrow;
                chat.resize(if narrow { 100 } else { SIZE.0 }, SIZE.1);
                chat.draw();
            })
        },
    ));

    // `/resume` of another chat: its whole window replaces this one's.
    let chats = [window.clone(), window.copy()];
    let mut chat = window.chat(TerminalMode::Fullscreen);
    let mut attached = 0;
    cases.push(Case::new(
        "attach_replace/100_nodes",
        Some(Throughput::Elements(nodes)),
        move |iterations| {
            timed(iterations, || {
                attached += 1;
                let next = &chats[attached % 2];
                chat.attach(
                    next.session.clone(),
                    next.branch.clone(),
                    next.nodes.clone(),
                    next.summaries.clone(),
                );
                chat.draw();
            })
        },
    ));

    // Typing at the end of a long draft.
    let draft_bytes = context.scale().pick(64 * 1024, 1024 * 1024);
    let draft = corpus::prose(&mut SplitMix64::new(0xed_17), draft_bytes);
    let mut chat = window.chat(TerminalMode::Fullscreen);
    chat.set_draft(&draft)
        .map_err(|error| Error::Fixture(format!("draft: {error}")))?;
    chat.draw();
    let mut typed = false;
    cases.push(Case::new(
        "editor/type_at_end_1mib",
        Some(Throughput::Elements(1)),
        move |iterations| timed(1, || type_and_delete(&mut chat, iterations, &mut typed)),
    ));

    // Regular mode's frame: the inline document built and compared with the
    // one drawn before.
    let mut chat = window.chat(TerminalMode::Regular);
    cases.push(Case::new(
        "inline_document/compare",
        Some(Throughput::Elements(1)),
        move |iterations| {
            timed(iterations, || {
                black_box(chat.inline_document());
            })
        },
    ));
    Ok(cases)
}
