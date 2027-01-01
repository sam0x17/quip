//! Ground the first resumed turn in journal receipts. The handoff, saved
//! notes and tool output text can all repeat the same mistaken claim.

use super::*;
use std::path::Path;

#[derive(Default)]
pub(super) struct Receipts(BTreeMap<NodeId, Action>);

enum Action {
    Notes,
    File,
    Shell,
}

impl Receipts {
    pub(super) fn observe(&mut self, tool: &ToolInvocation) {
        if tool.state == ToolState::Settled
            && let Some(id) = tool.result_node_id
            && let Some(outcome) = &tool.outcome
            && let Some(action) = action(&tool.name, outcome)
        {
            self.0.insert(id, action);
        }
    }

    pub(super) fn append_hint(&self, hint: &mut String, newer: &[NodeId]) {
        use std::fmt::Write;
        let (mut notes, mut files, mut shells) = (0, 0, 0);
        for id in newer {
            match self.0.get(id) {
                Some(Action::Notes) => notes += 1,
                Some(Action::File) => files += 1,
                Some(Action::Shell) => shells += 1,
                None => {}
            }
        }
        write!(hint, "\n[Quip] This run since compaction (confirmed edit/write changes to MEMORY.md={notes}, \
            other files={files}, foreground commands exiting zero={shells}). \
            Earlier actions are excluded. Exit codes alone cannot confirm completion. \
            Check original results in read_history before retrying, saving or reporting disputed claims. \
            Verify files, commits and remote refs. Use only verified hashes. Correct unsupported notes. \
            Leave unknown outcomes open. Continue unfinished work.").unwrap();
    }
}

// Require Quip's structured evidence. Never quote paths, arguments, output
// or claims made by the summary model. A no-op write is not a change.
fn action(name: &str, outcome: &ToolOutcome) -> Option<Action> {
    let data = &outcome.structured_content;
    if outcome.is_error || data["outcome_unknown"] == true {
        return None;
    }
    match name {
        "write" | "edit" if data["artifact_version"]["content_changed"] == true => {
            let path = Path::new(data["artifact_version"]["path"].as_str()?);
            if path.file_name()? == "MEMORY.md" {
                (data["memory_sync_failed"] != true).then_some(Action::Notes)
            } else {
                Some(Action::File)
            }
        }
        "bash"
            if data["exit_code"] == 0
                && data["job"].is_null()
                && data["timed_out"] != true
                && data["output_limit"] != true =>
        {
            Some(Action::Shell)
        }
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn unconfirmed_changes_and_detached_shells_do_not_count() {
        let mut outcome = ToolOutcome {
            content: vec![ContentBlock::text("Pushed and saved the plan.")],
            is_error: false,
            structured_content: json!({}),
        };
        for details in [
            json!({}),
            json!({"artifact_version":{"path":"/project/plan","content_changed":false}}),
            json!({"artifact_version":{"path":"/project/plan","content_changed":true},"outcome_unknown":true}),
            json!({"artifact_version":{"path":"/project/MEMORY.md","content_changed":true},"memory_sync_failed":true}),
        ] {
            outcome.structured_content = details;
            assert!(action("write", &outcome).is_none());
        }
        for details in [
            json!({"exit_code":1}),
            json!({"exit_code":0,"job":"background"}),
            json!({"exit_code":0,"timed_out":true}),
            json!({"exit_code":0,"outcome_unknown":true}),
            json!({"exit_code":0,"output_limit":true}),
        ] {
            outcome.structured_content = details;
            assert!(action("bash", &outcome).is_none());
        }
        // Saving the chat notes may fail independently of the actual tool.
        outcome.structured_content = json!({"memory_sync_failed":true,
            "artifact_version":{"path":"/project/plan","content_changed":true}});
        assert!(matches!(action("edit", &outcome), Some(Action::File)));
        outcome.structured_content = json!({"exit_code":0, "memory_sync_failed":true});
        assert!(matches!(action("bash", &outcome), Some(Action::Shell)));
        outcome.is_error = true;
        assert!(action("bash", &outcome).is_none());
    }
}
