//! Saved chats get an ordinary temporary Markdown file. A user-approved
//! migration reviewer has a narrower scope than ordinary research agents.

use super::{Executor, ToolError, ToolResult, history::review::Progress, tool_effect};
use crate::{redact::SecretRedactor, secrets::KnownSecrets};
use quip_tools::native::Cancellation;
use quip_types::{AgentFileAccess, AgentPermissions, ContentBlock, EffectKind, ToolDefinition};
use serde_json::{Value, json};
use std::{fs, os::unix::fs::MetadataExt, path::Path};

pub(super) const FINISH_REVIEW: &str = "finish_memory_review";
const MAX_SUMMARY_BYTES: usize = 24 * 1024;

/// Local search terms for this preview only. A summary can name the topic even
/// when the last request predates several checkpoints. It proves no claims.
pub(super) fn recall_queries(projection: &crate::context::NativeProjection) -> Vec<String> {
    use crate::untrusted::{MessageOrigin, Provenance};
    use quip_types::Role;

    // Assistant messages inside imports can have ordinary assistant provenance.
    // Only consult the native chat after the last closed import.
    if projection.messages.len() != projection.provenance.len()
        || projection.import_notices.len() > projection.import_ends.len()
    {
        return Vec::new();
    }
    let start = projection
        .import_ends
        .last()
        .copied()
        .flatten()
        .map_or(0, |i| i + 1);
    let mut request = None;
    let mut assistant = None;
    // Use only native conversation text. Stop at the latest request to avoid
    // using an unrelated previous answer. Never search on raw mail, tool
    // arguments, results, hidden reasoning or imported messages.
    for (message, source) in projection
        .messages
        .iter()
        .zip(&projection.provenance)
        .skip(start)
        .rev()
    {
        if *source == Provenance::new(MessageOrigin::User) && message.role == Role::User {
            request = match message.content.as_slice() {
                [ContentBlock::Text { text, .. }] => Some(text),
                _ => None,
            };
            break;
        }
        if assistant.is_none()
            && *source == Provenance::new(MessageOrigin::Assistant)
            && message.role == Role::Assistant
        {
            assistant = message.content.iter().rev().find_map(|block| match block {
                ContentBlock::Text { text, .. } if !text.trim().is_empty() => Some(text),
                _ => None,
            });
        }
    }
    // The previous user turn can be hours old. Prefer unresolved questions
    // over the much longer list of finished work in a rolling summary.
    let summary = projection
        .checkpoint_summary
        .as_deref()
        .filter(|_| projection.import_notices.is_empty() && projection.import_ends.is_empty())
        .unwrap_or_default();
    let pending = crate::compaction::pending_topic(summary);
    let open = summary
        .lines()
        .filter_map(open_topic)
        .take(4)
        .collect::<Vec<_>>();
    let prior = projection
        .checkpoint_user_turns
        .last()
        .filter(|_| request.is_none());
    let prior_first = open.is_empty() && pending.is_none();
    if prior_first && request.is_none() {
        request = prior;
    }
    let mut queries: Vec<String> = [request, assistant]
        .into_iter()
        .flatten()
        .map(|text| text.chars().take(1024).collect())
        .collect();
    // Local selection gives the first query extra weight. Keep a new
    // request first. Otherwise prefer unfinished work to the latest recap.
    if let Some(topic) = pending {
        queries.insert(usize::from(request.is_some()), topic);
    }
    if !open.is_empty() {
        queries.push(open.join("\n"));
    } else if !summary.is_empty() {
        let start = summary.char_indices().nth_back(1024).map_or(0, |(i, _)| i);
        queries.push(summary[start..].to_owned());
    }
    if !prior_first && let Some(prior) = prior {
        queries.push(prior.chars().take(1024).collect());
    }
    queries
}

