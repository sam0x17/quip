use super::{Cancellation, NativeTools, ToolContext, ToolError, ToolResult, check_cancelled};
use quip_types::{ContentBlock, ToolDefinition};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    fs, io,
    os::unix::{ffi::OsStrExt, fs::MetadataExt},
    path::{Path, PathBuf},
};

mod command;
mod result;
use command::{Checkout, Git};
pub use result::GitWorktreeResult;

/// A managed child checkout. Persist the complete record with the child session.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GitWorktree {
    pub directory: PathBuf,
    pub branch: String,
    pub base_commit: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "operation", rename_all = "snake_case", deny_unknown_fields)]
pub enum GitWorktreeArgs {
    Create {
        directory: PathBuf,
        branch: String,
        base_commit: String,
    },
    Remove {
        worktree: GitWorktree,
        source_commit: String,
        target_branch: String,
        target_commit: String,
    },
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GitIntegrateArgs {
    pub worktree: GitWorktree,
    pub source_commit: String,
    pub target_branch: String,
    pub target_commit: String,
}

impl NativeTools {
    /// Resolve the base commit of a clean checkout before recording a child assignment.
    pub async fn git_worktree_base(
        &self,
        context: &ToolContext,
        cancellation: Cancellation,
    ) -> Result<String, ToolError> {
        let git = Git::new(context, cancellation)?;
        let _guard = git.within_deadline(self.git_mutations.lock()).await?;
        let parent = git.parent().await?;
        git.clean(&parent, false).await?;
        git.head_commit(&parent.root).await
    }

    /// Verify the recorded worktree, branch, and base commit after creation.
    pub async fn verify_git_worktree(
        &self,
        worktree: &GitWorktree,
        context: &ToolContext,
        cancellation: Cancellation,
    ) -> Result<(), ToolError> {
        validate_child(worktree)?;
        let git = Git::new(context, cancellation)?;
        let _guard = git.within_deadline(self.git_mutations.lock()).await?;
        let parent = git.parent().await?;
        let child = git.child(&parent, worktree).await?;
        git.branch_at(&child.root, &worktree.branch, &worktree.base_commit)
            .await
    }

    /// A runtime exposes these separately so workspace permissions can be checked
    /// against the persisted child assignment before dispatch.
    pub fn git_definitions(&self) -> Vec<ToolDefinition> {
        let object = |properties: Value, required: &[&str]| json!({"type":"object","properties":properties,"required":required,"additionalProperties":false});
        let oid = json!({"type":"string","pattern":"^([0-9a-f]{40}|[0-9a-f]{64})$"});
        let workspace = object(
            json!({"directory":{"type":"string"},"branch":{"type":"string"},"base_commit":oid}),
            &["directory", "branch", "base_commit"],
        );
        let remove = json!({
            "worktree": workspace,
            "source_commit": oid,
            "target_branch": {"type":"string"},
            "target_commit": oid,
        });
        let target_fields = [
            "worktree",
            "source_commit",
            "target_branch",
            "target_commit",
        ];
        let integrate = object(remove.clone(), &target_fields);
        let mut remove_props = remove;
        remove_props["operation"] = json!({"const":"remove"});
        let mut required_remove = target_fields.to_vec();
        required_remove.push("operation");
        let create = object(
            json!({"operation":{"const":"create"},"directory":{"type":"string"},"branch":{"type":"string"},"base_commit":oid}),
            &["operation", "directory", "branch", "base_commit"],
        );
        vec![
            ToolDefinition {
                name: "git_worktree".into(),
                description: "Create an assigned coding child worktree at a recorded commit, or remove a clean child after integration.".into(),
                parameters: json!({"type":"object","oneOf":[create, object(remove_props, &required_remove)]}),
            },
            ToolDefinition {
                name: "git_integrate".into(),
                description: "Integrate a committed child result into the current parent branch by fast-forward. Resolve divergent branches in the child workspace and retry with its new commit.".into(),
                parameters: integrate,
            },
        ]
    }

    /// The runtime supplies a tool context with an observer for an already
    /// journaled mutating invocation and authorizes the recorded workspace.
    pub async fn execute_git(
        &self,
        name: &str,
        arguments: Value,
        context: &ToolContext,
        cancellation: Cancellation,
    ) -> Result<ToolResult, ToolError> {
        match name {
            "git_worktree" => {
                self.git_worktree(super::parse(arguments)?, context, cancellation)
                    .await
            }
            "git_integrate" => {
                self.git_integrate(super::parse(arguments)?, context, cancellation)
                    .await
            }
            _ => Err(ToolError::Invalid(format!(
                "unknown managed Git tool: {name}"
            ))),
        }
    }

