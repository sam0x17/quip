#![cfg(feature = "native")]

mod common;

use common::{Fixture, text};
use quip_tools::{Cancellation, GitIntegrateArgs, GitWorktree, GitWorktreeArgs, ToolError};
use serde_json::json;
use std::{
    fs,
    path::{Path, PathBuf},
    process::Command,
    sync::atomic::Ordering,
};

struct Repo {
    fixture: Fixture,
    parent: PathBuf,
    child: PathBuf,
    base: String,
}

impl Repo {
    fn new() -> Self {
        let mut fixture = Fixture::new();
        let parent = fixture.context.cwd.join("parent project");
        let child = fixture.context.cwd.join("child 'workspace; $var");
        fs::create_dir(&parent).unwrap();
        git(&parent, &["init", "-q", "-b", "main"]);
        git(&parent, &["config", "user.name", "Fixture User"]);
        git(
            &parent,
            &["config", "user.email", "fixture@example.invalid"],
        );
        fs::write(parent.join("tracked.txt"), "original\n").unwrap();
        fs::write(parent.join(".gitignore"), "ignored/\n").unwrap();
        git(&parent, &["add", "."]);
        git(&parent, &["commit", "-qm", "initial state"]);
        let base = head(&parent);
        fixture.context.cwd = parent.clone();
        Self {
            fixture,
            parent,
            child,
            base,
        }
    }

    fn request(&self) -> GitWorktreeArgs {
        GitWorktreeArgs::Create {
            directory: self.child.clone(),
            branch: "quip/child-1".into(),
            base_commit: self.base.clone(),
        }
    }

    async fn create(&self) -> GitWorktree {
        let result = self
            .fixture
            .tools
            .git_worktree(self.request(), &self.fixture.context, Cancellation::new())
            .await
            .unwrap();
        assert!(!result.is_error, "{}", text(&result));
        assert_eq!(result.structured_content["status"], "created");
        serde_json::from_value(result.structured_content["worktree"].clone()).unwrap()
    }

    fn integrate_args(&self, worktree: &GitWorktree) -> GitIntegrateArgs {
        GitIntegrateArgs {
            worktree: worktree.clone(),
            source_commit: head(&self.child),
            target_branch: "main".into(),
            target_commit: head(&self.parent),
        }
    }

    fn cleanup_args(&self, worktree: &GitWorktree) -> GitWorktreeArgs {
        let GitIntegrateArgs {
            worktree,
            source_commit,
            target_branch,
            target_commit,
        } = self.integrate_args(worktree);
        GitWorktreeArgs::Remove {
            worktree,
            source_commit,
            target_branch,
            target_commit,
        }
    }
}

fn git_output(cwd: &Path, args: &[&str]) -> std::process::Output {
    Command::new("git")
        .current_dir(cwd)
        .args(args)
        .env_clear()
        .env("PATH", "/usr/bin:/bin")
        .env("HOME", "/nonexistent")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .output()
        .unwrap()
}

fn git(cwd: &Path, args: &[&str]) -> String {
    let output = git_output(cwd, args);
    assert!(
        output.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout).unwrap().trim().into()
}

fn head(cwd: &Path) -> String {
    git(cwd, &["rev-parse", "HEAD"])
}

fn commit_file(cwd: &Path, path: &str, content: &str) {
    fs::write(cwd.join(path), content).unwrap();
    git(cwd, &["add", "-f", "--", path]);
    git(cwd, &["commit", "-qm", "edit fixture file"]);
}

