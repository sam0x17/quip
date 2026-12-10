use quip_types::{AgentId, AgentSendArgs, AgentState, MailKind, MailSequence, ToolInvocationId};

pub(super) const HELP: &str = "Use /agents to list children. /agents inbox [after] shows incoming mail, including Quip's reminders of questions this chat has not answered. /agents sent <agent-id> [after] shows outgoing mail. /agents guide <agent-id> <message> gives a child guidance. /agents reply <agent-id> <mail-id> <answer> answers a question. /agents pause <agent-id> [--stop] pauses a child at its next boundary (--stop also stops its turn now); a paused child still answers mail in one turn. /agents reconcile <agent-id> [tool-id] succeeded|failed records the outcome of a child's tool call whose outcome is unknown. /agents wake <agent-id> lets updates between this chat and a child start turns again after an exchange of updates stopped them. /agents open <agent-id> opens its transcript. /agents parent returns to the parent chat.";

pub(super) const RECONCILE_HELP: &str = "Use /reconcile [tool-id] succeeded|failed to record what a tool call whose outcome is unknown did in this chat. The tool ID may be omitted when only one call is unknown. Nothing resumes.";

pub(super) enum Action {
    Help,
    List(Option<AgentId>),
    Inbox(MailSequence),
    Sent(AgentId, MailSequence),
    Open(AgentId),
    Parent,
    Send(AgentSendArgs),
    Wake(AgentId),
    Pause {
        child: AgentId,
        stop: bool,
    },
    /// Record the outcome of an unknown tool call in `target`, or in the
    /// attached chat.
    Reconcile {
        target: Option<AgentId>,
        tool: Option<ToolInvocationId>,
        succeeded: bool,
    },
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
            ["pause", child] => Self::Pause {
                child: id(child)?,
                stop: false,
            },
            ["pause", child, "--stop"] | ["pause", "--stop", child] => Self::Pause {
                child: id(child)?,
                stop: true,
            },
            ["reconcile", child, rest @ ..] => {
                let (tool, succeeded) = reconcile(rest).map_err(|_| HELP)?;
                Self::Reconcile {
                    target: Some(id(child)?),
                    tool,
                    succeeded,
                }
            }
            ["parent"] => Self::Parent,
            _ => return Err(HELP),
        })
    }
}

/// `/reconcile [tool-id] succeeded|failed` for the attached chat.
pub(super) fn parse_reconcile(input: &str) -> Result<Action, &'static str> {
    let parts = input.split_whitespace().collect::<Vec<_>>();
    let (tool, succeeded) = reconcile(&parts)?;
    Ok(Action::Reconcile {
        target: None,
        tool,
        succeeded,
    })
}

fn reconcile(parts: &[&str]) -> Result<(Option<ToolInvocationId>, bool), &'static str> {
    let (tool, outcome) = match parts {
        [outcome] => (None, *outcome),
        [tool, outcome] => (
            Some(
                tool.parse()
                    .map_err(|_| "Expected a full tool invocation ID.")?,
            ),
            *outcome,
        ),
        _ => return Err(RECONCILE_HELP),
    };
    match outcome {
        "succeeded" => Ok((tool, true)),
        "failed" => Ok((tool, false)),
        _ => Err(RECONCILE_HELP),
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

    #[test]
    fn pause_stops_the_turn_only_with_stop() {
        let child = AgentId::new();
        for (input, expected) in [
            (format!("pause {child}"), false),
            (format!("pause {child} --stop"), true),
            (format!("pause --stop {child}"), true),
        ] {
            assert!(
                matches!(
                    Action::parse(&input),
                    Ok(Action::Pause { child: id, stop }) if id == child && stop == expected
                ),
                "{input}"
            );
        }
    }

    #[test]
    fn reconcile_names_an_optional_tool_and_an_outcome() {
        let child = AgentId::new();
        let tool = ToolInvocationId::new();
        assert!(matches!(
            parse_reconcile("succeeded"),
            Ok(Action::Reconcile {
                target: None,
                tool: None,
                succeeded: true
            })
        ));
        assert!(matches!(
            parse_reconcile(&format!("{tool} failed")),
            Ok(Action::Reconcile { target: None, tool: Some(id), succeeded: false }) if id == tool
        ));
        assert!(matches!(
            Action::parse(&format!("reconcile {child} {tool} succeeded")),
            Ok(Action::Reconcile { target: Some(id), tool: Some(call), succeeded: true })
                if id == child && call == tool
        ));
        for input in ["", "maybe", "7f3a failed", "a b c"] {
            assert!(parse_reconcile(input).is_err(), "{input}");
        }
    }
}
