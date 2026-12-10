//! **Update now** and `quip update` for a crates.io install. Cargo builds the
//! release into a temporary root first, so a failed or cancelled build
//! leaves the installed command and the daemon as they were. After the new
//! binary starts, the user service switches to it, and only then does Cargo
//! install the same build over the launcher, which records it in the
//! tracker and takes seconds because the artifacts are already built.

use super::{Install, UPDATED_FROM, cache::Store, index};
use crate::{
    cargo_install::{self, CargoInstall, Origin, PACKAGE},
    source_update, update_cli,
};
use quip_runtime::{
    RuntimePaths,
    service::{ServiceResult, ServiceStatus},
};
use semver::Version;
use std::{
    env,
    ffi::OsString,
    io,
    os::{fd::AsFd, unix::process::CommandExt},
    path::{Path, PathBuf},
    process::{ExitStatus, Stdio},
    time::Duration,
};
use tokio::{
    signal::unix::{SignalKind, signal},
    sync::mpsc,
};

/// How long the freshly linked binary may take to answer `--version`. The
/// first run of a new executable on macOS includes a security scan.
const VERIFY_TIMEOUT: Duration = Duration::from_secs(30);
const RETRY: Duration = Duration::from_secs(5);

pub(super) enum Failure {
    /// Nothing changed, so the chat can open on the running version.
    Unchanged(String),
    /// Ctrl-C before anything changed.
    Cancelled,
    /// The service or the launcher may have changed. Stop and report.
    Stopped(String),
}

/// Ctrl-C while Cargo runs in the foreground reaches Cargo and Quip
/// together. Quip keeps running, waits for Cargo, and reports.
pub(super) struct Interrupts(mpsc::UnboundedReceiver<()>);

impl Interrupts {
    fn watch() -> io::Result<Self> {
        let mut signal = signal(SignalKind::interrupt())?;
        let (sender, receiver) = mpsc::unbounded_channel();
        tokio::spawn(
            async move { while signal.recv().await.is_some() && sender.send(()).is_ok() {} },
        );
        Ok(Self(receiver))
    }

    async fn recv(&mut self) {
        if self.0.recv().await.is_none() {
            std::future::pending::<()>().await;
        }
    }

    /// Whether Ctrl-C was pressed since the last check.
    fn take_pending(&mut self) -> bool {
        let mut pending = false;
        while self.0.try_recv().is_ok() {
            pending = true;
        }
        pending
    }
}

/// `cargo install` for `version` into `root`, building in `target`.
fn arguments(cargo: &CargoInstall, version: &Version, root: &Path, target: &Path) -> Vec<OsString> {
    let mut arguments: Vec<OsString> = vec![
        "install".into(),
        "--locked".into(),
        "--root".into(),
        root.into(),
        "--target-dir".into(),
        target.into(),
    ];
    arguments.extend(cargo.flags().into_iter().map(OsString::from));
    // `version` is a parsed SemVer value, so the index cannot add an argument.
    arguments.push(format!("{PACKAGE}@{version}").into());
    arguments
}

/// A Cargo home of its own: an install made with a `CARGO_HOME` this shell
/// does not set keeps that home's configuration and registry cache.
fn cargo_home(root: &Path) -> bool {
    ["config.toml", "config"]
        .iter()
        .any(|name| root.join(name).is_file())
        || root.join("registry").is_dir()
}

enum Step {
    Missing,
    Exited(ExitStatus),
    Interrupted,
    Failed(String),
}

impl Step {
    fn describe(&self) -> String {
        match self {
            Self::Missing => "cargo was not found on PATH".into(),
            Self::Exited(status) => match status.code() {
                Some(code) => format!("cargo install exited with status {code}"),
                None => format!("cargo install stopped ({status})"),
            },
            Self::Interrupted => "cargo install was interrupted".into(),
            Self::Failed(error) => format!("could not run cargo: {error}"),
        }
    }
}