#[tokio::test]
async fn creates_from_recorded_head_then_explicitly_integrates_and_removes() {
    let mut repo = Repo::new();
    // A captured Git override must not redirect the operation away from this checkout.
    repo.fixture
        .context
        .environment
        .push(("GIT_DIR".into(), "/nonexistent-git-dir".into()));
    assert_eq!(
        repo.fixture
            .tools
            .git_worktree_base(&repo.fixture.context, Cancellation::new())
            .await
            .unwrap(),
        repo.base
    );
    let tree = repo.create().await;
    assert_eq!(tree.directory, repo.child);
    assert_eq!(tree.base_commit, repo.base);
    assert_eq!(
        git(&repo.child, &["branch", "--show-current"]),
        "quip/child-1"
    );
    assert_eq!(head(&repo.child), repo.base);

    fs::write(repo.child.join("tracked.txt"), "local draft\n").unwrap();
    repo.fixture
        .tools
        .verify_git_worktree(&tree, &repo.fixture.context, Cancellation::new())
        .await
        .unwrap();
    let wrong_branch = GitWorktree {
        branch: "quip/unrelated".into(),
        ..tree.clone()
    };
    let error = repo
        .fixture
        .tools
        .verify_git_worktree(&wrong_branch, &repo.fixture.context, Cancellation::new())
        .await
        .unwrap_err();
    assert!(error.to_string().contains("recorded branch"));
    assert_eq!(repo.fixture.observer.processes.lock().unwrap().len(), 1);

    commit_file(&repo.child, "tracked.txt", "child update\n");
    let error = repo
        .fixture
        .tools
        .verify_git_worktree(&tree, &repo.fixture.context, Cancellation::new())
        .await
        .unwrap_err();
    assert!(error.to_string().contains("recorded commit"));
    assert_eq!(head(&repo.parent), repo.base);
    let removal = repo
        .fixture
        .tools
        .git_worktree(
            repo.cleanup_args(&tree),
            &repo.fixture.context,
            Cancellation::new(),
        )
        .await
        .unwrap_err();
    assert!(removal.to_string().contains("not integrated"));
    assert!(repo.child.exists());
    let args = repo.integrate_args(&tree);
    let stale = GitIntegrateArgs {
        target_commit: args.source_commit.clone(),
        ..args.clone()
    };
    let error = repo
        .fixture
        .tools
        .git_integrate(stale, &repo.fixture.context, Cancellation::new())
        .await
        .unwrap_err();
    assert!(error.to_string().contains("recorded commit"));
    let result = repo
        .fixture
        .tools
        .execute_git(
            "git_integrate",
            json!(args),
            &repo.fixture.context,
            Cancellation::new(),
        )
        .await
        .unwrap();
    assert!(!result.is_error, "{}", text(&result));
    assert_eq!(result.structured_content["status"], "integrated");
    assert_eq!(head(&repo.parent), args.source_commit);
    assert_eq!(
        fs::read_to_string(repo.parent.join("tracked.txt")).unwrap(),
        "child update\n"
    );
    let result = repo
        .fixture
        .tools
        .git_integrate(
            repo.integrate_args(&tree),
            &repo.fixture.context,
            Cancellation::new(),
        )
        .await
        .unwrap();
    assert_eq!(result.structured_content["status"], "already_integrated");

    let result = repo
        .fixture
        .tools
        .git_worktree(
            repo.cleanup_args(&tree),
            &repo.fixture.context,
            Cancellation::new(),
        )
        .await
        .unwrap();
    assert!(!result.is_error, "{}", text(&result));
    assert_eq!(result.structured_content["status"], "removed");
    assert!(!repo.child.exists());
    assert_eq!(
        git(&repo.parent, &["rev-parse", "refs/heads/quip/child-1"]),
        args.source_commit
    );
    assert_eq!(repo.fixture.observer.processes.lock().unwrap().len(), 3);
}

#[tokio::test]
async fn refuses_dirty_parents_and_never_releases_an_unrecorded_git_process() {
    let repo = Repo::new();
    let untracked = repo.parent.join("unfinished.txt");
    fs::write(&untracked, "preserve\n").unwrap();
    let error = repo
        .fixture
        .tools
        .git_worktree_base(&repo.fixture.context, Cancellation::new())
        .await
        .unwrap_err();
    assert!(error.to_string().contains("uncommitted or untracked"));
    let error = repo
        .fixture
        .tools
        .git_worktree(repo.request(), &repo.fixture.context, Cancellation::new())
        .await
        .unwrap_err();
    assert!(
        matches!(error, ToolError::Invalid(message) if message.contains("uncommitted or untracked"))
    );
    assert!(!repo.child.exists());
    assert!(repo.fixture.observer.processes.lock().unwrap().is_empty());
    fs::remove_file(untracked).unwrap();

    let cancellation = Cancellation::new();
    cancellation.cancel();
    let error = repo
        .fixture
        .tools
        .git_worktree(repo.request(), &repo.fixture.context, cancellation)
        .await
        .unwrap_err();
    assert!(matches!(error, ToolError::Cancelled));
    repo.fixture.observer.fail.store(true, Ordering::SeqCst);
    let result = repo
        .fixture
        .tools
        .git_worktree(repo.request(), &repo.fixture.context, Cancellation::new())
        .await
        .unwrap();
    assert!(result.is_error);
    assert_eq!(result.structured_content["binding_failed"], true);
    assert!(!repo.child.exists());
    assert!(git(&repo.parent, &["branch", "--list", "quip/*"]).is_empty());
}

