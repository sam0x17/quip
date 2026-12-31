//! Agent tool rows and mail rows (design 3.10).
//!
//! Upstream has no agent tools and no mail, so these follow Claude Code's rows for
//! background agents: a spawn is a launch block that never changes, several
//! spawns share a launch tree, each other agent tool and each message gets
//! one row, and an opened row is a readable box or card, never raw JSON.
//!
//! Every row is drawn from the journal alone, the call's arguments and
//! result or the mail node, plus the names of the chat's parent and
//! children. None follows live agent state, so a row reads the same on
//! replay, after a restart and in regular-mode scrollback.

use super::{
    Entry, EntryKind, MAX_SCAN_BYTES, Rows, TRUNCATED,
    compact::{clip, cut, running},
    fragment, fragment_of,
    group::{CallView, ToolKind},
    sanitize,
};
use crate::row_source::RowSource;
use quip_types::{
    AgentFileAccess, AgentInterruptMode, AgentMailOrigin, AgentPermissions, AgentState,
    ContentBlock, ConversationNode, JobId, MailEnvelope, MailEvent, MailId, MailKind, NodePayload,
    Role, SessionId, TimestampMs,
};
use ratatui::{
    style::{Modifier, Style},
    text::{Line, Span},
};
use serde_json::Value;
use std::collections::{HashMap, HashSet};
use std::time::Duration;

/// The names of the chat's parent and child agents, by session ID. The
/// terminal client asks the daemon for them with the history that shows
/// them (design 3.10); the root chat is `main`.
pub(crate) type AgentNames = HashMap<SessionId, String>;

/// The longest objective, body or summary an agent call keeps.
const TEXT_LIMIT: usize = 8 * 1024;
/// The longest name a row shows.
const NAME_LIMIT: usize = 64;
/// The widest name column of a launch tree.
const TREE_NAME_COLUMNS: usize = 16;
/// The columns a branch's objective is cut to before its route badge is
/// dropped.
const MIN_OBJECTIVE: usize = 8;
/// The lines a question's body shows under its row: the failure cap.
const QUESTION_LINES: usize = 10;
/// The largest result a receipt is read from.
const RECEIPT_LIMIT: usize = 64 * 1024;
/// The most children, checks, changed paths or unresolved items a receipt
/// reads; it counts the rest.
const LIST_LIMIT: usize = 32;
/// The longest objective a listed child keeps.
const LISTED_OBJECTIVE: usize = 200;
/// The most messages one `agent_mail_read` call names, as the daemon
/// accepts them.
const MAIL_READ_LIMIT: usize = 16;
/// Line 2 of a spawn and the launch tree name this until the agents panel
/// gives `↓` a meaning (batch TA2).
const MANAGE: &str = "/agents to manage";

/// What an agent tool's arguments say, read once when the call enters the
/// window, from the arguments themselves rather than their bounded preview.
#[derive(Clone, Debug, PartialEq)]
pub(super) enum AgentCall {
    Spawn {
        name: Option<String>,
        objective: String,
        model: Option<String>,
        workspace: Option<String>,
        permissions: Option<AgentPermissions>,
    },
    Send {
        recipient: Option<SessionId>,
        kind: Option<MailKind>,
        body: String,
        reply_to: Option<MailId>,
    },
    WaitChild(Option<SessionId>),
    WaitAnswer(Option<MailId>),
    WaitTimer(String),
    Interrupt(Option<SessionId>, AgentInterruptMode),
    FollowUp {
        agent: Option<SessionId>,
        objective: String,
    },
    List,
    Result(Option<SessionId>),
    History(Option<SessionId>),
    /// `agent_mail_read`: the messages it names.
    MailRead(Vec<MailId>),
    /// child-models' `propose_plan` (CM6).
    Plan {
        summary: String,
        steps: Vec<String>,
        children: Vec<PlanChild>,
    },
}

/// One entry of a plan's sub-agents.
#[derive(Clone, Debug, PartialEq)]
pub(super) struct PlanChild {
    model: String,
    effort: Option<String>,
    context: Option<String>,
    count: u64,
    purpose: String,
}

impl AgentCall {
    /// The facts of an agent tool's call, or `None` for any other tool.
    pub(super) fn parse(name: &str, args: &Value) -> Option<Self> {
        let text = |key: &str| args.get(key).and_then(Value::as_str);
        let id = |key: &str| text(key).and_then(|value| value.parse::<SessionId>().ok());
        let mail = |key: &str| text(key).and_then(|value| value.parse::<MailId>().ok());
        let short_text = |key: &str| {
            text(key)
                .map(|value| fragment_of(value, NAME_LIMIT))
                .filter(|value| !value.trim().is_empty())
        };
        Some(match name {
            "agent_spawn" => Self::Spawn {
                name: short_text("name"),
                objective: bounded(text("objective").unwrap_or_default()),
                model: short_text("model"),
                workspace: short_text("workspace"),
                permissions: args
                    .get("permissions")
                    .and_then(|value| serde_json::from_value(value.clone()).ok()),
            },
            "agent_send" => Self::Send {
                recipient: id("recipient"),
                kind: args
                    .get("kind")
                    .and_then(|value| serde_json::from_value(value.clone()).ok()),
                body: bounded(text("body").unwrap_or_default()),
                reply_to: mail("reply_to"),
            },
            "agent_wait" if text("kind") == Some("answer") => {
                Self::WaitAnswer(mail("correlation_id"))
            }
            "agent_wait" if text("kind") == Some("timer") => {
                let duration = args
                    .get("timeout_seconds")
                    .and_then(Value::as_u64)
                    .and_then(|seconds| running(Duration::from_secs(seconds)));
                Self::WaitTimer(match duration {
                    Some(time) => format!("timer for {time}"),
                    None => "timer".into(),
                })
            }
            "agent_wait" => Self::WaitChild(id("agent_id")),
            "agent_interrupt" => Self::Interrupt(
                id("agent_id"),
                match args.get("mode") {
                    Some(value) => serde_json::from_value(value.clone()).ok()?,
                    None => AgentInterruptMode::Pause,
                },
            ),
            "agent_follow_up" => Self::FollowUp {
                agent: id("agent_id"),
                objective: bounded(
                    text("objective")
                        .or_else(|| text("question"))
                        .unwrap_or_default(),
                ),
            },
            "agent_list" => Self::List,
            "agent_result" => Self::Result(id("agent_id")),
            "read_history" if args.get("agent_id").is_some() => Self::History(id("agent_id")),
            "agent_mail_read" => Self::MailRead(
                args.get("mail")
                    .and_then(Value::as_array)
                    .map(Vec::as_slice)
                    .unwrap_or_default()
                    .iter()
                    .take(MAIL_READ_LIMIT)
                    .filter_map(Value::as_str)
                    .filter_map(|id| id.parse().ok())
                    .collect(),
            ),
            "propose_plan" => {
                let list = |key: &str| {
                    args.get(key)
                        .and_then(Value::as_array)
                        .map(Vec::as_slice)
                        .unwrap_or_default()
                };
                Self::Plan {
                    summary: bounded(text("summary").unwrap_or_default()),
                    steps: list("steps")
                        .iter()
                        .take(20)
                        .filter_map(Value::as_str)
                        .map(|step| fragment_of(step, 300))
                        .collect(),
                    children: list("children")
                        .iter()
                        .take(8)
                        .map(|child| {
                            let text = |key: &str| {
                                child
                                    .get(key)
                                    .and_then(Value::as_str)
                                    .map(|value| fragment_of(value, 160))
                                    .filter(|value| !value.is_empty())
                            };
                            PlanChild {
                                model: text("model").unwrap_or_else(|| "a model".into()),
                                effort: text("effort"),
                                context: text("context"),
                                count: child.get("count").and_then(Value::as_u64).unwrap_or(1),
                                purpose: child
                                    .get("purpose")
                                    .and_then(Value::as_str)
                                    .map(|value| fragment_of(value, 200))
                                    .unwrap_or_default(),
                            }
                        })
                        .collect(),
                }
            }
            _ => return None,
        })
    }

    /// The bytes it holds, which count toward the window's limit.
    pub(super) fn bytes(&self) -> usize {
        let text = |value: &Option<String>| value.as_ref().map_or(0, String::len);
        match self {
            Self::Spawn {
                name,
                objective,
                model,
                workspace,
                ..
            } => text(name) + objective.len() + text(model) + text(workspace) + 16,
            Self::Send { body, .. } => body.len() + 64,
            Self::WaitTimer(label) => label.len(),
            Self::FollowUp { objective, .. } => objective.len() + 32,
            Self::MailRead(mail) => 16 * mail.len() + 16,
            Self::Plan {
                summary,
                steps,
                children,
            } => {
                summary.len()
                    + steps.iter().map(String::len).sum::<usize>()
                    + children
                        .iter()
                        .map(|child| {
                            child.model.len()
                                + text(&child.effort)
                                + text(&child.context)
                                + child.purpose.len()
                                + 8
                        })
                        .sum::<usize>()
            }
            Self::WaitChild(_)
            | Self::WaitAnswer(_)
            | Self::Interrupt(_, _)
            | Self::List
            | Self::Result(_)
            | Self::History(_) => 16,
        }
    }
}

