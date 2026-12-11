//! Find the commit a Quip source tree is built from by reading Git's files.
//!
//! The `quip-runtime` build script includes this file, and the crate's tests
//! exercise it directly. It never runs `git`: it reads `.git/HEAD`, follows a
//! `gitdir:` file for linked worktrees, and resolves the named ref from its
//! loose file or from `packed-refs`.

use std::{
    fs,
    io::Read,
    path::{Path, PathBuf},
};

/// A packager can name the commit when the source has no Git metadata.
pub const OVERRIDE: &str = "QUIP_BUILD_COMMIT";
const MAX_OVERRIDE_BYTES: usize = 64;
const MAX_SMALL_FILE_BYTES: u64 = 4096;
const MAX_PACKED_REFS_BYTES: u64 = 64 * 1024 * 1024;

/// The commit a build comes from and the files that can change it.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct BuildSource {
    /// The full commit ID, the override as given, or `None` when neither the
    /// override nor a Git checkout names one.
    pub commit: Option<String>,
    /// Files and directories whose change can change `commit`.
    pub watched: Vec<PathBuf>,
}

/// Find the commit for the crate in `manifest_dir`, a member under the
/// workspace's `crates/` directory. A nonempty `override_value` wins; an
/// invalid one is an error so a packager's mistake fails the build.
pub fn detect(manifest_dir: &Path, override_value: Option<&str>) -> Result<BuildSource, String> {
    if let Some(value) = override_value
        .map(str::trim)
        .filter(|value| !value.is_empty())
    {
        if value.len() > MAX_OVERRIDE_BYTES || !value.bytes().all(|byte| byte.is_ascii_graphic()) {
            return Err(format!(
                "{OVERRIDE} must be at most {MAX_OVERRIDE_BYTES} printable ASCII characters \
                 without spaces"
            ));
        }
        return Ok(BuildSource {
            commit: Some(value.to_owned()),
            watched: Vec::new(),
        });
    }
    let Some(root) = workspace_root(manifest_dir) else {
        return Ok(BuildSource::default());
    };
    let mut watched = Vec::new();
    let commit = read_head(&root, &mut watched);
    Ok(BuildSource { commit, watched })
}

/// Only the repository that contains this workspace counts. An unrelated
/// repository above an unpacked crate, such as a home directory under
/// version control, must not name the build.
fn workspace_root(manifest_dir: &Path) -> Option<PathBuf> {
    let members = manifest_dir.parent()?;
    if members.file_name()? != "crates" {
        return None;
    }
    let root = members.parent()?;
    root.join("Cargo.toml").is_file().then(|| root.to_owned())
}

fn read_head(root: &Path, watched: &mut Vec<PathBuf>) -> Option<String> {
    let dot_git = root.join(".git");
    let metadata = fs::metadata(&dot_git).ok()?;
    let git_dir = if metadata.is_dir() {
        dot_git
    } else {
        // A linked worktree or submodule: `gitdir: <path>`.
        let text = read_small(&dot_git)?;
        watched.push(dot_git);
        let target = text.trim().strip_prefix("gitdir:")?.trim();
        root.join(target)
    };
    let head_path = git_dir.join("HEAD");
    let head = read_small(&head_path)?;
    watched.push(head_path);
    let head = head.trim();
    let Some(name) = head.strip_prefix("ref:").map(str::trim) else {
        return commit_id(head);
    };
    if !valid_ref(name) {
        return None;
    }
    // Branches live in the common directory that linked worktrees share.
    let common = match read_small(&git_dir.join("commondir")) {
        Some(relative) => git_dir.join(relative.trim()),
        None => git_dir,
    };
    let loose = common.join(name);
    if let Some(text) = read_small(&loose) {
        watched.push(loose);
        return commit_id(text.trim());
    }
    // A later commit writes the loose file, so watch the nearest directory
    // that would hold it as well as the packed refs.
    if let Some(directory) = loose
        .ancestors()
        .skip(1)
        .take_while(|path| path.starts_with(&common) && *path != common)
        .find(|path| path.is_dir())
    {
        watched.push(directory.to_owned());
    }
    let packed_path = common.join("packed-refs");
    let packed = read_bounded(&packed_path, MAX_PACKED_REFS_BYTES)?;
    watched.push(packed_path);
    packed
        .lines()
        .filter(|line| !line.starts_with('#') && !line.starts_with('^'))
        .find_map(|line| {
            let (id, reference) = line.split_once(' ')?;
            (reference.trim() == name).then(|| commit_id(id)).flatten()
        })
}

fn valid_ref(name: &str) -> bool {
    name.starts_with("refs/")
        && name.len() <= 1024
        && !name
            .split('/')
            .any(|part| part.is_empty() || part == "." || part == "..")
        && !name.chars().any(|ch| ch.is_control() || ch == '\\')
}

/// SHA-1 or SHA-256 object names in lowercase hexadecimal.
fn commit_id(text: &str) -> Option<String> {
    (matches!(text.len(), 40 | 64)
        && text
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte)))
    .then(|| text.to_owned())
}

fn read_small(path: &Path) -> Option<String> {
    read_bounded(path, MAX_SMALL_FILE_BYTES)
}

fn read_bounded(path: &Path, limit: u64) -> Option<String> {
    let file = fs::File::open(path).ok()?;
    if !file.metadata().ok()?.is_file() {
        return None;
    }
    let mut text = String::new();
    file.take(limit + 1).read_to_string(&mut text).ok()?;
    (text.len() as u64 <= limit).then_some(text)
}
