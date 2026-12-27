//! A parent's read-only view of a direct assignment and its active branch.

use super::*;
use quip_agent::redact::SecretRedactor;
use serde_json::{Value, json};

/// Bind progress and history to the same child in one journal job. Only the
/// child's own branch is eligible, even if it is reviewing another branch.
pub(super) fn snapshot(
    store: &Store,
    parent: SessionId,
    id: AgentId,
) -> quip_store::Result<Option<(Branch, Value)>> {
    let child = match direct_child(store, parent, id) {
        Ok(child) => child,
        Err(StoreError::Invalid(_) | StoreError::NotFound { .. }) => return Ok(None),
        Err(error) => return Err(error),
    };
    let owner = store.get_session(parent)?;
    let chat = store.get_session(id)?;
    // Worktrees may have different directories. A separately refreshed
    // environment, however, is outside the parent's credential filter.
    if child.id != id
        || chat.id != id
        || owner.id != parent
        || owner.archived
        || chat.archived
        || chat.parent_id != Some(parent)
        || chat.root_id != owner.root_id
        || chat.root_id != child.root_id
        || chat.environment != owner.environment
        || chat.active_branch != child.branch_id
    {
        return Ok(None);
    }
    let branch = store.get_branch(chat.active_branch)?;
    if branch.session_id != id || branch.id != child.branch_id {
        return Ok(None);
    }
    let run = store.active_run(id)?;
    if run
        .as_ref()
        .is_some_and(|r| r.session_id != id || r.branch_id != branch.id)
    {
        return Ok(None);
    }
    // An answer turn temporarily works on a paused or finished assignment.
    let answering = match &run {
        Some(r) if matches!(r.state, RunState::Running | RunState::Waiting) => {
            store.answer_run(r.id)?.is_some()
        }
        _ => false,
    };
    let wait = store.agent_wait(id)?.map(|wait| {
        let kind = match wait {
            AgentWait::Timer { .. } => "timer",
            AgentWait::Child { .. } => "child",
            AgentWait::Answer { .. } => "answer",
        };
        json!({"kind": kind, "timeout_seconds": wait.timeout_seconds()})
    });
    // A reason can contain a user message, a path or a provider diagnostic.
    // Only publish known scheduler descriptions.
    let reason = child.reason.as_deref().filter(|reason| {
        matches!(
            *reason,
            "awaiting delegated work"
                | "awaiting answer"
                | "background command running"
                | "child turn finished without a report"
                | REQUESTED_PAUSE_REASON
                | REQUESTED_CANCELLATION_REASON
        )
    });
    let preferences = store.chat_model_preferences(id)?;
    let model = preferences.model.as_ref().unwrap_or(&child.model);
    let summary = json!({
        "agent_id": id, "name": chat.name, "objective": child.objective, "model": model,
        "state": child.state, "reason": reason, "pause_cause": child.paused_by(),
        "created_at": child.created_at, "updated_at": child.updated_at.max(chat.updated_at),
        "answering": answering, "wait": wait,
        "background_job_running": store.running_job(id)?.is_some(),
        "run": run.as_ref().map(|run| activity(store, run)).transpose()?,
    });
    Ok(Some((branch, summary)))
}

fn activity(store: &Store, run: &Run) -> quip_store::Result<Value> {
    const LIMIT: u32 = 8;
    let tools = store.unsettled_tool_names(run.id, LIMIT + 1)?;
    let more = tools.len() > LIMIT as usize;
    let pending: Vec<_> = tools
        .into_iter()
        .take(LIMIT as usize)
        .map(|(name, state)| json!({"name": name, "state": state}))
        .collect();
    let retry = run.model_retry.as_ref().map(|r| {
        json!({
            "attempt": r.attempt, "max_attempts": r.max_attempts,
            "cause": r.cause, "status": r.status,
        })
    });
    Ok(json!({
        "state": run.state, "attempt_started_at": run.attempt_started_at,
        "pause_requested": run.pause_requested, "model_retry": retry,
        "pending_tools": pending, "more_pending_tools": more,
    }))
}

/// Apply the agent list's preview length only after redacting complete
/// strings. Even a field name may have changed during redaction.
pub(super) fn preview(value: &mut Value, secrets: Option<&SecretRedactor>) {
    if let Some(secrets) = secrets {
        secrets.redact_json(value);
    }
    limit_previews(value);
}

fn limit_previews(value: &mut Value) {
    match value {
        Value::String(text) => {
            if let Some((end, _)) = text.char_indices().nth(512) {
                text.truncate(end);
            }
        }
        Value::Object(fields) => fields.values_mut().for_each(limit_previews),
        Value::Array(items) => items.iter_mut().for_each(limit_previews),
        _ => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn redacts_across_the_preview_boundary_including_tool_names() {
        let secrets = SecretRedactor::new(
            [("FIXTURE_API_TOKEN", "sample-key-123456789")],
            &Default::default(),
        );
        let text = format!("{}sample-key-123456789", "é".repeat(502));
        let mut summary = json!({
            "objective": text,
            "run": {"pending_tools": [{"name": text}]},
        });
        preview(&mut summary, Some(&secrets));
        let objective = summary["objective"].as_str().unwrap();
        assert_eq!(objective.chars().count(), 512);
        assert!(!objective.contains("sample"));
        assert_eq!(summary["run"]["pending_tools"][0]["name"], objective);
    }
}