pub(super) struct Update<'a> {
    pub(super) paths: &'a RuntimePaths,
    pub(super) store: &'a Store,
    pub(super) install: &'a Install,
    pub(super) current: &'a Version,
    pub(super) version: &'a Version,
    /// `quip update` keeps stdout for its JSON result.
    pub(super) cargo_stdout_to_stderr: bool,
}

impl Update<'_> {
    /// Both passes share one environment, so the second reuses every
    /// artifact of the first.
    fn command(&self, root: &Path, build: &Path) -> io::Result<tokio::process::Command> {
        let mut command = tokio::process::Command::new("cargo");
        // The state directory has no rust-toolchain.toml to choose a compiler.
        command
            .current_dir(&self.paths.state)
            .args(arguments(
                &self.install.cargo,
                self.version,
                root,
                &build.join("target"),
            ))
            .stdin(Stdio::null());
        if self.cargo_stdout_to_stderr {
            command.stdout(io::stderr().as_fd().try_clone_to_owned()?);
        }
        // Cargo warns when the temporary root's bin directory is not on PATH.
        let path = env::var_os("PATH").unwrap_or_default();
        let path =
            env::join_paths(std::iter::once(build.join("root/bin")).chain(env::split_paths(&path)))
                .map_err(io::Error::other)?;
        command.env("PATH", path);
        if env::var_os("CARGO_HOME").is_none() && cargo_home(&self.install.root) {
            command.env("CARGO_HOME", &self.install.root);
        }
        Ok(command)
    }

    /// Cargo stays in the terminal's foreground process group, so its
    /// progress shows and Ctrl-C stops it.
    async fn cargo(
        &self,
        root: &Path,
        build: &Path,
        interrupts: &mut Interrupts,
    ) -> Result<(), Step> {
        let mut child = self
            .command(root, build)
            .and_then(|mut command| command.spawn())
            .map_err(|error| match error.kind() {
                io::ErrorKind::NotFound => Step::Missing,
                _ => Step::Failed(error.to_string()),
            })?;
        let finished = tokio::select! {
            status = child.wait() => Some(status),
            () = interrupts.recv() => None,
        };
        match finished {
            Some(Ok(status)) if status.success() => Ok(()),
            Some(Ok(status)) => Err(Step::Exited(status)),
            Some(Err(error)) => Err(Step::Failed(error.to_string())),
            None => {
                // A signal sent to Quip alone must stop Cargo too.
                if let Some(pid) = child
                    .id()
                    .and_then(|id| rustix::process::Pid::from_raw(id as i32))
                {
                    let _ = rustix::process::kill_process(pid, rustix::process::Signal::INT);
                }
                let _ = child.wait().await;
                Err(Step::Interrupted)
            }
        }
    }

    /// The tracker under `root` must record this release from crates.io.
    fn recorded(&self, root: &Path) -> Result<(), String> {
        match cargo_install::quip_owner(root) {
            Ok(Some(tracked))
                if tracked.name == PACKAGE
                    && Origin::of(&tracked.source) == Origin::CratesIo
                    && Version::parse(&tracked.version).ok().as_ref() == Some(self.version) =>
            {
                Ok(())
            }
            Ok(Some(tracked)) => Err(format!(
                "Cargo recorded {} {} ({}) instead of {PACKAGE} {}",
                tracked.name, tracked.version, tracked.source, self.version
            )),
            Ok(None) => Err(format!("Cargo did not record {PACKAGE} {}", self.version)),
            Err(error) => Err(format!("could not read Cargo's install record: {error}")),
        }
    }

    fn unchanged(&self, reason: impl std::fmt::Display) -> Failure {
        Failure::Unchanged(format!(
            "Update failed: {reason}. Quip {} is unchanged.",
            self.current
        ))
    }

    /// Build, verify, switch the service, then install over the launcher.
    /// Returns the service status when a user service was switched.
    pub(super) async fn run(
        &self,
        interrupts: &mut Interrupts,
    ) -> Result<Option<ServiceStatus>, Failure> {
        let build = self
            .store
            .directory()
            .and_then(|directory| {
                tempfile::Builder::new()
                    .prefix("build-")
                    .tempdir_in(directory)
            })
            .map_err(|error| {
                self.unchanged(format_args!("could not create a build directory ({error})"))
            })?;
        let root = build.path().join("root");
        if interrupts.take_pending() {
            return Err(Failure::Cancelled);
        }
        match self.cargo(&root, build.path(), interrupts).await {
            Ok(()) => {}
            Err(Step::Interrupted) => return Err(Failure::Cancelled),
            Err(step) => return Err(self.unchanged(step.describe())),
        }
        self.recorded(&root)
            .map_err(|reason| self.unchanged(reason))?;
        let candidate = root.join("bin/quip");
        verify(&candidate, self.version, &self.paths.state)
            .await
            .map_err(|reason| {
                self.unchanged(format_args!(
                    "Quip {} did not start ({reason})",
                    self.version
                ))
            })?;
        let status = if self.paths.config.join("service/owner.json").is_file() {
            Some(self.hand_over(&candidate, interrupts).await?)
        } else {
            None
        };
        let finish = |reason: String| {
            let failed = match status {
                Some(_) => format!(
                    "The Quip daemon now runs {}, but installing the quip command failed",
                    self.version
                ),
                None => format!(
                    "Installing Quip {} over the quip command failed",
                    self.version
                ),
            };
            Failure::Stopped(format!(
                "{failed}: {reason}. Run cargo install --locked {PACKAGE}@{} to finish.",
                self.version
            ))
        };
        // The service already switched; finish rather than cancel.
        interrupts.take_pending();
        if let Err(step) = self
            .cargo(&self.install.root, build.path(), interrupts)
            .await
        {
            return Err(finish(step.describe()));
        }
        self.recorded(&self.install.root).map_err(finish)?;
        Ok(status)
    }

    /// Switch the user service to `candidate`, waiting while turns are
    /// active. The manager is built from the candidate, never from this
    /// process's executable: once Cargo replaces the launcher, Linux reports
    /// that path as deleted.
    async fn hand_over(
        &self,
        candidate: &Path,
        interrupts: &mut Interrupts,
    ) -> Result<ServiceStatus, Failure> {
        let home = env::var_os("HOME")
            .map(PathBuf::from)
            .ok_or_else(|| self.unchanged("HOME is unset, so the user service cannot be found"))?;
        let manager = update_cli::manager(self.paths, &home, candidate.to_owned())
            .map_err(|error| self.unchanged(error))?;
        let mut announced = false;
        let status = activate(
            || manager.update(),
            interrupts,
            RETRY,
            || {
                if !std::mem::replace(&mut announced, true) {
                    eprintln!(
                        "Waiting for active turns to finish before restarting the Quip daemon.\nPress Ctrl-C to cancel the update."
                    );
                }
            },
        )
        .await
        .map_err(|outcome| match outcome {
            Activation::Cancelled => Failure::Cancelled,
            Activation::Failed(error) => Failure::Stopped(format!(
                "Update failed: the Quip daemon could not switch to {}: {error}",
                self.version
            )),
        })?;
        let digest = source_update::sha256(candidate).ok();
        let generation = status
            .executable
            .as_deref()
            .and_then(Path::parent)
            .and_then(Path::file_name)
            .and_then(|name| name.to_str());
        if status.pending.is_some() || generation.is_none() || generation != digest.as_deref() {
            return Err(Failure::Stopped(format!(
                "Update failed: the Quip service did not activate {}. Run quip daemon status to check it.",
                self.version
            )));
        }
        Ok(status)
    }
}

