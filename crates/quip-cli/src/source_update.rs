//! The default Cargo Git installation tracks the official main branch. Cargo
//! retains the original package ID when Quip atomically replaces its launcher.
use crate::cargo_install::{self, CargoInstall, PACKAGE};
use rustix::{
    fs::{CWD, Mode, OFlags, RenameFlags},
    process::{Pid, Signal, geteuid, kill_process_group},
};
use sha2::{Digest, Sha256};
use std::{
    collections::HashMap,
    fs::{self, File, Metadata, Permissions, TryLockError},
    io::{self, Read, Write},
    os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt},
    path::{Path, PathBuf},
    process::{ExitStatus, Stdio},
    time::Duration,
};
use tempfile::{NamedTempFile, TempDir};
use tokio::{
    io::{AsyncRead, AsyncReadExt},
    process::Command,
};

const REPOSITORY: &str = "https://github.com/sam0x17/quip";
const MAIN_REF: &str = "refs/heads/main";

#[derive(PartialEq, Eq)]
pub(crate) struct Installation {
    config: PathBuf,
    cargo: CargoInstall,
    revision: String,
    launcher_digest: String,
}

pub(crate) struct Candidate {
    pub(crate) executable: PathBuf,
    pub(crate) sha256: String,
    _build: TempDir,
}

impl Installation {
    pub(crate) fn detect(launcher: &Path, config: &Path) -> io::Result<Option<Self>> {
        let Some(root) = cargo_install::root_of(launcher) else {
            return Ok(None);
        };
        let Some((source, cargo)) = cargo_install(root)? else {
            return Ok(None);
        };
        let Some(installed_revision) = tracking_revision(&source) else {
            return Ok(None);
        };
        if cargo.version_req.is_some() {
            return Ok(None);
        }
        let config = config.canonicalize()?;
        let metadata = fs::symlink_metadata(launcher)?;
        if !metadata.is_symlink() && !metadata.is_file() {
            return Ok(None);
        }
        let launcher_digest = sha256(launcher)?;
        let revision = if metadata.is_symlink() {
            let expected = config
                .join("service/bin")
                .join(&launcher_digest)
                .join("quip");
            if fs::canonicalize(launcher)? != expected {
                return Ok(None);
            }
            // A manually staged binary can share Cargo's original receipt. Only
            // resume following main when this generation has known provenance.
            let recorded = match fs::read_to_string(receipt_path(&config, &launcher_digest)) {
                Ok(value) => value,
                Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
                Err(error) => return Err(error),
            };
            validate_revision(recorded.trim())?.to_owned()
        } else {
            installed_revision.to_owned()
        };
        Ok(Some(Self {
            config,
            cargo,
            revision,
            launcher_digest,
        }))
    }

    pub(crate) fn revision(&self) -> &str {
        &self.revision
    }

    /// The tracked Git revision, but only when `executable` is this
    /// installation's launcher. A development build reports nothing.
    pub(crate) fn revision_of(&self, executable: &Path) -> Option<&str> {
        let digest = sha256(executable).ok()?;
        (digest == self.launcher_digest).then_some(self.revision.as_str())
    }

    pub(crate) async fn build(&self, revision: &str) -> io::Result<Candidate> {
        validate_revision(revision)?;
        let cache = BuildTarget::open(&self.config, true)?
            .ok_or_else(|| io::Error::other("missing Quip configuration directory"))?;
        let build = tempfile::Builder::new()
            .prefix("quip-build-")
            .permissions(Permissions::from_mode(0o700))
            .tempdir_in(&self.config)?;
        let root = build.path();
        let mut command = build_command(&self.cargo, root, &cache.path, revision);
        development_profile(&mut command, self.cargo.profile.as_deref(), |key| {
            std::env::var_os(key).is_some()
        });
        workspace_wrapper(
            &mut command,
            root,
            revision,
            std::env::var_os("RUSTC_WORKSPACE_WRAPPER")
                .or_else(|| std::env::var_os("CARGO_BUILD_RUSTC_WORKSPACE_WRAPPER")),
        )?;
        // An empty, read-only lock file also gives Cargo EOF on stdin. If
        // the updater dies, Cargo can keep the cache locked until it exits.
        run_with_stdin(
            command,
            "cargo install",
            None,
            Stdio::from(cache.lock.try_clone()?),
        )
        .await?;
        let built = cargo_install::quip_owner(root)?
            .filter(|tracked| tracked.name == PACKAGE)
            .ok_or_else(|| io::Error::other("Cargo did not record the built Quip binary"))?;
        let expected = format!("git+{REPOSITORY}?rev={revision}#{revision}");
        if built.source != expected {
            return Err(io::Error::other(
                "Cargo installed a different Quip source revision",
            ));
        }
        let executable = root.join("bin/quip");
        isolate_executable(&executable)?;
        verify_revision(&executable, root, &built.version, revision).await?;
        let sha256 = sha256(&executable)?;
        if sha256 == self.launcher_digest && revision != self.revision {
            return Err(stale_build());
        }
        Ok(Candidate {
            executable,
            sha256,
            _build: build,
        })
    }

    /// Record both builds before the queue publishes the new launcher. A
    /// rollback to the previous generation can then recover its source too.
    pub(crate) fn record_candidate(&self, revision: &str, digest: &str) -> io::Result<()> {
        validate_revision(revision)?;
        if !is_hex(digest, 64) {
            return Err(io::Error::other("invalid source update digest"));
        }
        write_receipt(&self.config, &self.launcher_digest, &self.revision)?;
        write_receipt(&self.config, digest, revision)
    }
}

