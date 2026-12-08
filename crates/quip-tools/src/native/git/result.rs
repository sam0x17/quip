//! A bounded report of committed changes in an assigned child checkout.

use super::{
    Cancellation, Git, GitWorktree, NativeTools, ToolContext, ToolError, invalid, validate_child,
};
use quip_types::BlobRef;

const MAX_PATH_BYTES: u64 = 64 * 1024;
const MAX_PATHS: usize = 1_024;
const MAX_DIFF_BYTES: u64 = 4 * 1024 * 1024;

#[derive(Debug)]
pub struct GitWorktreeResult {
    pub commit: String,
    pub changed_paths: Vec<String>,
    pub diff: Option<BlobRef>,
    pub unresolved: Vec<String>,
}

impl NativeTools {
    /// Inspect the recorded checkout through the child's captured environment.
    /// The artifact is the committed delta from the assigned base to verified HEAD.
    pub async fn inspect_git_worktree(
        &self,
        worktree: &GitWorktree,
        context: &ToolContext,
        cancellation: Cancellation,
    ) -> Result<GitWorktreeResult, ToolError> {
        validate_child(worktree)?;
        if context.cwd.canonicalize()? != worktree.directory {
            return Err(invalid(
                "expected the assigned child checkout as Git inspection context",
            ));
        }
        let git = Git::new(context, cancellation)?;
        let _guard = git.within_deadline(self.git_mutations.lock()).await?;
        let child = git.registered_worktree(worktree).await?;
        let commit = git.head_commit(&child.root).await?;
        git.branch_at(&child.root, &worktree.branch, &commit)
            .await?;
        if !git
            .ancestor(&child.root, &worktree.base_commit, &commit)
            .await?
        {
            return Err(invalid(
                "child HEAD does not descend from its assigned base",
            ));
        }
        let mut unresolved = match git.result_clean(&child).await {
            Ok(()) => Vec::new(),
            Err(ToolError::Invalid(reason)) => vec![format!(
                "Check the working tree before integration ({reason})."
            )],
            Err(error) => return Err(error),
        };
        let paths = git
            .result_output(
                &child,
                &[
                    "diff",
                    "--name-only",
                    "-z",
                    "--no-ext-diff",
                    "--no-textconv",
                    "--no-renames",
                    "--ignore-submodules=none",
                    &worktree.base_commit,
                    &commit,
                    "--",
                ],
                MAX_PATH_BYTES,
            )
            .await?;
        let changed_paths = match paths {
            Some(paths) => parse_paths(&paths, &mut unresolved),
            None => {
                unresolved.push("The committed changed-path list exceeds its byte limit.".into());
                Vec::new()
            }
        };
        let diff_limit = MAX_DIFF_BYTES.min(context.limits.max_artifact_bytes);
        let diff = git
            .result_output(
                &child,
                &[
                    "diff",
                    "--patch",
                    "--binary",
                    "--full-index",
                    "--no-color",
                    "--no-ext-diff",
                    "--no-textconv",
                    "--no-renames",
                    "--submodule=short",
                    "--ignore-submodules=none",
                    "--src-prefix=a/",
                    "--dst-prefix=b/",
                    &worktree.base_commit,
                    &commit,
                    "--",
                ],
                diff_limit,
            )
            .await?;
        git.branch_at(&child.root, &worktree.branch, &commit)
            .await?;
        let diff = match diff {
            Some(bytes) if bytes.is_empty() => None,
            Some(bytes) => {
                match context
                    .artifacts
                    .store("text/x-diff", &mut bytes.as_slice(), diff_limit)
                {
                    Ok(reference) => Some(reference),
                    Err(_) => {
                        unresolved.push("Could not save the committed Git diff artifact.".into());
                        None
                    }
                }
            }
            None => {
                unresolved.push(format!(
                    "The committed Git diff exceeds its {diff_limit}-byte artifact limit."
                ));
                None
            }
        };
        Ok(GitWorktreeResult {
            commit,
            changed_paths,
            diff,
            unresolved,
        })
    }
}

fn parse_paths(data: &[u8], unresolved: &mut Vec<String>) -> Vec<String> {
    if data.is_empty() {
        return Vec::new();
    }
    let Some(paths) = data.strip_suffix(&[0]) else {
        unresolved.push("Git returned an incomplete changed-path list.".into());
        return Vec::new();
    };
    let mut omitted = false;
    let mut result = Vec::new();
    for raw in paths.split(|byte| *byte == 0) {
        if result.len() == MAX_PATHS {
            omitted = true;
            break;
        }
        match std::str::from_utf8(raw) {
            Ok(path) if path.len() <= 4_096 && !path.trim().is_empty() => {
                result.push(path.to_owned())
            }
            _ => omitted = true,
        }
    }
    if omitted {
        unresolved
            .push("Some changed paths exceed the path count, length, or encoding limits.".into());
    }
    result
}
