//! Optional local evidence for a checkpoint. Call only with permission to read
//! the project. All returned text, including commit subjects, is untrusted.

use crate::redact::SecretRedactor;
use std::{
    fs,
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
    process::Stdio,
    time::Duration,
};
use tokio::{io::AsyncReadExt, process::Command, time::timeout};

/// Observe the nearest checkout, with a single deadline across all queries.
/// A missing tool, unsupported repository or failed observation is harmless.
pub(super) async fn snapshot(
    cwd: &Path,
    home: Option<&Path>,
    secrets: &SecretRedactor,
) -> Option<String> {
    if !cwd.is_absolute() {
        return None;
    }
    let observation = observe(cwd.to_owned(), home.map(Path::to_owned), secrets);
    timeout(Duration::from_millis(1500), observation)
        .await
        .ok()?
}

// Never ask a chat's PATH to find a program for an implicit observation.
// Apple's /usr/bin/git shim can open a software installation prompt.
fn program() -> Option<&'static str> {
    #[cfg(target_os = "macos")]
    let candidates = [
        "/Library/Developer/CommandLineTools/usr/bin/git",
        "/Applications/Xcode.app/Contents/Developer/usr/bin/git",
    ];
    #[cfg(not(target_os = "macos"))]
    let candidates = ["/usr/bin/git"];
    candidates
        .into_iter()
        .find(|path| Path::new(path).is_file())
}

fn root(cwd: PathBuf, home: Option<PathBuf>) -> Option<PathBuf> {
    let home = home
        .or_else(std::env::home_dir)
        .map(|p| p.canonicalize().unwrap_or(p));
    for parent in cwd.canonicalize().ok()?.ancestors() {
        if parent.parent().is_none() || Some(parent) == home.as_deref() {
            break;
        }
        match fs::symlink_metadata(parent.join(".git")) {
            Ok(marker) if marker.is_dir() || marker.is_file() => return Some(parent.to_owned()),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            _ => break,
        }
    }
    None
}

fn git() -> Option<Command> {
    let mut command = Command::new(program()?);
    command
        .current_dir("/")
        .env_clear()
        .env("LC_ALL", "C")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_ATTR_NOSYSTEM", "1")
        .env("GIT_NO_REPLACE_OBJECTS", "1")
        .env("GIT_NO_LAZY_FETCH", "1")
        .env("GIT_ALLOW_PROTOCOL", "")
        .env("GIT_TERMINAL_PROMPT", "0")
        .args([
            "--no-pager",
            "--no-optional-locks",
            "-c",
            "core.fsmonitor=false",
            "-c",
            "core.hooksPath=/dev/null",
        ])
        .kill_on_drop(true)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    Some(command)
}

const MAX_BYTES: usize = 64 * 1024;

async fn read(command: &mut Command, args: &[&str]) -> Option<String> {
    let mut child = command.args(args).spawn().ok()?;
    let mut bytes = Vec::new();
    child
        .stdout
        .take()?
        .take(MAX_BYTES as u64 + 1)
        .read_to_end(&mut bytes)
        .await
        .ok()?;
    if bytes.len() > MAX_BYTES || !child.wait().await.ok()?.success() {
        return None;
    }
    Some(
        String::from_utf8(bytes)
            .ok()?
            .trim_end_matches('\n')
            .to_owned(),
    )
}

fn clipped(text: &str, limit: usize) -> String {
    let mut out = String::new();
    for c in text.chars() {
        if out.len() + c.len_utf8() > limit {
            out.push_str("… [truncated]");
            break;
        }
        out.push(if c.is_control() && c != '\n' { ' ' } else { c });
    }
    out
}

fn oid(text: &str) -> bool {
    matches!(text.len(), 40 | 64) && text.bytes().all(|b| b.is_ascii_hexdigit())
}

