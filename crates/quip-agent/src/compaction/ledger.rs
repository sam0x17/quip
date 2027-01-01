//! The projection selects the branch and the calls. Only the journal's
//! settlement records say how those calls ended. Never interpret text in a
//! result, assistant reply or earlier summary as evidence of an action.

use crate::{
    context::NativeProjection,
    executor::Journal,
    untrusted::{MessageOrigin, Provenance},
};
use quip_types::{CheckpointTool, ContentBlock, NodeId, Role, SessionId, ToolState, ToolSummary};
use std::path::{Component, Path, PathBuf};

const MAX_CALLS: usize = 32;

#[derive(Debug, Default, PartialEq)]
pub(super) struct Report {
    pub full: String,
    pub brief: String,
}

#[derive(Default)]
pub(super) struct Recent<'a> {
    pub details: String,
    pub output: Option<(NodeId, &'a str)>,
    pub update: Option<&'a str>,
}

pub(super) async fn observe<'a>(
    journal: &dyn Journal,
    session: SessionId,
    projection: &'a NativeProjection,
    cwd: &Path,
    covered: &[CheckpointTool],
) -> (Recent<'a>, Report, Option<PathBuf>) {
    let actions = calls(projection);
    if actions.is_empty() && covered.is_empty() {
        return Default::default();
    }
    let ids = covered
        .iter()
        .map(|call| call.call_id.clone())
        .chain(actions.iter().map(|call| call.id.to_owned()))
        .collect();
    let receipts = journal
        .checkpoint_tools(session, ids)
        .await
        .unwrap_or_default();
    let (ledger, project) = describe(&actions, &receipts, cwd);
    (recent(projection, covered, &receipts), ledger, project)
}

pub(super) fn recent<'a>(
    projection: &'a NativeProjection,
    covered: &[CheckpointTool],
    receipts: &[ToolSummary],
) -> Recent<'a> {
    Recent {
        details: outcomes(covered, receipts),
        output: shell_report(projection, covered, receipts),
        update: last_update(projection, covered),
    }
}

struct Call<'a> {
    request: usize,
    id: &'a str,
    name: &'a str,
    argument: &'a str,
    replacements: Option<usize>,
    result: usize,
}

/// Newest first. Require both halves of a complete, original tool group.
/// In particular, imported assistant calls can have native-looking names.
fn calls(projection: &NativeProjection) -> Vec<Call<'_>> {
    native_calls(projection, MAX_CALLS, true)
}

/// Keys for looking up tool receipts in the observer's native projection.
/// Do not expose any of the ledger's argument or result details.
pub(crate) fn native_tool_keys(
    projection: &NativeProjection,
    limit: usize,
) -> impl Iterator<Item = (usize, &str, &str)> {
    native_calls(projection, limit, false)
        .into_iter()
        .map(|call| (call.request, call.id, call.name))
}

fn native_calls(projection: &NativeProjection, limit: usize, actions_only: bool) -> Vec<Call<'_>> {
    let mut recent = Vec::new();
    if projection.messages.len() != projection.provenance.len() {
        return recent;
    }
    for group in projection.tool_groups.iter().rev() {
        if !group.complete || group.tool_call_ids.is_empty() {
            continue;
        }
        let Some([request, results @ ..]) =
            projection.messages.get(group.start..group.end_exclusive)
        else {
            continue;
        };
        if request.role != Role::Assistant
            || projection.provenance[group.start] != Provenance::new(MessageOrigin::Assistant)
        {
            continue;
        }
        for block in request.content.iter().rev() {
            let ContentBlock::ToolCall {
                call_id,
                name,
                arguments,
                ..
            } = block
            else {
                continue;
            };
            let key = match name.as_str() {
                "edit" | "write" => "path",
                "bash" => "command",
                _ if actions_only => continue,
                _ => "",
            };
            let argument = arguments.get(key).and_then(|value| value.as_str());
            if actions_only && argument.is_none() {
                continue;
            }
            let Some((offset, _)) = results.iter().enumerate().find(|(offset, result)| {
                result.role == Role::Tool
                    && result.tool_call_id.as_ref() == Some(call_id)
                    && projection.provenance[group.start + 1 + offset]
                        == Provenance::new(MessageOrigin::ToolResult)
            }) else {
                continue;
            };
            recent.push(Call {
                request: group.start,
                id: call_id,
                name,
                argument: argument.unwrap_or_default(),
                replacements: arguments
                    .get("edits")
                    .and_then(|v| v.as_array())
                    .map(Vec::len),
                result: group.start + 1 + offset,
            });
            if recent.len() == limit {
                return recent;
            }
        }
    }
    recent
}

