use quip_types::{AgentId, AgentState, JobId, MailId, MailKind, MailSequence, ToolInvocationId};

pub(super) const HELP: &str = "Use /agents allow <code> or /agents deny <code> for a pending one-time model decision. Use /agents clear to hide finished assignments. Active and paused agents stay listed. /agents history [after] includes cleared agents. Use /agents to list this chat's agents with their state, pause cause, unread mail in and out and open questions. Name an agent by its name, its ID, or a unique start of either; a name may have several words, and quotes end it where it is ambiguous. Commands reach any agent below this chat, a direct agent first; for one further down you act as its parent, which gets a quiet note of it. /agents inbox shows unread mail and the questions this chat has not answered, newest first, including Quip's reminders of them; /agents inbox all [before] shows everything. /agents activity [agent] shows the mail on this chat's edges in both directions, with what you sent, or on one agent's edge with its parent. /agents sent <agent> [after] shows what its parent sent an agent. /agents ask <agent> <question> asks; /agents tell <agent> <message> (or guide) sends an update; /agents follow-up <agent> <objective> gives an agent, even a finished one, a new task. /agents reply [agent] [mail-id] <answer> answers a question; with one open question it needs neither. A mail ID is the eight characters Quip shows, or the whole ID. /agents pause <agent> [--stop] pauses at the agent's next boundary (--stop also stops its turn now); a paused agent still answers mail in one turn. An agent whose working directory or environment snapshot cannot be used pauses until its chat can run, reads its mail after that, and resumes on its own once it can. Use /agents resume <agent> to continue. /agents cancel <agent> (or /agents kill <agent>) stops the agent and its descendants. /agents reconcile <agent> [tool-id] succeeded|failed records what a tool call with an unknown outcome did. /agents wake <agent> lets updates start turns again after an exchange of updates stopped them, and retries mail after a failed mail turn. /agents open <agent> opens its transcript; /agents parent returns to the parent chat. Typing in an agent's chat sends it an update. /ps lists this chat's background commands. /stop stops them all and /stop <job-id> stops one. /jobs lists background commands across chats.";

pub(super) const JOBS_HELP: &str = "Use /jobs to list the commands running in the background in any chat: long bash calls that moved there so their chat could read mail that needs a reply. Each one's chat hears when it ends. /jobs kill <job-id> stops one, and its chat hears that you killed it. A job ID is the eight characters Quip shows, or the whole ID. Use /ps and /stop for this chat only.";

pub(super) const RECONCILE_HELP: &str = "Use /reconcile [tool-id] succeeded|failed to record what a tool call whose outcome is unknown did in this chat. The tool ID may be omitted when only one call is unknown. Nothing resumes.";

/// How the user names an agent below this chat: its full ID, a unique
/// start of its ID, its name, or a unique start of its name. A name may
/// have several words, and may be quoted. The worker resolves it among the
/// chat's direct agents first, then among each level below them.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct AgentRef(pub String);