    pub async fn git_worktree(
        &self,
        args: GitWorktreeArgs,
        context: &ToolContext,
        cancellation: Cancellation,
    ) -> Result<ToolResult, ToolError> {
        let git = Git::new(context, cancellation)?;
        let _guard = git.within_deadline(self.git_mutations.lock()).await?;
        match args {
            GitWorktreeArgs::Create {
                directory,
                branch,
                base_commit,
            } => {
                create(
                    &git,
                    GitWorktree {
                        directory,
                        branch,
                        base_commit,
                    },
                )
                .await
            }
            GitWorktreeArgs::Remove {
                worktree,
                source_commit,
                target_branch,
                target_commit,
            } => {
                remove(
                    &git,
                    GitIntegrateArgs {
                        worktree,
                        source_commit,
                        target_branch,
                        target_commit,
                    },
                )
                .await
            }
        }
    }

    pub async fn git_integrate(
        &self,
        args: GitIntegrateArgs,
        context: &ToolContext,
        cancellation: Cancellation,
    ) -> Result<ToolResult, ToolError> {
        let git = Git::new(context, cancellation)?;
        let _guard = git.within_deadline(self.git_mutations.lock()).await?;
        integrate(&git, args).await
    }
}

async fn create(git: &Git, mut worktree: GitWorktree) -> Result<ToolResult, ToolError> {
    validate_child(&worktree)?;
    let parent = git.parent().await?;
    git.commit_at(&parent.root, &worktree.base_commit).await?;
    git.clean(&parent, false).await?;

    let leaf = worktree
        .directory
        .file_name()
        .ok_or_else(|| invalid("child worktree needs a directory name"))?;
    let root = fs::canonicalize(
        worktree
            .directory
            .parent()
            .expect("absolute path with a name"),
    )?;
    worktree.directory = root.join(leaf);
    validate_child(&worktree)?;
    if within(&root, &parent.root)? || within(&root, &parent.common_dir)? {
        return Err(invalid(
            "child worktree must be outside the parent checkout and Git metadata",
        ));
    }
    if entry_exists(&worktree.directory)? {
        return Err(invalid("child worktree destination already exists"));
    }
    if git.same_ref(&parent.root, &worktree.branch).await? {
        return Err(invalid("child branch already exists"));
    }
    git.commit_at(&parent.root, &worktree.base_commit).await?;

    let mut result = git
        .change(
            vec![
                "worktree".into(),
                "add".into(),
                "--no-track".into(),
                "-b".into(),
                worktree.branch.clone().into(),
                "--".into(),
                worktree.directory.as_os_str().into(),
                worktree.base_commit.clone().into(),
            ],
            &parent.root,
        )
        .await?;
    if result.is_error {
        // Checkout/filter failures can leave files, a ref or a worktree record.
        return Ok(unknown(
            result,
            "Inspect the assigned worktree and branch before retrying.",
        ));
    }
    let check = async {
        let child = git.child(&parent, &worktree).await?;
        git.branch_at(&child.root, &worktree.branch, &worktree.base_commit)
            .await?;
        git.clean(&child, false).await
    };
    if check.await.is_err() {
        return Ok(unknown(
            result,
            "Could not verify the new worktree and branch.",
        ));
    }
    result.structured_content["status"] = "created".into();
    result.structured_content["worktree"] = json!(worktree);
    Ok(result)
}

async fn remove(git: &Git, args: GitIntegrateArgs) -> Result<ToolResult, ToolError> {
    let (parent, child) = check_pair(git, &args, true).await?;
    if !git
        .ancestor(&parent.root, &args.source_commit, &args.target_commit)
        .await?
    {
        return Err(invalid(
            "the recorded child result is not integrated into the target branch",
        ));
    }
    let mut result = git
        .change(
            vec![
                "worktree".into(),
                "remove".into(),
                "--".into(),
                child.root.as_os_str().into(),
            ],
            &parent.root,
        )
        .await?;
    if result.is_error || !matches!(entry_exists(&child.root), Ok(false)) {
        return Ok(unknown(
            result,
            "Inspect the worktree registration and directory before retrying cleanup.",
        ));
    }
    result.structured_content["status"] = "removed".into();
    result.structured_content["worktree"] = json!(args.worktree);
    Ok(result)
}

async fn integrate(git: &Git, args: GitIntegrateArgs) -> Result<ToolResult, ToolError> {
    let (parent, _) = check_pair(git, &args, false).await?;
    if git
        .ancestor(&parent.root, &args.source_commit, &args.target_commit)
        .await?
    {
        let mut result =
            ToolResult::text("The target branch already contains the recorded child commit.");
        result.structured_content =
            json!({"status":"already_integrated","target_commit":args.target_commit});
        return Ok(result);
    }
    if !git
        .ancestor(&parent.root, &args.target_commit, &args.source_commit)
        .await?
    {
        let mut result = ToolResult::text(
            "The branches diverged. Resolve their differences in the child worktree and retry with its updated commit.",
        );
        result.is_error = true;
        result.structured_content = json!({"status":"diverged","target_commit":args.target_commit,"source_commit":args.source_commit});
        return Ok(result);
    }
    git.branch_at(&parent.root, &args.target_branch, &args.target_commit)
        .await?;
    let mut result = git
        .change(
            vec![
                "merge".into(),
                "--ff-only".into(),
                "--no-autostash".into(),
                "--no-overwrite-ignore".into(),
                "--no-squash".into(),
                "--no-edit".into(),
                "--".into(),
                args.source_commit.clone().into(),
            ],
            &parent.root,
        )
        .await?;
    if result.is_error {
        // A rejected or interrupted Git merge can have changed files or refs.
        return Ok(unknown(
            result,
            "Inspect the parent checkout and branch before retrying integration.",
        ));
    }
    let check = async {
        git.branch_at(&parent.root, &args.target_branch, &args.source_commit)
            .await?;
        git.clean(&parent, false).await
    };
    if check.await.is_err() {
        return Ok(unknown(
            result,
            "Could not verify the target branch after integration.",
        ));
    }
    result.structured_content["status"] = "integrated".into();
    result.structured_content["source_commit"] = json!(args.source_commit);
    result.structured_content["target_commit"] = result.structured_content["source_commit"].clone();
    Ok(result)
}

async fn check_pair(
    git: &Git,
    args: &GitIntegrateArgs,
    cleanup: bool,
) -> Result<(Checkout, Checkout), ToolError> {
    validate_child(&args.worktree)?;
    validate_oid(&args.source_commit)?;
    validate_oid(&args.target_commit)?;
    let parent = git.parent().await?;
    let child = git.child(&parent, &args.worktree).await?;
    git.branch_at(&parent.root, &args.target_branch, &args.target_commit)
        .await?;
    git.branch_at(&child.root, &args.worktree.branch, &args.source_commit)
        .await?;
    git.clean(&parent, false).await?;
    git.clean(&child, cleanup).await?;
    if !git
        .ancestor(
            &parent.root,
            &args.worktree.base_commit,
            &args.source_commit,
        )
        .await?
    {
        return Err(invalid(
            "child result does not descend from the recorded base commit",
        ));
    }
    Ok((parent, child))
}

fn unknown(mut result: ToolResult, message: &'static str) -> ToolResult {
    result.is_error = true;
    result.structured_content["outcome_unknown"] = true.into();
    result.structured_content["status"] = "uncertain".into();
    result.content.push(ContentBlock::text(message));
    result
}

fn validate_oid(oid: &str) -> Result<(), ToolError> {
    if !matches!(oid.len(), 40 | 64)
        || !oid
            .bytes()
            .all(|byte| byte.is_ascii_digit() || matches!(byte, b'a'..=b'f'))
    {
        return Err(invalid("Git commit must be a full lowercase object ID"));
    }
    Ok(())
}

fn validate_child(worktree: &GitWorktree) -> Result<(), ToolError> {
    validate_oid(&worktree.base_commit)?;
    if !worktree.branch.strip_prefix("quip/").is_some_and(|name| {
        !name.is_empty()
            && name.len() <= 128
            && name
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
    }) {
        return Err(invalid("child branches must use quip/<child-id>"));
    }
    if !worktree.directory.is_absolute()
        || worktree.directory.as_os_str().as_bytes().contains(&0)
        || worktree
            .directory
            .components()
            .any(|part| part == std::path::Component::ParentDir)
        || worktree.directory.to_str().is_none()
    {
        return Err(invalid(
            "child worktree directory must be an absolute UTF-8 path without parent traversal",
        ));
    }
    Ok(())
}

fn entry_exists(path: &Path) -> Result<bool, ToolError> {
    match fs::symlink_metadata(path) {
        Ok(_) => Ok(true),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error.into()),
    }
}

fn within(directory: &Path, root: &Path) -> Result<bool, ToolError> {
    let root = fs::metadata(root)?;
    for ancestor in directory.ancestors() {
        let metadata = fs::metadata(ancestor)?;
        if metadata.dev() == root.dev() && metadata.ino() == root.ino() {
            return Ok(true);
        }
    }
    Ok(false)
}

fn invalid(message: impl Into<String>) -> ToolError {
    ToolError::Invalid(message.into())
}
