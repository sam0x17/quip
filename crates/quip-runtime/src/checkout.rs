//! Read the checkout for a chat's footer on the machine where that chat runs.
//! Ordinary repositories need only their own Git metadata. Reftables use Git
//! when either the shared or the worktree's table list changes.

use rustix::fs::{AtFlags, FileType, Mode, OFlags, open, openat, statat};
use std::fs;
use std::io::{self, BufRead, BufReader, Read};
use std::os::unix::fs::MetadataExt;
use std::path::{Component, Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

/// Retry a failed Git lookup on the next tick. After two failures on the same
/// tables, space further attempts ten ticks apart.
const RETRY_SKIP_TICKS: u8 = 9;

/// A checkout label and enough information to reuse expensive lookups.
#[derive(Clone, Default)]
pub struct Sample {
    label: Option<String>,
    cache: Option<Cache>,
    skip_ticks: u8,
}

impl Sample {
    /// Read again from the chat's effective directory. Call off the event
    /// loop for periodic updates. An absent checkout clears the label.
    pub fn sample(&self, cwd: &Path) -> Self {
        self.read(cwd, reftable_label)
    }

    /// Fetch inexpensive metadata for the first frame. Leave subprocesses
    /// and large packed refs to the background reader without caching a miss.
    pub fn initial(cwd: &Path) -> Self {
        Self::default().read_inner(cwd, |_| None, true)
    }

    /// The branch or detached status, plus eight commit digits when known.
    pub fn label(&self) -> Option<&str> {
        self.label.as_deref()
    }

    /// Two matching reads avoid flashing an incomplete ref during checkout.
    pub fn confirmed_by(&self, previous: &Self) -> bool {
        // Matching table snapshots also confirm a label when Git succeeded
        // on the second tick after a failed lookup on the first.
        self.label == previous.label
            || (matches!(self.cache, Some(Cache::Tables { .. })) && self.cache == previous.cache)
    }

    fn read(&self, cwd: &Path, ask_git: impl FnOnce(&Path) -> Option<String>) -> Self {
        self.read_inner(cwd, ask_git, false)
    }

    fn read_inner(
        &self,
        cwd: &Path,
        ask_git: impl FnOnce(&Path) -> Option<String>,
        initial: bool,
    ) -> Self {
        // Rediscover .git too. A new repository or a redirected worktree
        // can change the label without touching the previous HEAD.
        let mut next = Self::default();
        let Some(paths) = find_git_paths(cwd) else {
            return next;
        };
        let Some(head) = read_file(&paths.head).and_then(|data| String::from_utf8(data).ok())
        else {
            return next;
        };
        let head = trim(&head);
        next.label = match head.strip_prefix("ref: refs/heads/") {
            Some(".invalid") if initial => None,
            Some(".invalid") => {
                next.cache = Some(Cache::Tables {
                    local: stamp(&paths.head.with_file_name("reftable/tables.list")),
                    shared: stamp(&paths.common.join("reftable/tables.list")),
                    head: paths.head,
                });
                if next.cache != self.cache {
                    ask_git(&paths.repo_dir)
                } else if self.label.is_some() {
                    return self.clone();
                } else if self.skip_ticks > 0 {
                    next.skip_ticks = self.skip_ticks - 1;
                    None
                } else {
                    let answer = ask_git(&paths.repo_dir);
                    if answer.is_none() {
                        next.skip_ticks = RETRY_SKIP_TICKS;
                    }
                    answer
                }
            }
            Some(branch) if valid_branch(branch) => {
                let id = match loose_ref(&paths.common, branch) {
                    Ok(file) => read_small(file).and_then(|bytes| short_id(&bytes)),
                    Err(e) if e.kind() == io::ErrorKind::NotFound => {
                        let path = paths.common.join("packed-refs");
                        if let Some(stamp) = stamp(&path)
                            && (!initial || stamp.2 <= 64 * 1024)
                        {
                            next.cache = Some(Cache::Packed {
                                path: path.clone(),
                                branch: branch.to_owned(),
                                stamp,
                            });
                            if next.cache == self.cache {
                                return self.clone();
                            }
                            packed_id(&path, branch, initial)
                        } else {
                            None
                        }
                    }
                    Err(_) => None,
                };
                Some(label(branch, id))
            }
            Some(_) => None,
            None => Some(label("detached", short_id(head.as_bytes()))),
        };
        next
    }
}

fn label(name: &str, id: Option<String>) -> String {
    match id {
        Some(id) => format!("{name} • {id}"),
        None => name.to_owned(),
    }
}

fn short_id(bytes: &[u8]) -> Option<String> {
    let id = bytes.trim_ascii();
    (matches!(id.len(), 40 | 64) && id.iter().all(u8::is_ascii_hexdigit))
        .then(|| String::from_utf8_lossy(&id[..8]).to_ascii_lowercase())
}

// A branch is both untrusted display text and a path under refs/heads.
fn valid_branch(name: &str) -> bool {
    name.len() <= 1024
        && !name.contains("..")
        && !name.contains("@{")
        && !name.ends_with('.')
        && name.split('/').all(|part| !part.is_empty() && !part.starts_with('.') && !part.ends_with(".lock"))
        && !name.chars().any(|c| c.is_control() || c.is_whitespace()
            || matches!(c, '\\' | '~' | '^' | ':' | '?' | '*' | '[' | '\u{061c}' | '\u{200e}' | '\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}'))
}

#[derive(Clone, PartialEq, Eq)]
enum Cache {
    Tables {
        head: PathBuf,
        local: Option<Stamp>,
        shared: Option<Stamp>,
    },
    Packed {
        path: PathBuf,
        branch: String,
        stamp: Stamp,
    },
}

type Stamp = (u64, u64, u64, i64, i64);

fn stamp(path: &Path) -> Option<Stamp> {
    let file = fs::symlink_metadata(path).ok()?;
    file.is_file().then(|| {
        (
            file.dev(),
            file.ino(),
            file.size(),
            file.ctime(),
            file.ctime_nsec(),
        )
    })
}

const READ: OFlags = OFlags::RDONLY
    .union(OFlags::CLOEXEC)
    .union(OFlags::NONBLOCK)
    .union(OFlags::NOCTTY)
    .union(OFlags::NOFOLLOW);

/// Read through directory handles to keep symbolic links inside the ref
/// name from redirecting a lookup. Only a missing ref permits packed fallback.
fn loose_ref(common: &Path, branch: &str) -> io::Result<fs::File> {
    let mut parts = branch.split('/');
    let name = parts.next_back().expect("validated branch");
    let mut dir = open(common, READ | OFlags::DIRECTORY, Mode::empty())?;
    for part in ["refs", "heads"].into_iter().chain(parts) {
        dir = openat(&dir, part, READ | OFlags::DIRECTORY, Mode::empty())?;
    }
    let meta = statat(&dir, name, AtFlags::SYMLINK_NOFOLLOW)?;
    if FileType::from_raw_mode(meta.st_mode) != FileType::RegularFile {
        return Err(io::ErrorKind::InvalidData.into());
    }
    Ok(fs::File::from(openat(&dir, name, READ, Mode::empty())?))
}

/// Scan packed refs only on change. Bound both total input and individual
/// lines without requiring other branches to be valid UTF-8.
fn packed_id(path: &Path, branch: &str, initial: bool) -> Option<String> {
    let file = fs::File::from(open(path, READ, Mode::empty()).ok()?);
    if !file.metadata().ok()?.is_file() {
        return None;
    }
    let suffix = format!(" refs/heads/{branch}\n");
    let mut reader = BufReader::new(file.take(if initial { 64 * 1024 } else { 64 * 1024 * 1024 }));
    let mut line = Vec::new();
    loop {
        line.clear();
        reader
            .by_ref()
            .take(8192)
            .read_until(b'\n', &mut line)
            .ok()?;
        if !line.ends_with(b"\n") {
            return None;
        }
        if let Some(id) = line.strip_suffix(suffix.as_bytes()) {
            return short_id(id);
        }
    }
}

/// A checkout can replace a file between metadata and open. Keep the
/// descriptor nonblocking and recheck its type.
fn read_file(path: &Path) -> Option<Vec<u8>> {
    if !fs::symlink_metadata(path).ok()?.is_file() {
        return None;
    }
    read_small(fs::File::from(open(path, READ, Mode::empty()).ok()?))
}

fn read_small(file: fs::File) -> Option<Vec<u8>> {
    const LIMIT: u64 = 64 * 1024;
    if !file.metadata().ok()?.is_file() {
        return None;
    }
    let mut bytes = Vec::new();
    file.take(LIMIT + 1).read_to_end(&mut bytes).ok()?;
    (bytes.len() as u64 <= LIMIT).then_some(bytes)
}

/// Only a reftable's placeholder HEAD needs Git. Neither command reads a
/// working file, uses a revision supplied by the checkout or needs a remote.
fn reftable_label(repo: &Path) -> Option<String> {
    let reference = git_query(repo, &["symbolic-ref", "--quiet", "HEAD"])?;
    let branch = match reference.strip_prefix("refs/heads/") {
        Some(name) if valid_branch(name) => name,
        Some(_) => return None,
        None => "detached",
    };
    let id = git_query(repo, &["rev-parse", "--verify", "--quiet", "HEAD"])?;
    Some(label(branch, short_id(id.as_bytes())))
}

fn git_program() -> Option<&'static str> {
    // Avoid a chat's PATH and the macOS shim's developer tools prompt.
    #[cfg(target_os = "macos")]
    let programs = [
        "/Library/Developer/CommandLineTools/usr/bin/git",
        "/Applications/Xcode.app/Contents/Developer/usr/bin/git",
    ];
    #[cfg(not(target_os = "macos"))]
    let programs = ["/usr/bin/git"];
    programs.into_iter().find(|p| Path::new(p).is_file())
}