/// Terminal-safe text of at most `TEXT_LIMIT` bytes, marked when cut.
fn bounded(text: &str) -> String {
    let mut scan = MAX_SCAN_BYTES;
    let (mut text, cut) = sanitize(text, TEXT_LIMIT, &mut scan);
    if cut {
        text.push_str(TRUNCATED);
    }
    text
}

/// What an agent tool's result recorded, read once when the result enters
/// the window. Results carry no tool name, so this is read from the shape
/// of the JSON the coordinated tools return, and used only for the calls of
/// agent tools.
#[derive(Clone, Debug, PartialEq)]
pub(super) enum Receipt {
    /// The agent a spawn or interrupt left behind.
    Agent {
        id: Option<SessionId>,
        context: Option<quip_types::ContextGrant>,
        model: Option<String>,
        state: Option<AgentState>,
        workspace: Option<String>,
        permissions: Option<AgentPermissions>,
    },
    /// The message a send or follow-up delivered, and the sentence on what
    /// its delivery decided when it says more than `Sent.`, such as a hold.
    Mail {
        id: MailId,
        delivery: Option<String>,
    },
    /// A wait: whether the turn ended to wait.
    Wait(bool),
    /// The direct children `agent_list` returned.
    List(Kept<Listed>),
    /// What `agent_result` read.
    Result {
        state: Option<AgentState>,
        reason: Option<String>,
        result: Option<Box<Outcome>>,
    },
}

/// The first items of a list a receipt keeps, and how many it left out.
#[derive(Clone, Debug, PartialEq)]
pub(super) struct Kept<T> {
    items: Vec<T>,
    more: usize,
}

impl<T> Kept<T> {
    /// The first `LIST_LIMIT` of `values` that `item` reads, or `None` when
    /// one of those cannot be read.
    fn read(values: &[Value], item: impl Fn(&Value) -> Option<T>) -> Option<Self> {
        let items = values
            .iter()
            .take(LIST_LIMIT)
            .map(item)
            .collect::<Option<Vec<_>>>()?;
        Some(Self {
            more: values.len() - items.len(),
            items,
        })
    }

    /// The first `LIST_LIMIT` of the `values` that `item` reads, skipping
    /// the rest.
    fn readable(values: &[Value], item: impl Fn(&Value) -> Option<T>) -> Self {
        let mut read = values.iter().filter_map(item);
        let items = read.by_ref().take(LIST_LIMIT).collect();
        Self {
            items,
            more: read.count(),
        }
    }

    /// Keep the first items whose `size` fits in `budget`, which they use
    /// up, counting the rest.
    fn fit(&mut self, budget: &mut usize, size: impl Fn(&T) -> usize) {
        let mut kept = 0;
        for item in &self.items {
            let Some(left) = budget.checked_sub(size(item)) else {
                break;
            };
            *budget = left;
            kept += 1;
        }
        self.more += self.items.len() - kept;
        self.items.truncate(kept);
    }

    fn bytes(&self, size: impl Fn(&T) -> usize) -> usize {
        self.items.iter().map(size).sum()
    }
}

/// One child in an `agent_list` result.
#[derive(Clone, Debug, PartialEq)]
pub(super) struct Listed {
    id: SessionId,
    state: Option<AgentState>,
    objective: String,
}

impl Listed {
    fn bytes(&self) -> usize {
        self.objective.len() + 48
    }
}

/// A finished agent's recorded result.
#[derive(Clone, Debug, PartialEq)]
pub(super) struct Outcome {
    summary: String,
    commit: Option<String>,
    checks: Kept<(String, Option<i64>)>,
    changed: Kept<String>,
    unresolved: Kept<String>,
}

impl Outcome {
    fn bytes(&self) -> usize {
        self.summary.len()
            + self.commit.as_ref().map_or(0, String::len)
            + self.checks.bytes(check_bytes)
            + self.changed.bytes(String::len)
            + self.unresolved.bytes(String::len)
    }

    /// Cut to at most `budget` bytes. Checks, unresolved items and changed
    /// paths come first, in that order, within half of it; the summary
    /// keeps its start in what is left.
    fn fit(&mut self, budget: usize) {
        let commit = self.commit.as_ref().map_or(0, String::len);
        let mut lists = budget.saturating_sub(commit) / 2;
        let before = lists;
        self.checks.fit(&mut lists, check_bytes);
        self.unresolved.fit(&mut lists, String::len);
        self.changed.fit(&mut lists, String::len);
        let room = budget.saturating_sub(commit + before - lists);
        if self.summary.len() > room {
            let mut end = room.saturating_sub(TRUNCATED.len());
            while !self.summary.is_char_boundary(end) {
                end -= 1;
            }
            self.summary.truncate(end);
            self.summary.push_str(TRUNCATED);
        }
    }
}

fn check_bytes(check: &(String, Option<i64>)) -> usize {
    check.0.len() + 8
}

impl Receipt {
    /// The receipt in a tool result's text, if it is one.
    pub(super) fn parse(blocks: &[ContentBlock]) -> Option<Self> {
        let Some(ContentBlock::Text { text, .. }) = blocks.first() else {
            return None;
        };
        if text.len() > RECEIPT_LIMIT {
            return None;
        }
        // A send's result starts with a sentence on what its delivery
        // decided, on a line of its own above the JSON.
        let (delivery, json) = match text.split_once('\n') {
            Some((sentence, json)) if !text.starts_with(['{', '[']) => (Some(sentence), json),
            _ => (None, text.as_str()),
        };
        if !json.starts_with(['{', '[']) {
            return None;
        }
        let value: Value = serde_json::from_str(json).ok()?;
        let delivery = delivery
            .map(str::trim)
            .filter(|sentence| *sentence != "Sent.")
            .map(|sentence| clipped(sentence, 512));
        fn id<T: std::str::FromStr>(value: &Value) -> Option<T> {
            value.as_str().and_then(|text| text.parse().ok())
        }
        let state = |value: &Value| serde_json::from_value(value.clone()).ok();
        let line = |value: &Value| value.as_str().map(|text| fragment_of(text, 1024));
        match &value {
            Value::Object(object) if object.contains_key("command_id") => {
                let result = object.get("result")?;
                let data = result.get("data")?;
                match result.get("kind")?.as_str()? {
                    "agent" => Some(Self::Agent {
                        id: data.get("id").and_then(id),
                        context: data
                            .get("context")
                            .and_then(|value| serde_json::from_value(value.clone()).ok()),
                        model: data
                            .get("model")
                            .and_then(Value::as_str)
                            .map(|model| fragment_of(model, NAME_LIMIT)),
                        state: data.get("state").and_then(state),
                        workspace: data.get("workspace").and_then(workspace),
                        permissions: data
                            .get("permissions")
                            .and_then(|value| serde_json::from_value(value.clone()).ok()),
                    }),
                    "mail" => Some(Self::Mail {
                        id: id(data.get("context")?.get("id")?)?,
                        delivery,
                    }),
                    _ => None,
                }
            }
            Value::Object(object) => Some(Self::Wait(object.get("waiting")?.as_bool()?)),
            Value::Array(items) => match items.as_slice() {
                [context, sequence] if sequence.is_u64() => {
                    context.get("correlation_id")?;
                    Some(Self::Mail {
                        id: id(context.get("id")?)?,
                        delivery,
                    })
                }
                [agent, agent_state, reason, result] if id::<SessionId>(agent).is_some() => {
                    Some(Self::Result {
                        state: state(agent_state),
                        reason: line(reason),
                        result: result.as_object().map(|_| Box::new(outcome(result))),
                    })
                }
                children => Kept::read(children, |child| {
                    Some(Listed {
                        id: id(child.get("id")?)?,
                        state: child.get("state").and_then(state),
                        objective: clipped(
                            &first_line(child.get("objective")?.as_str()?),
                            LISTED_OBJECTIVE,
                        ),
                    })
                })
                .map(Self::List),
            },
            _ => None,
        }
    }

    /// The bytes it holds, which count toward the window's limit.
    pub(super) fn bytes(&self) -> usize {
        match self {
            Self::Agent {
                model, workspace, ..
            } => {
                16 + model.as_ref().map_or(0, String::len)
                    + workspace.as_ref().map_or(0, String::len)
            }
            Self::Mail { delivery, .. } => 16 + delivery.as_ref().map_or(0, String::len),
            Self::Wait(_) => 16,
            Self::List(children) => children.bytes(Listed::bytes),
            Self::Result { reason, result, .. } => {
                reason.as_ref().map_or(0, String::len)
                    + result.as_ref().map_or(0, |result| result.bytes())
            }
        }
    }

