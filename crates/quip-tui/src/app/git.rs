//! The footer's Git branch, read from the repository's own files.
//!
//! The search walks up from the chat's directory to the first `.git` entry:
//! a directory, or a worktree's or submodule's `.git` file naming its
//! `gitdir:`. The branch is the name in that checkout's `HEAD`. A `HEAD` that
//! names no branch shows as `detached`. Git runs only for a reftable
//! repository, whose `HEAD` always names the placeholder branch `.invalid`.
//! Nothing here starts a process for an ordinary repository, so the attach
//! that reads the branch on the client's thread never waits for one.

use std::fs;
use std::path::{Component, Path, PathBuf};
use std::process::{Command, Stdio};

/// What a branch read needs: the directory holding `.git`, where git runs
/// for a reftable repository, and the checkout's `HEAD` file (a worktree's
/// own, never the main checkout's).
#[derive(Debug, PartialEq, Eq)]
struct GitPaths {
    repo_dir: PathBuf,
    head: PathBuf,
}

/// The branch the footer shows for a chat running in `cwd`: the branch its
/// repository's `HEAD` names, `detached` when it names none, or `None`
/// outside a repository or when the files cannot be read.
pub(super) fn branch(cwd: &Path) -> Option<String> {
    read_branch(&find_git_paths(cwd)?, symbolic_ref)
}

/// Walks up from `cwd` to the first `.git` that is a directory, or a file
/// whose content starts with `gitdir: `. A `.git` file without that prefix,
/// or an entry that is neither, is passed over. The search ends with `None`
/// when the repository it finds has no `HEAD`, its `.git` file cannot be
/// read, or the `gitdir:` directory has a `commondir` that cannot be read
/// (see `commondir_readable`). The walk follows `cwd` as written, so a
/// symbolic link in it leads up through the link's parent, not its target's.
fn find_git_paths(cwd: &Path) -> Option<GitPaths> {
    let mut dir = cwd;
    loop {
        let git = dir.join(".git");
        if let Ok(metadata) = fs::metadata(&git) {
            if metadata.is_file() {
                let content = fs::read(&git).ok()?;
                let content = String::from_utf8_lossy(&content);
                if let Some(target) = trim(&content).strip_prefix("gitdir: ") {
                    let gitdir = resolve(dir, trim(target));
                    let head = gitdir.join("HEAD");
                    if !head.exists() || !commondir_readable(&gitdir) {
                        return None;
                    }
                    return Some(GitPaths {
                        repo_dir: dir.to_owned(),
                        head,
                    });
                }
            } else if metadata.is_dir() {
                let head = git.join("HEAD");
                return head.exists().then(|| GitPaths {
                    repo_dir: dir.to_owned(),
                    head,
                });
            }
        }
        dir = dir.parent()?;
    }
}

/// Whether the `commondir` file in a worktree's `gitdir`, which names the
/// main repository's directory, is absent or can be read. Its content is not
/// used, since the branch comes from the worktree's own `HEAD`, but a
/// `commondir` that is a directory or cannot be read ends the search with no
/// branch. Only a regular file is read, so a pipe named `commondir` shows no
/// branch instead of blocking the client's thread. A symbolic link that
/// leads nowhere counts as absent.
fn commondir_readable(gitdir: &Path) -> bool {
    let commondir = gitdir.join("commondir");
    match fs::metadata(&commondir) {
        Err(_) => true,
        Ok(metadata) => metadata.is_file() && fs::read(&commondir).is_ok(),
    }
}

/// The branch `paths.head` names. `symbolic_ref` answers for a reftable
/// repository; when it has no answer the head shows as `detached`. An empty
/// branch name shows nothing.
fn read_branch(
    paths: &GitPaths,
    symbolic_ref: impl FnOnce(&Path) -> Option<String>,
) -> Option<String> {
    // Only a regular file is read: a pipe named `HEAD` would block the
    // client's thread.
    if !fs::metadata(&paths.head).ok()?.is_file() {
        return None;
    }
    let content = fs::read(&paths.head).ok()?;
    let content = String::from_utf8_lossy(&content);
    let branch = match trim(&content).strip_prefix("ref: refs/heads/") {
        Some(".invalid") => symbolic_ref(&paths.repo_dir).unwrap_or_else(|| "detached".to_owned()),
        Some(branch) => branch.to_owned(),
        None => "detached".to_owned(),
    };
    (!branch.is_empty()).then_some(branch)
}