fn open_topic(line: &str) -> Option<String> {
    let marker = line
        .split(|c: char| !c.is_alphabetic())
        .find(|word| {
            [
                "unknown",
                "unclear",
                "unconfirmed",
                "unidentified",
                "unsure",
                "uncertain",
                "unverified",
                "missing",
            ]
            .iter()
            .any(|term| word.eq_ignore_ascii_case(term))
        })
        .unwrap_or("?");
    let index = line.find(marker)?;
    let start = line[..index]
        .char_indices()
        .nth_back(256)
        .map_or(0, |(i, _)| i);
    Some(line[start..].chars().take(512).collect())
}

// The approved migration already supplies its own chronological review instructions.
pub(super) fn guidance(migration: bool, access: AgentFileAccess) -> &'static str {
    if migration {
        "Quip saves edits. Keep concise Markdown on durable decisions, reasons, sources and corrections. Index long notes at the top. Update or remove stale notes. No secrets, raw logs or temporary tasks. "
    } else if access == AgentFileAccess::ReadWrite {
        "Quip saves edits. It checks this file after shell commands. Check sync warnings. \
         Missing text alone cannot prove an overwrite. The preview can end mid-section. \
         First search MEMORY.md and read the relevant lines. Verify corrections and live state. \
         Put preferences and stable environment facts before any index. Replace stale claims. \
         Keep one entry per topic with scope, reason and source. Honor requests to remember or forget. \
         Skip edits for routine work. No secrets, logs or backups. "
    } else {
        ""
    }
}

/// Only a new, explicitly approved review has this tool. Never include it
/// in the default coordination catalog or let a model select its target.
pub(super) fn finish_definition() -> ToolDefinition {
    ToolDefinition {
        name: FINISH_REVIEW.into(),
        description: "After the full overview and MEMORY.md edits, call alone to submit the parent summary (up to 24 KiB). Include ## Pending work among the opening sections, one '- [stable-key] task, status and next check' per unfinished request. Prefix the current task with ACTIVE, its last verified result and next unfinished step. Mark stalled tasks BLOCKED with the prerequisite. Follow-ups add work unless cancelled or replaced. Keep intent, rules, decisions and current state. Omit secrets and logs. Report after acceptance.".into(),
        parameters: json!({
            "type": "object",
            "properties": {"summary": {"type": "string", "minLength": 1, "maxLength": MAX_SUMMARY_BYTES}},
            "required": ["summary"],
            "additionalProperties": false
        }),
    }
}

pub(super) fn size_error(
    args: &Value,
    policy: crate::compaction::CompactionPolicy,
) -> Option<String> {
    let text = args["summary"].as_str()?;
    let bytes = crate::compaction::bytes_within(policy.summary_ceiling());
    (text.len() as u64 > bytes).then(|| format!(
        "Shorten the handoff to at most {bytes} UTF-8 bytes for this context window. Keep ## Pending work with a separate '- [stable-key] task' line for every unfinished request. Keep ACTIVE with the last verified result and next step, and BLOCKED with the prerequisite. Keep decisions, user instructions and next steps."
    ))
}

pub(super) fn summary_error(
    args: &Value,
    secrets: Option<&SecretRedactor>,
) -> Option<&'static str> {
    let Some(summary) = args
        .as_object()
        .filter(|fields| fields.len() == 1)
        .and_then(|fields| fields.get("summary")?.as_str())
    else {
        return Some("Pass only a summary string. Quip selects the approved parent.");
    };
    if summary.len() > MAX_SUMMARY_BYTES
        || crate::compaction::validate_review_summary(summary).is_err()
    {
        return Some(
            "Use a nonempty summary of at most 24 KiB. Omit control characters, model delimiters and Quip notices.",
        );
    }
    if KnownSecrets::default().redact_generated(summary) != summary
        || secrets.is_some_and(|known| known.redact(summary) != summary)
    {
        return Some("Remove credentials from the summary before submitting it.");
    }
    None
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Access {
    Disabled,
    Available,
    Migration,
}

