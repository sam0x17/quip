use quip_types::{AgentId, AgentSendArgs, AgentState, MailKind, MailSequence};

pub(super) const HELP: &str = "Use /agents to list children. /agents inbox [after] shows incoming mail. /agents sent <agent-id> [after] shows outgoing mail. /agents guide <agent-id> <message> gives a child guidance. /agents reply <agent-id> <mail-id> <answer> answers a question. /agents open <agent-id> opens its transcript. /agents parent returns to the parent chat.";

pub(super) enum Action {
    Help,
    List(Option<AgentId>),
    Inbox(MailSequence),
    Sent(AgentId, MailSequence),
    Open(AgentId),
    Parent,
    Send(AgentSendArgs),
}

impl Action {
    pub(super) fn parse(input: &str) -> Result<Self, &'static str> {
        let (command, rest) = word(input.trim_start());
        if matches!(command, "guide" | "reply") {
            let (target, message) = word(rest);
            let recipient = target.parse().map_err(|_| "Expected a full agent ID.")?;
            let (kind, reply_to, message) = if command == "reply" {
                let (id, body) = word(message);
                let id = id.parse().map_err(|_| "Expected the question's mail ID.")?;
                (MailKind::Answer, Some(id), body)
            } else {
                (MailKind::Redirect, None, message)
            };
            if message.trim().is_empty() {
                return Err("Enter a message to send to the agent.");
            }
            return Ok(Self::Send(AgentSendArgs {
                recipient,
                kind,
                body: message.into(),
                reply_to,
                attachments: Vec::new(),
            }));
        }
        let parts = input.split_whitespace().collect::<Vec<_>>();
        let id = |value: &str| value.parse().map_err(|_| "Expected a full agent ID.");
        let sequence = |value: &str| {
            value
                .parse()
                .map_err(|_| "Expected a mailbox sequence number.")
        };
        Ok(match parts.as_slice() {
            ["help"] => Self::Help,
            [] | ["list"] => Self::List(None),
            ["list", after] => Self::List(Some(id(after)?)),
            ["inbox"] => Self::Inbox(0),
            ["inbox", after] => Self::Inbox(sequence(after)?),
            ["sent", child] => Self::Sent(id(child)?, 0),
            ["sent", child, after] => Self::Sent(id(child)?, sequence(after)?),
            ["open", child] => Self::Open(id(child)?),
            ["parent"] => Self::Parent,
            _ => return Err(HELP),
        })
    }
}

fn word(input: &str) -> (&str, &str) {
    input
        .split_once(char::is_whitespace)
        .map_or((input, ""), |(word, rest)| (word, rest.trim_start()))
}

/// What a child with the stored `cap` can use now within the settings'
/// `ceiling`, and whether the settings hold it below its cap. Without the
/// settings, the cap. `None` for full access, as almost every child has.
pub(super) fn permissions_label(
    cap: quip_types::AgentPermissions,
    ceiling: Option<quip_types::AgentPermissions>,
) -> Option<String> {
    let effective = ceiling.map_or(cap, |ceiling| cap.intersect(ceiling));
    if effective == quip_types::AgentPermissions::FULL {
        return None;
    }
    let mut label = effective.summary();
    if effective != cap {
        label.push_str(" (limited by settings)");
    }
    Some(label)
}

pub(super) fn state_label(state: AgentState) -> &'static str {
    match state {
        AgentState::Pending => "pending",
        AgentState::Running => "running",
        AgentState::Waiting => "waiting",
        AgentState::Paused => "paused",
        AgentState::Complete => "complete",
        AgentState::Failed => "failed",
        AgentState::Cancelled => "cancelled",
    }
}