#[tokio::test]
async fn reports_divergence_without_touching_the_parent_or_autostashing() {
    let repo = Repo::new();
    let tree = repo.create().await;
    commit_file(&repo.parent, "tracked.txt", "parent work\n");
    commit_file(&repo.child, "tracked.txt", "child work\n");
    let args = repo.integrate_args(&tree);
    let result = repo
        .fixture
        .tools
        .git_integrate(args.clone(), &repo.fixture.context, Cancellation::new())
        .await
        .unwrap();
    assert!(result.is_error);
    assert_eq!(result.structured_content["status"], "diverged");
    assert_eq!(head(&repo.parent), args.target_commit);
    assert_eq!(
        fs::read_to_string(repo.parent.join("tracked.txt")).unwrap(),
        "parent work\n"
    );
    assert!(!repo.parent.join(".git/MERGE_HEAD").exists());
    assert_eq!(repo.fixture.observer.processes.lock().unwrap().len(), 1);

    // Follow the recovery advice in the child. The original integration
    // request must stay pinned to the old result even after resolution.
    let merge = git_output(&repo.child, &["merge", "--no-edit", "main"]);
    assert_eq!(merge.status.code(), Some(1));
    assert_eq!(
        git(&repo.child, &["rev-parse", "MERGE_HEAD"]),
        args.target_commit
    );
    assert_eq!(
        git(&repo.child, &["status", "--porcelain"]),
        "UU tracked.txt"
    );
    let resolved = "parent work\nchild work\n";
    commit_file(&repo.child, "tracked.txt", resolved);
    let error = repo
        .fixture
        .tools
        .git_integrate(args.clone(), &repo.fixture.context, Cancellation::new())
        .await
        .unwrap_err();
    assert!(error.to_string().contains("recorded commit"));
    assert_eq!(head(&repo.parent), args.target_commit);
    let result = repo
        .fixture
        .tools
        .git_integrate(
            repo.integrate_args(&tree),
            &repo.fixture.context,
            Cancellation::new(),
        )
        .await
        .unwrap();
    assert!(!result.is_error, "{}", text(&result));
    assert_eq!(result.structured_content["status"], "integrated");
    assert_eq!(head(&repo.parent), head(&repo.child));
    assert_eq!(
        fs::read_to_string(repo.parent.join("tracked.txt")).unwrap(),
        resolved
    );
    assert!(git(&repo.parent, &["stash", "list"]).is_empty());
}

#[tokio::test]
async fn integration_preserves_ignored_parent_files_and_cleanup_preserves_ignored_child_files() {
    let repo = Repo::new();
    let tree = repo.create().await;
    fs::create_dir(repo.parent.join("ignored")).unwrap();
    fs::create_dir(repo.child.join("ignored")).unwrap();
    fs::write(repo.parent.join("ignored/file"), "keep this").unwrap();
    commit_file(&repo.child, "ignored/file", "child file\n");
    let result = repo
        .fixture
        .tools
        .git_integrate(
            repo.integrate_args(&tree),
            &repo.fixture.context,
            Cancellation::new(),
        )
        .await
        .unwrap();
    assert!(result.is_error, "{}", text(&result));
    assert_eq!(head(&repo.parent), repo.base);
    assert_eq!(
        fs::read_to_string(repo.parent.join("ignored/file")).unwrap(),
        "keep this"
    );
    fs::remove_file(repo.parent.join("ignored/file")).unwrap();
    let result = repo
        .fixture
        .tools
        .git_integrate(
            repo.integrate_args(&tree),
            &repo.fixture.context,
            Cancellation::new(),
        )
        .await
        .unwrap();
    assert!(!result.is_error, "{}", text(&result));
    fs::write(repo.child.join("ignored/private"), "keep this too").unwrap();
    let error = repo
        .fixture
        .tools
        .git_worktree(
            repo.cleanup_args(&tree),
            &repo.fixture.context,
            Cancellation::new(),
        )
        .await
        .unwrap_err();
    assert!(error.to_string().contains("ignored files"));
    assert_eq!(
        fs::read_to_string(repo.child.join("ignored/private")).unwrap(),
        "keep this too"
    );
    fs::remove_file(repo.child.join("ignored/private")).unwrap();

    git(
        &repo.child,
        &["update-index", "--assume-unchanged", "tracked.txt"],
    );
    fs::write(repo.child.join("tracked.txt"), "hidden modification\n").unwrap();
    let error = repo
        .fixture
        .tools
        .git_worktree(
            repo.cleanup_args(&tree),
            &repo.fixture.context,
            Cancellation::new(),
        )
        .await
        .unwrap_err();
    assert!(error.to_string().contains("assume-unchanged"));
    assert_eq!(
        fs::read_to_string(repo.child.join("tracked.txt")).unwrap(),
        "hidden modification\n"
    );
}