pub(super) enum Activation {
    Cancelled,
    Failed(String),
}

/// Retry a busy service update until it succeeds, fails, or Ctrl-C.
pub(super) async fn activate<Fut>(
    mut update: impl FnMut() -> Fut,
    interrupts: &mut Interrupts,
    retry: Duration,
    mut waiting: impl FnMut(),
) -> Result<ServiceStatus, Activation>
where
    Fut: Future<Output = ServiceResult<ServiceStatus>>,
{
    loop {
        match update().await {
            Ok(status) => return Ok(status),
            Err(error) if update_cli::busy(&error) => {
                waiting();
                tokio::select! {
                    () = tokio::time::sleep(retry) => {}
                    () = interrupts.recv() => return Err(Activation::Cancelled),
                }
            }
            Err(error) => return Err(Activation::Failed(error.to_string())),
        }
    }
}

/// The new binary must start and report the release it was built from.
async fn verify(candidate: &Path, version: &Version, directory: &Path) -> Result<(), String> {
    let mut command = tokio::process::Command::new(candidate);
    command.current_dir(directory).arg("--version");
    let output = source_update::run(command, "quip --version", Some(VERIFY_TIMEOUT))
        .await
        .map_err(|error| error.to_string())?;
    let expected = format!("quip {version}\n");
    if output == expected.as_bytes() {
        Ok(())
    } else {
        let reported: String = String::from_utf8_lossy(&output)
            .chars()
            .filter(|c| !c.is_control())
            .take(80)
            .collect();
        Err(format!("it reported {reported:?}"))
    }
}

