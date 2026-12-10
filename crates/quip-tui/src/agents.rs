use quip_types::{AgentId, AgentState, MailKind, MailSequence, ToolInvocationId};

pub(super) const HELP: &str = "Use /agents to list this chat's agents with their state, pause cause, unread mail in and out and open questions. Name an agent by its name, its ID, or a unique start of either. /agents inbox shows unread mail, newest first, including Quip's reminders of questions this chat has not answered; /agents inbox all [before] shows everything. /agents activity [agent] shows the mail on this chat's edges in both directions, with what you sent. /agents sent <agent> [after] shows what this chat sent an agent. /agents ask <agent> <question> asks; /agents tell <agent> <message> (or guide) sends an update; /agents follow-up <agent> <objective> gives an agent, even a finished one, a new task. /agents reply [agent] [mail-id] <answer> answers a question; with one open question it needs neither. /agents pause <agent> [--stop] pauses at the agent's next boundary (--stop also stops its turn now); a paused agent still answers mail in one turn. /agents resume <agent> and /agents cancel <agent>. /agents reconcile <agent> [tool-id] succeeded|failed records what a tool call with an unknown outcome did. /agents wake <agent> lets updates start turns again after an exchange of updates stopped them, and retries mail after a failed mail turn. /agents open <agent> opens its transcript; /agents parent returns to the parent chat. Typing in an agent's chat sends it an update.";

pub(super) const RECONCILE_HELP: &str = "Use /reconcile [tool-id] succeeded|failed to record what a tool call whose outcome is unknown did in this chat. The tool ID may be omitted when only one call is unknown. Nothing resumes.";

/// How the user names one of this chat's agents: its full ID, a unique
/// start of its ID, its name, or a unique start of its name. The worker
/// resolves it against the chat's direct agents.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct AgentRef(pub String);

#[derive(Debug, PartialEq, Eq)]
pub(super) enum Action {
    Help,
    List(Option<AgentId>),
    /// Unread mail newest first, or with `all` every message newest first,
    /// before a mailbox position.
    Inbox {
        all: bool,
        before: Option<MailSequence>,
    },
    Sent(AgentRef, MailSequence),
    /// Mail on this chat's edges, or on its edge with one agent.
    Activity(Option<AgentRef>),
    Open(AgentRef),
    Parent,
    /// `ask`, `tell` (or `guide`) and `follow-up`.
    Mail {
        to: AgentRef,
        kind: MailKind,
        body: String,
    },
    /// The words after `reply`: an optional agent and question ID, then the
    /// answer.
    Reply(String),
    Wake(AgentRef),
    Pause {
        child: AgentRef,
        stop: bool,
    },
    Resume(AgentRef),
    Cancel(AgentRef),
    /// Record the outcome of an unknown tool call in `target`, or in the
    /// attached chat.
    Reconcile {
        target: Option<AgentRef>,
        tool: Option<ToolInvocationId>,
        succeeded: bool,
    },
}

impl Action {
    pub(super) fn parse(input: &str) -> Result<Self, &'static str> {
        let (command, rest) = word(input.trim_start());
        let kind = match command {
            "ask" => Some(MailKind::Question),
            "tell" | "guide" => Some(MailKind::Update),
            "follow-up" | "followup" => Some(MailKind::Redirect),
            _ => None,
        };
        if let Some(kind) = kind {
            let (target, message) = word(rest);
            if target.is_empty() {
                return Err(HELP);
            }
            if message.trim().is_empty() {
                return Err("Enter a message to send to the agent.");
            }
            return Ok(Self::Mail {
                to: agent(target),
                kind,
                body: message.into(),
            });
        }
        if command == "reply" {
            if rest.trim().is_empty() {
                return Err("Enter an answer to send.");
            }
            return Ok(Self::Reply(rest.into()));
        }
        let parts = input.split_whitespace().collect::<Vec<_>>();
        let sequence = |value: &str| {
            value
                .parse()
                .map_err(|_| "Expected a mailbox sequence number.")
        };
        Ok(match parts.as_slice() {
            ["help"] => Self::Help,
            [] | ["list"] => Self::List(None),
            ["list", after] => Self::List(Some(
                after.parse().map_err(|_| "Expected a full agent ID.")?,
            )),
            ["inbox"] => Self::Inbox {
                all: false,
                before: None,
            },
            ["inbox", "all"] => Self::Inbox {
                all: true,
                before: None,
            },
            ["inbox", "all", before] => Self::Inbox {
                all: true,
                before: Some(sequence(before)?),
            },
            ["inbox", before] => Self::Inbox {
                all: false,
                before: Some(sequence(before)?),
            },
            ["activity"] => Self::Activity(None),
            ["activity", child] => Self::Activity(Some(agent(child))),
            ["sent", child] => Self::Sent(agent(child), 0),
            ["sent", child, after] => Self::Sent(agent(child), sequence(after)?),
            ["open", child] => Self::Open(agent(child)),
            ["wake", child] => Self::Wake(agent(child)),
            ["resume", child] => Self::Resume(agent(child)),
            ["cancel", child] => Self::Cancel(agent(child)),
            ["pause", "--stop"] => return Err(HELP),
            ["pause", child] => Self::Pause {
                child: agent(child),
                stop: false,
            },
            ["pause", child, "--stop"] | ["pause", "--stop", child] => Self::Pause {
                child: agent(child),
                stop: true,
            },
            ["reconcile", child, rest @ ..] => {
                let (tool, succeeded) = reconcile(rest).map_err(|_| HELP)?;
                Self::Reconcile {
                    target: Some(agent(child)),
                    tool,
                    succeeded,
                }
            }
            ["parent"] => Self::Parent,
            _ => return Err(HELP),
        })
    }
}