// Native file tools accept one optional @ before the path. Match that
// spelling when detecting stale copies and reporting a failed save. The
// migration reviewer's narrower exact-path grant remains separate.
pub(super) fn native_path(args: &Value) -> Option<&Path> {
    let path = args["path"].as_str()?;
    Some(Path::new(path.strip_prefix('@').unwrap_or(path)))
}

impl Executor {
    pub(super) fn supports_memory(&self) -> bool {
        !self.private
            && self
                .coordinated
                .as_ref()
                .is_some_and(|tools| tools.supports_memory())
    }

    pub(super) fn memory_migration(&self) -> bool {
        self.coordinated
            .as_ref()
            .is_some_and(|tools| tools.memory_migration())
    }

    pub(super) fn can_finish_review(&self) -> bool {
        self.memory_migration()
            && self.review_path().is_some()
            && self.coordinated.as_ref().is_some_and(|tools| {
                tools.review_checkpoint_enabled()
                    && tools
                        .migration_branch()
                        .is_some_and(|branch| branch.head.is_some())
            })
    }

    /// This tool only prepares a draft. The daemon can publish it after
    /// successful child completion, from the appended journal receipt.
    pub(super) fn finish_review(
        &self,
        progress: Progress,
        cancellation: &Cancellation,
    ) -> Result<ToolResult, ToolError> {
        if !self.safe_review_file() {
            return Err(ToolError::Refused(
                "The approved MEMORY.md is unavailable or unsafe. Stop and report the problem."
                    .into(),
            ));
        }
        let tools = self
            .coordinated
            .as_ref()
            .ok_or_else(|| ToolError::Refused("The approved review is unavailable.".into()))?;
        accept_draft(progress, cancellation, || tools.sync_memory())
    }

    pub(super) fn memory_access(&self, permissions: Option<AgentPermissions>) -> Access {
        if self.memory_migration() {
            Access::Migration
        } else if self.supports_memory()
            && permissions.is_none_or(|p| p.files != AgentFileAccess::None)
        {
            Access::Available
        } else {
            Access::Disabled
        }
    }

    pub(super) fn review_path(&self) -> Option<&Path> {
        let path = self.coordinated.as_ref()?.memory_path()?;
        (self.supports_memory() && path.is_absolute() && path.file_name()? == "MEMORY.md")
            .then_some(path)
    }

    /// Pending calls can survive a pause while the disposable directory
    /// does not. Never let a native write recreate a retired working path.
    pub(super) fn expired_notes_path(&self, name: &str, args: &Value) -> bool {
        if !matches!(name, "read" | "grep" | "edit" | "write") {
            return false;
        }
        let Some(path) = native_path(args) else {
            return false;
        };
        let Some(dir) = path.parent() else {
            return false;
        };
        path.file_name().is_some_and(|n| n == "MEMORY.md")
            && dir
                .file_name()
                .and_then(|s| s.to_str())
                .is_some_and(|s| s.starts_with("quip-memory-"))
            && self.review_path() != Some(path)
            && dir.parent().is_some_and(|root| {
                let tmp = std::env::temp_dir();
                root == tmp || tmp.canonicalize().is_ok_and(|p| p == root)
            })
    }

    /// Check the exact argument before start and again on the blocking
    /// worker, after restoring any neutralised control tokens. No path
    /// expansion, blob reads, directory search or alternate spelling.
    pub(super) fn permits_review_call(&self, name: &str, args: &Value) -> bool {
        match name {
            FINISH_REVIEW => self.can_finish_review(),
            "agent_send" => {
                !self.can_finish_review()
                    && plain_result(args)
                    && self
                        .coordinated
                        .as_ref()
                        .and_then(|tools| tools.migration_branch())
                        .is_some_and(|branch| args["recipient"] == branch.session_id.to_string())
            }
            "read_history" => {
                self.supports_memory()
                    && self
                        .coordinated
                        .as_ref()
                        .is_some_and(|tools| tools.migration_branch().is_some())
            }
            "read" | "grep" | "write" | "edit" => self.review_path().is_some_and(|path| {
                path.to_str()
                    .is_some_and(|expected| args["path"] == expected)
                    && args.get("blob").is_none()
                    && args.get("glob").is_none()
            }),
            _ => false,
        }
    }

