//! The lines the terminal draws about agent mail: the pending area's agent
//! lines, the transcript's labels for turns that mail started, and the
//! badges `quip resume` shows. They are kept here, apart from the renderer,
//! so that a later agents panel can replace them in one place.

use quip_types::*;

/// Model decisions are shown separately from the clipped mailbox
/// previews. Keep the decision and both commands visible on narrow screens.
pub(crate) fn model_review(request: &ChildModelReview) -> [String; 6] {
    let code = crate::agents::short(request.id);
    let field = |text: &str| crate::transcript::safe_text(text).replace('\n', " ");
    [
        format!(
            "Allow one agent on {} ({})?",
            field(&request.model),
            field(&request.effort)
        ),
        format!("Task preview · {}", field(&request.task)),
        format!("Endpoint · {}", field(&request.endpoint)),
        format!("Cost · {}", field(&request.cost)),
        format!("↳ /agents allow {code}"),
        format!("↳ /agents deny {code}"),
    ]
}

/// The pending area's agent lines, drawn below the upstream queued-input lines and
/// their `Alt+Up` hint, in the same dim style.
pub(crate) fn pending(
    summary: &MailboxSummary,
    shows_monitor: impl Fn(MailId) -> bool,
) -> Vec<String> {
    let mut lines = Vec::new();
    if let Some(id) = summary.waiting_goal {
        lines.push(format!(
            "Goal {} waiting for the current turn · /goal clear",
            crate::agents::short(id)
        ));
    }
    for question in &summary.questions {
        lines.push(format!(
            "Agent question ({} · {}): {}",
            question.from_name,
            crate::agents::short(question.id),
            question.preview
        ));
    }
    // One open question needs no ID; with more, the reply names the agent
    // or the question.
    match summary.open_questions {
        0 => {}
        1 if summary.questions.first().is_some_and(|q| q.read) => {
            lines.push(
                "↳ /agents reply <answer> · This chat has seen the question and can reply.".into(),
            );
        }
        1 => lines.push("↳ /agents reply <answer>".into()),
        open if open as usize > summary.questions.len() => lines.push(format!(
            "↳ {open} open questions, listed by /agents inbox; /agents reply <agent|id> <answer>"
        )),
        _ => lines.push("↳ /agents reply <agent|id> <answer>".into()),
    }
    for line in &summary.unread {
        // Mail from outside Quip names its sender, never the user.
        if let Some(sender) = &line.external {
            lines.push(format!("{}: {}", external_sender(sender), line.preview));
            continue;
        }
        // A note Quip wrote the chat about itself, such as a background
        // job's end, has no agent to name.
        if line.from == line.to {
            if line.kind == MailKind::Status && shows_monitor(line.id) {
                continue;
            }
            lines.push(format!("Quip: {}", line.preview));
            continue;
        }
        lines.push(format!(
            "Agent {} ({}): {}",
            kind_label(line.kind),
            line.from_name,
            line.preview
        ));
    }
    if let Some(hold) = &summary.held {
        lines.push(held(hold));
    }
    if let Some(deferred) = &summary.deferred {
        let mut line = format!("Deferred until {}: rate limit", clock(deferred.until));
        if !deferred.senders.is_empty() {
            line.push_str(&format!(" ({})", deferred.senders.join(", ")));
        }
        lines.push(line);
    }
    for sent in &summary.sent {
        lines.push(sent_line(sent));
    }
    lines
}

/// Keep monitors on their separate live display.
pub(crate) fn background_jobs(summary: &MailboxSummary) -> impl Iterator<Item = &BackgroundJob> {
    summary
        .jobs
        .iter()
        .filter(|job| !summary.monitor.as_ref().is_some_and(|m| m.job == job.id))
}

pub(crate) fn background_heading(job: &BackgroundJob, now: TimestampMs) -> String {
    format!(
        "Background: {} (job {}, {})",
        job.label,
        crate::agents::short(job.id),
        elapsed(now.saturating_sub(job.started_at))
    )
}

