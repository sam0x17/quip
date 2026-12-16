//! Fixture stores built from synthetic histories, cached by content.
//!
//! A fixture is a journal, its blobs and environment snapshots, a project
//! template and a manifest, built once per key under a cache root:
//!
//! ```text
//! <root>/<key>.lock                  per-key fs2 lock
//! <root>/<key>/manifest.json         quip-perf-fixture/1
//! <root>/<key>/journal.sqlite3       WAL checkpointed, no backups
//! <root>/<key>/blobs/
//! <root>/<key>/environments/
//! <root>/<key>/cwd-template/         the project, a Git checkout on main
//! <root>/cwd/<key>/project dir/      the cwd every fixture session records
//! <root>/cwd/<key>/home/             HOME in the environment snapshots
//! ```
//!
//! The key is `<profile>-s<seed>-d<digest12>-j<SCHEMA_VERSION>`, where the
//! digest covers the generated content and its timestamps, `SYNTH_VERSION`,
//! [`SINK_VERSION`], the cache root (which fixes the cwd and home paths), the
//! project template, the snapshot's search path and the admission window,
//! so any change to them builds a new fixture. A change to how [`StoreSink`] writes a history bumps
//! [`SINK_VERSION`]. A builder holds the key's lock
//! exclusively, builds into `<key>.tmp-<random>` and renames it into place; a
//! run holds it shared, and exclusively while it resets the cwd. A fixture
//! never contains `binding.json`: [`Fixture::copy_state`] copies the state for
//! one run, where a daemon writes its own.

pub mod admission;

use crate::{
    Error,
    guard::{Guard, mark_state},
    synth::{self, Locations, Profile, SINK_VERSION, SNAPSHOT_PATH, StoreSink, Summary, Target},
};
use quip_runtime::EnvironmentStore;
use quip_store::{BlobStore, SCHEMA_VERSION, Store};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    fs::{self, DirBuilder, File, OpenOptions},
    io::{self, Read},
    os::unix::fs::{DirBuilderExt, OpenOptionsExt},
    path::{Path, PathBuf},
    process::Command,
};

/// The manifest's format.
pub const MANIFEST_FORMAT: &str = "quip-perf-fixture/1";
const JOURNAL: &str = "journal.sqlite3";
const MANIFEST: &str = "manifest.json";
const TEMPLATE: &str = "cwd-template";
const PROJECT: &str = "project dir";
const SQLITE_HEADER: &[u8; 16] = b"SQLite format 3\0";

/// The project every fixture session works in: a few source files and the
/// scratch files tool scripts read and edit. Every path the generator's tool
/// calls name is here.
const PROJECT_FILES: &[(&str, &str)] = &[
    (
        "Cargo.toml",
        "[package]\nname = \"synthetic-project\"\nversion = \"0.1.0\"\nedition = \"2024\"\n\n\
         [dependencies]\n",
    ),
    (
        "README.md",
        "# Synthetic project\n\nA small crate that performance fixtures read and edit.\n",
    ),
    (
        "src/lib.rs",
        "pub mod parser;\npub mod render;\n\npub fn run(input: &str) -> Result<String, String> {\n    \
         let value = parser::parse(input)?;\n    Ok(render::render(&value))\n}\n",
    ),
    (
        "src/main.rs",
        "fn main() {\n    let input = std::env::args().nth(1).unwrap_or_default();\n    \
         match synthetic_project::run(&input) {\n        Ok(text) => println!(\"{text}\"),\n        \
         Err(error) => eprintln!(\"{error}\"),\n    }\n}\n",
    ),
    (
        "src/parser.rs",
        "pub fn parse(input: &str) -> Result<Vec<u32>, String> {\n    input\n        \
         .split(',')\n        .map(|part| part.trim().parse().map_err(|_| format!(\"bad number {part:?}\")))\n        \
         .collect()\n}\n",
    ),
    (
        "src/render.rs",
        "pub fn render(values: &[u32]) -> String {\n    values\n        .iter()\n        \
         .map(u32::to_string)\n        .collect::<Vec<_>>()\n        .join(\" \")\n}\n",
    ),
    (
        "tests/integration.rs",
        "#[test]\nfn renders_parsed_numbers() {\n    \
         assert_eq!(synthetic_project::run(\"1, 2\").unwrap(), \"1 2\");\n}\n",
    ),
    (
        "scratch/notes.md",
        "# Notes\n\n- Check the render width.\n- Keep the parser strict.\n",
    ),
    ("scratch/todo.txt", "parse ranges\nrender columns\n"),
];