fn agent(name: &str) -> AgentRef {
    AgentRef(name.to_owned())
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

pub(super) fn word(input: &str) -> (&str, &str) {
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

/// The receipt notice for mail the user sent: Quip's delivery sentence,
/// naming the recipient.
pub(super) fn sent_notice(name: &str, delivery: &str) -> String {
    match delivery.strip_prefix("Sent") {
        Some(rest) => format!("Sent to {name}{rest}"),
        None => format!("Sent to {name}. {delivery}"),
    }
}

/// The agent `reference` names among `agents`, given as (ID, name): its
/// full ID, a unique start of its ID, its name, or a unique start of its
/// name, ignoring case. An exact name wins over a longer name it starts.
pub(super) fn resolve<'a>(
    reference: &AgentRef,
    agents: &'a [(AgentId, String)],
) -> Result<&'a (AgentId, String), String> {
    let wanted = reference.0.trim();
    if wanted.is_empty() {
        return Err("Name an agent.".into());
    }
    let lower = wanted.to_lowercase();
    let unique = |matches: Vec<&'a (AgentId, String)>| match matches.as_slice() {
        [only] => Ok(Some(*only)),
        [] => Ok(None),
        several => Err(format!(
            "{wanted} matches several agents: {}. Use more of the name or the ID.",
            several
                .iter()
                .map(|(id, name)| format!("{name} ({})", short(*id)))
                .collect::<Vec<_>>()
                .join(", ")
        )),
    };
    if let Ok(id) = wanted.parse::<AgentId>() {
        return agents
            .iter()
            .find(|(agent, _)| *agent == id)
            .ok_or_else(|| "Expected an agent delegated by this chat.".into());
    }
    let exact = agents
        .iter()
        .filter(|(_, name)| name.to_lowercase() == lower)
        .collect();
    if let Some(found) = unique(exact)? {
        return Ok(found);
    }
    let named = agents
        .iter()
        .filter(|(_, name)| name.to_lowercase().starts_with(&lower))
        .collect();
    if let Some(found) = unique(named)? {
        return Ok(found);
    }
    let id = agents
        .iter()
        .filter(|(id, _)| id.to_string().starts_with(&lower))
        .collect();
    if let Some(found) = unique(id)? {
        return Ok(found);
    }
    Err(format!("No agent of this chat is named {wanted}."))
}

