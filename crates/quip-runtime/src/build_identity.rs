//! The Quip release and source commit a binary was built from.
//!
//! The crate's build script reads the commit from the checkout's Git files,
//! or from `QUIP_BUILD_COMMIT` when a packager sets it. Capacity reports and
//! receipt methods record this identity so a measurement names its build.
//!
//! The identity names the checked-out commit only. It has no marker for
//! uncommitted changes, which the build script cannot see without running
//! `git`, so a binary built from a modified tree names the commit its
//! changes started from. Commit before building a binary whose measurements
//! should name their source.

#[cfg(test)]
mod git_head;

use std::fmt;

/// A Quip version and, when the build could tell, its source commit.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BuildIdentity {
    version: &'static str,
    commit: Option<&'static str>,
}

/// The identity of this build.
pub fn build_identity() -> BuildIdentity {
    BuildIdentity::new(env!("CARGO_PKG_VERSION"), env!("QUIP_RUNTIME_BUILD_COMMIT"))
}

impl BuildIdentity {
    fn new(version: &'static str, commit: &'static str) -> Self {
        Self::from_parts(version, (!commit.is_empty()).then_some(commit))
    }

    /// An identity with this version and commit, such as one a test needs
    /// for a build without Git metadata.
    pub const fn from_parts(version: &'static str, commit: Option<&'static str>) -> Self {
        Self { version, commit }
    }

    pub fn version(&self) -> &'static str {
        self.version
    }

    /// The full commit ID or packager-supplied name, if known.
    pub fn commit(&self) -> Option<&'static str> {
        self.commit
    }

    /// The commit as people read it: a Git commit ID shortened to 12
    /// characters, a packager's name as given, or `unknown`.
    pub fn short_commit(&self) -> &'static str {
        match self.commit {
            Some(commit) if commit.len() > 12 && commit.bytes().all(|b| b.is_ascii_hexdigit()) => {
                &commit[..12]
            }
            Some(commit) => commit,
            None => "unknown",
        }
    }

    /// `<version> (<commit>)`, which `quip --version` prints after the
    /// program name. A crates.io install's update check accepts a new build
    /// only when it prints `quip <version>` or this form, so a later
    /// release must keep it.
    pub fn version_text(&self) -> String {
        format!("{} ({})", self.version, self.short_commit())
    }
}

/// `quip <version> (<commit>)`, with a Git commit ID shortened to 12
/// characters, or `quip <version> (unknown)`.
impl fmt::Display for BuildIdentity {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "quip {}", self.version_text())
    }
}

#[cfg(test)]
mod tests {
    use super::{git_head::detect, *};
    use std::{
        fs,
        path::{Path, PathBuf},
    };

    const COMMIT: &str = "0123456789abcdef0123456789abcdef01234567";
    const OTHER: &str = "fedcba9876543210fedcba9876543210fedcba98";

    /// `<root>/Cargo.toml` and `<root>/crates/quip-runtime`, the workspace layout.
    fn workspace() -> (tempfile::TempDir, PathBuf, PathBuf) {
        let root = tempfile::tempdir().unwrap();
        let manifest = root.path().join("crates").join("quip-runtime");
        fs::create_dir_all(&manifest).unwrap();
        fs::write(root.path().join("Cargo.toml"), "[workspace]\n").unwrap();
        let path = root.path().to_owned();
        (root, path, manifest)
    }

