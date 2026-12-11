use quip_types::{GoalCard, GoalId, GoalRecord, GoalSlot, GoalSpec, GoalStatusKind, GoalView};
use std::fmt::Write;

pub(crate) const HELP: &str =
    "+/goal <objective>  Start a goal. Add criteria on lines beginning with `- `.
/goal status [goal-id]  Show the active goal or a specific goal.
/goal list [after-id]  List goals in this chat.
/goal edit <objective>  Revise the goal. Include criteria to revise them.
/goal replace <objective>  Replace the active goal after its turn settles.
/goal queue <objective>  Start after the active goal.
/goal pause [goal-id]  Pause a goal and interrupt its turn.
/goal resume [work-item]  Resume the active goal, or retry an exhausted item or one waiting for a permission.
/goal cancel [goal-id]  Cancel a goal.
/goal reopen <goal-id>  Reopen a completed or cancelled goal.";

pub(crate) enum Action {
    Help,
    Status(Option<GoalId>),
    List(Option<GoalId>),
    Create(GoalSpec),
    Queue(GoalSpec),
    Change(Option<GoalId>, Change),
}

pub(crate) enum Change {
    Edit(GoalSpec),
    Replace(GoalSpec),
    Pause,
    Resume(Option<u64>),
    Cancel,
    Reopen,
}

impl Action {
    pub(crate) fn parse(argument: &str) -> Result<Self, &'static str> {
        let (verb, rest) = argument
            .split_once(char::is_whitespace)
            .map_or((argument, ""), |(verb, rest)| (verb, rest.trim()));
        Ok(match verb {
            "help" | "-h" | "--help" => {
                if !rest.is_empty() {
                    return Err("Use /goal help without arguments.");
                }
                Self::Help
            }
            "" | "status" => Self::Status(optional_id(rest)?),
            "list" => Self::List(optional_id(rest)?),
            "start" | "create" => Self::Create(spec(rest)?),
            "queue" => Self::Queue(spec(rest)?),
            "edit" => Self::Change(None, Change::Edit(spec(rest)?)),
            "replace" => Self::Change(None, Change::Replace(spec(rest)?)),
            "pause" => Self::Change(optional_id(rest)?, Change::Pause),
            "resume" => Self::Change(
                None,
                Change::Resume(if rest.is_empty() {
                    None
                } else {
                    Some(
                        rest.parse()
                            .ok()
                            .filter(|id| *id > 0)
                            .ok_or("Use /goal resume [work-item], with a positive work-item ID.")?,
                    )
                }),
            ),
            "cancel" => Self::Change(optional_id(rest)?, Change::Cancel),
            "reopen" => Self::Change(
                Some(
                    optional_id(rest)?
                        .ok_or("Use /goal reopen <goal-id>. Find IDs with /goal list.")?,
                ),
                Change::Reopen,
            ),
            _ => Self::Create(spec(argument)?),
        })
    }
}

fn optional_id(text: &str) -> Result<Option<GoalId>, &'static str> {
    if text.is_empty() {
        return Ok(None);
    }
    text.parse()
        .map(Some)
        .map_err(|_| "Expected a goal ID. Find IDs with /goal list.")
}

fn spec(text: &str) -> Result<GoalSpec, &'static str> {
    // Bound the input before splitting it and before queuing a durable mutation.
    if text.len() > 100 * 1024 {
        return Err("Goal objectives and acceptance criteria must fit in 100 KiB.");
    }
    let (objective, criteria) = match text.split_once("\n- ") {
        Some((objective, rest)) => {
            let mut criteria = Vec::new();
            let mut lines = rest.lines();
            criteria.push(lines.next().unwrap_or_default().trim().to_owned());
            for line in lines.filter(|line| !line.trim().is_empty()) {
                let criterion = line
                    .strip_prefix("- ")
                    .ok_or("Start each acceptance criterion with `- ` on its own line.")?;
                criteria.push(criterion.trim().to_owned());
            }
            if criteria.iter().any(String::is_empty) {
                return Err("Each acceptance criterion needs text after `- `.");
            }
            (objective, criteria)
        }
        None => (text, Vec::new()),
    };
    if objective.trim().is_empty() {
        return Err("Enter a goal objective. See /goal help.");
    }
    Ok(GoalSpec {
        objective: objective.trim().to_owned(),
        criteria,
    })
}