#[derive(Debug, PartialEq, Eq)]
pub(super) enum Action {
    DecideModel {
        code: String,
        allow: bool,
    },
    Help,
    List(Option<AgentId>),
    History(Option<AgentId>),
    Clear,
    /// Unread mail and open questions newest first, or with `all` every
    /// message newest first, before a mailbox position.
    Inbox {
        all: bool,
        before: Option<MailSequence>,
    },
    Sent(AgentRef, MailSequence),
    /// Mail on this chat's edges, or on one agent's edge with its parent.
    Activity(Option<AgentRef>),
    Open(AgentRef),
    Parent,
    /// `ask`, `tell` (or `guide`) and `follow-up`: the words after the
    /// command, an agent and then the message. The worker finds where the
    /// agent's name ends.
    Mail {
        kind: MailKind,
        text: String,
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
    /// Background jobs still running, in every chat.
    Jobs,
    /// List the attached chat's running background commands.
    ChatJobs,
    /// Stop one or all of the attached chat's running background commands.
    StopChatJobs(Option<String>),
    /// Kill the running job a word names: its ID, or the end that Quip
    /// shows.
    KillJob(String),
}

impl Action {
    pub(super) fn parse(input: &str) -> Result<Self, &'static str> {
        let (command, rest) = word(input.trim_start());
        let rest = rest.trim();
        let kind = match command {
            "ask" => Some(MailKind::Question),
            "tell" | "guide" => Some(MailKind::Update),
            "follow-up" | "followup" => Some(MailKind::Redirect),
            _ => None,
        };
        if let Some(kind) = kind {
            if rest.is_empty() {
                return Err(HELP);
            }
            let message = match quoted(rest) {
                Some((_, message)) => message,
                None => word(rest).1,
            };
            if message.is_empty() {
                return Err("Enter a message to send to the agent.");
            }
            return Ok(Self::Mail {
                kind,
                text: rest.into(),
            });
        }
        if command == "reply" {
            if rest.is_empty() {
                return Err("Enter an answer to send.");
            }
            return Ok(Self::Reply(rest.into()));
        }
        let named = |rest: &str| {
            if rest.is_empty() {
                Err(HELP)
            } else {
                Ok(agent(rest))
            }
        };
        let parts = rest.split_whitespace().collect::<Vec<_>>();
        let sequence = |value: &str| {
            value
                .parse()
                .map_err(|_| "Expected a mailbox sequence number.")
        };
        Ok(match (command, parts.as_slice()) {
            ("allow" | "deny", [code])
                if code.len() == 8 && code.bytes().all(|b| b.is_ascii_hexdigit()) =>
            {
                Self::DecideModel {
                    code: code.to_ascii_lowercase(),
                    allow: command == "allow",
                }
            }
            ("help", []) => Self::Help,
            ("clear", []) => Self::Clear,
            ("history", []) => Self::History(None),
            ("history", [after]) => Self::History(Some(
                after.parse().map_err(|_| "Expected a full agent ID.")?,
            )),
            ("" | "list", []) => Self::List(None),
            ("list", [after]) => Self::List(Some(
                after.parse().map_err(|_| "Expected a full agent ID.")?,
            )),
            ("inbox", []) => Self::Inbox {
                all: false,
                before: None,
            },
            ("inbox", ["all"]) => Self::Inbox {
                all: true,
                before: None,
            },
            ("inbox", ["all", before]) => Self::Inbox {
                all: true,
                before: Some(sequence(before)?),
            },
            ("inbox", [before]) => Self::Inbox {
                all: false,
                before: Some(sequence(before)?),
            },
            ("activity", []) => Self::Activity(None),
            ("activity", _) => Self::Activity(Some(agent(rest))),
            // A last word that is a number is the mailbox position to page
            // from; quote a name that ends in a number.
            ("sent", [.., last]) if parts.len() > 1 && last.parse::<MailSequence>().is_ok() => {
                Self::Sent(agent(&parts[..parts.len() - 1].join(" ")), sequence(last)?)
            }
            ("sent", _) => Self::Sent(named(rest)?, 0),
            ("open", _) => Self::Open(named(rest)?),
            ("wake", _) => Self::Wake(named(rest)?),
            ("resume", _) => Self::Resume(named(rest)?),
            ("cancel" | "kill", _) => Self::Cancel(named(rest)?),
            ("pause", _) => {
                let stop = parts.contains(&"--stop");
                let child = parts
                    .iter()
                    .filter(|part| **part != "--stop")
                    .copied()
                    .collect::<Vec<_>>()
                    .join(" ");
                Self::Pause {
                    child: named(&child)?,
                    stop,
                }
            }
            ("reconcile", [.., _]) => {
                // The outcome is the last word and a tool ID may precede it;
                // the agent is the words before them.
                let tool_given =
                    parts.len() > 2 && parts[parts.len() - 2].parse::<ToolInvocationId>().is_ok();
                let split = parts.len() - if tool_given { 2 } else { 1 };
                let (tool, succeeded) = reconcile(&parts[split..]).map_err(|_| HELP)?;
                Self::Reconcile {
                    target: Some(named(&parts[..split].join(" "))?),
                    tool,
                    succeeded,
                }
            }
            ("parent", []) => Self::Parent,
            _ => return Err(HELP),
        })
    }
}