const TARGET: &str = "target";
const MARKER: &str = ".quip-source-update";
const LOCK: &str = "source-update-target.lock";

struct BuildTarget {
    path: PathBuf,
    lock: File,
}

fn unsafe_target() -> io::Error {
    io::Error::new(
        io::ErrorKind::PermissionDenied,
        "refusing an unsafe or unrecognized Quip source build cache",
    )
}

fn private_dir(metadata: &Metadata) -> bool {
    metadata.is_dir() && metadata.uid() == geteuid().as_raw() && metadata.mode() & 0o7777 == 0o700
}

fn private_file(path: &Path, len: u64, create: bool) -> io::Result<File> {
    let mut flags = OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC;
    match fs::symlink_metadata(path) {
        Ok(metadata) if metadata.is_file() => {}
        Err(e) if e.kind() == io::ErrorKind::NotFound && create => {
            flags |= OFlags::CREATE;
        }
        Err(e) if e.kind() != io::ErrorKind::NotFound => return Err(e),
        _ => return Err(unsafe_target()),
    }
    let file = File::from(rustix::fs::open(path, flags, Mode::from_raw_mode(0o600))?);
    let metadata = file.metadata()?;
    if !metadata.is_file()
        || metadata.uid() != geteuid().as_raw()
        || metadata.mode() & 0o7777 != 0o600
        || metadata.nlink() != 1
        || metadata.len() != len
    {
        return Err(unsafe_target());
    }
    Ok(file)
}

fn marker_contents(parent: &Metadata, target: &Metadata) -> String {
    format!("Quip source build v1 {} {}\n", parent.ino(), target.ino())
}

/// Publish the marker and directory together. An interruption before the
/// rename must not leave an unmarked target that blocks every later update.
fn initialize(config: &Path, parent: &Metadata, path: &Path) -> io::Result<()> {
    let stage = tempfile::Builder::new()
        .prefix("quip-target-")
        .permissions(Permissions::from_mode(0o700))
        .tempdir_in(config)?;
    let target = fs::symlink_metadata(stage.path())?;
    let mut marker = File::options()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(stage.path().join(MARKER))?;
    marker.write_all(marker_contents(parent, &target).as_bytes())?;
    marker.sync_all()?;
    rustix::fs::renameat_with(CWD, stage.path(), CWD, path, RenameFlags::NOREPLACE)?;
    let _ = stage.keep();
    Ok(())
}

impl BuildTarget {
    /// The lock lives outside the cache so a clean cannot unlink an active
    /// build's lock, or race another build creating the replacement directory.
    fn open(config: &Path, build: bool) -> io::Result<Option<Self>> {
        let parent = match fs::symlink_metadata(config) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
            other => other?,
        };
        if !parent.is_dir()
            || parent.uid() != geteuid().as_raw()
            || parent.mode() & 0o022 != 0
            || config.canonicalize()? != config
        {
            return Err(unsafe_target());
        }
        let path = config.join(TARGET);
        if !build
            && matches!(fs::symlink_metadata(&path), Err(e) if e.kind() == io::ErrorKind::NotFound)
        {
            return Ok(None);
        }
        let lock = private_file(&config.join(LOCK), 0, build)?;
        // An unrelated fork can hold a copy of a just-closed descriptor
        // until exec. Allow that handoff to finish, but never queue a clean
        // behind an ongoing build.
        let mut retries = 10;
        loop {
            match lock.try_lock() {
                Ok(()) => break,
                Err(TryLockError::WouldBlock) if retries > 0 => {
                    retries -= 1;
                    std::thread::sleep(Duration::from_millis(5));
                }
                Err(TryLockError::WouldBlock) => {
                    return Err(io::Error::new(
                        io::ErrorKind::WouldBlock,
                        "Quip source build cache is in use",
                    ));
                }
                Err(TryLockError::Error(error)) => return Err(error),
            }
        }
        let target = match fs::symlink_metadata(&path) {
            Ok(metadata) => metadata,
            Err(e) if e.kind() == io::ErrorKind::NotFound && build => {
                initialize(config, &parent, &path)?;
                fs::symlink_metadata(&path)?
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(e),
        };
        if !private_dir(&target) || target.dev() != parent.dev() {
            return Err(unsafe_target());
        }
        // A pre-existing directory is never adopted. A copied marker must
        // not turn a different directory into something Quip can erase.
        let marker = path.join(MARKER);
        let expected = marker_contents(&parent, &target);
        let mut saved = String::new();
        private_file(&marker, expected.len() as u64, false)?
            .take(expected.len() as u64 + 1)
            .read_to_string(&mut saved)?;
        if saved != expected {
            return Err(unsafe_target());
        }
        check_contents(&path, target.dev(), build)?;
        if build {
            quip_runtime::capacity::host::mac::exclude_cache_from_backup(&path);
        }
        Ok(Some(Self { path, lock }))
    }

    /// Removing the marker before its siblings would make a partially
    /// cleaned cache indistinguishable from an unrelated target directory.
    /// Move the whole tree out of the build path first, under the lock.
    fn retire(&self, config: &Path) -> io::Result<TempDir> {
        let retired = tempfile::Builder::new()
            .prefix("quip-clean-")
            .permissions(Permissions::from_mode(0o700))
            .tempdir_in(config)?;
        fs::rename(&self.path, retired.path().join(TARGET))?;
        Ok(retired)
    }
}