fn git_query(repo: &Path, args: &[&str]) -> Option<String> {
    let mut child = Command::new(git_program()?)
        .current_dir(repo)
        .env_clear()
        .env("GIT_DIR", ".git")
        .env("GIT_WORK_TREE", ".")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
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
        .args(args)
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .stdout(Stdio::piped())
        .spawn()
        .ok()?;
    // A repository can contain a pipe even in a file Git itself opens,
    // e.g. config or an included file. Bound the wait and the output.
    let deadline = Instant::now() + Duration::from_millis(500);
    loop {
        match child.try_wait() {
            Ok(Some(status)) if status.success() => break,
            // --quiet exits with 1 for a detached HEAD or an unborn branch.
            Ok(Some(status)) => return (status.code() == Some(1)).then(String::new),
            Ok(None) if Instant::now() < deadline => std::thread::sleep(Duration::from_millis(2)),
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                return None;
            }
        }
    }
    let mut text = String::new();
    child.stdout?.take(4096).read_to_string(&mut text).ok()?;
    Some(text.strip_suffix('\n')?.to_owned())
}

/// A worktree has its own HEAD and shares the main repository's branch refs.
#[derive(Debug, PartialEq, Eq)]
struct GitPaths {
    repo_dir: PathBuf,
    head: PathBuf,
    common: PathBuf,
}