    /// Cut the receipt to at most `budget` bytes of [`Receipt::bytes`]
    /// instead of dropping it: a list keeps its first children, and a
    /// result its checks, unresolved items and changed paths before the
    /// start of its summary. What was left out is counted.
    pub(super) fn fit(&mut self, budget: usize) {
        match self {
            Self::List(children) => {
                let mut budget = budget;
                children.fit(&mut budget, Listed::bytes);
            }
            Self::Result { reason, result, .. } => {
                let reason = reason.as_ref().map_or(0, String::len);
                if let Some(result) = result {
                    result.fit(budget.saturating_sub(reason));
                }
            }
            // A model, a workspace and IDs, each bounded when read.
            Self::Agent { .. } | Self::Mail { .. } | Self::Wait(_) => {}
        }
    }
}

/// Terminal-safe text on one row of at most `limit` bytes, ending with `…`
/// when cut.
fn clipped(text: &str, limit: usize) -> String {
    let mut scan = limit.saturating_mul(4).max(1024);
    let (mut text, cut) = sanitize(text, limit, &mut scan);
    if cut {
        text.push('…');
    }
    text.replace('\n', " ")
}

fn workspace(value: &Value) -> Option<String> {
    Some(match value.get("kind")?.as_str()? {
        "worktree" => match value.get("branch").and_then(Value::as_str) {
            Some(branch) => format!("worktree on {}", fragment(branch)),
            None => "worktree".into(),
        },
        kind => fragment(kind),
    })
}

fn outcome(value: &Value) -> Outcome {
    let values = |key: &str| {
        value
            .get(key)
            .and_then(Value::as_array)
            .map(Vec::as_slice)
            .unwrap_or_default()
    };
    let text = |value: &Value| value.as_str().map(|text| fragment_of(text, 512));
    Outcome {
        summary: bounded(
            value
                .get("summary")
                .and_then(Value::as_str)
                .unwrap_or_default(),
        ),
        commit: value
            .get("commit")
            .and_then(Value::as_str)
            .map(|commit| fragment_of(commit, 64)),
        checks: Kept::readable(values("checks"), |check| {
            Some((
                fragment_of(check.get("command")?.as_str()?, 512),
                check.get("exit_code").and_then(Value::as_i64),
            ))
        }),
        changed: Kept::readable(values("changed_paths"), text),
        unresolved: Kept::readable(values("unresolved"), text),
    }
}

/// Identify a reading by its saved event and origin, never its display text.
pub(super) fn monitor_job(item: &quip_types::AgentInboxItem) -> Option<JobId> {
    let mail = &item.item.mail;
    let context = item.context.as_ref()?;
    if mail.kind == MailKind::Status
        && mail.from == mail.to
        && context.origin == AgentMailOrigin::System
        && let Some(MailEvent::Monitor { job, .. }) = &context.event
    {
        Some(*job)
    } else {
        None
    }
}

/// One saved message, including observations awaiting delivery to the model.
#[derive(Clone, Debug, PartialEq)]
pub(super) struct MailView {
    id: MailId,
    from: SessionId,
    /// The sender's name as the node's envelope recorded it at delivery,
    /// which never changes. Older nodes have none.
    from_name: Option<String>,
    /// A chat's note to itself, such as the copy of what the user sent as
    /// it, which names no sender.
    note: bool,
    /// The observed job and its reading's acceptance time, when recorded.
    monitor: Option<(JobId, Option<TimestampMs>)>,
    kind: MailKind,
    origin: Option<AgentMailOrigin>,
    /// For mail from outside Quip: whether its sender expects a reply, and
    /// the sender's id for the message. `from_name` holds its label.
    external: Option<(bool, String)>,
    /// It was sent from a one-turn answer run.
    sent_from: bool,
    /// Terminal-safe, and bounded with the node's other messages.
    body: String,
}

impl MailView {
    /// A reading has its own allowance for 2 KiB of output, a 120-byte
    /// label, framing and a truncation marker. Use the same bounds before
    /// and after delivery, including for imported records.
    fn monitor_body(body: &str) -> String {
        const LIMIT: usize = 2 * 1024 + 256;
        let mut scan = LIMIT;
        let (mut body, cut) = sanitize(body, LIMIT - TRUNCATED.len(), &mut scan);
        if cut {
            body.push_str(TRUNCATED);
        }
        body
    }

    pub(super) fn monitor_reading(&self) -> Option<(JobId, MailId)> {
        self.monitor.map(|(job, _)| (job, self.id))
    }

    pub(super) fn monitor_id(&self) -> Option<MailId> {
        self.monitor.map(|_| self.id)
    }

    /// A saved mailbox observation waiting to enter the transcript. Keep
    /// command output literal and use only the daemon's typed metadata.
    pub(super) fn pending_monitor(
        session: SessionId,
        reading: &quip_types::MonitorReading,
    ) -> Self {
        Self {
            id: reading.id,
            from: session,
            from_name: None,
            note: true,
            monitor: Some((reading.job, Some(reading.accepted_at))),
            kind: MailKind::Status,
            origin: Some(AgentMailOrigin::System),
            external: None,
            sent_from: false,
            body: Self::monitor_body(&reading.body),
        }
    }

    /// The agent the message names: its sender. A name the envelope
    /// recorded does not change with the name map.
    pub(super) fn from(&self) -> Option<SessionId> {
        (self.from_name.is_none() && !self.note).then_some(self.from)
    }

    /// The sender's name: the one recorded at delivery, else the name map's,
    /// else its short ID.
    fn sender(&self, names: &AgentNames) -> String {
        match &self.from_name {
            Some(name) => name.clone(),
            None => name(names, Some(self.from)),
        }
    }

    /// The first `limit` messages of a mail node and the bytes they hold.
    /// Ordinary mail shares `remaining` bytes. Each typed monitor reading
    /// is bounded independently so that even a full batch keeps every row.
    /// Both count against the transcript window.
    pub(super) fn of(
        items: &[quip_types::AgentInboxItem],
        envelope: Option<&MailEnvelope>,
        mut remaining: usize,
        limit: usize,
    ) -> (Vec<Self>, usize) {
        let mut scan = MAX_SCAN_BYTES;
        let mut views: Vec<Self> = Vec::new();
        let mut bytes = 0;
        let mut dropped = false;
        for item in items.iter().take(limit) {
            let mail = &item.item.mail;
            let monitor = monitor_job(item);
            let body = if monitor.is_some() {
                Self::monitor_body(&mail.body)
            } else {
                if remaining < 64 + TRUNCATED.len() || scan == 0 {
                    dropped = true;
                    continue;
                }
                let (mut body, cut) =
                    sanitize(&mail.body, remaining - 64 - TRUNCATED.len(), &mut scan);
                if cut {
                    body.push_str(TRUNCATED);
                }
                body
            };
            let origin = item.context.as_ref().map(|context| context.origin);
            let sender = item
                .context
                .as_ref()
                .filter(|_| origin == Some(AgentMailOrigin::External))
                .and_then(|context| context.external.as_ref());
            // Mail from outside Quip is named by its sender's label, and
            // is never the chat's note to itself.
            let from_name = match sender {
                Some(sender) => Some(fragment_of(
                    &quip_types::external_label_for_display(&sender.label),
                    NAME_LIMIT,
                )),
                None if origin == Some(AgentMailOrigin::External) => {
                    Some("external sender".to_owned())
                }
                None => envelope
                    .and_then(|envelope| {
                        envelope.parties.iter().find(|party| party.id == mail.from)
                    })
                    .map(|party| fragment_of(&party.name, NAME_LIMIT)),
            };
            let size = body.len() + 64 + from_name.as_ref().map_or(0, String::len);
            if monitor.is_none() {
                remaining = remaining.saturating_sub(size);
            }
            bytes += size;
            views.push(Self {
                id: mail.id,
                from: mail.from,
                from_name,
                note: mail.from == mail.to && origin != Some(AgentMailOrigin::External),
                monitor: monitor.map(|job| {
                    let accepted = envelope.and_then(|envelope| {
                        envelope
                            .accepted
                            .iter()
                            .take(limit)
                            .find(|time| time.mail == mail.id)
                    });
                    (job, accepted.map(|time| time.at))
                }),
                kind: mail.kind,
                origin,
                external: (origin == Some(AgentMailOrigin::External)).then(|| {
                    sender.map_or((false, String::new()), |sender| {
                        (sender.expects_reply, sender.message_id.to_string())
                    })
                }),
                sent_from: item
                    .context
                    .as_ref()
                    .is_some_and(|context| context.sent_from.is_some()),
                body,
            });
        }
        let omitted = if items.len() > limit {
            views.last_mut()
        } else if dropped {
            views.iter_mut().rev().find(|view| view.monitor.is_none())
        } else {
            None
        };
        if let Some(last) = omitted
            && !last.body.ends_with(TRUNCATED)
        {
            last.body.push_str(TRUNCATED);
            bytes += TRUNCATED.len();
        }
        (views, bytes)
    }
}

/// The last eight characters of an ID, which differ between IDs made in the
/// same minute; agent-comms' `/agents` takes the same eight.
pub(super) fn short(id: impl std::fmt::Display) -> String {
    let id = id.to_string();
    let skip = id.chars().count().saturating_sub(8);
    id.chars().skip(skip).collect()
}