#[tokio::test]
async fn inspects_the_committed_child_delta_and_reports_uncommitted_work() {
    let repo = Repo::new();
    let worktree = repo.create().await;
    let mut context = repo.fixture.context.clone();
    context.cwd = repo.child.clone();
    commit_file(
        &repo.child,
        "changed λ\nfile.txt",
        "observed child content\n",
    );
    fs::write(repo.child.join("tracked.txt"), "uncommitted edit\n").unwrap();
    let source = head(&repo.child);
    let report = repo
        .fixture
        .tools
        .inspect_git_worktree(&worktree, &context, Cancellation::new())
        .await
        .unwrap();
    assert_eq!(report.commit, source);
    assert_eq!(report.changed_paths, ["changed λ\nfile.txt"]);
    assert!(
        report
            .unresolved
            .iter()
            .any(|item| item.contains("uncommitted"))
    );
    let diff = report.diff.unwrap();
    assert_eq!(diff.media_type, "text/x-diff");
    let committed = repo.fixture.artifacts.bytes(&diff);
    let committed = std::str::from_utf8(&committed).unwrap();
    assert!(committed.contains("+observed child content"));
    assert!(!committed.contains("uncommitted edit"));
    assert_eq!(head(&repo.parent), repo.base);
    assert_eq!(
        fs::read_to_string(repo.child.join("tracked.txt")).unwrap(),
        "uncommitted edit\n"
    );

    git(&repo.child, &["checkout", "--detach", "HEAD"]);
    let error = repo
        .fixture
        .tools
        .inspect_git_worktree(&worktree, &context, Cancellation::new())
        .await
        .unwrap_err();
    assert!(matches!(error, ToolError::Invalid(_)));

    let tree = git(&repo.child, &["rev-parse", "HEAD^{tree}"]);
    let unrelated = git(&repo.child, &["commit-tree", &tree, "-m", "Unrelated root"]);
    git(
        &repo.child,
        &[
            "update-ref",
            &format!("refs/heads/{}", worktree.branch),
            &unrelated,
        ],
    );
    git(&repo.child, &["checkout", &worktree.branch]);
    let error = repo
        .fixture
        .tools
        .inspect_git_worktree(&worktree, &context, Cancellation::new())
        .await
        .unwrap_err();
    assert!(matches!(error, ToolError::Invalid(message) if message.contains("assigned base")));
}

#[tokio::test]
async fn result_artifact_cap_keeps_paths_and_reports_omitted_diff() {
    let repo = Repo::new();
    let worktree = repo.create().await;
    let mut context = repo.fixture.context.clone();
    context.cwd = repo.child.clone();
    context.limits.max_inline_bytes = 128;
    context.limits.max_artifact_bytes = 128;
    commit_file(
        &repo.child,
        "tracked.txt",
        &"expanded fixture data\n".repeat(50),
    );
    let report = repo
        .fixture
        .tools
        .inspect_git_worktree(&worktree, &context, Cancellation::new())
        .await
        .unwrap();
    assert_eq!(report.commit, head(&repo.child));
    assert_eq!(report.changed_paths, ["tracked.txt"]);
    assert!(report.diff.is_none());
    assert!(
        report
            .unresolved
            .iter()
            .any(|item| item.contains("128-byte artifact limit"))
    );
}

#[tokio::test]
async fn result_inspection_disables_git_filters_and_external_diff() {
    let repo = Repo::new();
    let worktree = repo.create().await;
    let mut context = repo.fixture.context.clone();
    context.cwd = repo.child.clone();
    commit_file(
        &repo.child,
        ".gitattributes",
        "tracked.txt filter=fixture diff=fixture\n",
    );
    commit_file(&repo.child, "tracked.txt", "child committed content\n");
    fs::write(
        repo.child.join("tracked.txt"),
        "would run a clean filter on this edit\n",
    )
    .unwrap();
    let marker = repo.fixture.root.path().join("external tool did run");
    let command = format!("printf invoked > '{}'; cat", marker.display());
    for key in [
        "filter.fixture.clean",
        "diff.fixture.textconv",
        "diff.external",
    ] {
        git(&repo.parent, &["config", key, &command]);
    }
    let report = repo
        .fixture
        .tools
        .inspect_git_worktree(&worktree, &context, Cancellation::new())
        .await
        .unwrap();
    assert!(report.diff.is_some());
    assert!(
        report
            .unresolved
            .iter()
            .any(|item| item.contains("clean filters"))
    );
    assert!(!marker.exists());
}