/// A fixed identity and date make the template's commit the same on every
/// host.
const GIT_IDENTITY: [(&str, &str); 6] = [
    ("GIT_AUTHOR_NAME", "Quip Perf"),
    ("GIT_AUTHOR_EMAIL", "perf@quip.invalid"),
    ("GIT_AUTHOR_DATE", "2026-01-01T00:00:00Z"),
    ("GIT_COMMITTER_NAME", "Quip Perf"),
    ("GIT_COMMITTER_EMAIL", "perf@quip.invalid"),
    ("GIT_COMMITTER_DATE", "2026-01-01T00:00:00Z"),
];

/// The template repository's settings, which its copies keep. A commit
/// otherwise starts Git's automatic maintenance (`git maintenance run
/// --auto --detach`, or `git gc --auto` before Git 2.29), which outlives
/// the commit and, from Git 2.55, holds `objects/maintenance.lock` until it
/// finishes. A copy of the template that lists the lock and opens it after
/// it is gone fails, as fixture builds on hosted macOS runners did. No Git
/// command in the template or a copy leaves work running behind it.
const GIT_CONFIG: [(&str, &str); 2] = [("maintenance.auto", "false"), ("gc.auto", "0")];

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Manifest {
    pub format: String,
    pub key: String,
    pub profile: String,
    pub seed: u64,
    pub synth_version: u32,
    /// [`SINK_VERSION`] of the sink that wrote the journal.
    pub sink_version: u32,
    /// `SCHEMA_VERSION` of the store that built the fixture.
    pub journal_schema: u32,
    /// The schema step in the journal's header, always `journal_schema`: the
    /// builder activates every step, so a run never migrates its copy.
    pub journal_user_version: u32,
    /// The generated content's digest.
    pub digest: String,
    /// The digest of the generated timestamps.
    pub times: String,
    pub target: Target,
    pub stats: synth::Stats,
    pub commands: u64,
    /// What the admission check measured, on the profiles turn scenarios
    /// run on (see [`admission::runs_turns`]).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub admission: Option<admission::Admission>,
    pub journal_bytes: u64,
    pub project: PathBuf,
    pub home: PathBuf,
}

/// One cached fixture, held under a shared lock until dropped.
#[derive(Debug)]
pub struct Fixture {
    pub manifest: Manifest,
    /// `<root>/<key>`.
    pub directory: PathBuf,
    /// Whether this call built the fixture rather than finding it.
    pub built: bool,
    /// The cache root, from which the project and home paths follow.
    root: PathBuf,
    guard: Guard,
    lock: File,
}

#[derive(Clone, Debug)]
pub struct FixtureCache {
    root: PathBuf,
    guard: Guard,
}

impl FixtureCache {
    /// Opens (creating) a cache root the guard accepts.
    pub fn open(root: impl AsRef<Path>, guard: Guard) -> Result<Self, Error> {
        let root = guard.check_directory(root.as_ref())?;
        private_directory_all(&root)?;
        let root = root.canonicalize()?;
        Ok(Self { root, guard })
    }