/// An agent's name, or its short ID when the client does not know it.
fn name(names: &AgentNames, id: Option<SessionId>) -> String {
    match id {
        Some(id) => names
            .get(&id)
            .filter(|name| !name.trim().is_empty())
            .cloned()
            .unwrap_or_else(|| format!("agent {}", short(id))),
        None => "an agent".into(),
    }
}

/// The first non-blank line of `text`, on one row.
fn first_line(text: &str) -> String {
    text.lines()
        .map(str::trim)
        .find(|line| !line.is_empty())
        .map(|line| fragment_of(line, 1024))
        .unwrap_or_default()
}

fn state_words(state: Option<AgentState>) -> &'static str {
    state.map_or("in an unknown state", crate::agents::state_label)
}

/// `Tester is running`, `Tester failed` or `Tester was cancelled`.
fn state_sentence(who: &str, state: Option<AgentState>) -> String {
    match state {
        Some(AgentState::Failed) => format!("{who} failed"),
        Some(AgentState::Cancelled) => format!("{who} was cancelled"),
        state => format!("{who} is {}", state_words(state)),
    }
}

fn permission_words(permissions: AgentPermissions) -> String {
    let mut words = vec![match permissions.files {
        AgentFileAccess::None => "no files",
        AgentFileAccess::Read => "read files",
        AgentFileAccess::ReadWrite => "read and write files",
    }];
    if permissions.shell {
        words.push("shell");
    }
    if permissions.browser {
        words.push("browser");
    }
    if permissions.spawn {
        words.push("start agents");
    }
    words.join(", ")
}

/// Names for the agents `nodes` refer to that the nodes themselves give: a
/// spawn's explicit `name` and the ID its result recorded. The rest are what the
/// client must ask the daemon for: every agent a call, an `agent_list`
/// result or a message refers to, up to 256. The latest child wait gets
/// a slot here and priority when the worker runs out of lookups.
pub(crate) fn names_in(
    nodes: &[ConversationNode],
) -> (AgentNames, Vec<SessionId>, Option<SessionId>) {
    const LIMIT: usize = 256;
    let mut spawns = HashMap::new();
    let mut lists: HashSet<&str> = HashSet::new();
    let mut known = AgentNames::new();
    let mut waited_for = None;
    let mut referred = Vec::new();
    let mut seen = HashSet::new();
    let mut refer = |id: Option<SessionId>| {
        if let Some(id) = id
            && seen.len() < LIMIT
            && seen.insert(id)
        {
            referred.push(id);
        }
    };
    for node in nodes {
        match &node.payload {
            NodePayload::Message(message) if message.role == Role::Assistant => {
                for block in &message.content {
                    let ContentBlock::ToolCall {
                        call_id,
                        name,
                        arguments,
                        ..
                    } = block
                    else {
                        continue;
                    };
                    match AgentCall::parse(name, arguments) {
                        Some(AgentCall::Spawn { name, .. }) => {
                            spawns.insert(call_id.as_str(), name);
                        }
                        Some(AgentCall::List) => {
                            lists.insert(call_id);
                        }
                        Some(AgentCall::WaitChild(Some(id))) => {
                            waited_for = Some(id);
                            refer(Some(id));
                        }
                        Some(
                            AgentCall::Send { recipient: id, .. }
                            | AgentCall::Interrupt(id, _)
                            | AgentCall::FollowUp { agent: id, .. }
                            | AgentCall::Result(id)
                            | AgentCall::History(id),
                        ) => refer(id),
                        _ => {}
                    }
                }
            }
            NodePayload::Message(message) if message.role == Role::Tool => {
                let Some(call_id) = message.tool_call_id.as_deref() else {
                    continue;
                };
                if let Some(name) = spawns.get(call_id)
                    && let Some(Receipt::Agent { id: Some(id), .. }) =
                        Receipt::parse(&message.content)
                {
                    if let Some(name) = name {
                        known.insert(id, name.clone());
                    } else {
                        // The daemon assigned the name on the child session.
                        refer(Some(id));
                    }
                } else if lists.contains(call_id)
                    && let Some(Receipt::List(children)) = Receipt::parse(&message.content)
                {
                    for child in children.items {
                        refer(Some(child.id));
                    }
                }
            }
            NodePayload::AgentMail {
                items, envelope, ..
            } => {
                for item in items {
                    let mail = &item.item.mail;
                    // A name the envelope recorded at delivery needs no
                    // lookup, and a chat's note to itself names no sender.
                    let recorded = envelope.as_deref().is_some_and(|envelope| {
                        envelope.parties.iter().any(|party| party.id == mail.from)
                    });
                    if !recorded && mail.from != mail.to {
                        refer(Some(mail.from));
                    }
                }
            }
            _ => {}
        }
    }
    referred.retain(|id| !known.contains_key(id));
    let waited_for = waited_for.filter(|id| !known.contains_key(id));
    if let Some(id) = waited_for
        && !seen.contains(&id)
    {
        referred.truncate(LIMIT - 1);
        referred.push(id);
    }
    (known, referred, waited_for)
}

/// A row's parts, fitted to the columns it has: the lead is kept, the tail
/// is cut with `…`, `after` follows the tail, and the optional parts after
/// it are dropped in order: before the tail is cut, or, with `tail_min`,
/// once the tail is cut to that many columns.
#[derive(Default)]
struct Fit {
    lead: Vec<Span<'static>>,
    tail: Option<Span<'static>>,
    after: Vec<Span<'static>>,
    optional: Vec<Vec<Span<'static>>>,
    tail_min: Option<usize>,
}

impl Fit {
    fn push(mut self, rows: &mut Rows, width: u16) {
        let pad = width >= 4;
        let columns = usize::from(width.max(1)) - if pad { 2 } else { 0 };
        let width_of = |spans: &[Span<'_>]| spans.iter().map(Span::width).sum::<usize>();
        let tail = self.tail.as_ref().map_or(0, Span::width);
        let kept = self.tail_min.map_or(tail, |min| tail.min(min));
        let fixed = width_of(&self.lead) + width_of(&self.after);
        let mut optional: usize = self.optional.iter().map(|part| width_of(part)).sum();
        while fixed + optional + kept > columns && !self.optional.is_empty() {
            optional -= width_of(&self.optional.remove(0));
        }
        let room = columns.saturating_sub(fixed + optional);
        if let Some(tail) = self.tail.as_mut()
            && tail.width() > room
        {
            tail.content = cut(&tail.content, room).into();
        }
        let mut spans = self.lead;
        spans.extend(self.tail.filter(|tail| !tail.content.is_empty()));
        spans.extend(self.after);
        spans.extend(self.optional.into_iter().flatten());
        let mut spans = clip(spans, columns);
        if pad {
            spans.insert(0, Span::raw(" "));
        }
        rows.push_with(Line::from(spans), RowSource::from(u16::from(pad)));
    }
}

/// The styles of agent and mail rows: the `⏺` and `⎿` marks dim, the words
/// in the tool output role, and names and counts bold.
#[derive(Clone, Copy)]
struct Styles {
    mark: Style,
    text: Style,
    bold: Style,
}

impl Styles {
    fn of(rows: &Rows) -> Self {
        let text = rows.theme.tool_output;
        Self {
            mark: crate::palette::role("dim"),
            text,
            bold: text.add_modifier(Modifier::BOLD),
        }
    }

    fn mark(self) -> Span<'static> {
        Span::styled("⏺ ", self.mark)
    }

    fn text(self, text: impl Into<String>) -> Span<'static> {
        Span::styled(text.into(), self.text)
    }

    fn bold(self, text: impl Into<String>) -> Span<'static> {
        Span::styled(text.into(), self.bold)
    }

    fn timing(self, call: &CallView<'_>) -> Vec<Vec<Span<'static>>> {
        call.duration()
            .into_iter()
            .map(|time| vec![self.text(format!(" · {time}"))])
            .collect()
    }
}