/// Cargo can hard-link outputs within its target. Do not let the compiler
/// write through a link elsewhere. Cleaning only unlinks such entries.
fn check_contents(path: &Path, device: u64, build: bool) -> io::Result<()> {
    let mut directories = vec![path.to_owned()];
    let mut links = HashMap::new();
    let uid = geteuid().as_raw();
    while let Some(directory) = directories.pop() {
        for entry in fs::read_dir(directory)? {
            let entry = entry?;
            let metadata = entry.metadata()?;
            if metadata.dev() != device {
                return Err(unsafe_target());
            }
            if build {
                if metadata.uid() != uid
                    || !(metadata.is_dir() || metadata.is_file())
                    // Cargo inherits the calling shell's umask (often
                    // 002). The cache root itself is always private and
                    // external hard links are rejected below.
                    || metadata.mode() & 0o002 != 0
                {
                    return Err(unsafe_target());
                }
                if metadata.is_file() && metadata.nlink() > 1 {
                    let remaining = links.entry(metadata.ino()).or_insert(metadata.nlink());
                    *remaining = remaining.checked_sub(1).ok_or_else(unsafe_target)?;
                }
            }
            if metadata.is_dir() {
                directories.push(entry.path());
            }
        }
    }
    if links.values().any(|count| *count != 0) {
        return Err(unsafe_target());
    }
    Ok(())
}

#[cfg(target_os = "macos")]
pub(crate) fn exclude_existing_target(config: &Path) {
    if !quip_runtime::capacity::host::mac::cache_is_excluded(&config.join(TARGET))
        && let Ok(Some(target)) = BuildTarget::open(config, false)
    {
        quip_runtime::capacity::host::mac::exclude_cache_from_backup(&target.path);
    }
}

/// Returns false if there is no cache. A concurrent build or clean returns
/// `WouldBlock` without disturbing the active owner.
pub(crate) fn clean(config: &Path) -> io::Result<bool> {
    let Some(cache) = BuildTarget::open(config, false)? else {
        return Ok(false);
    };
    cache.retire(config)?.close()?;
    Ok(true)
}

/// Keep the installation candidate independent of a later build or clean,
/// even if Cargo linked it to a cached executable.
fn isolate_executable(path: &Path) -> io::Result<()> {
    let metadata = fs::symlink_metadata(path)?;
    if !metadata.is_file() {
        return Err(io::Error::other(
            "Cargo did not produce a regular Quip executable",
        ));
    }
    if metadata.nlink() > 1 {
        let copy = NamedTempFile::new_in(path.parent().expect("Cargo bin directory"))?;
        fs::copy(path, copy.path())?;
        copy.persist(path)?;
    }
    Ok(())
}

/// The workspace tunes packaged binaries for size. For frequent main
/// updates, use Cargo's default release parallelism and skip cross-crate
/// link-time optimization. Keep the release optimization level and strip
/// settings, along with any explicit profile overrides from the caller.
fn development_profile(
    command: &mut Command,
    profile: Option<&str>,
    configured: impl Fn(&str) -> bool,
) {
    if matches!(profile, None | Some("release")) {
        for (key, value) in [
            ("CARGO_PROFILE_RELEASE_LTO", "false"),
            ("CARGO_PROFILE_RELEASE_CODEGEN_UNITS", "16"),
        ] {
            if !configured(key) {
                command.env(key, value);
            }
        }
    }
}

/// Cargo can treat two Git checkouts with the same package versions as
/// fresh even when their sources differ. Cargo includes the workspace
/// wrapper's path in artifact hashes for workspace members only. Give the
/// checkout its own path and keep the registry dependencies reusable.
fn workspace_wrapper(
    command: &mut Command,
    root: &Path,
    revision: &str,
    inherited: Option<std::ffi::OsString>,
) -> io::Result<()> {
    let path = root.join(format!("workspace-{}", validate_revision(revision)?));
    let mut script = File::options()
        .write(true)
        .create_new(true)
        .mode(0o700)
        .open(&path)?;
    script.write_all(b"#!/bin/sh\n")?;
    if let Some(wrapper) = inherited.filter(|value| !value.is_empty()) {
        command.env("QUIP_INNER_RUSTC_WRAPPER", wrapper);
        script.write_all(b"exec \"$QUIP_INNER_RUSTC_WRAPPER\" \"$@\"\n")?;
    } else {
        script.write_all(b"exec \"$@\"\n")?;
    }
    command
        .env_remove("QUIP_BUILD_COMMIT")
        .env("RUSTC_WORKSPACE_WRAPPER", path);
    Ok(())
}

fn stale_build() -> io::Error {
    io::Error::other(
        "the built Quip executable does not match the requested commit. Run quip clean and retry",
    )
}

/// Cargo writes the requested revision into its install tracker even when
/// it copies an outdated binary. Check the linked build identity as well.
async fn verify_revision(
    executable: &Path,
    root: &Path,
    version: &str,
    revision: &str,
) -> io::Result<()> {
    let short = &validate_revision(revision)?[..12];
    let version = semver::Version::parse(version).map_err(|_| stale_build())?;
    let output = version_output(executable, root).await?;
    if output != format!("quip {version} ({short})\n").as_bytes() {
        return Err(stale_build());
    }
    Ok(())
}