    /// `<checkout>/.local/perf/fixtures` when this crate was built from a
    /// checkout, otherwise `~/.cache/quip-perf`.
    pub fn default_root() -> Result<PathBuf, Error> {
        let checkout = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
        if checkout.join(".git").exists() {
            return Ok(checkout.canonicalize()?.join(".local/perf/fixtures"));
        }
        let home = std::env::var_os("HOME")
            .filter(|home| !home.is_empty())
            .ok_or_else(|| Error::Fixture("HOME is unset; pass a fixture cache".into()))?;
        Ok(PathBuf::from(home).join(".cache/quip-perf"))
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    /// The key of `profile` at `seed` in this cache, admitted against the
    /// default window (see [`admission::window`]), from a generation pass
    /// that writes nothing.
    pub fn key(&self, profile: Profile, seed: u64) -> Result<String, Error> {
        self.key_in(profile, seed, None)
    }

    /// The key of `profile` at `seed` admitted against a `window`-token
    /// context.
    pub fn key_at(&self, profile: Profile, seed: u64, window: u64) -> Result<String, Error> {
        self.key_in(profile, seed, Some(window))
    }

    fn key_in(&self, profile: Profile, seed: u64, window: Option<u64>) -> Result<String, Error> {
        let window = admission::window(profile, window)?;
        Ok(self.key_for(&synth::summarize(profile, seed)?, window))
    }

    fn key_for(&self, summary: &Summary, window: Option<u64>) -> String {
        let mut hasher = Sha256::new();
        for part in [
            summary.digest.as_bytes(),
            summary.times.as_bytes(),
            &summary.synth_version.to_le_bytes(),
            &SINK_VERSION.to_le_bytes(),
            self.root.as_os_str().as_encoded_bytes(),
            template_digest().as_bytes(),
            SNAPSHOT_PATH.as_bytes(),
            &window.unwrap_or(0).to_le_bytes(),
        ] {
            hasher.update((part.len() as u64).to_le_bytes());
            hasher.update(part);
        }
        let digest = hex(&hasher.finalize());
        format!(
            "{}-s{}-d{}-j{SCHEMA_VERSION}",
            summary.profile,
            summary.seed,
            &digest[..12]
        )
    }

    /// The fixture of `profile` at `seed`, built if no valid one exists. A
    /// profile that turn scenarios run on is admitted against its default
    /// window; `active@N` has none, so it needs [`Self::fixture_at`].
    pub fn fixture(&self, profile: Profile, seed: u64) -> Result<Fixture, Error> {
        self.get(profile, seed, None, false)
    }

    /// The fixture of `profile` at `seed`, admitted against the
    /// `window`-token context its scenario passes with `--context-tokens`,
    /// such as a live chat's ceiling. A fixture admitted against another
    /// window is a different fixture.
    pub fn fixture_at(&self, profile: Profile, seed: u64, window: u64) -> Result<Fixture, Error> {
        self.get(profile, seed, Some(window), false)
    }

    /// Builds the fixture again even if a valid one exists.
    pub fn rebuild(&self, profile: Profile, seed: u64) -> Result<Fixture, Error> {
        self.get(profile, seed, None, true)
    }

    /// [`Self::fixture_at`], built again even if a valid one exists.
    pub fn rebuild_at(&self, profile: Profile, seed: u64, window: u64) -> Result<Fixture, Error> {
        self.get(profile, seed, Some(window), true)
    }

    fn get(
        &self,
        profile: Profile,
        seed: u64,
        window: Option<u64>,
        rebuild: bool,
    ) -> Result<Fixture, Error> {
        let window = admission::window(profile, window)?;
        let summary = synth::summarize(profile, seed)?;
        let key = self.key_for(&summary, window);
        let directory = self.root.join(&key);
        let lock = OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .mode(0o600)
            .open(self.root.join(format!("{key}.lock")))?;
        if !rebuild {
            fs2::FileExt::lock_shared(&lock)?;
            if let Some(manifest) = valid(&self.root, &key, &summary, window) {
                return Ok(self.held(manifest, directory, false, lock));
            }
            fs2::FileExt::unlock(&lock)?;
        }
        fs2::FileExt::lock_exclusive(&lock)?;
        let found = if rebuild {
            None
        } else {
            // Another builder may have finished while this one waited.
            valid(&self.root, &key, &summary, window)
        };
        let (manifest, built) = match found {
            Some(manifest) => (manifest, false),
            None => (self.build(&key, &summary, window)?, true),
        };
        fs2::FileExt::unlock(&lock)?;
        fs2::FileExt::lock_shared(&lock)?;
        Ok(self.held(manifest, directory, built, lock))
    }

    fn held(&self, manifest: Manifest, directory: PathBuf, built: bool, lock: File) -> Fixture {
        Fixture {
            manifest,
            directory,
            built,
            root: self.root.clone(),
            guard: self.guard.clone(),
            lock,
        }
    }

    /// Builds under the exclusive lock, admitting the fixture against
    /// `window` when it has one.
    fn build(&self, key: &str, summary: &Summary, window: Option<u64>) -> Result<Manifest, Error> {
        let directory = self.root.join(key);
        remove_if_present(&directory)?;
        for entry in fs::read_dir(&self.root)? {
            let entry = entry?;
            let name = entry.file_name();
            // Leftovers of builders of this key that stopped part way.
            if name
                .to_str()
                .is_some_and(|name| name.starts_with(&format!("{key}.tmp-")))
            {
                remove_if_present(&entry.path())?;
            }
        }
        let temporary = tempfile::Builder::new()
            .prefix(&format!("{key}.tmp-"))
            .tempdir_in(&self.root)?;
        let staging = temporary.path();
        fs::set_permissions(staging, std::os::unix::fs::PermissionsExt::from_mode(0o700))?;
        write_template(&staging.join(TEMPLATE))?;

        let locations = locations(&self.root, key);
        self.guard.check_directory(&locations.project)?;
        self.guard.check_directory(&locations.home)?;
        reset_project(&staging.join(TEMPLATE), &locations)?;

        let profile: Profile = summary.profile.parse()?;
        let (built, commands) = {
            let mut store = Store::open(staging.join(JOURNAL))?;
            let blobs = std::sync::Arc::new(BlobStore::open(staging.join("blobs"))?);
            store.set_queue_blobs(blobs.clone());
            let environments = EnvironmentStore::open(staging)?;
            let mut sink = StoreSink::new(&mut store, &blobs, &environments, locations.clone());
            sink.activate_schema()?;
            let built = synth::generate(profile, summary.seed, &mut sink)?;
            (built, sink.commands())
        };
        if (&built.digest, &built.times) != (&summary.digest, &summary.times) {
            return Err(Error::Fixture(format!(
                "{key}: the stored history differs from the generated one"
            )));
        }
        // The daemon's own path must load and send the target's context
        // before a scenario relies on it.
        let admission = window
            .map(|window| admission::admit(staging, profile, summary.seed, &built.target, window))
            .transpose()?;
        let journal = staging.join(JOURNAL);
        for suffix in ["-wal", "-shm"] {
            let mut path = journal.clone().into_os_string();
            path.push(suffix);
            if Path::new(&path).try_exists()? {
                return Err(Error::Fixture(format!(
                    "{key}: closing the journal left {}",
                    Path::new(&path).display()
                )));
            }
        }
        let reached = user_version(&journal)?;
        if reached != SCHEMA_VERSION {
            return Err(Error::Fixture(format!(
                "{key}: the journal reached schema step {reached} of {SCHEMA_VERSION}; \
                 StoreSink::activate_schema must activate the later steps"
            )));
        }
        // Activating the schema steps saved a copy of the journal first.
        for entry in fs::read_dir(staging)? {
            let entry = entry?;
            if entry
                .file_name()
                .to_str()
                .is_some_and(|name| name.starts_with(&format!("{JOURNAL}.pre-v")))
            {
                fs::remove_file(entry.path())?;
            }
        }
        let manifest = Manifest {
            format: MANIFEST_FORMAT.into(),
            key: key.into(),
            profile: summary.profile.clone(),
            seed: summary.seed,
            synth_version: summary.synth_version,
            sink_version: SINK_VERSION,
            journal_schema: SCHEMA_VERSION,
            journal_user_version: reached,
            digest: summary.digest.clone(),
            times: summary.times.clone(),
            target: built.target,
            stats: built.stats,
            commands,
            admission,
            journal_bytes: fs::metadata(&journal)?.len(),
            project: locations.project,
            home: locations.home,
        };
        let mut file = OpenOptions::new()
            .create_new(true)
            .write(true)
            .mode(0o600)
            .open(staging.join(MANIFEST))?;
        serde_json::to_writer_pretty(&mut file, &manifest)?;
        file.sync_all()?;
        File::open(staging)?.sync_all()?;
        let staging = temporary.keep();
        if let Err(error) = fs::rename(&staging, &directory) {
            let _ = fs::remove_dir_all(&staging);
            return Err(error.into());
        }
        File::open(&self.root)?.sync_all()?;
        Ok(manifest)
    }
}

impl Fixture {
    pub fn key(&self) -> &str {
        &self.manifest.key
    }