/// How the terminal names the sender of mail from outside Quip: its label,
/// marked external, and whether it waits for a reply.
pub(crate) fn external_sender(sender: &ExternalMail) -> String {
    format!(
        "External · {}{}",
        external_label_for_display(&sender.label),
        if sender.expects_reply {
            " (expects a reply)"
        } else {
            ""
        }
    )
}

/// What the user wrote, while it waits, once its recipient read it, or
/// when its recipient ended before reading it.
pub(crate) fn sent_line(line: &MailLine) -> String {
    if line.read {
        format!("Read by {}: {}", line.to_name, line.preview)
    } else if let Some(cause) = line.undelivered {
        format!(
            "Not delivered to {} ({}): {}",
            line.to_name,
            undelivered_label(cause),
            line.preview
        )
    } else {
        format!("Sent to {}: {}", line.to_name, line.preview)
    }
}

fn undelivered_label(cause: UndeliveredCause) -> &'static str {
    match cause {
        UndeliveredCause::Cancelled => "cancelled",
        UndeliveredCause::Deleted => "deleted",
        UndeliveredCause::Unknown => "ended",
    }
}

/// Why unread mail waits, and what the user can do about it.
fn held(hold: &MailHold) -> String {
    let messages = match hold.messages {
        1 => "1 message".to_owned(),
        count => format!("{count} messages"),
    };
    match &hold.reason {
        HoldReason::UserPaused => format!("Held: chat paused. Resume to deliver {messages}."),
        HoldReason::UnknownEffect => match &hold.detail {
            Some(call) => format!("Held: the outcome of {call} is unknown."),
            None => "Held: a tool call has an unknown outcome.".into(),
        },
        HoldReason::Blocked { reason } => {
            format!("Held: chat blocked ({reason}). Resume to retry.")
        }
        HoldReason::Interrupted => {
            format!("Held: chat interrupted. Resume to deliver {messages}.")
        }
        HoldReason::EngineStopped => {
            format!("Held: the engine is stopped. Start it to deliver {messages}.")
        }
        HoldReason::RecipientBroken { reason } => format!(
            "Held: the last mail turn failed ({reason}). /agents wake from the parent retries."
        ),
        HoldReason::ChainLimit => {
            format!("Held: {messages} from a chain of one-turn answers. Read at the next turn.")
        }
        HoldReason::Unknown => format!("Held: {messages} wait for you."),
    }
}

pub(crate) fn kind_label(kind: MailKind) -> &'static str {
    match kind {
        MailKind::Update => "update",
        MailKind::Question => "question",
        MailKind::Answer => "answer",
        MailKind::Redirect => "follow-up",
        MailKind::Result => "result",
        MailKind::Status => "status",
        MailKind::Unknown => "message",
    }
}

pub(crate) fn origin_label(origin: Option<AgentMailOrigin>) -> &'static str {
    match origin {
        Some(AgentMailOrigin::Agent) => "Agent",
        Some(AgentMailOrigin::User) => "User",
        Some(AgentMailOrigin::System) => "Quip",
        Some(AgentMailOrigin::External) => "External",
        Some(AgentMailOrigin::Unknown) => "Unknown",
        None => "Legacy",
    }
}

/// Where a message stands, in a few words.
pub(crate) fn state_label(state: &MailState) -> String {
    match state {
        MailState::Pending => "unread".into(),
        MailState::Queued => "unread, waits for its next turn".into(),
        MailState::Held { reason } => format!("held: {}", hold_label(reason)),
        MailState::Deferred { until } => format!("deferred until {}", clock(*until)),
        MailState::Staged => "staged".into(),
        MailState::Read => "read".into(),
        MailState::Answered { .. } => "answered".into(),
        MailState::Undelivered { cause } => {
            format!("not delivered: recipient {}", undelivered_label(*cause))
        }
        MailState::Unknown => "unknown state".into(),
    }
}