/// Replace this process with the installed launcher, keeping its arguments.
/// Returns only on failure, with the exit status to use.
fn exec(launcher: &Path, from: &Version) -> i32 {
    let mut arguments = env::args_os();
    let name = arguments.next().unwrap_or_else(|| "quip".into());
    let error = std::process::Command::new(launcher)
        .arg0(name)
        .args(arguments)
        .env(UPDATED_FROM, from.to_string())
        .exec();
    eprintln!("Quip could not restart itself: {error}. Run quip again.");
    1
}

/// After a failure that changed nothing: Enter opens the chat on the
/// running version, Ctrl-C quits.
async fn pause(message: &str) -> Option<i32> {
    eprintln!("{message}");
    match quip_tui::update_prompt::pause().await {
        Ok(false) => Some(130),
        Ok(true) | Err(_) => None,
    }
}

/// **Update now**. `None` opens the chat on the running version.
pub(super) async fn interactive(
    paths: &RuntimePaths,
    store: &Store,
    install: &Install,
    current: &Version,
    version: &Version,
) -> Option<i32> {
    let mut interrupts = match Interrupts::watch() {
        Ok(interrupts) => interrupts,
        Err(error) => {
            return pause(&format!(
                "Update failed: {error}. Quip {current} is unchanged."
            ))
            .await;
        }
    };
    let _installing = match store.try_install_lock() {
        Ok(Some(lock)) => lock,
        Ok(None) => {
            eprintln!("Another Quip is installing an update. Opening the chat on Quip {current}.");
            return None;
        }
        Err(error) => {
            return pause(&format!(
                "Update failed: {error}. Quip {current} is unchanged."
            ))
            .await;
        }
    };
    // Another terminal may have finished first.
    if let Ok(Some(tracked)) = cargo_install::quip_owner(&install.root)
        && Version::parse(&tracked.version).ok().as_ref() != Some(current)
    {
        eprintln!(
            "Quip {} was installed from another terminal.",
            tracked.version
        );
        return Some(exec(&install.launcher, current));
    }
    // The cached release may have been yanked since the last check. A
    // failed request leaves the question to Cargo.
    let etag = store.load().etag;
    if let Ok(answer) = index::fetch(&index::CRATES_IO, etag.as_deref()).await {
        let now = quip_runtime::now_ms();
        if let Ok(cache) = store.update(|cache| cache.record(Ok(answer), now))
            && !cache.lists(version)
        {
            return pause(&format!(
                "Quip {version} is no longer available on crates.io. Quip {current} is unchanged."
            ))
            .await;
        }
    }
    let update = Update {
        paths,
        store,
        install,
        current,
        version,
        cargo_stdout_to_stderr: false,
    };
    match update.run(&mut interrupts).await {
        Ok(status) => {
            if status.is_none() {
                eprintln!("Quip {version} is installed. Restart your Quip daemon to use it.");
            } else {
                eprintln!("Quip {version} is ready.");
            }
            Some(exec(&install.launcher, current))
        }
        Err(Failure::Unchanged(message)) => pause(&message).await,
        Err(Failure::Cancelled) => {
            eprintln!("Update cancelled. Quip {current} is unchanged.");
            Some(130)
        }
        Err(Failure::Stopped(message)) => {
            eprintln!("{message}");
            Some(1)
        }
    }
}