    pub fn journal(&self) -> PathBuf {
        self.directory.join(JOURNAL)
    }

    /// The directory every fixture session records as its cwd.
    pub fn project(&self) -> &Path {
        &self.manifest.project
    }

    /// Recreates the project directory from the template, under the
    /// exclusive lock, so a run starts from the same files and Git state.
    /// The paths follow from the cache root and key, never from the
    /// manifest, and the guard checks them before anything is removed.
    pub fn reset_cwd(&mut self) -> Result<(), Error> {
        let expected = locations(&self.root, &self.manifest.key);
        let locations = Locations {
            project: self.guard.check_directory(&expected.project)?,
            elsewhere: PathBuf::new(),
            home: self.guard.check_directory(&expected.home)?,
        };
        fs2::FileExt::unlock(&self.lock)?;
        fs2::FileExt::lock_exclusive(&self.lock)?;
        let result = reset_project(&self.directory.join(TEMPLATE), &locations);
        fs2::FileExt::unlock(&self.lock)?;
        fs2::FileExt::lock_shared(&self.lock)?;
        result
    }

    /// Copies the journal, blobs and environment snapshots into a new state
    /// directory for one run and marks it as the harness's, so the guard
    /// accepts the `binding.json` the run's daemon writes there.
    pub fn copy_state(&self, destination: &Path) -> Result<PathBuf, Error> {
        let destination = self.guard.check_state(destination)?;
        if destination.try_exists()? {
            if fs::read_dir(&destination)?.next().is_some() {
                return Err(Error::Fixture(format!(
                    "{} is not empty",
                    destination.display()
                )));
            }
        } else {
            private_directory_all(&destination)?;
        }
        fs::copy(self.journal(), destination.join(JOURNAL))?;
        for directory in ["blobs", "environments"] {
            copy_tree(
                &self.directory.join(directory),
                &destination.join(directory),
            )?;
        }
        mark_state(&destination)?;
        Ok(destination)
    }
}

/// Where the sessions of fixture `key` under `root` say they run.
fn locations(root: &Path, key: &str) -> Locations {
    let cwd = root.join("cwd").join(key);
    Locations {
        project: cwd.join(PROJECT),
        elsewhere: cwd.join("elsewhere"),
        home: cwd.join("home"),
    }
}

/// A manifest under `root` that matches the key, the content, the fixture's
/// locations and the admission window, beside a journal at the current
/// schema step and of the length the builder left.
fn valid(root: &Path, key: &str, summary: &Summary, window: Option<u64>) -> Option<Manifest> {
    let directory = root.join(key);
    let expected = locations(root, key);
    let manifest: Manifest =
        serde_json::from_slice(&fs::read(directory.join(MANIFEST)).ok()?).ok()?;
    let mut journal = File::open(directory.join(JOURNAL)).ok()?;
    let mut header = [0; 64];
    journal.read_exact(&mut header).ok()?;
    let length = journal.metadata().ok()?.len();
    let schema = header_version(&header);
    let complete = ["blobs", "environments", TEMPLATE]
        .iter()
        .all(|name| directory.join(name).is_dir());
    // A fixture from before the admission check, or admitted against
    // another window, is built again.
    let admitted = manifest
        .admission
        .as_ref()
        .map(|admission| admission.window)
        == window;
    (manifest.format == MANIFEST_FORMAT
        && manifest.key == key
        && manifest.digest == summary.digest
        && manifest.times == summary.times
        && manifest.synth_version == summary.synth_version
        && manifest.sink_version == SINK_VERSION
        && manifest.journal_schema == SCHEMA_VERSION
        && manifest.journal_user_version == SCHEMA_VERSION
        && header.starts_with(SQLITE_HEADER)
        && schema == SCHEMA_VERSION
        && length == manifest.journal_bytes
        && manifest.project == expected.project
        && manifest.home == expected.home
        && complete
        && admitted)
        .then_some(manifest)
}

/// The schema step recorded in the journal's header (`PRAGMA user_version`).
fn user_version(journal: &Path) -> Result<u32, Error> {
    let mut header = [0; 64];
    File::open(journal)?.read_exact(&mut header)?;
    Ok(header_version(&header))
}

/// `PRAGMA user_version` from the first 64 bytes of a SQLite file.
fn header_version(header: &[u8; 64]) -> u32 {
    u32::from_be_bytes([header[60], header[61], header[62], header[63]])
}

/// SHA-256 over the template's paths and contents.
fn template_digest() -> String {
    let mut hasher = Sha256::new();
    for (path, contents) in PROJECT_FILES {
        for part in [path.as_bytes(), contents.as_bytes()] {
            hasher.update((part.len() as u64).to_le_bytes());
            hasher.update(part);
        }
    }
    for (name, value) in GIT_IDENTITY.iter().chain(&GIT_CONFIG) {
        hasher.update(name.as_bytes());
        hasher.update(value.as_bytes());
    }
    hex(&hasher.finalize())
}

fn write_template(template: &Path) -> Result<(), Error> {
    for (path, contents) in PROJECT_FILES {
        let path = template.join(path);
        fs::create_dir_all(path.parent().expect("files are in the template"))?;
        fs::write(path, contents)?;
    }
    git(template, &["init", "--quiet", "--initial-branch=main"])?;
    for (name, value) in GIT_CONFIG {
        git(template, &["config", name, value])?;
    }
    git(template, &["add", "--all"])?;
    git(
        template,
        &[
            "commit",
            "--quiet",
            "--no-verify",
            "--message",
            "Synthetic project",
        ],
    )?;
    Ok(())
}

/// Runs Git with no user or system configuration and a fixed identity.
fn git(directory: &Path, arguments: &[&str]) -> Result<(), Error> {
    let output = git_command(directory, arguments)
        .output()
        .map_err(|error| Error::Fixture(format!("cannot run git: {error}")))?;
    if !output.status.success() {
        return Err(Error::Fixture(format!(
            "git {} failed: {}",
            arguments.join(" "),
            String::from_utf8_lossy(&output.stderr).trim()
        )));
    }
    Ok(())
}

/// The command [`git`] runs.
fn git_command(directory: &Path, arguments: &[&str]) -> Command {
    let mut command = Command::new("git");
    command
        .current_dir(directory)
        .env_clear()
        .env("PATH", std::env::var_os("PATH").unwrap_or_default())
        .env("HOME", directory)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("LC_ALL", "C")
        .args([
            "-c",
            "commit.gpgsign=false",
            "-c",
            "core.hooksPath=/dev/null",
        ])
        .args(arguments);
    for (name, value) in GIT_IDENTITY {
        command.env(name, value);
    }
    command
}

fn reset_project(template: &Path, locations: &Locations) -> Result<(), Error> {
    remove_if_present(&locations.project)?;
    private_directory_all(
        locations
            .project
            .parent()
            .expect("the project has a parent"),
    )?;
    copy_tree(template, &locations.project)?;
    private_directory_all(&locations.home)?;
    Ok(())
}

/// Copies directories and regular files; anything else is refused.
fn copy_tree(from: &Path, to: &Path) -> Result<(), Error> {
    DirBuilder::new().mode(0o700).create(to)?;
    for entry in fs::read_dir(from)? {
        let entry = entry?;
        let kind = entry.file_type()?;
        let target = to.join(entry.file_name());
        if kind.is_dir() {
            copy_tree(&entry.path(), &target)?;
        } else if kind.is_file() {
            fs::copy(entry.path(), &target)?;
        } else {
            return Err(Error::Fixture(format!(
                "{} is neither a file nor a directory",
                entry.path().display()
            )));
        }
    }
    Ok(())
}

fn private_directory_all(path: &Path) -> io::Result<()> {
    DirBuilder::new().mode(0o700).recursive(true).create(path)
}

fn remove_if_present(path: &Path) -> io::Result<()> {
    match fs::remove_dir_all(path) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        result => result,
    }
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_template_holds_every_file_tool_calls_name() {
        for path in synth::PROJECT_FILES {
            assert!(
                PROJECT_FILES.iter().any(|(file, _)| file == path),
                "{path} is missing from the template"
            );
        }
    }