fn hold_label(reason: &HoldReason) -> String {
    match reason {
        HoldReason::EngineStopped => "engine stopped".into(),
        HoldReason::UserPaused => "chat paused".into(),
        HoldReason::UnknownEffect => "a tool call has an unknown outcome".into(),
        HoldReason::Blocked { reason } => format!("chat blocked ({reason})"),
        HoldReason::Interrupted => "chat interrupted".into(),
        HoldReason::RecipientBroken { reason } => format!("last mail turn failed ({reason})"),
        HoldReason::ChainLimit => "answer chain limit".into(),
        HoldReason::Unknown => "waits for you".into(),
    }
}

/// An agent's state, with why it is paused.
pub(crate) fn agent_state(agent: &AgentRecord) -> String {
    let state = crate::agents::state_label(agent.state);
    match agent.paused_by() {
        Some(PauseCause::Parent) => format!("{state} by this chat"),
        Some(PauseCause::User) => format!("{state} by you"),
        Some(PauseCause::System) => format!("{state} after a tool call with an unknown outcome"),
        Some(PauseCause::Ancestor) => format!("{state} while a chat above it is paused"),
        Some(PauseCause::Environment) => match agent.reason.as_deref() {
            Some(reason) => format!("{state} until its chat can run ({reason})"),
            None => format!("{state} until its chat can run"),
        },
        Some(PauseCause::Unknown) | None => state.to_owned(),
    }
}

/// One message on an edge of the chat `this`, as the activity view shows
/// it: who wrote it to whom, the start of it, its kind and state.
pub(crate) fn traffic_line(
    item: &AgentInboxItem,
    this: SessionId,
    names: &std::collections::HashMap<SessionId, String>,
) -> String {
    let mail = &item.item.mail;
    let name = |id: SessionId| {
        names
            .get(&id)
            .cloned()
            .unwrap_or_else(|| crate::agents::short(id))
    };
    let origin = item.context.as_ref().map(|context| context.origin);
    let external = item
        .context
        .as_ref()
        .and_then(|context| context.external.as_ref())
        .filter(|_| origin == Some(AgentMailOrigin::External));
    let from = match origin {
        Some(AgentMailOrigin::External) => match external {
            Some(sender) => format!("{} (external)", external_label_for_display(&sender.label)),
            None => "External sender".to_owned(),
        },
        Some(AgentMailOrigin::User) if mail.from == this => "You".to_owned(),
        Some(AgentMailOrigin::User) => format!("You as {}", name(mail.from)),
        Some(AgentMailOrigin::System) => format!("Quip for {}", name(mail.from)),
        _ => name(mail.from),
    };
    let preview: String = {
        let line = mail.body.split_whitespace().collect::<Vec<_>>().join(" ");
        if line.chars().count() > 160 {
            line.chars().take(160).chain("...".chars()).collect()
        } else {
            line
        }
    };
    let mut details = vec![kind_label(mail.kind).to_owned()];
    if let Some(state) = &item.state {
        details.push(state_label(state));
    }
    format!(
        "{from} -> {}: {preview} ({})",
        name(mail.to),
        details.join(", ")
    )
}

/// A local time of day, to the second.
pub(crate) fn clock(at: TimestampMs) -> String {
    use time::{OffsetDateTime, UtcOffset};
    let Ok(date) = OffsetDateTime::from_unix_timestamp_nanos(i128::from(at) * 1_000_000) else {
        return at.to_string();
    };
    let offset = UtcOffset::local_offset_at(date).unwrap_or(UtcOffset::UTC);
    let date = date.checked_to_offset(offset).unwrap_or(date);
    format!(
        "{:02}:{:02}:{:02}",
        date.hour(),
        date.minute(),
        date.second()
    )
}