/// A checkpoint omits any of the last three calls still present as
/// complete groups in the live tail. Carry only pointers to older
/// results, never a model's claims about which tools it executed.
pub(super) fn covered(
    projection: &NativeProjection,
    first_kept: Option<NodeId>,
) -> Vec<CheckpointTool> {
    use super::RECENT_TOOLS as KEEP;
    let nodes: Vec<_> = projection.message_source_ids().collect();
    if nodes.len() != projection.messages.len() {
        return Vec::new();
    }
    let end = first_kept.map_or(nodes.len(), |first| {
        nodes.iter().position(|id| *id == first).unwrap_or(0)
    });
    let mut saved = Vec::new();
    let calls = native_calls(projection, KEEP, false);
    for call in &calls {
        if call.result < end && call.id.len() <= 256 && call.name.len() <= 128 {
            saved.push(CheckpointTool {
                call_id: call.id.into(),
                name: call.name.into(),
                result: nodes[call.result],
            });
        }
    }
    saved.extend(
        projection
            .checkpoint_tools
            .iter()
            .take(KEEP - calls.len())
            .cloned(),
    );
    saved
}

/// The newest operation may have a follow-up answer. Never search past a
/// newer call, even one we cannot show. Only use a whole native text block.
pub(super) fn latest_shell(projection: &NativeProjection) -> Option<(usize, &str, &str)> {
    let group = super::recent_groups(projection).next()?;
    let index = group.end_exclusive.checked_sub(1)?;
    let id = group.tool_call_ids.last()?;
    let request = projection.messages.get(group.start)?;
    let result = projection.messages.get(index)?;
    if !group.complete
        || request.role != Role::Assistant
        || result.role != Role::Tool
        || projection.provenance.get(group.start)
            != Some(&Provenance::new(MessageOrigin::Assistant))
        || projection.provenance.get(index) != Some(&Provenance::new(MessageOrigin::ToolResult))
        || result.tool_call_id.as_ref() != Some(id)
        || !request.content.iter().any(|block| {
            matches!(block,
                ContentBlock::ToolCall { call_id, name, .. } if call_id == id && name == "bash"
            )
        })
    {
        return None;
    }
    match result.content.as_slice() {
        [ContentBlock::Text { text, item: None }] if !text.is_empty() => Some((index, id, text)),
        _ => None,
    }
}

/// Match the exact result omitted from this checkpoint, never a pointer
/// inherited from the previous one or a provisional background response.
fn shell_report<'a>(
    projection: &'a NativeProjection,
    covered: &[CheckpointTool],
    receipts: &[ToolSummary],
) -> Option<(NodeId, &'a str)> {
    let newest = covered.first()?;
    let (index, id, text) = latest_shell(projection)?;
    if newest.name != "bash"
        || newest.call_id != id
        || projection.message_source_ids().nth(index)? != newest.result
    {
        return None;
    }
    let row = receipts
        .iter()
        .find(|row| row.call_id == id && row.name == "bash")?;
    (row.state == ToolState::Settled
        && !row.uncertain
        && row.job.is_none()
        && row.exit_code.is_some())
    .then_some((newest.result, text))
}

/// Keep the visible statement immediately before a final, summarized
/// operation. Never quote hidden reasoning, tool arguments or a partial
/// update. Older plans can have been superseded by later messages.
fn last_update<'a>(
    projection: &'a NativeProjection,
    covered: &[CheckpointTool],
) -> Option<&'a str> {
    let group = projection.tool_groups.last()?;
    let newest = covered.first()?;
    if !group.complete
        || !group.tool_call_ids.contains(&newest.call_id)
        || projection.provenance.get(group.start)
            != Some(&Provenance::new(MessageOrigin::Assistant))
    {
        return None;
    }
    let mut update = None;
    for part in &projection.messages.get(group.start)?.content {
        match part {
            ContentBlock::Text { text, .. } if !text.trim().is_empty() => {
                if text.len() > 768 || update.is_some() {
                    return None;
                }
                update = Some(text.as_str());
            }
            ContentBlock::TextBlob {
                kind: quip_types::TextBlobKind::Text,
                ..
            } => return None,
            _ => {}
        }
    }
    update
}

