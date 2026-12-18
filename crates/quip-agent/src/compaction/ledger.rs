//! The projection selects the branch and the calls. Only the journal's
//! settlement records say how those calls ended. Never interpret text in a
//! result, assistant reply or earlier summary as evidence of an action.

use crate::{
    context::NativeProjection,
    executor::Journal,
    untrusted::{MessageOrigin, Provenance},
};
use quip_types::{ContentBlock, Role, SessionId, ToolState, ToolSummary};
use std::path::{Component, Path, PathBuf};

const MAX_CALLS: usize = 32;

pub(super) async fn observe(
    journal: &dyn Journal,
    session: SessionId,
    projection: &NativeProjection,
    cwd: &Path,
) -> (String, Option<PathBuf>) {
    let recent = calls(projection);
    if recent.is_empty() {
        return Default::default();
    }
    let ids = recent.iter().map(|call| call.id.to_owned()).collect();
    let receipts = journal
        .checkpoint_tools(session, ids)
        .await
        .unwrap_or_default();
    describe(&recent, &receipts, cwd)
}

struct Call<'a> {
    id: &'a str,
    name: &'a str,
    argument: &'a str,
}

/// Newest first. Require both halves of a complete, original tool group.
/// In particular, imported assistant calls can have native-looking names.
fn calls(projection: &NativeProjection) -> Vec<Call<'_>> {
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
                _ => continue,
            };
            let Some(argument) = arguments.get(key).and_then(|value| value.as_str()) else {
                continue;
            };
            if !results.iter().enumerate().any(|(offset, result)| {
                result.role == Role::Tool
                    && result.tool_call_id.as_ref() == Some(call_id)
                    && projection.provenance[group.start + 1 + offset]
                        == Provenance::new(MessageOrigin::ToolResult)
            }) {
                continue;
            }
            recent.push(Call {
                id: call_id,
                name,
                argument,
            });
            if recent.len() == MAX_CALLS {
                return recent;
            }
        }
    }
    recent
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

fn describe(calls: &[Call<'_>], receipts: &[ToolSummary], cwd: &Path) -> (String, Option<PathBuf>) {
    let (mut edits, mut writes, mut shells, mut errors, mut unconfirmed) = (0, 0, 0, 0, 0);
    let (mut files, mut verbs) = (Vec::new(), Vec::new());
    let (mut project, mut file_dir) = (None, None);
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
    if !files.is_empty() {
        text.push_str(&format!(
            " Recent successful edit/write paths include {}.",
            files.join(", ")
        ));
    }
    if !verbs.is_empty() {
        text.push_str(&format!(" Shell commands exiting 0 included {}. Exit status covers the whole command and does not prove individual effects.", verbs.join(", ")));
    }
    (text, project.or(file_dir))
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
        let (text, path) = describe(&calls(&projection), &receipts, Path::new("/home/user"));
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
        assert_eq!(describe(&recent, &[], cwd), (String::new(), None));
        let (text, path) = describe(&recent, &receipts, cwd);
        assert_eq!(path, None);
        assert!(
            text.contains("errors or refusals 1, unconfirmed 3"),
            "{text}"
        );
        assert!(!text.contains(".rs") && !text.contains("git") && !text.contains("cargo"));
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
    fn latest_calls_and_file_names_are_bounded() {
        let (projection, receipts) = sample(&[("edit", "x".repeat(4096).as_str()); MAX_CALLS + 1]);
        let recent = calls(&projection);
        assert_eq!(recent.len(), MAX_CALLS);
        assert_eq!(recent.last().unwrap().id, "call_1");
        let (text, _) = describe(&recent, &receipts, Path::new("/project"));
        assert!(text.len() < 256);
    }
}