/// The rows of settled agent calls that share one piece: one spawn's launch
/// block, several spawns' launch tree, or another agent tool's row.
pub(super) fn rows(rows: &mut Rows, width: u16, calls: &[CallView<'_>]) {
    match calls {
        [call] if call.kind() == ToolKind::Spawn => spawn_block(rows, width, call),
        [call] => single(rows, width, call),
        calls => launch_tree(rows, width, calls),
    }
}

/// `⏺ Reviewer(objective)` and `⎿  Started in the background · /agents to
/// manage`, with the child's model between them when it is not the
/// spawner's.
fn spawn_block(rows: &mut Rows, width: u16, call: &CallView<'_>) {
    let styles = Styles::of(rows);
    let Some(AgentCall::Spawn {
        name,
        objective,
        model,
        ..
    }) = call.agent()
    else {
        return;
    };
    Fit {
        lead: vec![
            styles.mark(),
            styles.bold(call.spawn_name(name.as_deref())),
            styles.text("("),
        ],
        tail: Some(styles.text(first_line(objective))),
        after: vec![styles.text(")")],
        optional: styles.timing(call),
        ..Fit::default()
    }
    .push(rows, width);
    let mut optional = Vec::new();
    if let Some(badge) = badge(call, model.as_ref()) {
        optional.push(vec![styles.text(format!(" · {badge}"))]);
    }
    if let Some(window) = full_window(call.receipt()) {
        optional.push(vec![styles.text(format!(" · {window}"))]);
    }
    optional.push(vec![styles.text(format!(" · {MANAGE}"))]);
    Fit {
        lead: vec![Span::styled("  ⎿  ", styles.mark)],
        tail: Some(styles.text("Started in the background")),
        optional,
        ..Fit::default()
    }
    .push(rows, width);
    window_notice(rows, width, call.receipt());
}

/// Read the actual grant from the saved receipt. A later plan change
/// must not rewrite the window this child received.
fn full_window(receipt: Option<&Receipt>) -> Option<String> {
    let Receipt::Agent {
        context: Some(grant),
        ..
    } = receipt?
    else {
        return None;
    };
    if grant.requested != quip_types::ContextRequest::Full {
        return None;
    }
    Some(match grant.window_tokens {
        Some(tokens) if tokens.is_multiple_of(1024) => format!("{}K window", tokens / 1024),
        Some(tokens) => format!("{tokens} tokens"),
        None => "Window set on first request".into(),
    })
}

// Keep the warning visible even when there is no room for optional badges.
fn fallback_notice(receipt: Option<&Receipt>) -> Option<String> {
    let Receipt::Agent {
        context: Some(grant),
        ..
    } = receipt?
    else {
        return None;
    };
    if !grant.fallback || grant.requested != quip_types::ContextRequest::Full {
        return None;
    }
    let tokens = grant.window_tokens?;
    Some(format!(
        "Using an unmeasured window of {tokens} tokens. Run quip probe to measure this host."
    ))
}

fn window_notice(rows: &mut Rows, width: u16, receipt: Option<&Receipt>) {
    if let Some(text) = fallback_notice(receipt) {
        rows.padded(&text, width, rows.theme.tool_output, Style::default(), true);
    }
}

/// The route badge of a spawn: the child's model, as recorded or else as
/// asked, when it is not the spawner's.
fn badge<'a>(call: &'a CallView<'_>, asked: Option<&'a String>) -> Option<&'a String> {
    let child = match call.receipt() {
        Some(Receipt::Agent { model, .. }) => model.as_ref(),
        _ => None,
    }
    .or(asked);
    child.filter(|child| {
        call.spawner
            .is_some_and(|spawner| spawner != child.as_str())
    })
}

/// `⏺ 2 agents started (/agents to manage)`, then each child's name and
/// objective on a branch of the tree, with its route badge after the
/// objective, which is cut first.
fn launch_tree(rows: &mut Rows, width: u16, calls: &[CallView<'_>]) {
    let styles = Styles::of(rows);
    Fit {
        lead: vec![
            styles.mark(),
            styles.bold(calls.len().to_string()),
            styles.text(" agents started"),
        ],
        optional: vec![vec![styles.text(format!(" ({MANAGE})"))]],
        ..Fit::default()
    }
    .push(rows, width);
    let children: Vec<(String, String, Option<&String>)> = calls
        .iter()
        .map(|call| match call.agent() {
            Some(AgentCall::Spawn {
                name,
                objective,
                model,
                ..
            }) => (
                cut(&call.spawn_name(name.as_deref()), TREE_NAME_COLUMNS),
                first_line(objective),
                badge(call, model.as_ref()),
            ),
            _ => ("Agent".into(), String::new(), None),
        })
        .collect();
    let column = children
        .iter()
        .map(|(name, ..)| unicode_width::UnicodeWidthStr::width(name.as_str()))
        .max()
        .unwrap_or(0)
        + 2;
    for (index, (name, objective, badge)) in children.iter().enumerate() {
        let branch = if index + 1 == children.len() {
            "└ "
        } else {
            "├ "
        };
        let padding = column - unicode_width::UnicodeWidthStr::width(name.as_str());
        Fit {
            lead: vec![
                styles.text("   "),
                Span::styled(branch, styles.mark),
                styles.bold(name.clone()),
                styles.text(" ".repeat(padding)),
            ],
            tail: Some(styles.text(objective.clone())),
            optional: styles
                .timing(&calls[index])
                .into_iter()
                .chain(
                    badge
                        .iter()
                        .map(|badge| vec![styles.text(format!(" · {badge}"))]),
                )
                .chain(
                    full_window(calls[index].receipt())
                        .map(|window| vec![styles.text(format!(" · {window}"))]),
                )
                .collect(),
            tail_min: Some(MIN_OBJECTIVE),
            ..Fit::default()
        }
        .push(rows, width);
        window_notice(rows, width, calls[index].receipt());
    }
}

/// One row for `agent_wait`, `agent_send`, `agent_interrupt`,
/// `agent_follow_up` or `propose_plan`.
fn single(rows: &mut Rows, width: u16, call: &CallView<'_>) {
    let styles = Styles::of(rows);
    let names = call.names;
    let mut lead = vec![styles.mark()];
    let mut tail = None;
    let mut after = Vec::new();
    let said = |lead: &mut Vec<Span<'static>>, text: &str| {
        let line = first_line(text);
        (!line.is_empty()).then(|| {
            lead.push(styles.text(": "));
            styles.text(line)
        })
    };
    match call.agent() {
        Some(AgentCall::WaitChild(id)) => {
            lead.extend([styles.text("Wait for "), styles.bold(name(names, *id))]);
        }
        Some(AgentCall::WaitAnswer(question)) => {
            lead.push(styles.text("Wait for an answer"));
            if let Some(question) = question {
                lead.push(styles.text(format!(" (question {})", short(question))));
            }
        }
        Some(AgentCall::WaitTimer(label)) => {
            // The receipt confirms registration, not how long the chat waited.
            let verb = match call.receipt() {
                Some(Receipt::Wait(true)) => "Set ",
                _ => "Requested ",
            };
            lead.extend([styles.text(verb), styles.text(label)]);
        }
        Some(AgentCall::Send {
            recipient,
            kind,
            body,
            ..
        }) => {
            let who = styles.bold(name(names, *recipient));
            match kind {
                Some(MailKind::Update) => {
                    lead.extend([styles.text("Sent "), who, styles.text(" an update")]);
                }
                Some(MailKind::Question) => lead.extend([styles.text("Asked "), who]),
                Some(MailKind::Answer) => lead.extend([styles.text("Answered "), who]),
                Some(MailKind::Redirect) => lead.extend([styles.text("Redirected "), who]),
                Some(MailKind::Result) => {
                    lead.extend([styles.text("Reported the result to "), who]);
                }
                Some(MailKind::Status | MailKind::Unknown) | None => {
                    lead.extend([styles.text("Sent "), who, styles.text(" a message")]);
                }
            }
            tail = said(&mut lead, body);
        }
        Some(AgentCall::Interrupt(id, mode)) => {
            let verb = match mode {
                AgentInterruptMode::Pause => "Paused ",
                AgentInterruptMode::Close => match call.receipt() {
                    Some(Receipt::Agent {
                        id: actual,
                        state: Some(AgentState::Cancelled),
                        ..
                    }) if id.is_some() && actual == id => "Closed ",
                    _ => "Requested closure of ",
                },
            };
            lead.extend([styles.text(verb), styles.bold(name(names, *id))]);
        }
        Some(AgentCall::FollowUp { agent, objective }) => {
            let who = styles.bold(name(names, *agent));
            if objective.trim().is_empty() {
                lead.extend([styles.text("Resumed "), who]);
            } else {
                lead.extend([styles.text("Reopened "), who]);
                tail = said(&mut lead, objective);
            }
        }
        Some(AgentCall::Plan {
            steps, children, ..
        }) => {
            let facts = plan_facts(steps.len(), plan_agents(children, call.spawner));
            match call.result.map(plan_outcome) {
                Some(PlanOutcome::Approved { at, plan }) => {
                    let mut approved = "Plan approved".to_owned();
                    if let Some(at) = at {
                        approved.push_str(&format!(" {at}"));
                    }
                    lead.push(styles.text(approved));
                    if !facts.is_empty() {
                        lead.push(styles.text(": "));
                        tail = Some(styles.text(facts));
                    }
                    if let Some(plan) = plan {
                        after.push(styles.text(format!(" (plan {plan})")));
                    }
                }
                Some(PlanOutcome::KeepPlanning) => {
                    lead.push(styles.text("Plan not approved: keep planning"));
                }
                Some(PlanOutcome::NotShown(text)) => {
                    lead.push(styles.text("Plan not shown"));
                    tail = said(&mut lead, &text);
                }
                Some(PlanOutcome::Declined) => lead.push(styles.text("Plan declined")),
                // A result this build does not know states no outcome of
                // its own, so the row quotes it.
                Some(PlanOutcome::Other(text)) => {
                    lead.push(styles.text("Plan"));
                    tail = said(&mut lead, &text);
                }
                None => lead.push(styles.text("Proposed a plan")),
            }
        }
        _ => lead.push(styles.text(format!("Called {}", call.name))),
    }
    Fit {
        lead,
        tail,
        after,
        optional: styles.timing(call),
        ..Fit::default()
    }
    .push(rows, width);
}