/// This text goes through the same redaction and untrusted-data wrapper
/// as the rest of the ledger. Never infer outcomes from tool output.
fn outcomes(covered: &[CheckpointTool], receipts: &[ToolSummary]) -> String {
    use std::fmt::Write;
    let mut text = String::new();
    for call in covered.iter().rev() {
        let Some(row) = receipts
            .iter()
            .find(|r| r.call_id == call.call_id && r.name == call.name)
        else {
            continue;
        };
        if text.is_empty() {
            text.push_str("Recent calls before the retained messages, oldest first. Use read_history with id for visible results.\n");
        }
        let status = if row.uncertain || row.state != ToolState::Settled {
            "unconfirmed".into()
        } else if let Some(job) = row.job {
            format!("background job {job}")
        } else if let Some(exit) = row.exit_code.filter(|_| row.name == "bash") {
            format!("exit {exit}")
        } else {
            match row.is_error {
                Some(true) => "error".into(),
                Some(false) if row.name != "bash" => "completed".into(),
                _ => "unconfirmed".into(),
            }
        };
        let name = serde_json::to_string(&row.name).expect("tool names serialize");
        writeln!(text, "{name} {status}, result id {}", call.result).unwrap();
    }
    text
}

/// A hint for the caller's permission and filesystem checks. Stay within
/// the chat's working directory and do not assume a value for $HOME.
fn directory(cwd: &Path, path: &Path) -> Option<PathBuf> {
    (path.is_absolute()
        && path.starts_with(cwd)
        && !path.components().any(|part| part == Component::ParentDir))
    .then(|| path.to_owned())
}

/// Recognize just a leading 'cd /literal && ...'. Don't evaluate shell
/// syntax. Skip ambiguous control flow that could mask a failed cd.
fn command_hint(command: &str) -> (Option<&Path>, &str) {
    let command = command.trim_start();
    if let Some((path, rest)) = command.strip_prefix("cd ").and_then(|s| s.split_once("&&")) {
        let path = path.trim_matches([' ', '\t']);
        let quoted = path
            .strip_prefix('"')
            .and_then(|s| s.strip_suffix('"'))
            .or_else(|| path.strip_prefix('\'').and_then(|s| s.strip_suffix('\'')));
        let literal = quoted.unwrap_or(path);
        if literal.starts_with('/')
            && literal.chars().all(|c| {
                c.is_alphanumeric() || "/._-+".contains(c) || (c == ' ' && quoted.is_some())
            })
        {
            let dir = rest
                .split("&&")
                .all(|step| !step.contains([';', '|', '&', '\r', '\n']))
                .then(|| Path::new(literal));
            return (dir, rest.trim_start());
        }
    }
    (None, command)
}

/// Return only fixed labels. Never copy arguments, output or commit text.
fn label(command: &str) -> Option<&'static str> {
    let command = match command.split_once("&&") {
        Some((first, rest))
            if matches!(first.trim(), "git add -A" | "git add ." | "git add --all") =>
        {
            rest.trim_start()
        }
        _ => command,
    };
    [
        "git commit",
        "git push",
        "cargo test",
        "cargo check",
        "cargo clippy",
    ]
    .into_iter()
    .find(|verb| {
        command
            .strip_prefix(verb)
            .is_some_and(|tail| tail.is_empty() || tail.starts_with([' ', '\t']))
    })
}