    fn write(path: &Path, text: &str) {
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, text).unwrap();
    }

    fn identity(commit: Option<String>) -> BuildIdentity {
        BuildIdentity::new("0.1.0-test", commit.unwrap_or_default().leak())
    }

    #[test]
    fn a_branch_in_head_resolves_through_its_loose_ref_or_the_packed_refs() {
        let (_root, root, manifest) = workspace();
        write(&root.join(".git/HEAD"), "ref: refs/heads/main\n");
        fs::create_dir_all(root.join(".git/refs/heads")).unwrap();
        write(
            &root.join(".git/packed-refs"),
            &format!("# pack-refs with: peeled\n{OTHER} refs/heads/main\n^{COMMIT}\n"),
        );
        let packed = detect(&manifest, None).unwrap();
        assert_eq!(packed.commit.as_deref(), Some(OTHER));
        // The next commit writes the loose ref inside the watched directory.
        assert_eq!(
            packed.watched,
            [
                root.join(".git/HEAD"),
                root.join(".git/refs/heads"),
                root.join(".git/packed-refs"),
            ]
        );

        write(&root.join(".git/refs/heads/main"), &format!("{COMMIT}\n"));
        let loose = detect(&manifest, None).unwrap();
        assert_eq!(loose.commit.as_deref(), Some(COMMIT));
        assert!(loose.watched.contains(&root.join(".git/refs/heads/main")));
        assert_eq!(
            identity(loose.commit).to_string(),
            "quip 0.1.0-test (0123456789ab)"
        );
    }

    #[test]
    fn a_linked_worktree_reads_its_own_head_and_the_shared_branches() {
        let (_root, root, manifest) = workspace();
        let common = root.join("main-checkout/.git");
        let worktree_git = common.join("worktrees/feature");
        write(
            &root.join(".git"),
            &format!("gitdir: {}\n", worktree_git.display()),
        );
        write(&worktree_git.join("HEAD"), "ref: refs/heads/work/feature\n");
        write(&worktree_git.join("commondir"), "../..\n");
        write(
            &common.join("refs/heads/work/feature"),
            &format!("{COMMIT}\n"),
        );
        let source = detect(&manifest, None).unwrap();
        assert_eq!(source.commit.as_deref(), Some(COMMIT));
        assert!(source.watched.contains(&root.join(".git")));
        assert!(source.watched.contains(&worktree_git.join("HEAD")));

        // A relative `gitdir:` resolves against the checkout.
        write(
            &root.join(".git"),
            "gitdir: main-checkout/.git/worktrees/feature\n",
        );
        assert_eq!(
            detect(&manifest, None).unwrap().commit.as_deref(),
            Some(COMMIT)
        );
    }

    #[test]
    fn a_detached_head_names_its_commit() {
        let (_root, root, manifest) = workspace();
        write(&root.join(".git/HEAD"), &format!("{COMMIT}\n"));
        let source = detect(&manifest, None).unwrap();
        assert_eq!(source.commit.as_deref(), Some(COMMIT));
        assert_eq!(source.watched, [root.join(".git/HEAD")]);
        // SHA-256 repositories use 64-character object names.
        let sha256 = format!("{COMMIT}{}", &OTHER[..24]);
        write(&root.join(".git/HEAD"), &sha256);
        assert_eq!(
            detect(&manifest, None).unwrap().commit.as_deref(),
            Some(sha256.as_str())
        );
    }

    #[test]
    fn a_tree_without_git_metadata_reports_an_unknown_commit() {
        let (_root, root, manifest) = workspace();
        let source = detect(&manifest, None).unwrap();
        assert_eq!(source, git_head::BuildSource::default());
        assert_eq!(
            identity(source.commit).to_string(),
            "quip 0.1.0-test (unknown)"
        );
        assert_eq!(
            BuildIdentity::from_parts("0.1.0-test", None).version_text(),
            "0.1.0-test (unknown)"
        );

        // Unreadable or malformed metadata is unknown too, never an error.
        for head in [
            "ref: refs/heads/missing\n",
            "ref: ../outside\n",
            "not a commit\n",
        ] {
            write(&root.join(".git/HEAD"), head);
            assert_eq!(detect(&manifest, None).unwrap().commit, None, "{head}");
        }

        // A repository above an unpacked crate is not this build's source.
        let unpacked = root.join("registry/quip-runtime-0.1.0");
        fs::create_dir_all(&unpacked).unwrap();
        write(&root.join(".git/HEAD"), &format!("{COMMIT}\n"));
        assert_eq!(detect(&unpacked, None).unwrap().commit, None);
    }

    #[test]
    fn a_packager_override_names_the_commit_and_is_validated() {
        let (_root, root, manifest) = workspace();
        write(&root.join(".git/HEAD"), &format!("{COMMIT}\n"));
        let source = detect(&manifest, Some(" v0.1.0-1a2b3c4 ")).unwrap();
        assert_eq!(source.commit.as_deref(), Some("v0.1.0-1a2b3c4"));
        assert!(source.watched.is_empty());
        assert_eq!(
            identity(source.commit).to_string(),
            "quip 0.1.0-test (v0.1.0-1a2b3c4)"
        );
        // An empty override falls back to the checkout.
        assert_eq!(
            detect(&manifest, Some("")).unwrap().commit.as_deref(),
            Some(COMMIT)
        );
        for invalid in ["two words", "tab\there", &"x".repeat(65)] {
            let error = detect(&manifest, Some(invalid)).unwrap_err();
            assert!(error.contains("QUIP_BUILD_COMMIT"), "{error}");
        }
    }

    #[test]
    fn this_build_reports_its_package_version() {
        let identity = build_identity();
        assert_eq!(identity.version(), env!("CARGO_PKG_VERSION"));
        assert!(
            identity
                .to_string()
                .starts_with(&format!("quip {} (", env!("CARGO_PKG_VERSION")))
        );
        assert!(identity.commit().is_none_or(|commit| !commit.is_empty()));
    }

    /// The real build script found this checkout's commit. Packaged sources
    /// have no `.git`, and a packager's `QUIP_BUILD_COMMIT` replaces the
    /// checkout, so neither is checked here.
    #[test]
    fn this_checkout_names_the_commit_the_build_script_read() {
        let manifest = Path::new(env!("CARGO_MANIFEST_DIR"));
        let dot_git = manifest.join("../../.git");
        if option_env!("QUIP_BUILD_COMMIT").is_some_and(|value| !value.trim().is_empty())
            || !dot_git.exists()
        {
            return;
        }
        let found = detect(manifest, None).unwrap().commit;
        assert_eq!(build_identity().commit(), found.as_deref());
        // A checkout whose Git directory is readable names a commit. A linked
        // worktree mounted without its main checkout, as in a container,
        // cannot.
        let git_dir = if dot_git.is_dir() {
            Some(dot_git)
        } else {
            fs::read_to_string(&dot_git).ok().and_then(|text| {
                let target = text.trim().strip_prefix("gitdir:")?.trim().to_owned();
                Some(manifest.join("../..").join(target))
            })
        };
        if git_dir.is_some_and(|directory| directory.join("HEAD").is_file()) {
            assert!(found.is_some(), "the checkout's commit was not found");
        }
    }
}