/// A running job as `/jobs` lists it: the end of its ID, its chat, how long
/// it has run and its command.
pub(crate) fn job_line(job: &JobRecord, chat: &str, now: TimestampMs) -> String {
    let command = job.command.split_whitespace().collect::<Vec<_>>().join(" ");
    let command = if command.chars().count() > MailboxSummary::PREVIEW {
        command
            .chars()
            .take(MailboxSummary::PREVIEW)
            .chain("...".chars())
            .collect()
    } else {
        command
    };
    format!(
        "Job {} in {chat}, running {}: {command}",
        crate::agents::short(job.id),
        elapsed(now.saturating_sub(job.started_at)),
    )
}

fn elapsed(ms: u64) -> String {
    let seconds = ms / 1_000;
    if seconds < 120 {
        format!("{seconds} s")
    } else {
        format!("{} min", seconds / 60)
    }
}

/// The badges `quip resume` shows beside a chat, or an empty string.
pub fn resume_badges(badges: &MailBadges) -> String {
    let plural = |count: u32, one: &str, many: &str| {
        if count == 1 {
            format!("1 {one}")
        } else {
            format!("{count} {many}")
        }
    };
    let mut parts = Vec::new();
    if badges.held > 0 {
        parts.push(plural(badges.held, "held message", "held messages"));
    }
    if badges.open_questions > 0 {
        parts.push(plural(
            badges.open_questions,
            "open question",
            "open questions",
        ));
    }
    if badges.deferred > 0 {
        parts.push(plural(badges.deferred, "deferred wake", "deferred wakes"));
    }
    if badges.mail_turns > 0 {
        parts.push(plural(
            badges.mail_turns,
            "turn started by agent mail",
            "turns started by agent mail",
        ));
    }
    parts.join(" · ")
}

/// What a one-turn answer run's framing says about why the agent is
/// stopped, and the state it returns to, as [`AnswerCause`] reads it back
/// from the framing Quip writes. Other text gets a plain label.
pub(crate) fn answer_run(framing: &str) -> (String, &'static str) {
    let Some(cause) = AnswerCause::parse(framing) else {
        return ("Woken for one turn to answer mail".into(), "where it was");
    };
    let why = match &cause {
        AnswerCause::Finished { failed: false } => "finished: complete".to_owned(),
        AnswerCause::Finished { failed: true } => "finished: failed".to_owned(),
        AnswerCause::Paused { why } => why.replace("your parent", "parent"),
        AnswerCause::GoalBlocked => "goal blocked".to_owned(),
        AnswerCause::Busy => "directory busy".to_owned(),
    };
    (
        format!("Woken for one turn to answer mail ({why})"),
        cause.returns_to(),
    )
}