/// Git's name for the branch of the repository at `repo_dir`, with no
/// optional locks taken, or `None` for a detached `HEAD` or when git cannot
/// run.
fn symbolic_ref(repo_dir: &Path) -> Option<String> {
    let output = Command::new("git")
        .args([
            "--no-optional-locks",
            "symbolic-ref",
            "--quiet",
            "--short",
            "HEAD",
        ])
        .current_dir(repo_dir)
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .ok()?;
    let branch = String::from_utf8_lossy(&output.stdout);
    let branch = trim(&branch);
    (output.status.success() && !branch.is_empty()).then(|| branch.to_owned())
}

/// `target` resolved against `base` and normalized by its components, so
/// `..` removes the component written before it, as path text, without
/// following a symbolic link. An absolute `target` replaces `base`.
fn resolve(base: &Path, target: &str) -> PathBuf {
    let mut resolved = PathBuf::new();
    for component in base.join(target).components() {
        match component {
            Component::ParentDir => {
                resolved.pop();
            }
            Component::CurDir => {}
            component => resolved.push(component),
        }
    }
    resolved
}

/// `text` without what JavaScript's `String.prototype.trim` removes around
/// it: Unicode white space and line terminators except NEL (U+0085), and
/// the byte order mark U+FEFF.
fn trim(text: &str) -> &str {
    text.trim_matches(|c: char| (c.is_whitespace() && c != '\u{85}') || c == '\u{feff}')
}

#[cfg(test)]
mod tests {
    use super::*;
    use quip_types::Session;