    #[test]
    fn keys_cover_timestamps_and_versions() {
        let root = tempfile::tempdir().unwrap();
        let home = root.path().join("home");
        fs::create_dir(&home).unwrap();
        let guard = Guard::with_home(&home, []).unwrap();
        let cache = FixtureCache::open(root.path().join("fixtures"), guard).unwrap();
        let summary = synth::summarize(Profile::Tiny, 1).unwrap();
        let key = cache.key_for(&summary, None);
        // Timestamps are not in the content digest, but a fixture stores them.
        let moved = Summary {
            times: "0".repeat(64),
            ..summary.clone()
        };
        let bumped = Summary {
            synth_version: summary.synth_version + 1,
            ..summary.clone()
        };
        for changed in [moved, bumped] {
            assert_eq!(changed.digest, summary.digest);
            assert_ne!(cache.key_for(&changed, None), key);
        }
        assert_eq!(cache.key_for(&summary, None), key);
        assert_ne!(cache.key_for(&summary, Some(32_768)), key);
    }

    #[test]
    fn git_commands_in_the_template_and_its_copies_leave_nothing_running() {
        let root = tempfile::tempdir().unwrap();
        let template = root.path().join(TEMPLATE);
        write_template(&template).unwrap();
        let copy = root.path().join("copy");
        copy_tree(&template, &copy).unwrap();
        for directory in [&template, &copy] {
            // Git traces each command it starts, the maintenance a commit
            // starts included.
            let output = git_command(
                directory,
                &["commit", "--allow-empty", "--quiet", "--message", "Again"],
            )
            .env("GIT_TRACE", "1")
            .output()
            .unwrap();
            let trace = String::from_utf8_lossy(&output.stderr);
            assert!(output.status.success(), "{trace}");
            assert!(trace.contains("trace: built-in: git commit"), "{trace}");
            for background in ["maintenance run", "gc --auto"] {
                assert!(!trace.contains(background), "{trace}");
            }
            assert!(!directory.join(".git/objects/maintenance.lock").exists());
        }
    }

    #[test]
    fn the_journal_header_names_its_schema_step() {
        let directory = tempfile::tempdir().unwrap();
        let journal = directory.path().join(JOURNAL);
        drop(Store::open(&journal).unwrap());
        assert_eq!(user_version(&journal).unwrap(), 1);
        let mut header = [0; 16];
        File::open(&journal)
            .unwrap()
            .read_exact(&mut header)
            .unwrap();
        assert_eq!(&header, SQLITE_HEADER);
    }
}
