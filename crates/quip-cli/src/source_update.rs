//! The default Cargo Git installation tracks the official main branch. Cargo
//! retains the original package ID when Quip atomically replaces its launcher.
use crate::cargo_install::{self, CargoInstall, PACKAGE};
use rustix::process::{Pid, Signal, kill_process_group};
use sha2::{Digest, Sha256};
use std::{
    fs::{self, File},
    io::{self, Read, Write},
    os::unix::fs::OpenOptionsExt,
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
        let build = tempfile::Builder::new()
            .prefix("quip-build-")
            .tempdir_in(&self.config)?;
        let root = build.path();
        run(
            build_command(&self.cargo, root, revision),
            "cargo install",
            None,
        )
        .await?;
        let built = cargo_install(root)?
            .ok_or_else(|| io::Error::other("Cargo did not record the built Quip binary"))?;
        let expected = format!("git+{REPOSITORY}?rev={revision}#{revision}");
        if built.0 != expected {
            return Err(io::Error::other(
                "Cargo installed a different Quip source revision",
            ));
        }
        let executable = root.join("bin/quip");
        if !fs::symlink_metadata(&executable)?.is_file() {
            return Err(io::Error::other(
                "Cargo did not produce a regular Quip executable",
            ));
        }
        let sha256 = sha256(&executable)?;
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

/// Build `revision` into the temporary Cargo root `root` with the flags of
/// the original install.
fn build_command(cargo: &CargoInstall, root: &Path, revision: &str) -> Command {
    let mut command = Command::new("cargo");
    command
        .current_dir(root)
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("CARGO_TARGET_DIR", root.join("target"))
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
    mut command: Command,
    step: &str,
    timeout: Option<Duration>,
) -> io::Result<Vec<u8>> {
    let mut child = command
        .process_group(0)
        .kill_on_drop(true)
        .stdin(Stdio::null())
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
    use std::os::unix::fs::symlink;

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
        let command = build_command(&cargo, root, NEW);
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
                    std::ffi::OsStr::new("CARGO_TARGET_DIR"),
                    Some(std::ffi::OsStr::new("/build/root/target"))
                ),
                (
                    std::ffi::OsStr::new("GIT_TERMINAL_PROMPT"),
                    Some(std::ffi::OsStr::new("0"))
                ),
            ]
        );
        let plain: CargoInstall =
            serde_json::from_value(serde_json::json!({ "bins": ["quip"] })).unwrap();
        let command = build_command(&plain, root, NEW);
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
