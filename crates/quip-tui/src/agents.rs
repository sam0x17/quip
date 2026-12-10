use quip_types::{AgentId, AgentSendArgs, AgentState, MailKind, MailSequence};

pub(super) const HELP: &str = "Use /agents to list children. /agents inbox [after] shows incoming mail. /agents sent <agent-id> [after] shows outgoing mail. /agents guide <agent-id> <message> gives a child guidance. /agents reply <agent-id> <mail-id> <answer> answers a question. /agents wake <agent-id> lets updates between this chat and a child start turns again after an exchange of updates stopped them. /agents open <agent-id> opens its transcript. /agents parent returns to the parent chat.";

pub(super) enum Action {
    Help,
    List(Option<AgentId>),
    Inbox(MailSequence),
    Sent(AgentId, MailSequence),
    Open(AgentId),
    Parent,
    Send(AgentSendArgs),
    Wake(AgentId),
}

impl Action {
    pub(super) fn parse(input: &str) -> Result<Self, &'static str> {
        let (command, rest) = word(input.trim_start());
        if matches!(command, "guide" | "reply") {
            let (target, message) = word(rest);
            let recipient = Some(target.parse().map_err(|_| "Expected a full agent ID.")?);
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
            ["wake", child] => Self::Wake(id(child)?),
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wake_names_one_child_by_its_full_id() {
        let child = AgentId::new();
        assert!(matches!(
            Action::parse(&format!("wake {child}")),
            Ok(Action::Wake(id)) if id == child
        ));
        assert_eq!(
            Action::parse("wake 7f3a").err(),
            Some("Expected a full agent ID.")
        );
        for input in ["wake", &format!("wake {child} extra")] {
            assert_eq!(Action::parse(input).err(), Some(HELP), "{input}");
        }
    }
}
