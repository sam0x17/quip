//! Saved chats get an ordinary temporary Markdown file. A user-approved
//! migration reviewer has a narrower scope than ordinary research agents.

use super::{Executor, ToolError, ToolResult, tool_effect};
use quip_types::{AgentFileAccess, AgentPermissions, ContentBlock, EffectKind, ToolDefinition};
use serde_json::{Value, json};
use std::{fs, os::unix::fs::MetadataExt, path::Path};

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
            "agent_send" => {
                plain_result(args)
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
        "read" | "grep" | "write" | "edit" | "read_history" | "agent_send"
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