pub(crate) fn status_label(status: GoalStatusKind) -> &'static str {
    match status {
        GoalStatusKind::Running => "running",
        GoalStatusKind::Waiting => "waiting",
        GoalStatusKind::Paused => "paused",
        GoalStatusKind::Blocked => "blocked",
        GoalStatusKind::Complete => "complete",
        GoalStatusKind::Cancelled => "cancelled",
    }
}

/// The goal row's status, with what blocked work needs.
pub(crate) fn card_status(card: &GoalCard) -> String {
    match &card.blocked_on {
        Some(needs) if card.status == GoalStatusKind::Blocked => {
            format!("{}: {needs}", status_label(card.status))
        }
        _ => status_label(card.status).to_owned(),
    }
}

pub(crate) fn record_status(record: &GoalRecord) -> &'static str {
    if record.slot == GoalSlot::Queued {
        "queued"
    } else {
        status_label(record.checkpoint.status)
    }
}

pub(crate) fn details(view: &GoalView) -> String {
    let mut message = format!(
        "Goal {} · {} · revision {}\n{}",
        record_status(&view.record),
        view.record.id,
        view.record.revision,
        view.spec.objective
    );
    if let Some(reason) = &view.reason
        && view.record.slot != GoalSlot::Queued
    {
        let _ = write!(message, "\n{reason}");
    }
    for (index, criterion) in view.spec.criteria.iter().enumerate() {
        let _ = write!(message, "\n{}. {criterion}", index + 1);
    }
    for item in &view.work_items {
        let _ = write!(
            message,
            "\nWork item {} · {} · {} unchanged attempts",
            item.id, item.label, item.consecutive_unchanged
        );
    }
    message
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_goal_row_says_what_blocked_work_needs() {
        let mut card = GoalCard {
            objective: "Ship it".into(),
            status: GoalStatusKind::Blocked,
            blocked_on: Some("needs shell commands".into()),
        };
        assert_eq!(card_status(&card), "blocked: needs shell commands");
        card.status = GoalStatusKind::Paused;
        assert_eq!(card_status(&card), "paused");
        card.blocked_on = None;
        card.status = GoalStatusKind::Blocked;
        assert_eq!(card_status(&card), "blocked");
    }

    #[test]
    fn goal_commands_keep_multiline_objectives_and_explicit_criteria() {
        let Action::Create(spec) =
            Action::parse("Ship λ\nafter review\n- Tests pass\n- Docs match").unwrap()
        else {
            panic!("expected goal creation");
        };
        assert_eq!(spec.objective, "Ship λ\nafter review");
        assert_eq!(spec.criteria, ["Tests pass", "Docs match"]);
        assert!(Action::parse("edit Ship λ\n- Tests pass\nmissing bullet").is_err());
        let Action::Create(spec) = Action::parse("create Pause the rollout").unwrap() else {
            panic!("expected explicit goal creation");
        };
        assert_eq!(spec.objective, "Pause the rollout");
    }

    #[test]
    fn control_arguments_cannot_accidentally_start_goals() {
        assert!(matches!(Action::parse(""), Ok(Action::Status(None))));
        assert!(matches!(
            Action::parse("resume 7"),
            Ok(Action::Change(None, Change::Resume(Some(7))))
        ));
        assert!(Action::parse("pause extra").is_err());
        assert!(Action::parse("resume 0").is_err());
        assert!(Action::parse("reopen").is_err());
    }
}