// On Linux, a concurrent fork can briefly retain a writable descriptor
// for the newly created file until exec. Retry only a refused spawn.
async fn version_output(executable: &Path, root: &Path) -> io::Result<Vec<u8>> {
    let mut retries = 10;
    loop {
        let mut command = Command::new(executable);
        command.current_dir(root).arg("--version");
        match run(command, "quip --version", Some(Duration::from_secs(15))).await {
            Err(error) if error.kind() == io::ErrorKind::ExecutableFileBusy && retries > 0 => {
                retries -= 1;
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            result => return result,
        }
    }
}

/// Build `revision` into a fresh Cargo install root. Only compiler output
/// survives between revisions of the official Git source.
fn build_command(cargo: &CargoInstall, root: &Path, target: &Path, revision: &str) -> Command {
    let mut command = Command::new("cargo");
    command
        .current_dir(root)
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("CARGO_TARGET_DIR", target)
        .env("CARGO_BUILD_BUILD_DIR", target)
        .args([
            "install", "--quiet", "--locked", "--git", REPOSITORY, "--rev", revision, "--root",
        ])
        .arg(root)
        .args(["--bin", "quip"])
        .args(cargo.flags())
        .arg(PACKAGE);
    command
}

fn cargo_install(root: &Path) -> io::Result<Option<(String, CargoInstall)>> {
    Ok(cargo_install::quip_owner(root)?
        .filter(|tracked| tracked.name == PACKAGE)
        .map(|tracked| (tracked.source, tracked.install)))
}

/// Whether the launcher's Cargo root records a Git install that follows the
/// official main branch. This is the part of [`Installation::detect`] that
/// reads only the tracker, so it never hashes the launcher.
pub(crate) fn follows_main(launcher: &Path) -> io::Result<bool> {
    let Some(root) = cargo_install::root_of(launcher) else {
        return Ok(false);
    };
    Ok(cargo_install(root)?.is_some_and(|(source, cargo)| {
        tracking_revision(&source).is_some() && cargo.version_req.is_none()
    }))
}

fn tracking_revision(source: &str) -> Option<&str> {
    let (url, revision) = source.strip_prefix("git+")?.split_once('#')?;
    let url = url.strip_suffix("?branch=main").unwrap_or(url);
    let url = url.strip_suffix('/').unwrap_or(url);
    (url.strip_suffix(".git").unwrap_or(url) == REPOSITORY && is_hex(revision, 40))
        .then_some(revision)
}

pub(crate) async fn latest() -> io::Result<String> {
    let mut command = Command::new("git");
    command
        .current_dir("/")
        .env("GIT_TERMINAL_PROMPT", "0")
        .args(["ls-remote", "--exit-code", "--refs", REPOSITORY, MAIN_REF]);
    let stdout = run(command, "git ls-remote", Some(Duration::from_secs(20))).await?;
    let response = std::str::from_utf8(&stdout).map_err(io::Error::other)?;
    let (revision, reference) = response
        .trim_end()
        .split_once('\t')
        .ok_or_else(|| io::Error::other("Git did not return the main branch"))?;
    if reference != MAIN_REF {
        return Err(io::Error::other("Git returned an unexpected branch"));
    }
    Ok(validate_revision(revision)?.to_owned())
}

fn is_hex(value: &str, length: usize) -> bool {
    value.len() == length
        && value
            .bytes()
            .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
}

fn validate_revision(value: &str) -> io::Result<&str> {
    if is_hex(value, 40) {
        Ok(value)
    } else {
        Err(io::Error::other("invalid Git commit ID"))
    }
}

pub(crate) fn sha256(path: &Path) -> io::Result<String> {
    let mut file = File::options()
        .read(true)
        .custom_flags(rustix::fs::OFlags::NONBLOCK.bits() as i32)
        .open(path)?;
    if !file.metadata()?.is_file() {
        return Err(io::Error::other(
            "the Quip executable is not a regular file",
        ));
    }
    let mut hash = Sha256::new();
    let mut buf = [0u8; 64 * 1024];
    loop {
        let n = file.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hash.update(&buf[..n]);
    }
    Ok(hash
        .finalize()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect())
}

fn receipt_path(config: &Path, digest: &str) -> PathBuf {
    config.join(format!("source-update-{digest}.rev"))
}

fn write_receipt(config: &Path, digest: &str, revision: &str) -> io::Result<()> {
    let mut temp = NamedTempFile::new_in(config)?;
    writeln!(temp, "{revision}")?;
    temp.as_file().sync_all()?;
    temp.persist(receipt_path(config, digest))?;
    File::open(config)?.sync_all()
}

// Keep the process leader unreaped until both output pipes close. On timeout
// or cancellation its PID still identifies the group that owns Cargo/Git and
// their compiler or transport processes.
struct ChildGroup(Option<Pid>);
impl Drop for ChildGroup {
    fn drop(&mut self) {
        if let Some(pid) = self.0 {
            let _ = kill_process_group(pid, Signal::KILL);
        }
    }
}

async fn output(mut stream: impl AsyncRead + Unpin) -> io::Result<Vec<u8>> {
    let mut kept = Vec::new();
    (&mut stream).take(8192).read_to_end(&mut kept).await?;
    tokio::io::copy(&mut stream, &mut tokio::io::sink()).await?;
    Ok(kept)
}

pub(crate) async fn run(
    command: Command,
    step: &str,
    timeout: Option<Duration>,
) -> io::Result<Vec<u8>> {
    run_with_stdin(command, step, timeout, Stdio::null()).await
}

async fn run_with_stdin(
    mut command: Command,
    step: &str,
    timeout: Option<Duration>,
    stdin: Stdio,
) -> io::Result<Vec<u8>> {
    let mut child = command
        .process_group(0)
        .kill_on_drop(true)
        .stdin(stdin)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    let mut group = ChildGroup(child.id().and_then(|id| Pid::from_raw(id as i32)));
    let stdout = child.stdout.take().expect("piped stdout");
    let stderr = child.stderr.take().expect("piped stderr");
    let wait = async {
        let (stdout, stderr) = tokio::try_join!(output(stdout), output(stderr))?;
        Ok::<(ExitStatus, Vec<u8>, Vec<u8>), io::Error>((child.wait().await?, stdout, stderr))
    };
    let (status, stdout, stderr) = match timeout {
        None => wait.await?,
        Some(limit) => tokio::time::timeout(limit, wait)
            .await
            .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, format!("{step} timed out")))??,
    };
    group.0 = None;
    if !status.success() {
        let diagnostic: String = String::from_utf8_lossy(&stderr)
            .chars()
            .filter(|c| !c.is_control() || *c == '\n')
            .take(2048)
            .collect();
        return Err(io::Error::other(format!(
            "{step} failed ({status}): {}",
            diagnostic.trim()
        )));
    }
    Ok(stdout)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::{DirBuilderExt, symlink};

    const OLD: &str = "0000000000000000000000000000000000000001";
    const NEW: &str = "0000000000000000000000000000000000000002";

    fn cargo_source(root: &Path, query: &str) {
        cargo_package(root, &format!("git+{REPOSITORY}{query}#{OLD}"));
    }

    fn cargo_package(root: &Path, source: &str) {
        let version = env!("CARGO_PKG_VERSION");
        let key = format!("quip-cli {version} ({source})");
        fs::write(
            root.join(".crates2.json"),
            serde_json::to_vec(&serde_json::json!({
                "installs":{ key: { "bins":["quip"], "profile": "release" } }
            }))
            .unwrap(),
        )
        .unwrap();
    }

    fn config() -> (TempDir, PathBuf) {
        let root = TempDir::new().unwrap();
        let config = root.path().canonicalize().unwrap().join("config");
        fs::DirBuilder::new().mode(0o700).create(&config).unwrap();
        (root, config)
    }

    fn build_target(config: &Path) -> BuildTarget {
        BuildTarget::open(config, true).unwrap().unwrap()
    }

    #[test]
    fn git_update_uses_parallel_release_defaults_and_respects_custom_profiles() {
        fn overrides(profile: Option<&str>, configured: &str) -> Vec<(String, String)> {
            let mut command = Command::new("cargo");
            development_profile(&mut command, profile, |name| name == configured);
            command
                .as_std()
                .get_envs()
                .map(|(k, v)| {
                    (
                        k.to_str().unwrap().to_owned(),
                        v.unwrap().to_str().unwrap().to_owned(),
                    )
                })
                .collect()
        }
        let defaults = overrides(None, "");
        assert_eq!(defaults, overrides(Some("release"), ""));
        assert_eq!(
            defaults,
            [
                ("CARGO_PROFILE_RELEASE_CODEGEN_UNITS".into(), "16".into()),
                ("CARGO_PROFILE_RELEASE_LTO".into(), "false".into()),
            ]
        );
        assert_eq!(overrides(None, &defaults[0].0), defaults[1..]);
        assert_eq!(overrides(None, &defaults[1].0), defaults[..1]);
        assert!(overrides(Some("production"), "").is_empty());
        assert!(overrides(Some("dev"), "").is_empty());
    }

    #[test]
    fn workspace_cache_key_changes_with_the_revision_and_keeps_compiler_arguments() {
        let (_root, config) = config();
        let inner = config.join("custom compiler wrapper ' $");
        symlink("/bin/sh", &inner).unwrap();
        let mut paths = Vec::new();
        for (revision, inherited, expected) in [
            (OLD, None, "one two|$three"),
            (NEW, Some(inner.into_os_string()), "wrapped: one two|$three"),
        ] {
            let mut command = Command::new("cargo");
            workspace_wrapper(&mut command, &config, revision, inherited).unwrap();
            let environment = command.as_std().get_envs().collect::<Vec<_>>();
            let path = config.join(format!("workspace-{revision}"));
            assert!(environment.contains(&(
                std::ffi::OsStr::new("RUSTC_WORKSPACE_WRAPPER"),
                Some(path.as_os_str())
            )));
            assert!(environment.contains(&(std::ffi::OsStr::new("QUIP_BUILD_COMMIT"), None)));
            // Read the script with its interpreter. Other test threads may
            // still have a writable descriptor between fork and exec.
            assert_eq!(fs::metadata(&path).unwrap().mode() & 0o777, 0o700);
            assert!(fs::read(&path).unwrap().starts_with(b"#!/bin/sh\n"));
            let mut shell = std::process::Command::new("/bin/sh");
            shell.arg(&path).envs(
                environment
                    .into_iter()
                    .filter_map(|(k, v)| v.map(|v| (k, v))),
            );
            if revision == OLD {
                shell.args(["printf", "%s|%s"]);
            } else {
                shell.args(["-c", r#"printf 'wrapped: %s|%s' "$1" "$2""#, "compiler"]);
            }
            let output = shell.args(["one two", "$three"]).output().unwrap();
            assert!(output.status.success());
            assert_eq!(output.stdout, expected.as_bytes());
            paths.push(path);
        }
        assert_ne!(paths[0], paths[1]);
    }

    #[tokio::test]
    async fn rejects_a_cached_binary_even_if_cargo_records_the_new_revision() {
        let (_root, config) = config();
        let revision = "123456789abcdef0123456789abcdef012345678";
        let source = format!("git+{REPOSITORY}?rev={revision}#{revision}");
        cargo_package(&config, &source);
        let built = cargo_install::quip_owner(&config).unwrap().unwrap();
        assert_eq!(built.source, source);
        let executable = config.join("quip");
        for (value, ok) in [
            ("(000000000000)", false),
            ("(unknown)", false),
            ("(123456789abc) (fault-injection)", false),
            ("(123456789abc)\\nextra", false),
            ("(123456789abc)", true),
        ] {
            let script = format!(
                "#!/bin/sh\n[ \"$1\" = --version ] || exit 1\nprintf 'quip {} {value}\\n'\n",
                built.version
            );
            fs::write(&executable, script).unwrap();
            fs::set_permissions(&executable, Permissions::from_mode(0o700)).unwrap();
            let result = verify_revision(&executable, &config, &built.version, revision).await;
            assert_eq!(result.is_ok(), ok, "{value}: {result:?}");
        }
    }

    #[test]
    fn reuses_compiler_output_but_not_the_installation_or_its_receipt() {
        let (_root, config) = config();
        let cache = build_target(&config);
        let artifact = cache.path.join("compiled");
        fs::write(&artifact, b"compiler output").unwrap();
        fs::set_permissions(&artifact, Permissions::from_mode(0o600)).unwrap();
        fs::hard_link(&artifact, cache.path.join("copy")).unwrap();
        let (_, cargo) = {
            let first = TempDir::new_in(&config).unwrap();
            cargo_source(first.path(), "");
            assert!(cargo_install(&cache.path).unwrap().is_none());
            cargo_install(first.path()).unwrap().unwrap()
        };
        cache.lock.unlock().unwrap();
        let next = build_target(&config);
        assert_eq!(cache.path, next.path);
        assert_eq!(fs::read(artifact).unwrap(), b"compiler output");
        let second = TempDir::new_in(&config).unwrap();
        assert!(cargo_install(second.path()).unwrap().is_none());
        let command = build_command(&cargo, second.path(), &next.path, NEW);
        assert_eq!(command.as_std().get_current_dir(), Some(second.path()));
        assert!(command.as_std().get_envs().any(|(key, value)| {
            key == "CARGO_TARGET_DIR" && value == Some(config.join(TARGET).as_os_str())
        }));
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn update_targets_are_excluded_on_creation_upgrade_and_recreation() {
        use quip_runtime::capacity::host::mac::cache_is_excluded;
        let (_root, config) = config();
        let path = config.join(TARGET);
        let cache = build_target(&config);
        assert!(cache_is_excluded(&path));
        assert!(!cache_is_excluded(&config));
        rustix::fs::removexattr(&path, "com.apple.metadata:com_apple_backup_excludeItem").unwrap();
        assert!(!cache_is_excluded(&path));
        drop(cache);
        exclude_existing_target(&config);
        assert!(cache_is_excluded(&path));
        assert!(clean(&config).unwrap());
        let next = build_target(&config);
        assert!(cache_is_excluded(&next.path));
    }

    #[test]
    fn clean_respects_the_lock_and_leaves_the_candidate_and_receipts_alone() {
        let (_root, config) = config();
        assert!(!clean(&config.join("absent")).unwrap());
        assert!(!clean(&config).unwrap());
        assert!(!config.join(LOCK).exists());
        let cache = build_target(&config);
        let compiled = cache.path.join("binary");
        fs::write(&compiled, b"first").unwrap();
        let build = TempDir::new_in(&config).unwrap();
        let candidate = build.path().join("quip");
        fs::hard_link(&compiled, &candidate).unwrap();
        isolate_executable(&candidate).unwrap();
        fs::write(&compiled, b"second").unwrap();
        let digest = sha256(&candidate).unwrap();
        write_receipt(&config, &digest, OLD).unwrap();
        assert_eq!(
            clean(&config).unwrap_err().kind(),
            io::ErrorKind::WouldBlock
        );
        assert!(
            matches!(BuildTarget::open(&config, true), Err(e) if e.kind() == io::ErrorKind::WouldBlock)
        );
        let cargo_stdin = cache.lock.try_clone().unwrap();
        drop(cache);
        assert_eq!(
            clean(&config).unwrap_err().kind(),
            io::ErrorKind::WouldBlock
        );
        cargo_stdin.unlock().unwrap();
        assert!(clean(&config).unwrap());
        assert!(!config.join(TARGET).exists());
        assert!(!clean(&config).unwrap());
        assert_eq!(fs::read(candidate).unwrap(), b"first");
        assert_eq!(
            fs::read_to_string(receipt_path(&config, &digest))
                .unwrap()
                .trim(),
            OLD
        );
    }

    #[test]
    fn an_interrupted_clean_does_not_strand_the_next_build() {
        let (_root, config) = config();
        let first = build_target(&config);
        fs::write(first.path.join("artifact"), b"previous").unwrap();
        let retired = first.retire(&config).unwrap();
        drop(first);
        let old = retired.path().join(TARGET);
        fs::remove_file(old.join(MARKER)).unwrap();
        let next = build_target(&config);
        assert!(next.path.join(MARKER).is_file());
        assert!(!next.path.join("artifact").exists());
        drop(next);
        assert!(clean(&config).unwrap());
        assert_eq!(fs::read(old.join("artifact")).unwrap(), b"previous");
    }

    #[test]
    fn never_adopts_a_foreign_target_even_with_a_copied_marker() {
        let (_root, config) = config();
        let cache = build_target(&config);
        let saved = config.join("saved");
        cache.lock.unlock().unwrap();
        fs::rename(&cache.path, &saved).unwrap();
        fs::DirBuilder::new()
            .mode(0o700)
            .create(&cache.path)
            .unwrap();
        let unrelated = cache.path.join("important");
        fs::write(&unrelated, b"keep").unwrap();
        assert!(BuildTarget::open(&config, true).is_err());
        assert!(clean(&config).is_err());
        let marker = cache.path.join(MARKER);
        assert!(!marker.exists());
        fs::copy(saved.join(MARKER), &marker).unwrap();
        assert!(BuildTarget::open(&config, true).is_err());
        assert!(clean(&config).is_err());
        assert_eq!(fs::read(unrelated).unwrap(), b"keep");
    }

    #[test]
    fn rejects_symlinked_or_insecure_cache_paths_before_reuse_or_removal() {
        let (_root, config) = config();
        let cache = build_target(&config);
        cache.lock.unlock().unwrap();
        let saved = config.join("saved");
        for entry in [
            cache.path.clone(),
            cache.path.join(MARKER),
            config.join(LOCK),
        ] {
            fs::rename(&entry, &saved).unwrap();
            symlink(&saved, &entry).unwrap();
            assert!(BuildTarget::open(&config, true).is_err());
            assert!(clean(&config).is_err());
            fs::remove_file(&entry).unwrap();
            fs::rename(&saved, &entry).unwrap();
            let private = fs::metadata(&entry).unwrap().permissions();
            fs::set_permissions(&entry, Permissions::from_mode(0o777)).unwrap();
            assert!(BuildTarget::open(&config, true).is_err());
            assert!(clean(&config).is_err());
            fs::set_permissions(&entry, private).unwrap();
        }
        fs::set_permissions(&config, Permissions::from_mode(0o755)).unwrap();
        fs::write(cache.path.join("artifact"), b"built").unwrap();
        fs::set_permissions(cache.path.join("artifact"), Permissions::from_mode(0o664)).unwrap();
        assert!(BuildTarget::open(&config, true).unwrap().is_some());
        fs::set_permissions(&config, Permissions::from_mode(0o775)).unwrap();
        assert!(BuildTarget::open(&config, true).is_err());
        assert!(clean(&config).is_err());
        assert!(cache.path.is_dir());
    }

    #[test]
    fn rejects_nested_links_out_of_the_cache_and_cleans_without_following_them() {
        let (_root, config) = config();
        let cache = build_target(&config);
        cache.lock.unlock().unwrap();
        let outside = config.join("settings.toml");
        fs::write(&outside, b"keep").unwrap();
        fs::set_permissions(&outside, Permissions::from_mode(0o600)).unwrap();
        symlink(&config, cache.path.join("release")).unwrap();
        assert!(BuildTarget::open(&config, true).is_err());
        fs::remove_file(cache.path.join("release")).unwrap();
        fs::hard_link(&outside, cache.path.join("artifact")).unwrap();
        assert!(BuildTarget::open(&config, true).is_err());
        symlink(&config, cache.path.join("release")).unwrap();
        assert!(clean(&config).unwrap());
        assert_eq!(fs::read(&outside).unwrap(), b"keep");
    }

    /// The owner's install depends on this argv; it must not change when
    /// the flag builder is shared with crates.io updates.
    #[test]
    fn builds_a_git_revision_with_the_same_cargo_arguments_as_before() {
        let cargo: CargoInstall = serde_json::from_value(serde_json::json!({
            "bins": ["quip"],
            "features": ["a", "b"],
            "all_features": true,
            "no_default_features": true,
            "profile": "release",
            "target": "aarch64-apple-darwin",
        }))
        .unwrap();
        let root = Path::new("/build/root");
        let target = Path::new("/config/target");
        let command = build_command(&cargo, root, target, NEW);
        let command = command.as_std();
        assert_eq!(command.get_program(), "cargo");
        assert_eq!(command.get_current_dir(), Some(root));
        let arguments: Vec<_> = command
            .get_args()
            .map(|arg| arg.to_str().unwrap())
            .collect();
        assert_eq!(
            arguments,
            [
                "install",
                "--quiet",
                "--locked",
                "--git",
                REPOSITORY,
                "--rev",
                NEW,
                "--root",
                "/build/root",
                "--bin",
                "quip",
                "--profile",
                "release",
                "--target",
                "aarch64-apple-darwin",
                "--all-features",
                "--no-default-features",
                "--features",
                "a,b",
                "quip-cli",
            ]
        );
        let environment: Vec<_> = command.get_envs().collect();
        assert_eq!(
            environment,
            [
                (
                    std::ffi::OsStr::new("CARGO_BUILD_BUILD_DIR"),
                    Some(target.as_os_str())
                ),
                (
                    std::ffi::OsStr::new("CARGO_TARGET_DIR"),
                    Some(target.as_os_str())
                ),
                (
                    std::ffi::OsStr::new("GIT_TERMINAL_PROMPT"),
                    Some(std::ffi::OsStr::new("0"))
                ),
            ]
        );
        let plain: CargoInstall =
            serde_json::from_value(serde_json::json!({ "bins": ["quip"] })).unwrap();
        let command = build_command(&plain, root, target, NEW);
        let arguments: Vec<_> = command.as_std().get_args().collect();
        assert_eq!(
            arguments[arguments.len() - 3..],
            ["--bin", "quip", "quip-cli"]
        );
    }

    #[test]
    fn follows_main_only_for_an_unpinned_official_git_install() {
        let temp = TempDir::new().unwrap();
        let launcher = temp.path().join("bin/quip");
        assert!(!follows_main(&launcher).unwrap());
        cargo_source(temp.path(), "");
        assert!(follows_main(&launcher).unwrap());
        assert!(!follows_main(&temp.path().join("bin/quip-dev")).unwrap());
        cargo_source(temp.path(), "?branch=main");
        assert!(follows_main(&launcher).unwrap());
        cargo_source(temp.path(), &format!("?rev={OLD}"));
        assert!(!follows_main(&launcher).unwrap());
        crate::cargo_install::tests::write_tracker(
            temp.path(),
            &[(
                "quip-cli 0.1.0 (sparse+https://index.crates.io/)",
                serde_json::json!({ "bins": ["quip"] }),
            )],
        );
        assert!(!follows_main(&launcher).unwrap());
        crate::cargo_install::tests::write_tracker(
            temp.path(),
            &[(
                &format!("quip-cli 0.1.0 (git+{REPOSITORY}#{OLD})"),
                serde_json::json!({ "bins": ["quip"], "version_req": "*" }),
            )],
        );
        assert!(!follows_main(&launcher).unwrap());

        let tracker = temp.path().join(".crates2.json");
        File::create(&tracker)
            .unwrap()
            .set_len(16 * 1024 * 1024 + 1)
            .unwrap();
        assert_eq!(
            follows_main(&launcher).unwrap_err().kind(),
            io::ErrorKind::InvalidData
        );
        fs::remove_file(&tracker).unwrap();
        let fifo = temp.path().join("pipe");
        assert!(
            std::process::Command::new("mkfifo")
                .arg(&fifo)
                .status()
                .unwrap()
                .success()
        );
        std::os::unix::fs::symlink(&fifo, tracker).unwrap();
        assert_eq!(
            follows_main(&launcher).unwrap_err().kind(),
            io::ErrorKind::InvalidData
        );
    }

    #[test]
    fn follows_only_the_official_default_or_main_branch() {
        for url in [REPOSITORY, &format!("{REPOSITORY}.git?branch=main")] {
            assert_eq!(tracking_revision(&format!("git+{url}#{OLD}")), Some(OLD));
        }
        for url in [
            format!("{REPOSITORY}?rev={OLD}"),
            format!("{REPOSITORY}?tag=v1"),
            format!("{REPOSITORY}?branch=dev"),
            format!("{REPOSITORY}.fork"),
            format!("{REPOSITORY}@example.org/fork"),
        ] {
            assert!(tracking_revision(&format!("git+{url}#{OLD}")).is_none());
        }
        assert!(tracking_revision(&format!("git+{REPOSITORY}#short")).is_none());
    }

    #[test]
    fn leaves_a_crates_io_installation_alone() {
        let temp = TempDir::new().unwrap();
        let config = temp.path().join("config");
        let bin = temp.path().join("bin");
        fs::create_dir(&bin).unwrap();
        fs::create_dir(&config).unwrap();
        let launcher = bin.join("quip");
        fs::write(&launcher, b"registry build").unwrap();
        cargo_package(
            temp.path(),
            "registry+https://github.com/rust-lang/crates.io-index",
        );
        assert!(Installation::detect(&launcher, &config).unwrap().is_none());
    }

    #[test]
    fn uses_the_revision_of_the_active_binary_across_staging_and_rollback() {
        let temp = TempDir::new().unwrap();
        let config = temp.path().join("config");
        let bin = temp.path().join("bin");
        fs::create_dir(&bin).unwrap();
        fs::create_dir(&config).unwrap();
        let launcher = bin.join("quip");
        fs::write(&launcher, b"old generation").unwrap();
        cargo_source(temp.path(), "");
        let original = Installation::detect(&launcher, &config).unwrap().unwrap();
        let next = temp.path().join("new");
        fs::write(&next, b"new generation").unwrap();
        let new_hash = sha256(&next).unwrap();
        let manual = temp.path().join("manual");
        fs::write(&manual, b"manual build").unwrap();
        let manual_hash = sha256(&manual).unwrap();
        original.record_candidate(NEW, &new_hash).unwrap();
        assert_eq!(
            Installation::detect(&launcher, &config)
                .unwrap()
                .unwrap()
                .revision(),
            OLD
        );
        for (hash, src, revision) in [
            (new_hash.as_str(), &b"new generation"[..], Some(NEW)),
            (
                original.launcher_digest.as_str(),
                &b"old generation"[..],
                Some(OLD),
            ),
            (manual_hash.as_str(), &b"manual build"[..], None),
        ] {
            let generation = config.join("service/bin").join(hash).join("quip");
            fs::create_dir_all(generation.parent().unwrap()).unwrap();
            fs::write(&generation, src).unwrap();
            fs::remove_file(&launcher).unwrap();
            symlink(generation, &launcher).unwrap();
            let detected = Installation::detect(&launcher, &config).unwrap();
            assert_eq!(detected.as_ref().map(Installation::revision), revision);
        }
        cargo_source(temp.path(), &format!("?rev={OLD}"));
        assert!(Installation::detect(&launcher, &config).unwrap().is_none());
    }

    #[test]
    fn reports_a_revision_only_for_the_installed_launcher() {
        let temp = TempDir::new().unwrap();
        let config = temp.path().join("config");
        let bin = temp.path().join("bin");
        fs::create_dir(&bin).unwrap();
        fs::create_dir(&config).unwrap();
        let launcher = bin.join("quip");
        fs::write(&launcher, b"installed build").unwrap();
        cargo_source(temp.path(), "");
        let installation = Installation::detect(&launcher, &config).unwrap().unwrap();
        let copy = temp.path().join("copy");
        fs::write(&copy, b"installed build").unwrap();
        let development = temp.path().join("development");
        fs::write(&development, b"development build").unwrap();

        assert_eq!(installation.revision_of(&launcher), Some(OLD));
        assert_eq!(installation.revision_of(&copy), Some(OLD));
        assert_eq!(installation.revision_of(&development), None);
        assert_eq!(installation.revision_of(&temp.path().join("missing")), None);
    }
}