fn agent(name: &str) -> AgentRef {
    AgentRef(name.trim().to_owned())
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

/// `/jobs` lists running jobs; `/jobs kill <job-id>` kills one.
pub(super) fn parse_jobs(input: &str) -> Result<Action, &'static str> {
    match input.split_whitespace().collect::<Vec<_>>().as_slice() {
        [] => Ok(Action::Jobs),
        ["kill", job] if mail_id_like(job) => Ok(Action::KillJob(job.to_lowercase())),
        ["kill", ..] => Err("Name the job to kill by the eight characters /jobs shows."),
        _ => Err(JOBS_HELP),
    }
}

pub(super) fn parse_ps(input: &str) -> Result<Action, &'static str> {
    if input.trim().is_empty() {
        Ok(Action::ChatJobs)
    } else {
        Err("Use /ps to list this chat's background commands.")
    }
}

pub(super) fn parse_stop(input: &str) -> Result<Action, &'static str> {
    let id = input.trim();
    if id.is_empty() {
        Ok(Action::StopChatJobs(None))
    } else if mail_id_like(id) {
        Ok(Action::StopChatJobs(Some(id.to_ascii_lowercase())))
    } else {
        Err(
            "Use /stop to stop all background commands in this chat, or /stop <job-id> for one from /ps.",
        )
    }
}

/// Whether the job `id` is the one `word` names: the start of its ID, or
/// the end that [`short`] shows.
pub(super) fn names_job(id: JobId, word: &str) -> bool {
    let id = id.to_string();
    let word = word.to_lowercase();
    id.starts_with(&word) || id.ends_with(&word)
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

/// The receipt notice for mail the user sent: Quip's delivery sentence,
/// naming the recipient.
pub(super) fn sent_notice(name: &str, delivery: &str) -> String {
    match delivery.strip_prefix("Sent") {
        Some(rest) => format!("Sent to {name}{rest}"),
        None => format!("Sent to {name}. {delivery}"),
    }
}

/// A name or ID as the user wrote it, without the quotes around it, with
/// its words separated by single spaces, ignoring case.
fn normalized(text: &str) -> String {
    let text = text.trim();
    let text = quoted(text)
        .filter(|(_, rest)| rest.is_empty())
        .map_or(text, |(inner, _)| inner);
    text.split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .to_lowercase()
}

/// A name in straight quotes at the start of `text`, and the text after
/// it.
fn quoted(text: &str) -> Option<(&str, &str)> {
    let quote = text.chars().next().filter(|c| *c == '"' || *c == '\'')?;
    let inner = &text[1..];
    let end = inner.find(quote)?;
    Some((&inner[..end], inner[end + 1..].trim_start()))
}

fn several(wanted: &str, matches: &[&(AgentId, String)]) -> String {
    format!(
        "{wanted} matches several agents: {}. Use more of the name or the ID.",
        matches
            .iter()
            .map(|(id, name)| format!("{name} ({id})"))
            .collect::<Vec<_>>()
            .join(", ")
    )
}

/// The one agent of `matches`, none, or an error naming them all.
fn unique<'a>(
    wanted: &str,
    matches: Vec<&'a (AgentId, String)>,
) -> Result<Option<&'a (AgentId, String)>, String> {
    match matches.as_slice() {
        [only] => Ok(Some(*only)),
        [] => Ok(None),
        many => Err(several(wanted, many)),
    }
}