/// How the user answered a plan, from the text `propose_plan` returned.
enum PlanOutcome {
    Approved {
        at: Option<String>,
        plan: Option<String>,
    },
    KeepPlanning,
    Declined,
    NotShown(String),
    /// A text this build does not recognise.
    Other(String),
}

fn plan_outcome(result: &Entry) -> PlanOutcome {
    let text = result
        .sections
        .iter()
        .map(|section| section.body.trim())
        .find(|body| !body.is_empty())
        .unwrap_or_default();
    if let Some(rest) = text.strip_prefix("Not shown:") {
        return PlanOutcome::NotShown(rest.trim().to_owned());
    }
    if let Some(rest) = text.strip_prefix("Approved") {
        let at = rest
            .trim_start()
            .strip_prefix("at ")
            .and_then(|rest| rest.split([' ', '.', '(']).next())
            .filter(|at| !at.is_empty())
            .map(|at| fragment_of(at, 16));
        let plan = rest
            .split_once("(plan ")
            .and_then(|(_, rest)| rest.split_once(')'))
            .map(|(plan, _)| fragment_of(plan, 16));
        return PlanOutcome::Approved { at, plan };
    }
    if text.starts_with("The user did not approve") || text.contains("eep planning") {
        return PlanOutcome::KeepPlanning;
    }
    if text.starts_with("The user declined") || text.starts_with("Declined") {
        return PlanOutcome::Declined;
    }
    PlanOutcome::Other(text.to_owned())
}

/// The sub-agents a plan starts on models other than its caller's: the
/// ones its approval grants.
fn plan_agents(children: &[PlanChild], spawner: Option<&str>) -> u64 {
    children
        .iter()
        .filter(|child| spawner != Some(child.model.as_str()))
        .map(|child| child.count)
        .sum()
}

/// `3 steps · 2 sub-agents on other models`, leaving out what is none.
fn plan_facts(steps: usize, agents: u64) -> String {
    let mut facts = Vec::new();
    match steps {
        0 => {}
        1 => facts.push("1 step".to_owned()),
        steps => facts.push(format!("{steps} steps")),
    }
    match agents {
        0 => {}
        1 => facts.push("1 sub-agent on another model".to_owned()),
        agents => facts.push(format!("{agents} sub-agents on other models")),
    }
    facts.join(" · ")
}

/// A running agent call's verb and what it names, for its live row.
pub(super) fn live_words(call: &CallView<'_>) -> (String, Option<String>) {
    let names = call.names;
    let named = |verb: &str, id: &Option<SessionId>| (verb.to_owned(), Some(name(names, *id)));
    match call.agent() {
        Some(AgentCall::Spawn { name, .. }) => (
            "Starting".into(),
            Some(name.clone().unwrap_or_else(|| "an agent".into())),
        ),
        Some(AgentCall::Send { recipient, .. }) => named("Messaging", recipient),
        Some(AgentCall::WaitChild(id)) => named("Waiting for", id),
        Some(AgentCall::WaitAnswer(_)) => ("Waiting for an answer".into(), None),
        Some(AgentCall::WaitTimer(label)) => ("Setting".into(), Some(label.clone())),
        Some(AgentCall::Interrupt(id, AgentInterruptMode::Pause)) => named("Pausing", id),
        Some(AgentCall::Interrupt(id, AgentInterruptMode::Close)) => named("Closing", id),
        Some(AgentCall::FollowUp { agent, objective }) if objective.trim().is_empty() => {
            named("Resuming", agent)
        }
        Some(AgentCall::FollowUp { agent, .. }) => named("Reopening", agent),
        Some(AgentCall::List) => ("Checking agents".into(), None),
        Some(AgentCall::History(id)) => (format!("Reading {}'s history", name(names, *id)), None),
        Some(AgentCall::Result(id)) => (format!("Reading {}'s result", name(names, *id)), None),
        Some(AgentCall::MailRead(mail)) => match mail.as_slice() {
            [one] => ("Reading mail".into(), Some(short(one))),
            [] => ("Reading mail".into(), None),
            many => (format!("Reading {} messages", many.len()), None),
        },
        Some(AgentCall::Plan { .. }) => ("Proposing a plan".into(), None),
        None => (format!("Calling {}", call.name), None),
    }
}

/// Name a single result or history read, including in a mixed group.
pub(super) fn result_words(call: &CallView<'_>) -> String {
    match call.agent() {
        Some(AgentCall::History(id)) => format!("{}'s history", name(call.names, *id)),
        Some(AgentCall::Result(id)) => format!("{}'s result", name(call.names, *id)),
        _ => "an agent's result".into(),
    }
}

/// The title of an agent tool's box after its name, and what follows in the
/// tool output role.
pub(super) fn title(call: &CallView<'_>) -> (String, String) {
    let names = call.names;
    match call.agent() {
        Some(AgentCall::Spawn { name, .. }) => (call.spawn_name(name.as_deref()), String::new()),
        Some(AgentCall::Send {
            recipient, kind, ..
        }) => (
            name(names, *recipient),
            kind.map(|kind| format!(" · {}", kind_word(kind)))
                .unwrap_or_default(),
        ),
        Some(
            AgentCall::WaitChild(id)
            | AgentCall::Interrupt(id, _)
            | AgentCall::FollowUp { agent: id, .. }
            | AgentCall::Result(id)
            | AgentCall::History(id),
        ) => (name(names, *id), String::new()),
        Some(AgentCall::WaitAnswer(question)) => (
            "answer".into(),
            question
                .map(|question| format!(" to question {}", short(question)))
                .unwrap_or_default(),
        ),
        Some(AgentCall::WaitTimer(label)) => (label.clone(), String::new()),
        Some(AgentCall::Plan {
            steps, children, ..
        }) => (
            plan_facts(steps.len(), plan_agents(children, call.spawner)),
            String::new(),
        ),
        Some(AgentCall::MailRead(mail)) => (
            mail.iter().map(short).collect::<Vec<_>>().join(", "),
            String::new(),
        ),
        Some(AgentCall::List) | None => (String::new(), String::new()),
    }
}

fn kind_word(kind: MailKind) -> &'static str {
    match kind {
        MailKind::Update => "update",
        MailKind::Question => "question",
        MailKind::Answer => "answer",
        MailKind::Redirect => "redirect",
        MailKind::Result => "result",
        MailKind::Status => "status",
        MailKind::Unknown => "message",
    }
}

/// `Label: value`, or the label on its own line above a value of several.
fn labeled(lines: &mut Vec<String>, label: &str, value: &str) {
    let value = value.trim_end();
    if value.is_empty() {
        return;
    }
    if value.contains('\n') {
        lines.push(format!("{label}:"));
        lines.extend(value.lines().map(str::to_owned));
    } else {
        lines.push(format!("{label}: {value}"));
    }
}