    /// The working directory is private. The reviewer has no shell or
    /// operations that can create a link. Refuse a replaced working path
    /// immediately before the native file operation.
    pub(super) fn safe_review_file(&self) -> bool {
        self.review_path().is_some_and(safe_file)
    }

    /// The blocking worker runs this even for a failed shell command,
    /// which may have successfully edited the file before it exited.
    pub(super) fn sync_after_native_tool(
        &self,
        name: &str,
        edits_notes: bool,
        result: Result<ToolResult, ToolError>,
    ) -> Result<ToolResult, ToolError> {
        let Some(coordinator) = &self.coordinated else {
            return result;
        };
        if !self.supports_memory() || coordinator.memory_path().is_none() {
            return result;
        }
        let Err(reason) = coordinator.sync_memory() else {
            return result;
        };
        let warning = format!(
            "[Quip] Could not sync MEMORY.md. {reason} Check the notes before retrying. Do not repeat completed work."
        );
        // Keep both the event and its actual outcome. In particular, an
        // uncertain command must never turn into a retryable refusal.
        match result {
            Ok(mut result) => {
                let status =
                    if result.is_error || result.structured_content["outcome_unknown"] == true {
                        "The reported tool outcome still applies."
                    } else {
                        "The tool itself succeeded."
                    };
                result
                    .content
                    .push(ContentBlock::text(format!("{warning} {status}")));
                if result.structured_content.is_object() || result.structured_content.is_null() {
                    result.structured_content["memory_sync_failed"] = true.into();
                }
                // Only a direct memory edit depends on persistence for
                // success. Preserve the status of every unrelated action.
                result.is_error |= edits_notes;
                Ok(result)
            }
            Err(ToolError::Refused(reason)) => {
                Err(ToolError::Refused(format!("{reason}\n{warning}")))
            }
            Err(ToolError::Uncertain(reason)) => {
                Err(ToolError::Uncertain(format!("{reason}\n{warning}")))
            }
            Err(error) if tool_effect(name) != EffectKind::ReadOnly => {
                Err(ToolError::Uncertain(format!("{error}\n{warning}")))
            }
            Err(error) => Err(ToolError::Refused(format!("{error}\n{warning}"))),
        }
    }
}

fn accept_draft(
    progress: Progress,
    cancellation: &Cancellation,
    sync: impl FnOnce() -> Result<(), String>,
) -> Result<ToolResult, ToolError> {
    if progress.batched {
        return Err(ToolError::Refused(
            "Read the other tool results first. Call finish_memory_review on its own in a new response.".into(),
        ));
    }
    if progress.submitted {
        return Err(ToolError::Refused(
            "Quip already accepted a summary. Finish with a short report to your parent.".into(),
        ));
    }
    if !progress.exhausted {
        return Err(ToolError::Refused(
            "Continue the approved history overview with read_history({}) until you reach the end."
                .into(),
        ));
    }
    if cancellation.is_cancelled() {
        return Err(ToolError::Cancelled);
    }
    sync().map_err(|reason| ToolError::Refused(format!("Could not save MEMORY.md. {reason}")))?;
    if cancellation.is_cancelled() {
        return Err(ToolError::Cancelled);
    }
    let mut result = ToolResult::text(
        "Draft accepted. Finish now with a short report to your parent, including any gaps.",
    );
    result.structured_content = json!({"memory_review_ready": true});
    Ok(result)
}

fn safe_file(path: &Path) -> bool {
    let Some(parent) = path.parent() else {
        return false;
    };
    let (Ok(dir), Ok(file)) = (fs::symlink_metadata(parent), fs::symlink_metadata(path)) else {
        return false;
    };
    dir.is_dir()
        && dir.mode() & 0o077 == 0
        && file.is_file()
        && file.nlink() == 1
        && file.uid() == dir.uid()
        && file.dev() == dir.dev()
        && fs::canonicalize(path).is_ok_and(|target| target == path)
}