/// The agent `reference` names among `agents`, given as (ID, name): its
/// full ID, a unique start of its ID, its whole name, or a unique start of
/// its name, ignoring case. An exact name wins over a longer name it
/// starts. `None` when no agent matches; an error when several do.
pub(super) fn resolve<'a>(
    reference: &AgentRef,
    agents: &'a [(AgentId, String)],
) -> Result<Option<&'a (AgentId, String)>, String> {
    let wanted = normalized(&reference.0);
    if wanted.is_empty() {
        return Err("Name an agent.".into());
    }
    if let Ok(id) = wanted.parse::<AgentId>() {
        return Ok(agents.iter().find(|(agent, _)| *agent == id));
    }
    let shown = reference.0.trim();
    let exact = agents
        .iter()
        .filter(|(_, name)| normalized(name) == wanted)
        .collect();
    if let Some(found) = unique(shown, exact)? {
        return Ok(Some(found));
    }
    let named = agents
        .iter()
        .filter(|(_, name)| normalized(name).starts_with(&wanted))
        .collect();
    if let Some(found) = unique(shown, named)? {
        return Ok(Some(found));
    }
    let id = agents
        .iter()
        .filter(|(id, _)| id.to_string().starts_with(&wanted))
        .collect();
    unique(shown, id)
}

/// An agent as names are resolved among: its ID and name.
pub(super) type Named = (AgentId, String);

/// How much of a name `resolve_leading` accepts.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Naming {
    /// A whole name or a full ID, as an answer's optional first words are
    /// read: any other start of the text is the answer itself.
    Whole,
    /// Also a unique start of a name or an ID, where an agent must come
    /// first.
    Prefix,
}

/// The agent named at the start of `text` among `agents`, with the rest of
/// `text`: a quoted name, else the longest run of leading words that is an
/// agent's whole name, else, with `Naming::Prefix`, the first word as
/// `resolve` reads it. `None` when no agent is named; an error when the
/// words name several.
pub(super) fn resolve_leading<'a, 't>(
    text: &'t str,
    agents: &'a [(AgentId, String)],
    naming: Naming,
) -> Result<Option<(&'a Named, &'t str)>, String> {
    let text = text.trim();
    if let Some((name, rest)) = quoted(text) {
        let found = match naming {
            Naming::Prefix => resolve(&AgentRef(name.into()), agents)?,
            Naming::Whole => unique(
                name,
                agents
                    .iter()
                    .filter(|(id, agent)| {
                        normalized(agent) == normalized(name) || id.to_string() == name.trim()
                    })
                    .collect(),
            )?,
        };
        return Ok(found.map(|found| (found, rest)));
    }
    let mut ends = text
        .char_indices()
        .zip(text.chars().skip(1).map(Some).chain([None]))
        .filter(|((_, c), next)| !c.is_whitespace() && next.is_none_or(char::is_whitespace))
        .map(|((at, c), _)| at + c.len_utf8())
        .collect::<Vec<_>>();
    // The longest run of words first.
    ends.reverse();
    for end in ends {
        let (words, rest) = text.split_at(end);
        let wanted = normalized(words);
        let matches = agents
            .iter()
            .filter(|(id, name)| normalized(name) == wanted || id.to_string() == wanted)
            .collect::<Vec<_>>();
        if let Some(found) = unique(words, matches)? {
            return Ok(Some((found, rest.trim_start())));
        }
    }
    if naming == Naming::Whole {
        return Ok(None);
    }
    let (first, rest) = word(text);
    Ok(resolve(&AgentRef(first.into()), agents)?.map(|found| (found, rest)))
}

/// Eight characters that name a message to the user: the end of its ID.
/// Mail IDs begin with the time they were made, so messages made within a
/// minute of each other share their first characters but not their last.
pub(super) fn short(id: impl std::fmt::Display) -> String {
    let id = id.to_string();
    let skip = id.chars().count().saturating_sub(8);
    id.chars().skip(skip).collect()
}