async fn observe(cwd: PathBuf, home: Option<PathBuf>, secrets: &SecretRedactor) -> Option<String> {
    let root = tokio::task::spawn_blocking(move || root(cwd, home))
        .await
        .ok()??;

    // Query only administrative paths and reference names/IDs with the
    // checkout's configuration. In particular core.worktree cannot redirect
    // the observation and no user-supplied string becomes a revision argument.
    let metadata = || {
        let mut cmd = git()?;
        cmd.env("GIT_DIR", root.join(".git"))
            .env("GIT_WORK_TREE", &root);
        Some(cmd)
    };
    let paths = read(
        &mut metadata()?,
        &[
            "rev-parse",
            "--path-format=absolute",
            "--absolute-git-dir",
            "--git-common-dir",
            "--show-object-format",
        ],
    )
    .await?;
    let mut lines = paths.lines();
    let admin = Path::new(lines.next()?);
    let common = Path::new(lines.next()?);
    let format = lines.next()?;
    if !admin.is_absolute() || !common.is_absolute() || lines.next().is_some() {
        return None;
    }
    // Never take the history of a different project just because a .git
    // file points there. A linked worktree must also be registered in the
    // opposite direction. The first list entry is the main checkout.
    if admin == root.join(".git") {
        if common != admin {
            return None;
        }
    } else {
        if admin.parent()? != common.join("worktrees") {
            return None;
        }
        let registered = read(&mut metadata()?, &["worktree", "list", "--porcelain", "-z"]).await?;
        if !registered.split("\0\0").skip(1).any(|entry| {
            entry
                .split('\0')
                .next()
                .and_then(|s| s.strip_prefix("worktree "))
                .is_some_and(|path| Path::new(path) == root)
        }) {
            return None;
        }
    }
    let branch = read(
        &mut metadata()?,
        &["symbolic-ref", "--quiet", "--short", "HEAD"],
    )
    .await;
    let head = read(
        &mut metadata()?,
        &["rev-parse", "--verify", "--quiet", "HEAD"],
    )
    .await;
    if head.as_ref().is_some_and(|hash| !oid(hash)) || (head.is_none() && branch.is_none()) {
        return None;
    }

    // A config preflight followed by 'git status' would still allow a new
    // clean filter to be installed between the two calls. Give Git a private
    // administrative directory with only a fixed HEAD, the existing objects
    // and this worktree's index. Never link the repository's config or hooks.
    let private = tempfile::Builder::new()
        .permissions(fs::Permissions::from_mode(0o700))
        .tempdir()
        .ok()?;
    fs::create_dir(private.path().join("refs")).ok()?;
    fs::write(
        private.path().join("HEAD"),
        head.as_deref().unwrap_or("ref: refs/heads/new"),
    )
    .ok()?;
    match format {
        "sha1" => {}
        "sha256" => fs::write(
            private.path().join("config"),
            "[core]\nrepositoryformatversion = 1\n[extensions]\nobjectFormat = sha256\n",
        )
        .ok()?,
        _ => return None,
    }
    let view = || {
        let mut cmd = git()?;
        cmd.env("GIT_DIR", private.path())
            .env("GIT_WORK_TREE", &root)
            .env("GIT_INDEX_FILE", admin.join("index"))
            .env("GIT_OBJECT_DIRECTORY", common.join("objects"))
            // Keep repository-local exclusions without loading any global
            // Git configuration or sharing the checkout's hooks directory.
            .arg("-c")
            .arg(format!(
                "core.excludesFile={}/info/exclude",
                common.display()
            ))
            .arg("-C")
            .arg(&root);
        Some(cmd)
    };
    // Redact before clipping. A value spanning the cutoff must never
    // leave a prefix that will no longer match after truncation.
    let clipped = |text: &str, limit| clipped(&secrets.redact(text), limit);
    let mut text = format!(
        "Git checkout at {} ({}).",
        clipped(&root.to_string_lossy(), 256),
        clipped(branch.as_deref().unwrap_or("detached HEAD"), 128)
    );
    if let Some(head) = head {
        text.push_str(&format!(" HEAD is {}.", &head[..12]));
        if branch.is_some() {
            let upstream = read(
                &mut metadata()?,
                &["rev-parse", "--verify", "--quiet", "@{upstream}"],
            )
            .await;
            if let Some(hash) = upstream.filter(|hash| oid(hash)) {
                text.push_str(&format!(" Cached upstream is {}.", &hash[..12]));
                let range = format!("HEAD...{hash}");
                if let Some(count) = read(
                    &mut view()?,
                    &["rev-list", "--left-right", "--count", &range, "--"],
                )
                .await
                    && let Some((ahead, behind)) = count.split_once('\t')
                {
                    text.push_str(&format!(" HEAD is {ahead} ahead and {behind} behind."));
                }
            } else {
                text.push_str(" No local upstream found.");
            }
        }
        if let Some(log) = read(
            &mut view()?,
            &[
                "log",
                "-3",
                "--abbrev=12",
                "--format=%h %ct %s",
                "--no-patch",
                "--no-notes",
                "HEAD",
                "--",
            ],
        )
        .await
        {
            text.push_str("\nRecent commits with committer times\n");
            let log = log
                .lines()
                .filter_map(|line| {
                    let (id, rest) = line.split_once(' ')?;
                    let (epoch, subject) = rest.split_once(' ')?;
                    let date = crate::clock::from_epoch(epoch.parse().ok()?)?;
                    Some(format!("{id} {date} {subject}"))
                })
                .collect::<Vec<_>>()
                .join("\n");
            text.push_str(&clipped(&log, 768));
        }
    } else {
        text.push_str(" No HEAD commit found.");
    }
    text.push_str("\nShort status excludes filters, global rules and submodules.\n");
    match read(
        &mut view()?,
        &[
            "status",
            "--porcelain=v1",
            "--untracked-files=normal",
            "--ignore-submodules=all",
            "--no-renames",
        ],
    )
    .await
    {
        Some(status) if status.is_empty() => text.push_str("No changes listed."),
        Some(status) => text.push_str(&clipped(&status, 1024)),
        None => text.push_str("Status was unavailable or exceeded the output limit."),
    }
    Some(text)
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn snapshot(cwd: &Path, home: Option<&Path>) -> Option<String> {
        super::snapshot(cwd, home, &SecretRedactor::default()).await
    }

    #[tokio::test]
    async fn git_secrets_are_removed_before_the_log_cutoff() {
        let tmp = repo();
        let secret = "private-example-of-a-crossing-value";
        let subject = format!("{}{secret}", "x".repeat(716));
        run(tmp.path(), &["commit", "--allow-empty", "-qm", &subject]);
        let redactor = SecretRedactor::new(
            [("TEST_TOKEN", secret)],
            &crate::secrets::Credentials::default(),
        );
        let text = super::snapshot(tmp.path(), None, &redactor).await.unwrap();
        assert!(text.contains("[truncated]"));
        assert!(!text.contains("private-"));
    }

    fn run(dir: &Path, args: &[&str]) {
        let output = std::process::Command::new(program().expect("system Git"))
            .env_clear()
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .current_dir(dir)
            .args(args)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{:?}",
            String::from_utf8_lossy(&output.stderr)
        );
    }

    fn repo() -> tempfile::TempDir {
        let tmp = tempfile::Builder::new()
            .prefix("checkout fixture ")
            .tempdir()
            .unwrap();
        run(tmp.path(), &["init", "-q", "-b", "trunk"]);
        run(tmp.path(), &["config", "user.name", "Fixture"]);
        run(
            tmp.path(),
            &["config", "user.email", "fixture@example.invalid"],
        );
        tmp
    }

    #[tokio::test]
    async fn checkpoint_reads_recent_commits_and_cached_divergence_from_nested_directory() {
        let tmp = repo();
        let dir = tmp.path();
        fs::create_dir(dir.join("nested")).unwrap();
        fs::write(dir.join("source"), "original").unwrap();
        run(dir, &["add", "source"]);
        run(dir, &["commit", "-qm", "older than three"]);
        run(dir, &["branch", "base"]);
        run(dir, &["branch", "--set-upstream-to=base"]);
        for title in ["first change", "second change", "latest change"] {
            run(dir, &["commit", "--allow-empty", "-qm", title]);
        }
        fs::write(dir.join("source"), "updated").unwrap();
        fs::write(dir.join("new name"), "secret file contents").unwrap();
        fs::create_dir_all(dir.join(".git/info")).unwrap();
        fs::write(dir.join(".git/info/exclude"), "private-file\n").unwrap();
        fs::write(dir.join("private-file"), "local").unwrap();
        let index = fs::read(dir.join(".git/index")).unwrap();
        let text = snapshot(&dir.join("nested"), None).await.unwrap();
        for expected in [
            "trunk",
            "3 ahead and 0 behind",
            "first change",
            "second change",
            "latest change",
            " M source",
            "?? \"new name\"",
        ] {
            assert!(text.contains(expected), "{text}");
        }
        assert!(!text.contains("older than three"));
        assert!(!text.contains("secret file contents"));
        assert!(!text.contains("private-file"));
        let epoch = read(
            git().unwrap().current_dir(dir),
            &["log", "-1", "--format=%ct"],
        )
        .await
        .unwrap();
        let date = crate::clock::from_epoch(epoch.parse().unwrap()).unwrap();
        assert!(
            text.lines()
                .nth(2)
                .unwrap()
                .ends_with(&format!(" {date} latest change"))
        );
        assert_eq!(index, fs::read(dir.join(".git/index")).unwrap());
        assert!(!dir.join(".git/index.lock").exists());
    }

    #[tokio::test]
    async fn unborn_and_detached_linked_worktrees_keep_their_own_status() {
        let tmp = repo();
        let dir = tmp.path();
        fs::write(dir.join("source"), "original").unwrap();
        let unborn = snapshot(dir, None).await.unwrap();
        assert!(
            unborn.contains("No HEAD commit found") && unborn.contains("?? source"),
            "{unborn}"
        );
        run(dir, &["add", "source"]);
        run(dir, &["commit", "-qm", "first"]);
        run(
            dir,
            &["worktree", "add", "-q", "--detach", "linked checkout"],
        );
        let linked = dir.join("linked checkout");
        fs::write(linked.join("file"), "new").unwrap();
        run(&linked, &["add", "file"]);
        let text = snapshot(&linked, None).await.unwrap();
        assert!(
            text.contains("detached HEAD") && text.contains("A  file") && text.contains("first"),
            "{text}"
        );
    }

    #[tokio::test]
    async fn implicit_observation_skips_configured_commands_and_hides_control_bytes() {
        let tmp = repo();
        let dir = tmp.path();
        fs::write(dir.join("source"), "original").unwrap();
        run(dir, &["add", "source"]);
        run(dir, &["commit", "-qm", "untrusted \u{1b}[31m commit"]);
        fs::write(dir.join(".gitattributes"), "source filter=trap diff=trap\n").unwrap();
        fs::write(dir.join("source"), "updated").unwrap();
        let trap = dir.join("trap");
        fs::write(
            &trap,
            "#!/bin/sh\ntouch \"$(dirname \"$0\")/ran\"\nexit 1\n",
        )
        .unwrap();
        fs::set_permissions(&trap, fs::Permissions::from_mode(0o755)).unwrap();
        for key in [
            "core.fsmonitor",
            "filter.trap.clean",
            "diff.trap.textconv",
            "gpg.program",
            "diff.external",
        ] {
            run(dir, &["config", key, "./trap"]);
        }
        run(dir, &["config", "log.showSignature", "true"]);
        let text = snapshot(dir, None).await.unwrap();
        assert!(
            text.contains("No local upstream found") && text.contains(" M source"),
            "{text}"
        );
        assert!(text.contains("untrusted") && !text.contains('\u{1b}'));
        assert!(!dir.join("ran").exists());
    }

    #[tokio::test]
    async fn observations_stop_at_home_and_reject_an_unrelated_git_directory() {
        let tmp = repo();
        let dir = tmp.path();
        let child = dir.join("project");
        fs::create_dir(&child).unwrap();
        assert!(snapshot(dir, Some(dir)).await.is_none());
        assert!(snapshot(&child, Some(dir)).await.is_none());
        assert!(snapshot(Path::new("/"), None).await.is_none());
        fs::write(child.join(".git"), "gitdir: ../.git\n").unwrap();
        assert!(snapshot(&child, None).await.is_none());

        run(dir, &["commit", "--allow-empty", "-qm", "first"]);
        run(dir, &["worktree", "add", "-q", "--detach", "legitimate"]);
        fs::copy(dir.join("legitimate/.git"), child.join(".git")).unwrap();
        assert!(snapshot(&child, None).await.is_none());
    }

    #[tokio::test]
    async fn blocked_git_query_does_not_hold_the_checkpoint_open() {
        let tmp = repo();
        let config = tmp.path().join(".git/config");
        fs::remove_file(&config).unwrap();
        assert!(
            std::process::Command::new("/usr/bin/mkfifo")
                .arg(&config)
                .status()
                .unwrap()
                .success()
        );
        let result = timeout(Duration::from_secs(5), snapshot(tmp.path(), None)).await;
        assert!(result.unwrap().is_none());
    }

    #[tokio::test]
    async fn missing_checkout_and_large_status_are_bounded() {
        let tmp = tempfile::tempdir().unwrap();
        assert!(snapshot(tmp.path(), None).await.is_none());
        assert!(snapshot(Path::new("."), None).await.is_none());
        let tmp = repo();
        for i in 0..100 {
            fs::write(tmp.path().join(format!("long-file-name-{i}")), "").unwrap();
        }
        let text = snapshot(tmp.path(), None).await.unwrap();
        assert!(text.contains("[truncated]") && text.len() < 2700, "{text}");
    }
}