fn describe(calls: &[Call<'_>], receipts: &[ToolSummary], cwd: &Path) -> (Report, Option<PathBuf>) {
    let (mut edits, mut writes, mut shells, mut errors, mut unconfirmed) = (0, 0, 0, 0, 0);
    let (mut files, mut verbs) = (Vec::new(), Vec::new());
    let (mut project, mut file_dir) = (None, None);
    // Calls are newest first. A missing or uncertain newer receipt must
    // not make an older failure look like the latest file operation.
    let latest_notes = calls.iter().find(|call| {
        matches!(call.name, "edit" | "write")
            && Path::new(call.argument.strip_prefix('@').unwrap_or(call.argument))
                .file_name()
                .is_some_and(|name| name == "MEMORY.md")
    });
    let mut notes_error = None;
    for call in calls {
        let Some(receipt) = receipts
            .iter()
            .find(|r| r.call_id == call.id && r.name == call.name)
        else {
            continue;
        };
        if receipt.state != ToolState::Settled
            || receipt.uncertain
            || receipt.job.is_some()
            || receipt.is_error.is_none()
        {
            unconfirmed += 1;
        } else if receipt.is_error == Some(true) {
            errors += 1;
            if latest_notes.is_some_and(|latest| latest.id == call.id) {
                notes_error = Some(call);
            }
        } else if call.name == "bash" {
            if receipt.exit_code != Some(0) {
                unconfirmed += 1;
                continue;
            }
            shells += 1;
            let (dir, command) = command_hint(call.argument);
            if project.is_none() {
                project = dir.and_then(|path| directory(cwd, path));
            }
            if let Some(verb) = label(command)
                && !verbs.contains(&verb)
            {
                verbs.push(verb);
            }
        } else {
            if call.name == "edit" {
                edits += 1;
            } else {
                writes += 1;
            }
            let path = call.argument.strip_prefix('@').unwrap_or(call.argument);
            if file_dir.is_none() && !path.starts_with('~') {
                file_dir = cwd.join(path).parent().and_then(|dir| directory(cwd, dir));
            }
            if files.len() < 4
                && path.len() <= 96
                && !path.contains(char::is_control)
                && !files.contains(&path)
            {
                files.push(path);
            }
        }
    }
    if edits + writes + shells + errors + unconfirmed == 0 {
        return Default::default();
    }
    let mut text = format!(
        "Recent tool results in this session — successful edits {edits}, successful writes {writes}, {shells} shell calls with exit code 0, errors or refusals {errors}, unconfirmed {unconfirmed}."
    );
    let mut brief = format!(
        "{edits} edits OK, {writes} writes OK, {shells} shell exits 0, {errors} errors, {unconfirmed} uncertain."
    );
    if let Some(call) = notes_error {
        let warning = format!(
            " Latest {} of a file named MEMORY.md in this sample returned an error.",
            call.name
        );
        text.push_str(&warning);
        brief.push_str(&format!(" MEMORY.md {} error.", call.name));
        if call.name == "edit"
            && let Some(count @ 2..) = call.replacements
        {
            brief.push_str(&format!(" Verify all {count} replacements."));
            text.push_str(&format!(
                " It requested {count} replacements. A missing or ambiguous match rejects the entire call."
            ));
        }
        text.push_str(
            " Check the tool result and each intended change, including any index entry.",
        );
    }
    if !files.is_empty() {
        text.push_str(&format!(
            " Recent successful edit/write paths include {}.",
            files.join(", ")
        ));
    }
    if !verbs.is_empty() {
        text.push_str(&format!(
            " Shell commands exiting 0 included {}.",
            verbs.join(", ")
        ));
    }
    if shells > 0 {
        text.push_str(
            " Exit status covers the whole command and does not prove individual effects.",
        );
    }
    (Report { full: text, brief }, project.or(file_dir))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::context::project_native;
    use quip_types::{
        BranchId, ConversationNode, JobId, Message, NodeId, NodePayload, ToolInvocationId,
    };
    use serde_json::json;

    fn sample(items: &[(&str, &str)]) -> (NativeProjection, Vec<ToolSummary>) {
        let session_id = SessionId::new();
        let branch_id = BranchId::new();
        let mut parent = None;
        let mut nodes = Vec::new();
        let mut receipts = Vec::new();
        for (index, &(name, argument)) in items.iter().enumerate() {
            let call = format!("call_{index}");
            let args = if name == "bash" {
                json!({"command":argument})
            } else if name == "edit" {
                json!({"path":argument, "edits":[{}, {}]})
            } else {
                json!({"path":argument, "content":"private file content"})
            };
            let mut request = Message::text(Role::Assistant, "Unverified claims");
            request
                .content
                .push(ContentBlock::tool_call(&call, name, args));
            let mut result = Message::text(Role::Tool, "private command output");
            result.tool_call_id = Some(call.clone());
            for message in [request, result] {
                let id = NodeId::new();
                nodes.push(ConversationNode {
                    id,
                    session_id,
                    branch_id,
                    parent,
                    created_at: 1,
                    step_ms: None,
                    payload: NodePayload::Message(message),
                });
                parent = Some(id);
            }
            receipts.push(
                serde_json::from_value(json!({
                    "call_id":call, "tool_id":ToolInvocationId::new(),
                    "name":name, "state":"settled", "is_error":false,
                    "exit_code":(name == "bash").then_some(0)
                }))
                .unwrap(),
            );
        }
        (project_native(&nodes).unwrap(), receipts)
    }

    #[test]
    fn a_chat_started_at_home_can_identify_its_project_without_replaying_commands() {
        let (projection, receipts) = sample(&[
            ("edit", "/home/user/project/src/lib.rs"),
            ("write", "notes.md"),
            (
                "bash",
                "cd /home/user/project && git add -A && git commit -q -m 'private message'",
            ),
            ("bash", "cd /home/user/project && cargo test"),
            ("bash", "echo 'git push'"),
        ]);
        let (Report { full: text, .. }, path) =
            describe(&calls(&projection), &receipts, Path::new("/home/user"));
        assert_eq!(path.as_deref(), Some(Path::new("/home/user/project")));
        for expected in [
            "successful edits 1",
            "successful writes 1",
            "lib.rs",
            "notes.md",
            "git commit",
            "cargo test",
            "3 shell calls with exit code 0",
        ] {
            assert!(text.contains(expected), "{text}");
        }
        for absent in ["git push", "private", "Unverified", "git add", "cd "] {
            assert!(!text.contains(absent), "{text}");
        }
    }

    #[test]
    fn missing_errors_uncertain_and_detached_receipts_never_count_as_success() {
        let (projection, mut receipts) = sample(&[
            ("edit", "private.rs"),
            ("bash", "cd /home/user/project && git push"),
            ("bash", "cd /home/user/project && git commit"),
            ("bash", "cd /home/user/project && cargo test"),
            ("write", "unknown.rs"),
        ]);
        receipts[0].is_error = Some(true);
        receipts[1].uncertain = true;
        receipts[2].exit_code = None;
        receipts[3].job = Some(JobId::new());
        receipts.pop();
        let recent = calls(&projection);
        let cwd = Path::new("/home/user");
        assert_eq!(describe(&recent, &[], cwd), (Report::default(), None));
        let (Report { full: text, .. }, path) = describe(&recent, &receipts, cwd);
        assert_eq!(path, None);
        assert!(
            text.contains("errors or refusals 1, unconfirmed 3"),
            "{text}"
        );
        assert!(!text.contains(".rs") && !text.contains("git") && !text.contains("cargo"));
    }

    #[test]
    fn only_the_latest_native_memory_result_can_flag_an_error() {
        let (projection, mut receipts) = sample(&[
            ("edit", "MEMORY.md"),
            ("write", "@/private/MEMORY.md"),
            ("bash", "printf x >> MEMORY.md"),
            ("edit", "other/MEMORY.md.bak"),
        ]);
        let recent = calls(&projection);
        let report = |rows: &[ToolSummary]| describe(&recent, rows, Path::new("/project")).0.full;
        receipts[0].is_error = Some(true);
        receipts[3].is_error = Some(true);
        assert!(!report(&receipts).contains("returned an error"));
        assert!(!report(&receipts[..1]).contains("returned an error"));
        receipts[1].is_error = Some(true);
        receipts[1].uncertain = true;
        assert!(!report(&receipts).contains("returned an error"));
        receipts[1].uncertain = false;
        let text = report(&receipts);
        assert!(text.contains("write of a file named MEMORY.md in this sample returned an error"));
        assert!(text.contains("does not prove individual effects"));
        let brief = describe(&recent, &receipts, Path::new("/project")).0.brief;
        assert!(brief.contains("MEMORY.md write error"));
        assert!(!brief.contains("private"));
        for hidden in ["printf", ">>", "private", "replacements", "ambiguous"] {
            assert!(!text.contains(hidden), "{text}");
        }
    }

    #[test]
    fn failed_multi_edit_receipt_outlasts_an_assistant_claim_in_a_tight_checkpoint() {
        use super::super::observation::render;
        let (projection, mut receipts) = sample(&[
            ("edit", "/private/MEMORY.md"),
            ("read", "a"),
            ("read", "b"),
            ("read", "c"),
        ]);
        receipts[0].is_error = Some(true);
        let (report, _) = describe(&calls(&projection), &receipts, Path::new("/project"));
        let details = outcomes(&covered(&projection, None), &receipts);
        let claim = "Saved it. ".repeat(30);
        let secrets = crate::redact::SecretRedactor::default();
        let show = |budget, update, ledger| {
            let evidence = Recent {
                details: details.clone(),
                update,
                output: None,
            };
            render(evidence, ledger, None, &secrets, budget, 4096)
        };
        let totals = "Recent tool results in this session — successful edits 0, successful writes 0, 0 shell calls with exit code 0, errors or refusals 1, unconfirmed 0.";
        let (prior, links) = show(4096, None, (totals, ""));
        let (_, with_update) = show(4096, Some(&claim), (totals, ""));
        assert_eq!(links.matches("result id").count(), 3);
        assert!(with_update.contains("assistant-update"));
        for budget in [prior.len() + links.len(), prior.len() + with_update.len()] {
            let (notes, recent) = show(budget, Some(&claim), (&report.full, &report.brief));
            assert!(notes.len() + recent.len() <= budget);
            assert_eq!(recent.matches("result id").count(), 3);
            assert!(notes.contains("MEMORY.md edit error") || notes.contains("named MEMORY.md"));
            assert!(notes.contains("2 replacements"));
            assert!(!notes.contains("private"));
        }
        let (notes, recent) = show(links.len(), Some(&claim), (&report.full, &report.brief));
        assert!(notes.is_empty());
        assert_eq!(recent.matches("result id").count(), 3);
    }

    #[test]
    fn calls_require_intact_matching_native_pairs() {
        let (mut projection, _) = sample(&[("bash", "git commit"); 6]);
        projection.provenance[1].origin = MessageOrigin::Imported;
        projection.provenance[2].edited_by = Some(NodeId::new());
        projection.provenance[5].edited_by = Some(NodeId::new());
        projection.messages[7].tool_call_id = Some("different".into());
        projection.tool_groups[4].complete = false;
        projection.provenance[11].origin = MessageOrigin::Mail;
        assert!(calls(&projection).is_empty());
        projection.provenance.clear();
        assert!(calls(&projection).is_empty());
    }

    #[test]
    fn path_hints_exclude_expansion_masked_failures_and_parent_traversal() {
        let cwd = Path::new("/home/user");
        for command in [
            "cd /home/user/$repo && git commit",
            "cd /home/user/$(echo repo) && git commit",
            "cd /home/user/repo && git commit || true",
            "cd /home/user/repo && git commit; true",
            "cd /home/user/repo && git commit\ntrue",
            "cd /home/user/../other && git commit",
            "cd /other && git commit",
        ] {
            assert!(
                command_hint(command)
                    .0
                    .and_then(|p| directory(cwd, p))
                    .is_none()
            );
        }
        assert_eq!(
            command_hint("cd '/home/user/my repo' && true").0,
            Some(Path::new("/home/user/my repo"))
        );
        let (projection, receipts) = sample(&[("write", "repo/src/lib.rs")]);
        assert_eq!(
            describe(&calls(&projection), &receipts, cwd).1,
            Some(cwd.join("repo/src"))
        );
    }

    #[test]
    fn delivered_mail_keeps_the_last_shell_report_but_a_real_call_displaces_it() {
        let (mut projection, rows) = sample(&[("bash", "status"), ("agent_mail_read", "")]);
        let report =
            |p: &NativeProjection| shell_report(p, &covered(p, None), &rows).map(|(id, _)| id);
        assert_eq!(report(&projection), None);
        projection.provenance[3] = Provenance::new(MessageOrigin::Mail);
        let result = projection.message_source_ids().nth(1).unwrap();
        assert_eq!(report(&projection), Some(result));
        projection.provenance[3] = Provenance::new(MessageOrigin::Imported);
        assert_eq!(report(&projection), None);
    }

    #[test]
    fn the_last_shell_report_requires_a_fresh_visible_result_and_settled_receipt() {
        let (mut projection, mut rows) = sample(&[("bash", "first"), ("bash", "last")]);
        let links = covered(&projection, None);
        assert_eq!(
            shell_report(&projection, &links, &rows),
            Some((links[0].result, "private command output"))
        );
        assert!(shell_report(&projection, &links[1..], &rows).is_none());
        assert!(shell_report(&projection, &links, &rows[..1]).is_none());
        rows[1].job = Some(JobId::new());
        assert!(shell_report(&projection, &links, &rows).is_none());
        rows[1].job = None;
        rows[1].uncertain = true;
        assert!(shell_report(&projection, &links, &rows).is_none());
        rows[1].uncertain = false;
        projection.provenance[3].edited_by = Some(NodeId::new());
        assert!(shell_report(&projection, &links, &rows).is_none());
        projection.provenance[3] = Provenance::new(MessageOrigin::Imported);
        assert!(shell_report(&projection, &links, &rows).is_none());
        projection.provenance[3] = Provenance::new(MessageOrigin::ToolResult);
        projection.messages[3]
            .content
            .push(ContentBlock::thinking("hidden"));
        assert!(shell_report(&projection, &links, &rows).is_none());
    }

    #[test]
    fn the_last_three_calls_span_the_checkpoint_and_the_live_tail() {
        let (projection, mut receipts) = sample(&[
            ("edit", "private.rs"),
            ("read", "private.rs"),
            ("bash", "private command"),
            ("grep", "private pattern"),
        ]);
        receipts[1].is_error = Some(true);
        receipts[2].uncertain = true;
        let ids = projection.message_source_ids().collect::<Vec<_>>();
        let saved = covered(&projection, Some(ids[6]));
        assert_eq!(saved.len(), 2);
        assert_eq!((saved[0].result, saved[1].result), (ids[5], ids[3]));
        let text = outcomes(&saved, &receipts);
        assert!(text.contains(&format!("\"read\" error, result id {}", ids[3])));
        assert!(text.contains(&format!("\"bash\" unconfirmed, result id {}", ids[5])));
        assert!(!text.contains("private") && !text.contains("grep"));
        assert!(outcomes(&saved, &[]).is_empty());
        assert!(covered(&projection, Some(ids[2])).is_empty());

        let mut next = NativeProjection {
            checkpoint_tools: saved.clone(),
            ..Default::default()
        };
        assert_eq!(covered(&next, None), saved);
        next = projection.clone();
        next.checkpoint_tools = saved;
        let latest = covered(&next, None);
        assert_eq!(latest.len(), 3);
        assert_eq!(latest[0].result, ids[7]);
        assert_eq!(latest[2].result, ids[3]);
        receipts[2].uncertain = false;
        receipts[2].job = Some(JobId::new());
        let text = outcomes(&latest, &receipts);
        assert!(text.contains("background job"));
        assert!(text.contains("\"grep\" completed"));
        assert!(!text.contains("exit 0"));
    }

    #[test]
    fn only_the_last_summarized_operation_can_carry_a_short_visible_update() {
        let (mut projection, _) = sample(&[("edit", "private.rs"), ("read", "private.txt")]);
        let calls = covered(&projection, None);
        projection.messages[2]
            .content
            .insert(0, ContentBlock::thinking("private reasoning"));
        assert_eq!(last_update(&projection, &calls), Some("Unverified claims"));
        assert_eq!(last_update(&projection, &calls[1..]), None);
        projection.messages[2]
            .content
            .push(ContentBlock::text("second part"));
        assert_eq!(last_update(&projection, &calls), None);
        projection.messages[2].content.pop();
        projection.messages[2].content[1] = ContentBlock::text("x".repeat(769));
        assert_eq!(last_update(&projection, &calls), None);
    }

    #[test]
    fn latest_calls_and_file_names_are_bounded() {
        let (projection, receipts) = sample(&[("edit", "x".repeat(4096).as_str()); MAX_CALLS + 1]);
        let recent = calls(&projection);
        assert_eq!(recent.len(), MAX_CALLS);
        assert_eq!(recent.last().unwrap().id, "call_1");
        let (Report { full: text, .. }, _) = describe(&recent, &receipts, Path::new("/project"));
        assert!(text.len() < 256);
    }
}