/// Whether `word` looks like a message's ID or a part of one that names it:
/// at least eight hexadecimal digits, with only hyphens besides.
pub(super) fn mail_id_like(word: &str) -> bool {
    word.chars().all(|c| c.is_ascii_hexdigit() || c == '-')
        && word.chars().filter(char::is_ascii_hexdigit).count() >= 8
}

/// Whether the message `id` is the one `word` names: the start of its ID,
/// or the end that [`short`] shows.
pub(super) fn names_mail(id: MailId, word: &str) -> bool {
    let id = id.to_string();
    let word = word.to_lowercase();
    id.starts_with(&word) || id.ends_with(&word)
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
        let find = |name: &str| {
            resolve(&AgentRef(name.into()), &agents).map(|found| found.map(|(id, _)| *id))
        };
        assert_eq!(find("tes"), Ok(Some(tester)));
        // An exact name wins over a longer name it starts.
        assert_eq!(find("builder"), Ok(Some(builder)));
        assert_eq!(find(&tester.to_string()), Ok(Some(tester)));
        assert_eq!(find("9c"), Ok(Some(build_two)));
        assert_eq!(find("7f3a"), Ok(Some(builder)));
        assert!(find("7f3").is_err());
        let several = find("bui").unwrap_err();
        assert!(
            several.starts_with("bui matches several agents: Builder ("),
            "{several}"
        );
        // A name of several words, in any spacing or case, or quoted.
        assert_eq!(find("builder   TWO"), Ok(Some(build_two)));
        assert_eq!(find("\"Builder two\""), Ok(Some(build_two)));
        assert_eq!(find("nobody"), Ok(None));
        assert_eq!(find(&AgentId::new().to_string()), Ok(None));
    }

    #[test]
    fn a_message_starts_after_the_longest_name_it_begins_with() {
        let id = |text: &str| text.parse::<AgentId>().unwrap();
        let parser = id("7f3a0000-0000-7000-8000-000000000001");
        let builder = id("7f3b0000-0000-7000-8000-000000000002");
        let agents = vec![
            (parser, "Parser builder".to_owned()),
            (builder, "Builder".to_owned()),
        ];
        let leading = |text: &str, naming| {
            resolve_leading(text, &agents, naming)
                .map(|found| found.map(|((id, _), rest)| (*id, rest.to_owned())))
        };
        let sent = |id, rest: &str| Ok(Some((id, rest.to_owned())));
        // The whole multi-word name, in any case, then the message.
        assert_eq!(
            leading("Parser builder Keep the old API.", Naming::Prefix),
            sent(parser, "Keep the old API.")
        );
        assert_eq!(
            leading("parser BUILDER Keep it.", Naming::Whole),
            sent(parser, "Keep it.")
        );
        // A unique start of a name is one word.
        assert_eq!(
            leading("Pars Keep it.", Naming::Prefix),
            sent(parser, "Keep it.")
        );
        // A quoted name ends where its quote does.
        assert_eq!(
            leading("\"Builder\" builder tests pass", Naming::Prefix),
            sent(builder, "builder tests pass")
        );
        assert_eq!(
            leading(&format!("{builder} Go."), Naming::Whole),
            sent(builder, "Go.")
        );
        // An answer's first words name an agent only in full.
        assert_eq!(leading("Pars Keep it.", Naming::Whole), Ok(None));
        assert_eq!(leading("Keep the old API.", Naming::Prefix), Ok(None));
        // Agents with the same name are refused, not picked.
        let twins = vec![(parser, "Agent".to_owned()), (builder, "Agent".to_owned())];
        let error = resolve_leading("Agent ok", &twins, Naming::Whole).unwrap_err();
        assert!(
            error.starts_with("Agent matches several agents: Agent ("),
            "{error}"
        );
    }

    #[test]
    fn short_mail_ids_are_the_end_that_differs_within_a_minute() {
        let first: MailId = "0193f2a4-7c1e-7d3a-9b2f-1a2b3c4d5e6f".parse().unwrap();
        let second: MailId = "0193f2a4-7c2f-7e00-8a01-99aa00bb11cc".parse().unwrap();
        assert_eq!(short(first), "3c4d5e6f");
        assert_eq!(short(second), "00bb11cc");
        assert!(names_mail(first, "3C4D5E6F"));
        assert!(names_mail(first, "0193f2a4"));
        assert!(names_mail(second, "0193f2a4"));
        assert!(!names_mail(second, "3c4d5e6f"));
        assert!(mail_id_like("3c4d5e6f"));
        assert!(mail_id_like("0193f2a4-7c1e"));
        assert!(!mail_id_like("3c4d5e6"));
        assert!(!mail_id_like("deadbeefs"));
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
        // A name may have several words.
        assert_eq!(
            Action::parse("cancel Research  child"),
            Ok(Action::Cancel(AgentRef("Research  child".into())))
        );
        assert_eq!(
            Action::parse("pause Research child --stop"),
            Ok(Action::Pause {
                child: AgentRef("Research child".into()),
                stop: true
            })
        );
        assert_eq!(
            Action::parse("sent Research child 12"),
            Ok(Action::Sent(AgentRef("Research child".into()), 12))
        );
        for input in ["wake", "resume", "cancel", "kill", "pause --stop"] {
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
                    kind,
                    text: "Builder Keep the old API.".into(),
                }),
                "{command}"
            );
        }
        for input in ["tell Builder", "tell \"Research child\""] {
            assert_eq!(
                Action::parse(input).err(),
                Some("Enter a message to send to the agent."),
                "{input}"
            );
        }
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
    fn chat_jobs_reject_extra_arguments_instead_of_stopping_everything() {
        assert_eq!(parse_ps(""), Ok(Action::ChatJobs));
        assert!(parse_ps("other").is_err());
        assert_eq!(parse_stop("  "), Ok(Action::StopChatJobs(None)));
        assert_eq!(
            parse_stop(" 3C4D5E6F "),
            Ok(Action::StopChatJobs(Some("3c4d5e6f".into())))
        );
        for input in ["--all", "123", "3c4d5e6f ff998877", "kill 3c4d5e6f"] {
            assert!(parse_stop(input).is_err(), "{input}");
        }
    }

    #[test]
    fn jobs_lists_and_kill_names_a_job_by_its_shown_end_or_whole_id() {
        let job: JobId = "0193f2a4-7c1e-7d3a-9b2f-1a2b3c4d5e6f".parse().unwrap();
        assert_eq!(parse_jobs(""), Ok(Action::Jobs));
        assert_eq!(
            parse_jobs("kill 3C4D5E6F"),
            Ok(Action::KillJob("3c4d5e6f".into()))
        );
        assert_eq!(
            parse_jobs(&format!("kill {job}")),
            Ok(Action::KillJob(job.to_string()))
        );
        for input in [
            "kill",
            "kill 3c4d",
            "kill build",
            "list",
            "kill 3c4d5e6f now",
        ] {
            assert!(parse_jobs(input).is_err(), "{input}");
        }
        assert!(names_job(job, "3c4d5e6f"));
        assert!(names_job(job, &job.to_string()));
        assert!(!names_job(job, "1a2b3c4d"));
    }

    #[test]
    fn clear_is_explicit_and_history_accepts_its_own_cursor() {
        let id = AgentId::new();
        assert_eq!(Action::parse(" clear  "), Ok(Action::Clear));
        assert_eq!(Action::parse("history"), Ok(Action::History(None)));
        assert_eq!(
            Action::parse(&format!("history {id}")),
            Ok(Action::History(Some(id)))
        );
        for invalid in ["clear all", "clear Grace", "history invalid", "history a b"] {
            assert!(Action::parse(invalid).is_err());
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