/// The header of a turn that mail started.
pub(crate) fn mail_turn(senders: &[String]) -> String {
    match senders {
        [] => "Woken by mail".into(),
        senders => format!("Woken by mail from {}", senders.join(", ")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn line(kind: MailKind, from: &str, preview: &str) -> MailLine {
        MailLine {
            id: MailId::new(),
            kind,
            origin: AgentMailOrigin::Agent,
            from: SessionId::new(),
            from_name: from.into(),
            to: SessionId::new(),
            to_name: "Parent chat".into(),
            preview: preview.into(),
            accepted_at: None,
            read: false,
            undelivered: None,
            waiting: false,
            external: None,
        }
    }

    #[test]
    fn external_mail_names_its_sender_and_never_the_user() {
        let chat = SessionId::new();
        let sender = ExternalMail {
            label: "gent:alice".into(),
            message_id: MailId::new().0,
            expects_reply: true,
        };
        let external = MailLine {
            origin: AgentMailOrigin::External,
            from: chat,
            from_name: "gent:alice".into(),
            to: chat,
            external: Some(sender.clone()),
            ..line(MailKind::Update, "gent:alice", "Can you review PR 12?")
        };
        let quiet = MailLine {
            external: Some(ExternalMail {
                expects_reply: false,
                ..sender.clone()
            }),
            ..external.clone()
        };
        let summary = MailboxSummary {
            unread: vec![external, quiet],
            unread_count: 2,
            ..MailboxSummary::default()
        };
        assert_eq!(
            pending(&summary, |_| false),
            [
                "External · gent:alice (expects a reply): Can you review PR 12?",
                "External · gent:alice: Can you review PR 12?",
            ]
        );
        assert_eq!(origin_label(Some(AgentMailOrigin::External)), "External");
        let id = MailId::new();
        let mut context = AgentMailContext::new(id, id, AgentMailOrigin::External);
        context.external = Some(sender);
        let item = AgentInboxItem {
            item: MailItem {
                sequence: 1,
                mail: AgentMail {
                    id,
                    from: chat,
                    to: chat,
                    reply_to: None,
                    kind: MailKind::Update,
                    body: "Hi.".into(),
                    attachments: Vec::new(),
                },
            },
            context: Some(context),
            accepted_at: None,
            state: None,
        };
        let names = [(chat, "Parent chat".to_owned())].into_iter().collect();
        assert_eq!(
            traffic_line(&item, chat, &names),
            "gent:alice (external) -> Parent chat: Hi. (update)"
        );
    }

    #[test]
    fn one_open_question_offers_a_reply_without_an_id() {
        let question = line(MailKind::Question, "Builder", "Should I keep the old API?");
        let id = crate::agents::short(question.id);
        let summary = MailboxSummary {
            questions: vec![question.clone()],
            open_questions: 1,
            unread: vec![line(MailKind::Update, "Tester", "Tests pass.")],
            unread_count: 2,
            ..MailboxSummary::default()
        };
        assert_eq!(
            pending(&summary, |_| false),
            [
                format!("Agent question (Builder · {id}): Should I keep the old API?"),
                "↳ /agents reply <answer>".into(),
                "Agent update (Tester): Tests pass.".into(),
            ]
        );
        let mut seen = summary.clone();
        seen.questions[0].read = true;
        assert_eq!(
            pending(&seen, |_| false)[1],
            "↳ /agents reply <answer> · This chat has seen the question and can reply."
        );
        // With more than one, the reply names the agent or the question,
        // and each question line shows its ID.
        let other = line(MailKind::Question, "Tester", "Which file?");
        let two = MailboxSummary {
            questions: vec![question.clone(), other.clone()],
            open_questions: 2,
            ..summary.clone()
        };
        assert_eq!(
            pending(&two, |_| false)[1..3],
            [
                format!(
                    "Agent question (Tester · {}): Which file?",
                    crate::agents::short(other.id)
                ),
                "↳ /agents reply <agent|id> <answer>".into(),
            ]
        );
        let three = MailboxSummary {
            open_questions: 3,
            ..two
        };
        assert_eq!(
            pending(&three, |_| false)[2],
            "↳ 3 open questions, listed by /agents inbox; /agents reply <agent|id> <answer>"
        );
    }

    #[test]
    fn traffic_names_an_unnamed_session_by_the_random_end_of_its_id() {
        // Two sessions made in the same minute: their IDs share the first
        // eight characters, which are the time.
        let (chat, stranger) = (SessionId::new(), SessionId::new());
        let id = MailId::new();
        let item = AgentInboxItem {
            item: MailItem {
                sequence: 1,
                mail: AgentMail {
                    id,
                    from: stranger,
                    to: chat,
                    reply_to: None,
                    kind: MailKind::Update,
                    body: "Done.".into(),
                    attachments: Vec::new(),
                },
            },
            context: Some(AgentMailContext::new(id, id, AgentMailOrigin::Agent)),
            accepted_at: None,
            state: None,
        };
        let names = [(chat, "Parent chat".to_owned())].into_iter().collect();
        let stranger = stranger.to_string();
        assert_eq!(
            traffic_line(&item, chat, &names),
            format!("{} -> Parent chat: Done. (update)", &stranger[28..])
        );
    }

    #[test]
    fn a_held_note_about_the_chat_itself_names_quip_and_the_resume() {
        let chat = SessionId::new();
        let note = MailLine {
            kind: MailKind::Status,
            origin: AgentMailOrigin::System,
            from: chat,
            from_name: "Parent chat".into(),
            to: chat,
            ..line(
                MailKind::Status,
                "Parent chat",
                "Your background command `make` (job 1) failed with exit code 7.",
            )
        };
        let summary = MailboxSummary {
            unread: vec![note],
            unread_count: 1,
            held: Some(MailHold {
                reason: HoldReason::UserPaused,
                messages: 1,
                detail: None,
            }),
            ..MailboxSummary::default()
        };
        assert_eq!(
            pending(&summary, |_| false),
            [
                "Quip: Your background command `make` (job 1) failed with exit code 7.",
                "Held: chat paused. Resume to deliver 1 message.",
            ]
        );
    }

    #[test]
    fn answer_run_labels_name_the_cause_and_the_return() {
        // The framing as the store writes it, from the same cause.
        let framed = |cause: AnswerCause| answer_run(&cause.framing("agent_send"));
        assert_eq!(
            framed(AnswerCause::Paused {
                why: "paused by your parent".into()
            }),
            (
                "Woken for one turn to answer mail (paused by parent)".into(),
                "paused"
            )
        );
        assert_eq!(
            framed(AnswerCause::Finished { failed: false }),
            (
                "Woken for one turn to answer mail (finished: complete)".into(),
                "complete"
            )
        );
        assert_eq!(
            framed(AnswerCause::Finished { failed: true }),
            (
                "Woken for one turn to answer mail (finished: failed)".into(),
                "failed"
            )
        );
        assert_eq!(
            framed(AnswerCause::GoalBlocked),
            (
                "Woken for one turn to answer mail (goal blocked)".into(),
                "blocked"
            )
        );
        assert_eq!(
            framed(AnswerCause::Busy),
            (
                "Woken for one turn to answer mail (directory busy)".into(),
                "waiting for the directory"
            )
        );
        // A note after the first sentences, such as a parent's reason for
        // its pause, leaves the label as it is.
        assert_eq!(
            answer_run(&AnswerCause::Paused {
                why: "paused by your parent".into()
            }
            .framing_with("agent_send", Some("Your parent gave this reason for the pause (JSON string): \"You are not done. Wait.\"."))),
            (
                "Woken for one turn to answer mail (paused by parent)".into(),
                "paused"
            )
        );
        assert_eq!(
            answer_run("Read the mail below."),
            ("Woken for one turn to answer mail".into(), "where it was")
        );
    }

    #[test]
    fn an_agent_paused_because_its_chat_cannot_run_shows_the_problem() {
        let id = SessionId::new();
        let mut agent = AgentRecord {
            context: None,
            model_approval_required: false,
            id,
            parent_id: SessionId::new(),
            root_id: SessionId::new(),
            branch_id: BranchId::new(),
            parent_goal: None,
            depth: 1,
            objective: "Read the fixture.".into(),
            model: "fixture".into(),
            permissions: AgentPermissions::FULL,
            workspace: AgentWorkspace::Shared,
            state: AgentState::Paused,
            reason: Some("working directory missing: /gone".into()),
            result: None,
            revision: 2,
            created_at: 1,
            updated_at: 2,
            assignment_event: 0,
            pause_cause: Some(PauseCause::Environment),
        };
        assert_eq!(
            agent_state(&agent),
            "paused until its chat can run (working directory missing: /gone)"
        );
        agent.reason = None;
        assert_eq!(agent_state(&agent), "paused until its chat can run");
    }

    #[test]
    fn badges_count_each_kind() {
        assert_eq!(resume_badges(&MailBadges::default()), "");
        assert_eq!(
            resume_badges(&MailBadges {
                held: 2,
                open_questions: 1,
                deferred: 1,
                mail_turns: 3,
            }),
            "2 held messages · 1 open question · 1 deferred wake · 3 turns started by agent mail"
        );
    }
}