impl GitPaths {
    fn at(dir: &Path, git: PathBuf) -> Option<Self> {
        let head = git.join("HEAD");
        if !head.exists() {
            return None;
        }
        let common = git.join("commondir");
        let common = if common.exists() {
            let name = read_file(&common)?;
            resolve(&git, trim(&String::from_utf8_lossy(&name)))
        } else {
            git
        };
        Some(Self {
            repo_dir: dir.to_owned(),
            head,
            common,
        })
    }
}

/// Walks up from `cwd` to the first `.git` that is a directory, or a file
/// whose content starts with `gitdir: `. A `.git` file without that prefix,
/// or an entry that is neither, is passed over. The search ends with `None`
/// when the repository it finds has no `HEAD`, its `.git` file cannot be
/// read, or the `gitdir:` directory has a `commondir` that cannot be read
/// by this process. The walk follows `cwd` as written, so a
/// symbolic link in it leads up through the link's parent, not its target's.
fn find_git_paths(cwd: &Path) -> Option<GitPaths> {
    let mut dir = cwd;
    loop {
        let git = dir.join(".git");
        if let Ok(metadata) = fs::metadata(&git) {
            if metadata.is_file() {
                let content = read_file(&git)?;
                let content = String::from_utf8_lossy(&content);
                if let Some(target) = trim(&content).strip_prefix("gitdir: ") {
                    return GitPaths::at(dir, resolve(dir, trim(target)));
                }
            } else if metadata.is_dir() {
                return GitPaths::at(dir, git);
            }
        }
        dir = dir.parent()?;
    }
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

    fn branch(cwd: &Path) -> Option<String> {
        Sample::default().sample(cwd).label
    }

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
        Command::new(git_program().expect("Git on the test host"))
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
                Sample::default()
                    .read(&dir, git_never_runs)
                    .label
                    .as_deref(),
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

        // A missing common directory, invalid UTF-8 or a broken symbolic
        // link still leave the local HEAD available for the branch name.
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
        write(
            &root.join(".git/modules/lib/refs/heads/pinned"),
            &"9".repeat(40),
        );
        assert_eq!(branch(&lib).as_deref(), Some("pinned • 99999999"));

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
            "0123456789abcdef\n",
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
    fn a_packed_branch_follows_replacements_and_loose_updates() {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path();
        repository(dir, "ref: refs/heads/feature/one\n");
        let pack = dir.join(".git/packed-refs");
        let tags = format!("{} refs/tags/start\n", "0".repeat(40)).repeat(1300);
        let rows = format!(
            "# pack-refs with: peeled \n{tags}{} refs/heads/feature/one-more\n",
            "2".repeat(40)
        );
        assert!(rows.len() > 64 * 1024);
        let set = |digit: &str| {
            let entry = format!("{rows}{} refs/heads/feature/one\n", digit.repeat(40));
            let lock = pack.with_extension("lock");
            write(&lock, &entry);
            fs::rename(lock, &pack).unwrap();
        };
        set("a");
        let initial = Sample::initial(dir);
        assert_eq!(initial.label(), Some("feature/one"));
        let first = initial.read(dir, git_never_runs);
        assert_eq!(first.label(), Some("feature/one • aaaaaaaa"));
        assert_eq!(first.read(dir, git_never_runs).label(), first.label());
        set("b");
        let next = first.read(dir, git_never_runs);
        assert_eq!(next.label(), Some("feature/one • bbbbbbbb"));
        assert!(!next.confirmed_by(&first));
        let loose = dir.join(".git/refs/heads/feature/one");
        write(&loose, &"C".repeat(64));
        let latest = next.read(dir, git_never_runs);
        assert_eq!(latest.label(), Some("feature/one • cccccccc"));
        write(&loose, "truncated");
        assert_eq!(
            latest.read(dir, git_never_runs).label(),
            Some("feature/one")
        );
    }

    #[test]
    fn the_checkout_uses_only_complete_hex_object_names() {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path();
        for len in [40, 64] {
            repository(dir, &format!("ABCDEF01{}\n", "2".repeat(len - 8)));
            assert_eq!(branch(dir).as_deref(), Some("detached • abcdef01"));
        }
        for head in [
            "f".repeat(39),
            "f".repeat(41),
            format!("{}g", "a".repeat(39)),
        ] {
            repository(dir, &head);
            assert_eq!(branch(dir).as_deref(), Some("detached"));
        }
    }

    #[test]
    fn branch_names_cannot_redirect_reads_or_insert_terminal_controls() {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path();
        for name in [
            "side/../../outside",
            "/absolute",
            ".hidden",
            "wrong//branch",
            "a\\b",
            "a\nb",
            "a\x1b]52;x",
            "a\u{202e}end",
        ] {
            repository(dir, &format!("ref: refs/heads/{name}\n"));
            assert_eq!(branch(dir), None, "{name:?}");
        }
        repository(dir, "ref: refs/heads/side/next\n");
        write(&dir.join("outside/next"), &"e".repeat(40));
        let heads = dir.join(".git/refs/heads");
        fs::create_dir_all(&heads).unwrap();
        std::os::unix::fs::symlink(dir.join("outside"), heads.join("side")).unwrap();
        assert_eq!(branch(dir).as_deref(), Some("side/next"));
    }

    #[test]
    fn named_pipes_cannot_block_loose_or_packed_ref_reads() {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path();
        repository(dir, "ref: refs/heads/main\n");
        let loose = dir.join(".git/refs/heads/main");
        pipe(&loose);
        assert_eq!(branch_without_waiting(dir).as_deref(), Some("main"));
        fs::remove_file(loose).unwrap();
        pipe(&dir.join(".git/packed-refs"));
        assert_eq!(branch_without_waiting(dir).as_deref(), Some("main"));
    }

    #[test]
    fn only_a_reftable_head_asks_git_and_a_failed_lookup_has_no_label() {
        let root = tempfile::tempdir().unwrap();
        let nested = root.path().join("src");
        repository(root.path(), "ref: refs/heads/.invalid\n");
        assert_eq!(Sample::initial(&nested).label(), None);
        let mut asked = None;
        let answer = Sample::default().read(&nested, |dir| {
            asked = Some(dir.to_owned());
            Some("trunk".to_owned())
        });
        assert_eq!(answer.label(), Some("trunk"));
        assert_eq!(asked.as_deref(), Some(root.path()));
        assert_eq!(Sample::default().read(&nested, |_| None).label(), None);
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
        let id = fs::read_to_string(repo.join(".git/refs/heads/trunk")).unwrap();
        let short = &id[..8];
        let side = root.path().join("side");
        assert_eq!(branch(&side), Some(format!("side • {short}")));
        assert!(git(&repo, &["pack-refs", "--all"]));
        assert_eq!(branch(&repo), Some(format!("trunk • {short}")));
        assert!(git(&repo, &["checkout", "-q", "--detach"]));
        assert_eq!(branch(&repo), Some(format!("detached • {short}")));
        assert_eq!(reftable_label(&repo), Some(format!("detached • {short}")));
        assert_eq!(branch(&side), Some(format!("side • {short}")));

        // Even with a detached HEAD, Git can fail before it resolves HEAD.
        write(&repo.join(".git/config"), "[broken\n");
        assert_eq!(reftable_label(&repo), None);
        fs::remove_file(repo.join(".git/config")).unwrap();
        pipe(&repo.join(".git/config"));
        repository(&repo, "ref: refs/heads/.invalid\n");
        assert_eq!(branch_without_waiting(&repo), None);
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
        assert!(commit(&repo));
        let sample = Sample::default().sample(&repo);
        let short = sample.label().unwrap().strip_prefix("trunk • ").unwrap();
        assert_eq!(short.len(), 8);
        assert!(git(&repo, &["checkout", "-q", "--detach"]));
        let sample = sample.sample(&repo);
        assert_eq!(sample.label, Some(format!("detached • {short}")));
        assert_eq!(sample.read(&repo, git_never_runs).label, sample.label);
    }

    #[test]
    fn a_reftable_retry_recovers_in_two_ticks_without_another_table_change() {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path();
        repository(dir, "ref: refs/heads/.invalid\n");
        let old = Sample::default().read(dir, |_| Some("main".into()));
        write(&dir.join(".git/reftable/tables.list"), "one.ref\n");
        let failed = old.read(dir, |_| None);
        assert_eq!(failed.label, None);
        assert!(!failed.confirmed_by(&old));
        let recovered = failed.read(dir, |_| Some("next".into()));
        assert_eq!(recovered.label.as_deref(), Some("next"));
        assert!(recovered.confirmed_by(&failed));
        assert_eq!(recovered.read(dir, git_never_runs).label, recovered.label);
    }

    #[test]
    fn persistent_reftable_errors_back_off_until_a_retry_or_a_new_stack() {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path();
        repository(dir, "ref: refs/heads/.invalid\n");
        let first = Sample::default().read(dir, |_| None);
        let mut failed = first.read(dir, |_| None);
        assert_eq!(failed.label, None);
        assert!(failed.confirmed_by(&first));
        for _ in 0..RETRY_SKIP_TICKS {
            failed = failed.read(dir, git_never_runs);
        }
        let retry = failed.read(dir, |_| Some("trunk".into()));
        assert_eq!(retry.label.as_deref(), Some("trunk"));
        let failed_again = failed.read(dir, |_| None);
        assert_eq!(failed_again.read(dir, git_never_runs).label, None);
        write(&dir.join(".git/reftable/tables.list"), "new.ref\n");
        let recovered = failed_again.read(dir, |_| Some("side".into()));
        assert_eq!(recovered.label.as_deref(), Some("side"));
        assert!(!recovered.confirmed_by(&failed_again));
    }

    #[test]
    fn a_reftable_checkout_only_asks_git_when_a_stack_changes() {
        let root = tempfile::tempdir().unwrap();
        let side = root.path().join("side");
        let admin = root.path().join("admin");
        write(&side.join(".git"), "gitdir: ../admin\n");
        write(&admin.join("HEAD"), "ref: refs/heads/.invalid\n");
        write(&admin.join("commondir"), "../shared\n");
        let local = admin.join("reftable/tables.list");
        let shared = root.path().join("shared/reftable/tables.list");
        write(&local, "one.ref\n");
        write(&shared, "one.ref\n");
        let mut sample = Sample::default().read(&side, |_| Some("first".into()));
        for (path, label) in [(local, "second"), (shared, "third")] {
            let old = sample.read(&side, git_never_runs);
            assert_eq!(old.label, sample.label);
            let lock = path.with_extension("lock");
            write(&lock, "two.ref\n");
            fs::rename(lock, path).unwrap();
            sample = old.read(&side, |_| Some(label.into()));
            assert_eq!(sample.label.as_deref(), Some(label));
            assert_eq!(sample.read(&side, git_never_runs).label, sample.label);
        }
    }
}