/// The first eight characters of an ID, as the transcript shows it.
pub(super) fn short(id: impl std::fmt::Display) -> String {
    id.to_string().chars().take(8).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn agents_are_named_by_unique_prefixes_of_names_or_ids() {
        let id = |text: &str| text.parse::<AgentId>().unwrap();
        let builder = id("7f3a0000-0000-7000-8000-000000000001");
        let tester = id("7f3b0000-0000-7000-8000-000000000002");
        let build_two = id("9c000000-0000-7000-8000-000000000003");
        let agents = vec![
            (builder, "Builder".to_owned()),
            (tester, "Tester".to_owned()),
            (build_two, "Builder two".to_owned()),
        ];
        let find = |name: &str| resolve(&AgentRef(name.into()), &agents).map(|(id, _)| *id);
        assert_eq!(find("tes"), Ok(tester));
        // An exact name wins over a longer name it starts.
        assert_eq!(find("builder"), Ok(builder));
        assert_eq!(find(&tester.to_string()), Ok(tester));
        assert_eq!(find("9c"), Ok(build_two));
        assert_eq!(find("7f3a"), Ok(builder));
        assert!(find("7f3").is_err());
        let several = find("bui").unwrap_err();
        assert!(
            several.starts_with("bui matches several agents: Builder ("),
            "{several}"
        );
        assert_eq!(
            find("nobody").unwrap_err(),
            "No agent of this chat is named nobody."
        );
        assert_eq!(
            find(&AgentId::new().to_string()).unwrap_err(),
            "Expected an agent delegated by this chat."
        );
    }

    #[test]
    fn wake_resume_and_cancel_name_one_agent() {
        assert_eq!(
            Action::parse("wake build"),
            Ok(Action::Wake(AgentRef("build".into())))
        );
        assert_eq!(
            Action::parse("resume Builder"),
            Ok(Action::Resume(AgentRef("Builder".into())))
        );
        assert_eq!(
            Action::parse("cancel Builder"),
            Ok(Action::Cancel(AgentRef("Builder".into())))
        );
        for input in ["wake", "wake builder extra", "resume", "cancel a b"] {
            assert_eq!(Action::parse(input).err(), Some(HELP), "{input}");
        }
    }

    #[test]
    fn ask_tell_guide_and_follow_up_send_typed_mail() {
        for (command, kind) in [
            ("ask", MailKind::Question),
            ("tell", MailKind::Update),
            ("guide", MailKind::Update),
            ("follow-up", MailKind::Redirect),
        ] {
            assert_eq!(
                Action::parse(&format!("{command} Builder Keep the old API.")),
                Ok(Action::Mail {
                    to: AgentRef("Builder".into()),
                    kind,
                    body: "Keep the old API.".into(),
                }),
                "{command}"
            );
        }
        assert_eq!(
            Action::parse("tell Builder").err(),
            Some("Enter a message to send to the agent.")
        );
        assert_eq!(
            Action::parse("reply Yes, keep it."),
            Ok(Action::Reply("Yes, keep it.".into()))
        );
        assert_eq!(
            Action::parse("reply").err(),
            Some("Enter an answer to send.")
        );
    }

    #[test]
    fn inbox_defaults_to_unread_newest_first() {
        assert_eq!(
            Action::parse("inbox"),
            Ok(Action::Inbox {
                all: false,
                before: None
            })
        );
        assert_eq!(
            Action::parse("inbox all 12"),
            Ok(Action::Inbox {
                all: true,
                before: Some(12)
            })
        );
        assert_eq!(
            Action::parse("activity build"),
            Ok(Action::Activity(Some(AgentRef("build".into()))))
        );
    }

    #[test]
    fn pause_stops_the_turn_only_with_stop() {
        for (input, expected) in [
            ("pause Builder", false),
            ("pause Builder --stop", true),
            ("pause --stop Builder", true),
        ] {
            assert_eq!(
                Action::parse(input),
                Ok(Action::Pause {
                    child: AgentRef("Builder".into()),
                    stop: expected
                }),
                "{input}"
            );
        }
    }

    #[test]
    fn reconcile_names_an_optional_tool_and_an_outcome() {
        let tool = ToolInvocationId::new();
        assert_eq!(
            parse_reconcile("succeeded"),
            Ok(Action::Reconcile {
                target: None,
                tool: None,
                succeeded: true
            })
        );
        assert_eq!(
            parse_reconcile(&format!("{tool} failed")),
            Ok(Action::Reconcile {
                target: None,
                tool: Some(tool),
                succeeded: false
            })
        );
        assert_eq!(
            Action::parse(&format!("reconcile build {tool} succeeded")),
            Ok(Action::Reconcile {
                target: Some(AgentRef("build".into())),
                tool: Some(tool),
                succeeded: true
            })
        );
        for input in ["", "maybe", "7f3a failed", "a b c"] {
            assert!(parse_reconcile(input).is_err(), "{input}");
        }
    }

    #[test]
    fn sent_notices_name_the_recipient() {
        assert_eq!(
            sent_notice(
                "Builder",
                "Sent. Builder sees it before its next model request."
            ),
            "Sent to Builder. Builder sees it before its next model request."
        );
        assert_eq!(
            sent_notice(
                "Builder",
                "Sent and held: Builder is blocked (provider error)."
            ),
            "Sent to Builder and held: Builder is blocked (provider error)."
        );
        assert_eq!(sent_notice("Builder", "Sent."), "Sent to Builder.");
    }
}