/// An agent tool's box body, never raw JSON: what the call asked for, and
/// what its result recorded. Names stand for agent IDs.
pub(super) fn details(call: &CallView<'_>) -> (Vec<String>, Vec<String>) {
    let names = call.names;
    let receipt = call.receipt();
    let mut asked = Vec::new();
    let mut done = Vec::new();
    let mail = |done: &mut Vec<String>, to: &Option<SessionId>| {
        let mut sent = format!("Sent to {}", name(names, *to));
        if let Some(Receipt::Mail { id, .. }) = receipt {
            sent.push_str(&format!(" · mail {}", short(id)));
        }
        done.push(sent);
        if let Some(Receipt::Mail {
            delivery: Some(delivery),
            ..
        }) = receipt
        {
            done.push(delivery.clone());
        }
    };
    match call.agent() {
        Some(AgentCall::Spawn {
            objective,
            model,
            workspace,
            permissions,
            ..
        }) => {
            labeled(&mut asked, "Objective", objective);
            let (mut model, mut workspace, mut permissions) =
                (model.clone(), workspace.clone(), *permissions);
            if let Some(Receipt::Agent {
                model: recorded,
                workspace: recorded_workspace,
                permissions: recorded_permissions,
                ..
            }) = receipt
            {
                model = recorded.clone().or(model);
                workspace = recorded_workspace.clone().or(workspace);
                permissions = recorded_permissions.or(permissions);
            }
            if let Some(workspace) = workspace {
                asked.push(format!("Workspace: {workspace}"));
            }
            if let Some(model) = model {
                asked.push(format!("Model: {model}"));
            }
            if let Some(permissions) = permissions {
                asked.push(format!("Permissions: {}", permission_words(permissions)));
            }
            if let Some(window) = full_window(receipt) {
                done.push(window);
            }
            done.push(format!("Started in the background · {MANAGE}"));
            done.extend(fallback_notice(receipt));
        }
        Some(AgentCall::Send {
            recipient,
            body,
            reply_to,
            ..
        }) => {
            asked.extend(body.trim_end().lines().map(str::to_owned));
            if let Some(question) = reply_to {
                asked.push(format!("In reply to question {}", short(question)));
            }
            mail(&mut done, recipient);
        }
        Some(AgentCall::WaitChild(id)) => {
            let who = name(names, *id);
            asked.push(format!("Waits for {who} to finish"));
            done.push(match receipt {
                Some(Receipt::Wait(false)) => format!("{who} had already finished"),
                _ => format!("The turn ended; Quip wakes it when {who} finishes"),
            });
        }
        Some(AgentCall::WaitAnswer(question)) => {
            asked.push(match question {
                Some(question) => format!("Waits for the answer to question {}", short(question)),
                None => "Waits for an answer".into(),
            });
            done.push(match receipt {
                Some(Receipt::Wait(false)) => "The answer had already arrived".into(),
                _ => "The turn ended; Quip wakes it when the answer arrives".into(),
            });
        }
        Some(AgentCall::WaitTimer(_)) => {
            asked.push("Wait until the timer expires or a message arrives.".into());
            if let Some(Receipt::Wait(waiting)) = receipt {
                done.push(if *waiting {
                    "Timer set".into()
                } else {
                    "No wait needed".into()
                });
            }
        }
        Some(AgentCall::Interrupt(id, mode)) => {
            let who = name(names, *id);
            asked.push(match mode {
                AgentInterruptMode::Pause => format!("Pauses {who} once running tools finish"),
                AgentInterruptMode::Close => {
                    format!("Permanently stops {who} and its unfinished descendants")
                }
            });
            if let Some(Receipt::Agent {
                id: actual, state, ..
            }) = receipt
                && actual == id
                && id.is_some()
            {
                done.push(state_sentence(&who, *state));
            }
        }
        Some(AgentCall::FollowUp { agent, objective }) => {
            labeled(&mut asked, "Objective", objective);
            mail(&mut done, agent);
        }
        Some(AgentCall::List) => match receipt {
            Some(Receipt::List(children)) if children.items.is_empty() && children.more == 0 => {
                done.push("No child agents".into());
            }
            Some(Receipt::List(children)) => {
                done.extend(children.items.iter().map(|child| {
                    let mut line = format!(
                        "{} · {}",
                        name(names, Some(child.id)),
                        state_words(child.state)
                    );
                    if !child.objective.is_empty() {
                        line.push_str(&format!(" · {}", child.objective));
                    }
                    line
                }));
                more(&mut done, children.more, "agent", "agents");
            }
            _ => {}
        },
        Some(AgentCall::Result(id)) => {
            if let Some(Receipt::Result {
                state,
                reason,
                result,
            }) = receipt
            {
                let mut line = state_sentence(&name(names, *id), *state);
                if let Some(reason) = reason.as_deref().filter(|reason| !reason.is_empty()) {
                    line.push_str(&format!(": {reason}"));
                }
                done.push(line);
                match result {
                    Some(result) => {
                        labeled(&mut done, "Summary", &result.summary);
                        let changed = &result.changed;
                        if !changed.items.is_empty() {
                            let mut line = format!("Changed: {}", changed.items.join(", "));
                            if changed.more > 0 {
                                line.push_str(&format!(" and {} more", changed.more));
                            }
                            done.push(line);
                        } else {
                            more(&mut done, changed.more, "changed path", "changed paths");
                        }
                        for (command, exit) in &result.checks.items {
                            done.push(match exit {
                                Some(code) => format!("Check: {command} · exit {code}"),
                                None => format!("Check: {command}"),
                            });
                        }
                        more(&mut done, result.checks.more, "check", "checks");
                        for item in &result.unresolved.items {
                            done.push(format!("Unresolved: {item}"));
                        }
                        more(
                            &mut done,
                            result.unresolved.more,
                            "unresolved item",
                            "unresolved items",
                        );
                        if let Some(commit) = &result.commit {
                            done.push(format!("Commit: {commit}"));
                        }
                    }
                    None => done.push("No result recorded yet".into()),
                }
            }
        }
        // The messages it read are its stored text, below.
        Some(AgentCall::History(_) | AgentCall::MailRead(_)) => {}
        Some(AgentCall::Plan {
            summary,
            steps,
            children,
        }) => {
            labeled(&mut asked, "Summary", summary);
            if !steps.is_empty() {
                asked.push("Steps:".into());
                asked.extend(
                    steps
                        .iter()
                        .enumerate()
                        .map(|(index, step)| format!("{}. {step}", index + 1)),
                );
            }
            if !children.is_empty() {
                asked.push("Sub-agents:".into());
                asked.extend(children.iter().map(|child| {
                    let mut line = format!("{} × {}", child.count, child.model);
                    if let Some(effort) = &child.effort {
                        line.push_str(&format!(" · effort {effort}"));
                    }
                    if let Some(context) = &child.context {
                        line.push_str(&format!(" · context {context}"));
                    }
                    if !child.purpose.is_empty() {
                        line.push_str(&format!(": {}", child.purpose));
                    }
                    line
                }));
            }
            if let Some(result) = call.result {
                done = stored(result);
            }
        }
        None => {}
    }
    // A result that is not a receipt, such as one over 16 KiB that the
    // executor saved as a blob, is shown as stored, as is the output
    // of a tool without a renderer of its own.
    if let Some(result) = call.result
        && receipt.is_none()
        && !matches!(call.agent(), Some(AgentCall::Plan { .. }) | None)
    {
        done = stored(result);
    }
    (asked, done)
}

/// The lines of a result as the window holds it.
fn stored(result: &Entry) -> Vec<String> {
    result
        .sections
        .iter()
        .map(|section| section.body.trim_end_matches('\n'))
        .filter(|body| !body.is_empty())
        .flat_map(str::lines)
        .map(str::to_owned)
        .collect()
}

/// `… 3 more checks`, when some were left out.
fn more(lines: &mut Vec<String>, count: usize, one: &str, many: &str) {
    match count {
        0 => {}
        1 => lines.push(format!("… 1 more {one}")),
        count => lines.push(format!("… {count} more {many}")),
    }
}

// Use each reading's own acceptance time, independent of when a batch
// reaches the model or any time printed by the command.
fn monitor_time(mail: &MailView) -> Option<time::OffsetDateTime> {
    let (_, at) = mail.monitor?;
    time::OffsetDateTime::from_unix_timestamp_nanos(i128::from(at?) * 1_000_000).ok()
}

fn monitor_output(mail: &MailView) -> &str {
    mail.body
        .strip_prefix("Monitor event: ")
        .unwrap_or(&mail.body)
}

pub(super) fn monitor_rows<'a>(
    rows: &mut Rows,
    width: u16,
    job: JobId,
    mut readings: impl DoubleEndedIterator<Item = &'a MailView> + ExactSizeIterator,
    open: bool,
    clickable: bool,
) -> std::ops::Range<usize> {
    let count = readings.len();
    let mut heading = format!("Monitor {}", short(job));
    if count > 1 {
        heading.push_str(&format!(" · {count} events"));
    }
    if !open {
        let start = rows.pushed;
        if let Some(mail) = readings.next_back() {
            let mut body = monitor_output(mail);
            let mut clock = String::new();
            if let Some(time) = monitor_time(mail) {
                let (hour, minute, second) = time.to_hms();
                clock = format!("{hour:02}:{minute:02}:{second:02}Z · ");
                // Older commands sometimes emitted their own UTC minute.
                for stamp in [
                    format!("{hour:02}:{minute:02}Z "),
                    format!("{hour:02}:{minute:02}:{second:02}Z "),
                ] {
                    if let Some(rest) = body.strip_prefix(&stamp) {
                        body = rest;
                        break;
                    }
                }
            }
            monitor_row(rows, width, &clock, &heading, body);
        }
        return start..rows.pushed;
    }
    let (card, text, label) = (
        rows.theme.custom,
        rows.theme.custom_text,
        rows.theme.custom_label,
    );
    rows.blank(crate::palette::role("text"));
    rows.blank(card);
    let start = rows.pushed;
    if clickable {
        heading.insert_str(0, super::compact::disclosure(true, width));
    }
    rows.padded(&heading, width, label, card, true);
    // Leave room for the bottom padding and transcript omission notice.
    // On very narrow screens a 120-event watch can otherwise evict its
    // own header and oldest timestamps. Widening the terminal rewraps it.
    let budget = super::MAX_ROWS.saturating_sub(rows.pushed + 2);
    let limit = (budget / count.max(1)).max(2);
    for mail in readings {
        let mut reading = rows.nested();
        let clock = monitor_time(mail).map_or_else(String::new, |time| {
            let (hour, minute, second) = time.to_hms();
            format!("{} {hour:02}:{minute:02}:{second:02} UTC · ", time.date())
        });
        // Each line gets its own time. Keep user output literal, including
        // its own timestamps, Markdown and potential links.
        for (index, line) in monitor_output(mail).split('\n').enumerate() {
            let stamp = if index == 0 { clock.as_str() } else { "" };
            reading.styled(
                &[Span::styled(stamp, label), Span::styled(line, text)],
                width,
                card,
                true,
            );
        }
        if reading.rows.len() > limit {
            clip_monitor_rows(&mut reading, limit - 1);
            reading.push_with(Line::styled("…", label), RowSource::SYNTHETIC);
        }
        rows.take_rows(reading, 0, 0);
    }
    let end = rows.pushed;
    rows.blank(card);
    start..end
}