pub(super) fn allows(name: &str) -> bool {
    matches!(
        name,
        "read" | "grep" | "write" | "edit" | "read_history" | "agent_send" | FINISH_REVIEW
    )
}

fn plain_result(args: &Value) -> bool {
    args["kind"] == "result"
        && args["recipient"].is_string()
        && args["reply_to"].is_null()
        && args
            .get("attachments")
            .is_none_or(|value| value.as_array().is_some_and(Vec::is_empty))
}

/// Never put a temporary filename in a saved tool definition.
pub(super) fn restrict_definition(tool: &mut ToolDefinition) {
    if !matches!(tool.name.as_str(), "read" | "grep" | "write" | "edit") {
        return;
    }
    tool.description
        .push_str(" Use only the current absolute MEMORY.md working path.");
    if matches!(tool.name.as_str(), "read" | "grep") {
        let schema = &mut tool.parameters;
        if let Some(fields) = schema["properties"].as_object_mut() {
            fields.remove("blob");
            fields.remove("glob");
        }
        if let Some(properties) = schema.as_object_mut() {
            properties.remove("oneOf");
        }
        schema["required"] = if tool.name == "read" {
            json!(["path"])
        } else {
            json!(["path", "pattern"])
        };
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pending_topic_survives_a_long_recap_and_a_new_request() {
        use crate::untrusted::{MessageOrigin, Provenance};
        use quip_types::{Message, Role};

        let mut projection = crate::context::NativeProjection {
            messages: vec![Message::text(Role::User, "Compare dates.")],
            provenance: vec![Provenance::new(MessageOrigin::User)],
            checkpoint_summary: Some(format!(
                "## Pending work\n- [atlas] Verify the timer.\n- [map] Check labels.\n\n{}",
                "Other work finished. ".repeat(200)
            )),
            ..Default::default()
        };
        let queries = recall_queries(&projection);
        assert_eq!(queries[0], "Compare dates.");
        assert!(
            queries
                .iter()
                .any(|q| q.contains("atlas") && q.contains("Verify the timer."))
        );
        projection.import_ends.push(None);
        assert_eq!(recall_queries(&projection), ["Compare dates."]);
    }

    #[test]
    fn active_work_guides_recall_until_a_new_direct_request_arrives() {
        use crate::untrusted::{MessageOrigin, Provenance};
        use quip_types::{Message, Role};

        let mut projection = crate::context::NativeProjection {
            checkpoint_summary: Some(
                "## Pending work\n- [survey] BLOCKED Waiting for samples.\n- [build] ACTIVE Check both projects.".into(),
            ),
            checkpoint_user_turns: vec!["Look for samples.".into()],
            ..Default::default()
        };
        let queries = recall_queries(&projection);
        assert!(queries[0].contains("build"));
        assert!(!queries[0].contains("survey"));
        projection
            .messages
            .push(Message::text(Role::User, "Hold both builds."));
        projection
            .provenance
            .push(Provenance::new(MessageOrigin::User));
        let updated = recall_queries(&projection);
        assert_eq!(updated[0], "Hold both builds.");
        assert_eq!(updated[1], queries[0]);
    }

    #[test]
    fn memory_recall_keeps_the_first_pending_key_beside_open_questions() {
        let mut projection = crate::context::NativeProjection {
            checkpoint_summary: Some(format!(
                "## Pending work\n- [atlas-timer] Check read_history.\n\nWhich build?\n{}",
                "Done. ".repeat(300)
            )),
            ..Default::default()
        };
        let queries = recall_queries(&projection);
        assert!(queries.contains(&"atlas-timer".to_owned()));
        assert!(queries.contains(&"Which build?".to_owned()));
        projection
            .checkpoint_summary
            .as_mut()
            .unwrap()
            .insert_str(0, "Quoted example\n");
        assert_eq!(recall_queries(&projection), ["Which build?"]);
    }

    #[test]
    fn review_submission_and_shortening_keep_the_pending_list() {
        let policy = crate::compaction::CompactionPolicy::for_capacity(65_536, 4096).unwrap();
        let refusal = size_error(&json!({"summary":"猫".repeat(5000)}), policy).unwrap();
        for message in [finish_definition().description, refusal] {
            assert!(message.contains("## Pending work"));
            assert!(message.contains("[stable-key]"));
            assert!(message.contains("ACTIVE"));
            assert!(message.contains("BLOCKED"));
        }
    }

    #[test]
    fn memory_search_uses_recent_native_text_and_checkpoint_topics_only() {
        use crate::untrusted::{MessageOrigin, Provenance};
        use quip_types::{Message, Role};

        let mut projection = crate::context::NativeProjection {
            checkpoint_user_turns: vec!["prior request".into()],
            checkpoint_summary: Some("recent topic".into()),
            ..Default::default()
        };
        assert_eq!(
            recall_queries(&projection),
            ["prior request", "recent topic"]
        );
        for (origin, role, text) in [
            (MessageOrigin::Assistant, Role::Assistant, "previous topic"),
            (MessageOrigin::User, Role::User, "current request"),
            (MessageOrigin::Assistant, Role::Assistant, "current answer"),
            (MessageOrigin::Imported, Role::Assistant, "unrelated answer"),
            (MessageOrigin::ToolResult, Role::Tool, "command result"),
            (MessageOrigin::Mail, Role::User, "external message"),
        ] {
            projection.messages.push(Message::text(role, text));
            projection.provenance.push(Provenance::new(origin));
        }
        assert_eq!(
            recall_queries(&projection),
            ["current request", "current answer", "recent topic"]
        );
        projection.checkpoint_summary = Some(format!(
            "{}\nService schedule unknown.\n{}",
            "Done. ".repeat(500),
            "Other work. ".repeat(500)
        ));
        assert_eq!(
            recall_queries(&projection),
            [
                "current request",
                "current answer",
                "Service schedule unknown."
            ]
        );
        projection.messages.clear();
        projection.provenance.clear();
        assert_eq!(
            recall_queries(&projection),
            ["Service schedule unknown.", "prior request"]
        );
        let line = format!("{}Atlas schedule unknown.", "Past work. ".repeat(200));
        assert!(open_topic(&line).unwrap().contains("Atlas schedule"));
        projection
            .provenance
            .push(Provenance::new(MessageOrigin::Mail));
        assert!(recall_queries(&projection).is_empty());
    }

    #[test]
    fn ordinary_memory_guidance_is_only_for_writable_chats() {
        for access in [AgentFileAccess::None, AgentFileAccess::Read] {
            assert!(guidance(false, access).is_empty());
        }
        let writable = guidance(false, AgentFileAccess::ReadWrite);
        assert!(writable.contains("before any index"));
        assert!(writable.contains("Replace stale claims"));
        assert!(writable.contains("remember or forget"));
        assert!(writable.contains("Skip edits"));
        let reviewer = guidance(true, AgentFileAccess::Read);
        assert_eq!(reviewer, guidance(true, AgentFileAccess::ReadWrite));
        assert!(reviewer.contains("Index long notes at the top."));
        assert_ne!(reviewer, writable);
    }

    #[test]
    fn migration_checkpoint_takes_only_bounded_handoff_text() {
        let definition = finish_definition();
        assert_eq!(definition.name, FINISH_REVIEW);
        assert_eq!(definition.parameters["additionalProperties"], false);
        assert_eq!(definition.parameters["required"], json!(["summary"]));
        assert_eq!(
            definition.parameters["properties"]
                .as_object()
                .unwrap()
                .len(),
            1
        );
        let small = crate::compaction::CompactionPolicy::for_capacity(65_536, 4096).unwrap();
        assert!(
            size_error(&json!({"summary":"猫".repeat(5000)}), small)
                .unwrap()
                .contains("14563")
        );
        assert!(size_error(&json!({"summary":"Short enough."}), small).is_none());
        let exact = "猫".repeat(MAX_SUMMARY_BYTES / 3);
        assert!(summary_error(&json!({"summary":exact}), None).is_none());
        for invalid in [
            json!(null),
            json!({}),
            json!({"summary":true}),
            json!({"summary":"   \t\n"}),
            json!({"summary":"contains\u{001b}control"}),
            json!({"summary":format!("{exact}x")}),
            json!({"summary":"Legitimate report", "session_id":quip_types::SessionId::new()}),
            json!({"summary":"Legitimate report", "branch":null}),
        ] {
            assert!(summary_error(&invalid, None).is_some());
        }
        let secrets = SecretRedactor::new(
            [("REVIEW_TOKEN", "private-test-value")],
            &crate::secrets::Credentials::default(),
        );
        assert!(
            summary_error(
                &json!({"summary":"Keep private-test-value"}),
                Some(&secrets)
            )
            .is_some()
        );
    }

    #[test]
    fn migration_draft_requires_paging_and_sync_before_its_only_receipt() {
        let mut progress = Progress::default();
        let cancel = Cancellation::new();
        assert!(accept_draft(progress, &cancel, || panic!("premature save")).is_err());
        progress.exhausted = true;
        assert!(accept_draft(progress, &cancel, || Err("changed".into())).is_err());
        let ready = accept_draft(progress, &cancel, || Ok(())).unwrap();
        assert!(!ready.is_error);
        assert_eq!(
            ready.structured_content,
            json!({"memory_review_ready":true})
        );
        progress.submitted = true;
        assert!(accept_draft(progress, &cancel, || panic!("repeated save")).is_err());
    }

    #[test]
    fn migration_draft_cannot_complete_on_cancellation_or_an_answer_turn() {
        let mut progress = Progress::default();
        let cancel = Cancellation::new();
        assert!(!progress.submitted);
        progress.exhausted = true;
        assert!(matches!(
            accept_draft(progress, &cancel, || {
                cancel.cancel();
                Ok(())
            }),
            Err(ToolError::Cancelled)
        ));
        assert!(matches!(
            accept_draft(progress, &cancel, || panic!("cancelled save")),
            Err(ToolError::Cancelled)
        ));
        // An interrupted draft has no parent effect to reconcile.
        assert_eq!(tool_effect(FINISH_REVIEW), EffectKind::ReadOnly);
        assert!(!super::super::answer_permits(
            quip_types::AnswerTools::ReadAndMail,
            FINISH_REVIEW,
            &json!({"summary":"task"})
        ));
        assert!(
            !super::super::coordinated_tool_definitions()
                .iter()
                .any(|tool| tool.name == FINISH_REVIEW)
        );
    }

    #[test]
    fn migration_reports_only_plain_final_results() {
        let result =
            json!({"kind":"result", "recipient":quip_types::AgentId::new(), "body":"Reviewed."});
        assert!(plain_result(&result));
        for (name, value) in [
            ("kind", json!("question")),
            ("kind", json!("redirect")),
            ("recipient", Value::Null),
            ("reply_to", json!(quip_types::MailId::new())),
            ("attachments", json!([{}])),
        ] {
            let mut changed = result.clone();
            changed[name] = value;
            assert!(!plain_result(&changed));
        }
    }

    #[test]
    fn migration_rejects_substituted_working_files() {
        use std::os::unix::fs::{PermissionsExt, symlink};
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().canonicalize().unwrap();
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o700)).unwrap();
        let file = dir.join("MEMORY.md");
        let other = dir.join("other");
        fs::write(&file, "ordinary").unwrap();
        assert!(safe_file(&file));
        fs::hard_link(&file, &other).unwrap();
        assert!(!safe_file(&file));
        fs::remove_file(&file).unwrap();
        symlink(other, &file).unwrap();
        assert!(!safe_file(&file));
    }
}