/// `quip update`: check now, ignore a skipped version, and install the
/// newest release. Progress goes to stderr and the result to stdout as JSON.
pub(super) async fn command(
    paths: &RuntimePaths,
    store: &Store,
    install: &Install,
    current: &Version,
) -> Result<(), Box<dyn std::error::Error>> {
    let _installing = store
        .try_install_lock()?
        .ok_or("another Quip is installing an update")?;
    let etag = store.load().etag;
    let answer = index::fetch(&index::CRATES_IO, etag.as_deref()).await;
    let failure = answer.as_ref().err().cloned();
    let now = quip_runtime::now_ms();
    let cache = store.update(|cache| cache.record(answer, now))?;
    if let Some(error) = failure {
        return Err(format!("could not check crates.io for a newer Quip: {error}").into());
    }
    let Some(version) = index::select(&cache.releases, current, cache.rustc.as_deref()) else {
        println!("{{\"state\":\"up_to_date\"}}");
        return Ok(());
    };
    eprintln!("Updating Quip {current} -> {version}");
    let update = Update {
        paths,
        store,
        install,
        current,
        version: &version,
        cargo_stdout_to_stderr: true,
    };
    match update.run(&mut Interrupts::watch()?).await {
        Ok(Some(status)) => println!("{}", serde_json::to_string_pretty(&status)?),
        Ok(None) => println!(
            "{}",
            serde_json::json!({"state": "installed", "version": version.to_string()})
        ),
        Err(Failure::Cancelled) => {
            return Err(format!("update cancelled; Quip {current} is unchanged").into());
        }
        Err(Failure::Unchanged(message) | Failure::Stopped(message)) => return Err(message.into()),
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use quip_runtime::service::{ManagerState, ServiceError, ServicePlatform};
    use std::cell::Cell;

    fn status() -> ServiceStatus {
        ServiceStatus {
            service_id: "fixture".into(),
            platform: ServicePlatform::Launchd,
            registration: "/fixture.plist".into(),
            installed: true,
            executable: Some("/config/service/bin/digest/quip".into()),
            previous_executable: None,
            enabled: true,
            inhibited: false,
            manager_state: ManagerState::Running,
            generation: 2,
            pending: None,
            daemon: None,
        }
    }

    #[test]
    fn installs_the_exact_release_with_the_recorded_flags() {
        let cargo: CargoInstall = serde_json::from_value(serde_json::json!({
            "bins": ["quip"],
            "features": ["extra"],
            "no_default_features": true,
            "profile": "release",
            "target": "aarch64-apple-darwin",
            "version_req": "=0.1.0",
        }))
        .unwrap();
        let version = Version::parse("0.1.2").unwrap();
        assert_eq!(
            arguments(
                &cargo,
                &version,
                Path::new("/r/root"),
                Path::new("/r/target")
            ),
            [
                "install",
                "--locked",
                "--root",
                "/r/root",
                "--target-dir",
                "/r/target",
                "--profile",
                "release",
                "--target",
                "aarch64-apple-darwin",
                "--no-default-features",
                "--features",
                "extra",
                "quip-cli@0.1.2",
            ]
        );
        let plain: CargoInstall =
            serde_json::from_value(serde_json::json!({ "bins": ["quip"] })).unwrap();
        let pre = Version::parse("1.0.0-beta.2").unwrap();
        assert_eq!(
            arguments(&plain, &pre, Path::new("/a"), Path::new("/b"))
                .last()
                .unwrap(),
            "quip-cli@1.0.0-beta.2"
        );
    }

    #[test]
    fn uses_a_cargo_home_root_only_when_it_has_cargo_files() {
        let temp = tempfile::tempdir().unwrap();
        assert!(!cargo_home(temp.path()));
        std::fs::create_dir(temp.path().join("bin")).unwrap();
        assert!(!cargo_home(temp.path()));
        std::fs::write(temp.path().join("config.toml"), "").unwrap();
        assert!(cargo_home(temp.path()));
        let registry = tempfile::tempdir().unwrap();
        std::fs::create_dir(registry.path().join("registry")).unwrap();
        assert!(cargo_home(registry.path()));
    }

    fn interrupts() -> (mpsc::UnboundedSender<()>, Interrupts) {
        let (sender, receiver) = mpsc::unbounded_channel();
        (sender, Interrupts(receiver))
    }

    #[tokio::test]
    async fn waits_while_the_daemon_is_busy_then_activates() {
        let (_sender, mut interrupts) = interrupts();
        let attempts = Cell::new(0);
        let waits = Cell::new(0);
        let result = activate(
            || {
                attempts.set(attempts.get() + 1);
                let busy = attempts.get() < 3;
                async move {
                    if busy {
                        Err(ServiceError::Busy("active turn".into()))
                    } else {
                        Ok(status())
                    }
                }
            },
            &mut interrupts,
            Duration::from_millis(1),
            || waits.set(waits.get() + 1),
        )
        .await;
        assert!(result.is_ok());
        assert_eq!((attempts.get(), waits.get()), (3, 2));
    }

    #[tokio::test]
    async fn ctrl_c_while_waiting_cancels_and_other_errors_stop() {
        let (sender, mut interrupts) = interrupts();
        sender.send(()).unwrap();
        let result = activate(
            || async { Err(ServiceError::Busy("active turn".into())) },
            &mut interrupts,
            Duration::from_secs(60),
            || {},
        )
        .await;
        assert!(matches!(result, Err(Activation::Cancelled)));
        let result = activate(
            || async { Err(ServiceError::Lifecycle("not ready".into())) },
            &mut interrupts,
            Duration::from_secs(60),
            || {},
        )
        .await;
        assert!(matches!(result, Err(Activation::Failed(error)) if error.contains("not ready")));
    }

    /// Cargo renames the new launcher over the running one before the
    /// service switches. The manager comes from the candidate, so the
    /// renamed (on Linux, deleted) executable is never needed.
    #[test]
    fn builds_the_service_manager_after_the_launcher_was_renamed_over() {
        use std::os::unix::fs::PermissionsExt;
        let temp = tempfile::tempdir().unwrap();
        let home = temp.path().canonicalize().unwrap();
        let paths = RuntimePaths::new(home.join("state"), home.join("config")).unwrap();
        let bin = home.join("cargo/bin");
        std::fs::create_dir_all(&bin).unwrap();
        let launcher = bin.join("quip");
        let candidate = home.join("build/root/bin/quip");
        std::fs::create_dir_all(candidate.parent().unwrap()).unwrap();
        for path in [&launcher, &candidate] {
            std::fs::write(path, b"#!/bin/sh\n").unwrap();
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        let running = launcher.canonicalize().unwrap();
        let replacement = bin.join(".quip-replacement");
        std::fs::copy(&candidate, &replacement).unwrap();
        std::fs::rename(&replacement, &launcher).unwrap();
        std::fs::remove_file(&launcher).unwrap();
        assert!(update_cli::manager(&paths, &home, running).is_err());
        assert!(update_cli::manager(&paths, &home, candidate).is_ok());
    }
}