    fn write(path: &Path, text: &str) {
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, text).unwrap();
    }

    /// A repository at `dir` whose `.git/HEAD` holds `head`.
    fn repository(dir: &Path, head: &str) {
        write(&dir.join(".git/HEAD"), head);
    }

    fn git_never_runs(_: &Path) -> Option<String> {
        panic!("git ran for a HEAD that names its branch")
    }

    /// Runs git in `dir` without the user's or the system's configuration.
    fn git(dir: &Path, args: &[&str]) -> bool {
        Command::new("git")
            .arg("-C")
            .arg(dir)
            .args(["-c", "maintenance.auto=false", "-c", "gc.auto=0"])
            .args(args)
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env_remove("GIT_DIR")
            .env_remove("GIT_WORK_TREE")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .is_ok_and(|status| status.success())
    }

    fn commit(repo: &Path) -> bool {
        git(
            repo,
            &[
                "-c",
                "user.name=Quip",
                "-c",
                "user.email=quip@example.invalid",
                "commit",
                "-q",
                "--allow-empty",
                "-m",
                "start",
            ],
        )
    }

    #[test]
    fn a_repository_shows_the_branch_its_head_names_from_any_directory_below_it() {
        let root = tempfile::tempdir().unwrap();
        repository(root.path(), "ref: refs/heads/feature/footer\n");
        let nested = root.path().join("src/app");
        fs::create_dir_all(&nested).unwrap();
        // A directory that is gone still finds the repository above it.
        for dir in [root.path().to_owned(), nested, root.path().join("gone/dir")] {
            let paths = find_git_paths(&dir).unwrap();
            assert_eq!(paths.repo_dir, root.path(), "{}", dir.display());
            assert_eq!(paths.head, root.path().join(".git/HEAD"));
            assert_eq!(
                read_branch(&paths, git_never_runs).as_deref(),
                Some("feature/footer")
            );
        }
    }

    #[test]
    fn a_worktree_shows_its_own_branch_and_not_the_main_checkouts() {
        let root = tempfile::tempdir().unwrap();
        let main = root.path().join("main");
        repository(&main, "ref: refs/heads/main\n");
        let admin = main.join(".git/worktrees/side");
        write(&admin.join("HEAD"), "ref: refs/heads/side\n");
        write(&admin.join("commondir"), "../..\n");
        let side = root.path().join("side");
        write(
            &side.join(".git"),
            &format!("gitdir: {}\n", admin.display()),
        );
        fs::create_dir_all(side.join("src")).unwrap();

        let paths = find_git_paths(&side.join("src")).unwrap();
        assert_eq!(paths.repo_dir, side);
        assert_eq!(paths.head, admin.join("HEAD"));
        assert_eq!(branch(&side.join("src")).as_deref(), Some("side"));
        assert_eq!(branch(&main).as_deref(), Some("main"));
    }

    #[test]
    fn a_worktree_whose_commondir_cannot_be_read_shows_no_branch() {
        use std::os::unix::fs::PermissionsExt;

        let root = tempfile::tempdir().unwrap();
        let main = root.path().join("main");
        repository(&main, "ref: refs/heads/main\n");
        let admin = main.join(".git/worktrees/side");
        write(&admin.join("HEAD"), "ref: refs/heads/side\n");
        let side = root.path().join("side");
        write(
            &side.join(".git"),
            &format!("gitdir: {}\n", admin.display()),
        );
        let commondir = admin.join("commondir");

        // Its content is not used: a path to nowhere, bytes that are not
        // UTF-8 and a symbolic link that leads nowhere still show the branch.
        for content in [&b"../..\n"[..], b"nowhere\n", b"\xff\xfe"] {
            fs::write(&commondir, content).unwrap();
            assert_eq!(branch(&side).as_deref(), Some("side"), "{content:?}");
        }
        fs::remove_file(&commondir).unwrap();
        std::os::unix::fs::symlink(root.path().join("missing"), &commondir).unwrap();
        assert_eq!(branch(&side).as_deref(), Some("side"));
        fs::remove_file(&commondir).unwrap();

        fs::create_dir(&commondir).unwrap();
        assert_eq!(find_git_paths(&side), None);
        assert_eq!(branch(&side), None);
        fs::remove_dir(&commondir).unwrap();

        write(&commondir, "../..\n");
        fs::set_permissions(&commondir, fs::Permissions::from_mode(0o000)).unwrap();
        // A user who may read any file, such as root, still reads this one.
        if fs::read(&commondir).is_err() {
            assert_eq!(find_git_paths(&side), None);
            assert_eq!(branch(&side), None);
        }
    }

    #[test]
    fn a_relative_gitdir_resolves_from_the_path_as_written() {
        let root = tempfile::tempdir().unwrap();
        let root = root.path();
        repository(root, "ref: refs/heads/main\n");
        // A submodule's `.git` file names its directory relative to itself.
        let lib = root.join("vendor/lib");
        write(&lib.join(".git"), "gitdir: ../../.git/modules/lib");
        write(
            &root.join(".git/modules/lib/HEAD"),
            "ref: refs/heads/pinned\n",
        );
        assert_eq!(
            find_git_paths(&lib).unwrap().head,
            root.join(".git/modules/lib/HEAD")
        );
        assert_eq!(branch(&lib).as_deref(), Some("pinned"));

        // `..` steps back over the path as written, not out of a link's
        // target: through `linked`, one level below the root, the same file
        // names a directory above the root, which has no `HEAD`.
        let linked = root.join("linked");
        std::os::unix::fs::symlink(&lib, &linked).unwrap();
        assert_eq!(resolve(&linked, "../../.git/modules/lib"), {
            let mut above = root.to_owned();
            above.pop();
            above.join(".git/modules/lib")
        });
        assert_eq!(find_git_paths(&linked), None);
    }

    #[test]
    fn a_git_file_without_a_gitdir_is_passed_over() {
        let root = tempfile::tempdir().unwrap();
        repository(root.path(), "ref: refs/heads/main\n");
        let odd = root.path().join("odd");
        write(&odd.join(".git"), "not a git file\n");
        assert_eq!(find_git_paths(&odd).unwrap().repo_dir, root.path());
        assert_eq!(branch(&odd).as_deref(), Some("main"));
    }

    #[test]
    fn a_repository_without_head_ends_the_search_with_no_branch() {
        let root = tempfile::tempdir().unwrap();
        repository(root.path(), "ref: refs/heads/main\n");
        let moved = root.path().join("moved");
        let gone = root.path().join("gone");
        write(
            &moved.join(".git"),
            &format!("gitdir: {}\n", gone.display()),
        );
        assert_eq!(find_git_paths(&moved), None);
        assert_eq!(branch(&moved), None);
        let empty = root.path().join("empty");
        fs::create_dir_all(empty.join(".git")).unwrap();
        assert_eq!(find_git_paths(&empty), None);
    }

    #[test]
    fn a_head_that_names_no_branch_is_detached() {
        for head in [
            "0123456789abcdef0123456789abcdef01234567\n",
            "ref: refs/remotes/origin/main\n",
            "ref: refs/tags/v1\n",
            "",
        ] {
            let root = tempfile::tempdir().unwrap();
            repository(root.path(), head);
            assert_eq!(branch(root.path()).as_deref(), Some("detached"), "{head:?}");
        }
    }

    #[test]
    fn an_empty_name_or_an_unreadable_head_shows_no_branch() {
        let root = tempfile::tempdir().unwrap();
        repository(root.path(), "ref: refs/heads/\n");
        assert_eq!(branch(root.path()), None);

        let root = tempfile::tempdir().unwrap();
        fs::create_dir_all(root.path().join(".git/HEAD")).unwrap();
        assert_eq!(branch(root.path()), None);
    }

    /// Makes a named pipe at `path`.
    fn pipe(path: &Path) {
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        assert!(
            Command::new("/usr/bin/mkfifo")
                .arg(path)
                .status()
                .unwrap()
                .success()
        );
    }

    /// `branch(dir)`, read on another thread, so a read that waits for a
    /// pipe's writer fails the test instead of hanging it.
    fn branch_without_waiting(dir: &Path) -> Option<String> {
        let (sender, receiver) = std::sync::mpsc::channel();
        let label = dir.display().to_string();
        let dir = dir.to_owned();
        std::thread::spawn(move || sender.send(branch(&dir)));
        receiver
            .recv_timeout(std::time::Duration::from_secs(5))
            .unwrap_or_else(|_| panic!("reading the branch in {label} blocked"))
    }

    #[test]
    fn a_pipe_in_place_of_head_or_commondir_shows_no_branch_without_blocking() {
        let root = tempfile::tempdir().unwrap();
        let root = root.path();

        // Opening a pipe for reading waits for a writer, so neither is opened.
        let piped = root.join("piped");
        pipe(&piped.join(".git/HEAD"));
        assert_eq!(branch_without_waiting(&piped), None);
        let linked = root.join("linked");
        fs::create_dir_all(linked.join(".git")).unwrap();
        std::os::unix::fs::symlink(piped.join(".git/HEAD"), linked.join(".git/HEAD")).unwrap();
        assert_eq!(branch_without_waiting(&linked), None);

        let admin = root.join("admin");
        write(&admin.join("HEAD"), "ref: refs/heads/side\n");
        let side = root.join("side");
        write(
            &side.join(".git"),
            &format!("gitdir: {}\n", admin.display()),
        );
        pipe(&admin.join("commondir"));
        assert_eq!(branch_without_waiting(&side), None);
        fs::remove_file(admin.join("commondir")).unwrap();
        std::os::unix::fs::symlink(piped.join(".git/HEAD"), admin.join("commondir")).unwrap();
        assert_eq!(branch_without_waiting(&side), None);

        // A pipe named `.git` is neither a repository nor a `.git` file, so
        // the walk passes over it to the repository above.
        let outer = root.join("outer");
        repository(&outer, "ref: refs/heads/main\n");
        let inner = outer.join("inner");
        pipe(&inner.join(".git"));
        assert_eq!(branch_without_waiting(&inner).as_deref(), Some("main"));
    }

    #[test]
    fn white_space_and_byte_order_marks_around_the_files_are_trimmed() {
        let root = tempfile::tempdir().unwrap();
        let admin = root.path().join("admin");
        write(&admin.join("HEAD"), "\u{feff}ref: refs/heads/main \r\n");
        let side = root.path().join("side");
        write(
            &side.join(".git"),
            &format!("\u{feff}gitdir:  {} \r\n", admin.display()),
        );
        assert_eq!(branch(&side).as_deref(), Some("main"));
    }

    #[test]
    fn only_a_reftable_head_asks_git_and_detached_is_the_fallback() {
        let root = tempfile::tempdir().unwrap();
        let nested = root.path().join("src");
        repository(root.path(), "ref: refs/heads/.invalid\n");
        let paths = find_git_paths(&nested).unwrap();
        let mut asked = None;
        let answer = read_branch(&paths, |dir| {
            asked = Some(dir.to_owned());
            Some("trunk".to_owned())
        });
        assert_eq!(answer.as_deref(), Some("trunk"));
        assert_eq!(asked.as_deref(), Some(root.path()));
        assert_eq!(read_branch(&paths, |_| None).as_deref(), Some("detached"));
    }

    #[test]
    fn outside_a_repository_there_is_no_branch() {
        let root = tempfile::tempdir().unwrap();
        assert_eq!(find_git_paths(root.path()), None);
        assert_eq!(branch(root.path()), None);
    }

    #[test]
    fn repositories_git_made_show_the_branch_git_reports() {
        let root = tempfile::tempdir().unwrap();
        let repo = root.path().join("repo");
        assert!(git(root.path(), &["init", "-q", "-b", "trunk", "repo"]));
        assert_eq!(branch(&repo).as_deref(), Some("trunk"));
        assert!(commit(&repo));
        assert!(git(
            &repo,
            &["worktree", "add", "-q", "-b", "side", "../side"]
        ));
        assert_eq!(branch(&root.path().join("side")).as_deref(), Some("side"));
        assert!(git(&repo, &["checkout", "-q", "--detach"]));
        assert_eq!(branch(&repo).as_deref(), Some("detached"));
        assert_eq!(branch(&root.path().join("side")).as_deref(), Some("side"));
    }

    /// Needs a git that can create a reftable repository (2.45 or later);
    /// an older one skips it.
    #[test]
    fn a_reftable_repository_asks_git_for_its_branch() {
        let root = tempfile::tempdir().unwrap();
        let repo = root.path().join("repo");
        if !git(
            root.path(),
            &["init", "-q", "--ref-format=reftable", "-b", "trunk", "repo"],
        ) {
            eprintln!("skipped: this git cannot create a reftable repository");
            return;
        }
        let head = fs::read_to_string(repo.join(".git/HEAD")).unwrap();
        assert_eq!(head.trim(), "ref: refs/heads/.invalid");
        assert_eq!(branch(&repo).as_deref(), Some("trunk"));
        assert!(commit(&repo));
        assert!(git(&repo, &["checkout", "-q", "--detach"]));
        assert_eq!(branch(&repo).as_deref(), Some("detached"));
    }

    #[test]
    fn the_footer_shows_a_detached_head_after_the_directory() {
        let root = tempfile::tempdir().unwrap();
        repository(root.path(), "0123456789abcdef0123456789abcdef01234567\n");
        let mut app = super::super::tests::attached();
        let session = app.session.clone().unwrap();
        let branch = app.branch.clone().unwrap();
        app.update(super::super::Update::Attached {
            ephemeral: false,
            session: Box::new(Session {
                cwd: root.path().to_string_lossy().into_owned(),
                ..session
            }),
            branch,
            nodes: Vec::new(),
            run: None,
            summaries: Vec::new(),
            names: Default::default(),
        });
        let screen = super::super::tests::drawn_screen(&mut app, 200, 24);
        let footer = screen
            .lines()
            .find(|line| line.contains(" (detached)"))
            .unwrap_or_else(|| panic!("{screen}"));
        let name = root.path().file_name().unwrap().to_string_lossy();
        assert!(
            footer
                .trim_end()
                .ends_with(&format!("{name} (detached) • A chat")),
            "{footer}"
        );
    }
}