fn clip_monitor_rows(rows: &mut Rows, limit: usize) {
    rows.rows.truncate(limit);
    rows.sources.truncate(limit);
    if let Some(source) = rows.sources.back_mut() {
        source.wraps = None;
    }
}

/// Keep typical readings and their labels together. A large burst must
/// still leave room for the chat. A click opens the reading in a card.
fn monitor_row(rows: &mut Rows, width: u16, clock: &str, heading: &str, body: &str) {
    const LIMIT: usize = 3;
    let styles = Styles::of(rows);
    let mut wrapped = rows.nested();
    let mark = super::compact::disclosure(false, width);
    let indent = mark.len() as u16;
    let inner = width.saturating_sub(indent + 1).max(1);
    let base = Style::default();
    wrapped.wrap_spans(
        &[
            Span::styled(clock, styles.mark),
            styles.bold(heading),
            styles.text(" · "),
            styles.text(body.replace('\n', " ")),
        ],
        &[],
        inner,
        base,
        true,
        false,
    );
    let hidden = wrapped.rows.len().saturating_sub(LIMIT);
    if hidden > 0 {
        clip_monitor_rows(&mut wrapped, LIMIT);
    }
    if indent > 0 {
        // Continuations line up with the reading, and selection skips
        // the mark and indentation.
        for (index, line) in wrapped.rows.iter_mut().enumerate() {
            if index == 0 {
                line.spans.insert(0, Span::styled(mark, styles.mark));
            } else {
                line.spans
                    .insert(0, Span::raw(" ".repeat(usize::from(indent))));
            }
        }
    }
    rows.take_rows(wrapped, 0, indent);
    if hidden > 0 {
        super::tool::expand_hint(rows, width, &format!("... ({hidden} more lines,"), base);
    }
}

/// One message's row: `⏺ Tester: <first line>` and the like. A question,
/// a parent's instruction and the user's own message follow theirs with
/// the body, a question's up to ten lines.
pub(super) fn mail_row(rows: &mut Rows, width: u16, mail: &MailView, names: &AgentNames) {
    let styles = Styles::of(rows);
    let who = styles.bold(mail.sender(names));
    let mut lead = vec![styles.mark()];
    let (words, body): (&[&str], _) = if mail.note {
        // A chat's note to itself names no sender.
        (&[], None)
    } else if let Some((expects_reply, _)) = &mail.external {
        // Mail from outside Quip: never the user's words.
        lead.push(who);
        let words: &[&str] = if *expects_reply {
            &[" · external, expects a reply:"]
        } else {
            &[" · external:"]
        };
        (words, Some(QUESTION_LINES))
    } else if mail.origin == Some(AgentMailOrigin::User) {
        lead.extend([styles.text("You, from "), who, styles.text(":")]);
        (&[], Some(usize::MAX))
    } else {
        lead.push(who);
        match mail.kind {
            MailKind::Redirect => (&[" redirected you:"], Some(usize::MAX)),
            MailKind::Question => (&[" asks:"], Some(QUESTION_LINES)),
            MailKind::Update | MailKind::Status | MailKind::Unknown => (&[], None),
            MailKind::Result => (&[" reported its result"], None),
            MailKind::Answer => (&[" answered"], None),
        }
    };
    lead.extend(words.iter().map(|word| styles.text(*word)));
    let mut tail = None;
    if body.is_none() {
        let line = first_line(&mail.body);
        if !line.is_empty() {
            if !mail.note {
                lead.push(styles.text(": "));
            }
            tail = Some(styles.text(line));
        }
    }
    Fit {
        lead,
        tail,
        ..Fit::default()
    }
    .push(rows, width);
    let Some(limit) = body else {
        return;
    };
    let lines: Vec<&str> = mail
        .body
        .trim_end()
        .lines()
        .skip_while(|line| line.trim().is_empty())
        .collect();
    let shown = lines.len().min(limit);
    let style = crate::palette::role("text");
    let mut wrapped = rows.nested();
    let inner = width.saturating_sub(2).max(1);
    for line in &lines[..shown] {
        wrapped.padded(line, inner, style, Style::default(), true);
    }
    let hidden = lines.len() - shown;
    if hidden > 0 {
        super::tool::expand_hint(
            &mut wrapped,
            inner,
            &format!("... ({hidden} more lines,"),
            Style::default(),
        );
    }
    let indent = if width >= 4 { 2 } else { 0 };
    for line in &mut wrapped.rows {
        if indent > 0 {
            line.spans.insert(0, Span::raw("  "));
        }
    }
    rows.take_rows(wrapped, 0, indent);
}

/// One message as agent-comms' transcript item shows it, inside a custom
/// message card: its origin and kind, who sent it unless it is the chat's
/// note to itself, the short ID that `/agents reply` takes, whether a
/// one-turn answer run sent it, and the whole body. Labels are the bold
/// `customMessageLabel` and the body is card Markdown in
/// `customMessageText`. Returns the rows a click toggles: the card's inside.
pub(super) fn mail_card(
    rows: &mut Rows,
    width: u16,
    mail: &MailView,
    names: &AgentNames,
) -> std::ops::Range<usize> {
    let (card, text, label) = (
        rows.theme.custom,
        rows.theme.custom_text,
        rows.theme.custom_label,
    );
    rows.blank(crate::palette::role("text"));
    rows.blank(card);
    let start = rows.pushed;
    rows.padded("Agent activity", width, label, card, true);
    rows.blank(card);
    let from = if mail.note {
        String::new()
    } else {
        format!(" from {}", mail.sender(names))
    };
    let mut title = format!(
        "{} {}{from} · {}",
        crate::agent_lines::origin_label(mail.origin),
        crate::agent_lines::kind_label(mail.kind),
        short(mail.id)
    );
    if let Some((expects_reply, message)) = &mail.external {
        if !message.is_empty() {
            title.push_str(&format!(" · message {message}"));
        }
        if *expects_reply {
            title.push_str(" · expects a reply");
        }
    }
    if mail.sent_from {
        title.push_str(" · sent from a one-turn answer run");
    }
    rows.padded(&title, width, label, card, true);
    rows.blank(card);
    let options = crate::markdown::MarkdownOptions::default().text(text);
    rows.markdown_with(mail.body.trim(), width, card, options);
    let end = rows.pushed;
    rows.blank(card);
    start..end
}

impl CallView<'_> {
    /// What the agent tool's arguments say.
    pub(super) fn agent(&self) -> Option<&AgentCall> {
        self.preview.agent.as_deref()
    }

    /// What the agent tool's result recorded.
    fn receipt(&self) -> Option<&Receipt> {
        match &self.result?.kind {
            EntryKind::Tool { receipt, .. } => receipt.as_deref(),
            _ => None,
        }
    }

    /// The full count, including any children outside the receipt's display budget.
    pub(super) fn listed_agents(
        &self,
    ) -> Option<(usize, impl ExactSizeIterator<Item = SessionId> + '_)> {
        let Receipt::List(children) = self.receipt()? else {
            return None;
        };
        Some((
            children.items.len() + children.more,
            children.items.iter().map(|child| child.id),
        ))
    }

    fn spawned_id(&self) -> Option<SessionId> {
        match self.receipt()? {
            Receipt::Agent { id, .. } => *id,
            _ => None,
        }
    }

    fn spawn_name(&self, explicit: Option<&str>) -> String {
        match (explicit, self.spawned_id()) {
            (Some(label), _) => label.to_owned(),
            (None, Some(id)) => name(self.names, Some(id)),
            (None, None) => "Agent".into(),
        }
    }

    /// Only automatically named launches depend on the session name.
    pub(super) fn names_any(&self, agents: &HashSet<SessionId>) -> bool {
        let named = match self.agent() {
            Some(AgentCall::Spawn { name: None, .. }) => self.spawned_id(),
            Some(
                AgentCall::Send { recipient: id, .. }
                | AgentCall::WaitChild(id)
                | AgentCall::Interrupt(id, _)
                | AgentCall::FollowUp { agent: id, .. }
                | AgentCall::Result(id)
                | AgentCall::History(id),
            ) => *id,
            _ => None,
        };
        named.is_some_and(|id| agents.contains(&id))
            || matches!(self.receipt(), Some(Receipt::List(children))
                if children.items.iter().any(|child| agents.contains(&child.id)))
    }

    /// Whether the plan's result says it was not shown to the user, which
    /// is a row of its own even when it is reported as an error.
    pub(super) fn plan_not_shown(&self) -> bool {
        self.kind() == ToolKind::Plan
            && self
                .result
                .is_some_and(|result| matches!(plan_outcome(result), PlanOutcome::NotShown(_)))
    }
}

#[cfg(test)]
#[path = "agent_tests.rs"]
mod tests;
