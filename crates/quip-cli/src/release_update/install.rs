//! **Update now** and `quip update` for a crates.io install. Cargo builds the
//! release into a temporary root first, so a failed or cancelled build
//! leaves the installed command and the daemon as they were. After the new
//! binary starts, the user service switches to it, and only then does Cargo
//! install the same build over the launcher, offline, which records it in
//! the tracker and takes seconds because the artifacts are already built.
//! The service follows only when it runs this install's build; one that
//! another install owns is left alone.

use super::{
    Install,
    cache::{InstallLock, Store},
    fetch_detached, index,
};
use crate::update_cli::{
    activity::Phase,
    progress::{Progress, Session},
    timing::{self, BuildKind},
};
use crate::{
    cargo_install::{self, CargoInstall, PACKAGE},
    source_update, update_cli,
};
use quip_runtime::{
    RuntimePaths,
    service::{ServiceManager, ServiceResult, ServiceStatus},
};
use rustix::process::Signal;
use semver::Version;
use std::{
    env,
    ffi::OsString,
    io,
    os::{
        fd::OwnedFd,
        unix::process::{CommandExt, ExitStatusExt},
    },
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
/// The hidden `quip` argument that marks a process **Update now** started,
/// which then does not offer an update. Every release must accept it,
/// because the release before it passes it.
const UPDATED_FROM: &str = "--updated-from";

pub(super) enum Failure {
    /// Nothing changed, so the chat can open on the running version.
    Unchanged(String),
    /// A command in the active chat would wait for itself to finish.
    SelfWait,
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

/// The two `cargo install` runs.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Pass {
    /// Build the release into a temporary root.
    Build,
    /// Install the same build over the launcher. It runs after the service
    /// switched, so it stays offline: the build filled the registry cache
    /// with everything it needs, and a network error cannot stop it.
    Install,
}

/// `cargo install` for `version` into `root`, building in `target`.
fn arguments(
    cargo: &CargoInstall,
    version: &Version,
    pass: Pass,
    root: &Path,
    target: &Path,
) -> Vec<OsString> {
    let mut arguments: Vec<OsString> = vec!["install".into(), "--locked".into()];
    if pass == Pass::Install {
        arguments.push("--offline".into());
    }
    arguments.extend([
        "--root".into(),
        root.into(),
        "--target-dir".into(),
        target.into(),
    ]);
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
    /// How a Cargo that failed with `status` ended. A terminal's Ctrl-C
    /// reaches Cargo and Quip together, and Cargo's exit can be seen before
    /// Quip's own signal, which may then be `pending`.
    fn failed(status: ExitStatus, pending: bool) -> Self {
        if pending || status.signal() == Some(Signal::INT.as_raw()) {
            Self::Interrupted
        } else {
            Self::Exited(status)
        }
    }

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

/// What **Update now** and `quip update` work on.
pub(super) struct Request<'a> {
    pub(super) paths: &'a RuntimePaths,
    pub(super) store: &'a Store,
    pub(super) install: &'a Install,
    pub(super) current: &'a Version,
    pub(super) endpoint: index::Endpoint,
}

/// What a request finds before it builds anything.
pub(super) enum Prepared {
    /// Another Quip holds the install lock.
    Busy,
    /// The tracker records this version now: an update from another
    /// terminal finished first.
    Replaced(String),
    /// **Update now**: the offered release is no longer listed, because it
    /// was yanked or the crate was removed. `quip update`: nothing newer.
    Unavailable,
    /// Build this release, holding the install lock.
    Build(InstallLock, Version),
}

impl Request<'_> {
    /// Take the install lock, then ask the index again and record the
    /// answer. **Update now** passes the release it offered, and a failed
    /// request leaves the question to Cargo. `quip update` passes `None`,
    /// needs an answer, and gets the newest release, whatever was skipped.
    pub(super) async fn prepare(&self, offered: Option<&Version>) -> Result<Prepared, String> {
        let Some(installing) = self
            .store
            .try_install_lock()
            .map_err(|error| error.to_string())?
        else {
            return Ok(Prepared::Busy);
        };
        if let Ok(Some(tracked)) = cargo_install::quip_owner(&self.install.root)
            && !tracked.is_crates_io_release(self.current)
        {
            return Ok(Prepared::Replaced(tracked.version));
        }
        let etag = self.store.load().etag;
        let answer = fetch_detached(self.endpoint.clone(), etag).await;
        let failure = answer.as_ref().err().cloned();
        let now = quip_runtime::now_ms();
        let cache = self
            .store
            .update(|cache| cache.record(answer, now))
            .map_err(|error| error.to_string())?;
        let version = match (offered, failure) {
            (Some(offered), Some(_)) => Some(offered.clone()),
            (Some(offered), None) => cache.lists(offered).then(|| offered.clone()),
            (None, Some(error)) => {
                return Err(format!(
                    "could not check crates.io for a newer Quip: {error}"
                ));
            }
            (None, None) => index::select(&cache.releases, self.current, cache.rustc.as_deref()),
        };
        Ok(version.map_or(Prepared::Unavailable, |version| {
            Prepared::Build(installing, version)
        }))
    }
}

/// The user service as found before the build.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Found {
    /// No owned user service: a foreground daemon, or no `quip setup` yet.
    Absent,
    /// It runs this install's build, so it follows the update.
    Ours,
    /// It runs another build, such as a Git install's, so it is left alone.
    Other,
}

impl Found {
    // Release updates always wait when switching the service, even
    // without --wait. Updating only the launcher does not need an idle turn.
    fn check_wait(self, from_own_chat: bool) -> Result<(), Failure> {
        if self == Self::Ours && from_own_chat {
            return Err(Failure::SelfWait);
        }
        Ok(())
    }
}

/// What an update did with the user service.
#[derive(Debug)]
pub(super) enum Service {
    Switched(Box<ServiceStatus>),
    Absent,
    Other,
}

/// The digest in a service generation's path, `.../service/bin/<digest>/quip`.
fn generation(executable: &Path) -> Option<&str> {
    executable.parent()?.file_name()?.to_str()
}

/// Whether the service's current or previous generation is the build whose
/// SHA-256 is `digest`. A crates.io install's launcher and its generation
/// hold the same bytes after `quip setup` and after each update, whose two
/// Cargo passes copy one build. The previous generation counts so that a
/// retry after a failed install over the launcher finishes the update.
fn runs(status: &ServiceStatus, digest: &str) -> bool {
    [&status.executable, &status.previous_executable]
        .into_iter()
        .flatten()
        .any(|executable| generation(executable) == Some(digest))
}

struct Update<'a> {
    request: &'a Request<'a>,
    version: &'a Version,
    installing: &'a InstallLock,
    progress: &'a Progress,
}

impl Update<'_> {
    /// Both passes share one environment, so the second reuses every
    /// artifact of the first.
    fn command(
        &self,
        pass: Pass,
        root: &Path,
        build: &Path,
    ) -> io::Result<tokio::process::Command> {
        let mut command = tokio::process::Command::new("cargo");
        // The state directory has no rust-toolchain.toml to choose a compiler.
        command
            .current_dir(&self.request.paths.state)
            .args(arguments(
                &self.request.install.cargo,
                self.version,
                pass,
                root,
                &build.join("target"),
            ))
            .stdin(Stdio::null());
        // Cargo warns when the temporary root's bin directory is not on PATH.
        let path = env::var_os("PATH").unwrap_or_default();
        let path =
            env::join_paths(std::iter::once(build.join("root/bin")).chain(env::split_paths(&path)))
                .map_err(io::Error::other)?;
        command.env("PATH", path);
        if env::var_os("CARGO_HOME").is_none() && cargo_home(&self.request.install.root) {
            command.env("CARGO_HOME", &self.request.install.root);
        }
        Ok(command)
    }

    /// Cargo stays in the terminal's foreground process group, so its
    /// progress shows and Ctrl-C stops it.
    async fn cargo(
        &self,
        pass: Pass,
        root: &Path,
        build: &Path,
        interrupts: &mut Interrupts,
    ) -> Result<(), Step> {
        // Send both Cargo channels to the same pipe to preserve order.
        // The command reserves stdout for the final JSON document.
        let (mut child, mut output) = self
            .command(pass, root, build)
            .and_then(|mut command| {
                let (reader, writer) = io::pipe()?;
                let reader = tokio::process::ChildStdout::from_std(
                    std::process::ChildStdout::from(OwnedFd::from(reader)),
                )?;
                let child = command.stdout(writer.try_clone()?).stderr(writer).spawn()?;
                Ok((child, reader))
            })
            .map_err(|error| match error.kind() {
                io::ErrorKind::NotFound => Step::Missing,
                _ => Step::Failed(error.to_string()),
            })?;
        let relay = async {
            use tokio::io::AsyncReadExt;
            let mut bytes = [0u8; 8192];
            while let Ok(n @ 1..) = output.read(&mut bytes).await {
                self.progress.write(&bytes[..n]);
            }
        };
        tokio::pin!(relay);
        let mut eof = false;
        let mut interrupted = false;
        let finished = loop {
            tokio::select! {
                status = child.wait() => break status,
                () = interrupts.recv(), if !interrupted => {
                    // A signal sent to Quip alone must stop Cargo too. Keep
                    // draining its pipe while it handles the interruption.
                    interrupted = true;
                    if let Some(pid) = child
                        .id()
                        .and_then(|id| rustix::process::Pid::from_raw(id as i32))
                    {
                        let _ = rustix::process::kill_process(pid, Signal::INT);
                    }
                }
                () = &mut relay, if !eof => eof = true,
            }
        };
        if !eof {
            // A build helper may retain the pipe after Cargo exits.
            let _ = tokio::time::timeout(Duration::from_secs(1), &mut relay).await;
        }
        if interrupted {
            return Err(Step::Interrupted);
        }
        match finished {
            Ok(status) if status.success() => Ok(()),
            Ok(status) => Err(Step::failed(status, interrupts.take_pending())),
            Err(error) => Err(Step::Failed(error.to_string())),
        }
    }

    /// The tracker under `root` must record this release from crates.io.
    fn recorded(&self, root: &Path) -> Result<(), String> {
        match cargo_install::quip_owner(root) {
            Ok(Some(tracked)) if tracked.is_crates_io_release(self.version) => Ok(()),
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
            self.request.current
        ))
    }

    fn manager(&self, executable: PathBuf) -> Result<ServiceManager, Failure> {
        let home = env::var_os("HOME")
            .map(PathBuf::from)
            .ok_or_else(|| self.unchanged("HOME is unset, so the user service cannot be found"))?;
        update_cli::manager(self.request.paths, &home, executable)
            .map_err(|error| self.unchanged(error))
    }

    /// Whether the user service runs this install's build, read before the
    /// build so that a service another install owns is never moved.
    async fn find_service(&self) -> Result<Found, Failure> {
        let paths = self.request.paths;
        if !paths.config.join("service/owner.json").is_file() {
            return Ok(Found::Absent);
        }
        let launcher = &self.request.install.launcher;
        let status = self
            .manager(launcher.clone())?
            .status()
            .await
            .map_err(|error| {
                let error = update_cli::explain_service_startup(paths, error);
                self.unchanged(format_args!("could not read the Quip service ({error})"))
            })?;
        let digest = source_update::sha256(launcher).map_err(|error| {
            self.unchanged(format_args!("could not read the quip command ({error})"))
        })?;
        Ok(if runs(&status, &digest) {
            Found::Ours
        } else {
            Found::Other
        })
    }

    /// Build, verify, switch the service, then install over the launcher.
    async fn run(&self, interrupts: &mut Interrupts) -> Result<Service, Failure> {
        if interrupts.take_pending() {
            return Err(Failure::Cancelled);
        }
        let found = tokio::select! {
            biased;
            () = interrupts.recv() => return Err(Failure::Cancelled),
            found = self.find_service() => found?,
        };
        found.check_wait(update_cli::from_own_chat(self.request.paths))?;
        let build = self
            .request
            .store
            .build_directory(self.installing)
            .map_err(|error| {
                self.unchanged(format_args!("could not create a build directory ({error})"))
            })?;
        let root = build.path().join("root");
        if interrupts.take_pending() {
            return Err(Failure::Cancelled);
        }
        let elapsed = match self
            .progress
            .build(
                self.request.paths,
                BuildKind::Release,
                self.cargo(Pass::Build, &root, build.path(), interrupts),
            )
            .await
        {
            Ok(((), elapsed)) => elapsed,
            Err(Step::Interrupted) => return Err(Failure::Cancelled),
            Err(step) => return Err(self.unchanged(step.describe())),
        };
        self.recorded(&root)
            .map_err(|reason| self.unchanged(reason))?;
        let candidate = root.join("bin/quip");
        // The check runs in its own process group, so only Quip sees Ctrl-C.
        tokio::select! {
            verified = verify(&candidate, self.version, &self.request.paths.state) => {
                verified.map_err(|reason| {
                    self.unchanged(format_args!("Quip {} did not start ({reason})", self.version))
                })?;
            }
            () = interrupts.recv() => return Err(Failure::Cancelled),
        }
        if interrupts.take_pending() {
            return Err(Failure::Cancelled);
        }
        timing::remember(self.request.paths, BuildKind::Release, elapsed);
        let service = match found {
            Found::Ours => {
                Service::Switched(Box::new(self.hand_over(&candidate, interrupts).await?))
            }
            Found::Absent => Service::Absent,
            Found::Other => Service::Other,
        };
        let finish = |reason: String| {
            let failed = match service {
                Service::Switched(_) => format!(
                    "The Quip daemon now runs {}, but installing the quip command failed",
                    self.version
                ),
                Service::Absent | Service::Other => format!(
                    "Installing Quip {} over the quip command failed",
                    self.version
                ),
            };
            Failure::Stopped(format!(
                "{failed}: {reason}. Run cargo install --locked {PACKAGE}@{} to finish.",
                self.version
            ))
        };
        // Ctrl-C while the service switched does not cancel: the install
        // over the launcher finishes the update.
        interrupts.take_pending();
        if let Err(step) = self
            .progress
            .during(
                Phase::Installing,
                self.cargo(
                    Pass::Install,
                    &self.request.install.root,
                    build.path(),
                    interrupts,
                ),
            )
            .await
        {
            return Err(finish(step.describe()));
        }
        self.recorded(&self.request.install.root).map_err(finish)?;
        Ok(service)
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
        let manager = self.manager(candidate.to_owned())?;
        let mut waiting = None;
        let status = activate(
            || manager.update(),
            interrupts,
            RETRY,
            || {
                if waiting.is_none() {
                    self.progress.write(
                        b"Waiting for active turns and background jobs to finish before restarting the Quip daemon.\n",
                    );
                    eprintln!("Press Ctrl-C to cancel the update.");
                    waiting = Some(self.progress.start(Phase::Waiting));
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
        drop(waiting);
        let digest = source_update::sha256(candidate).ok();
        let active = status.executable.as_deref().and_then(generation);
        if status.pending.is_some() || active.is_none() || active != digest.as_deref() {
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
    if reports_version(&output, version) {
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

/// Whether `quip --version` printed `version`: `quip <version>` alone, as
/// 0.1.0 does, or followed by a parenthesized build detail, as in
/// `quip 0.2.0 (7a1ba8403e19)` or `quip 0.2.0 (unknown)` for a build from
/// crates.io. The detail is a commit or a packager's name, so any text
/// without control characters is accepted.
fn reports_version(output: &[u8], version: &Version) -> bool {
    let Ok(output) = std::str::from_utf8(output) else {
        return false;
    };
    let Some(rest) = output
        .strip_prefix("quip ")
        .and_then(|rest| rest.strip_prefix(version.to_string().as_str()))
    else {
        return false;
    };
    rest == "\n"
        || rest
            .strip_prefix(" (")
            .and_then(|detail| detail.strip_suffix(")\n"))
            .is_some_and(|detail| !detail.is_empty() && !detail.chars().any(char::is_control))
}

/// Replace this process with the installed launcher, keeping its arguments.
/// `from`, the version that installed it, keeps the new process from
/// offering an update. Returns only on failure, with the exit status to use.
fn exec(launcher: &Path, from: Option<&Version>) -> i32 {
    let mut arguments = env::args_os();
    let mut command = std::process::Command::new(launcher);
    command.arg0(arguments.next().unwrap_or_else(|| "quip".into()));
    if let Some(from) = from {
        command.arg(UPDATED_FROM).arg(from.to_string());
    }
    let error = command.args(arguments).exec();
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

/// **Update now** for the release the prompt `offered`. `None` opens the
/// chat on the running version.
pub(super) async fn interactive(request: &Request<'_>, offered: &Version) -> Option<i32> {
    let current = request.current;
    let mut interrupts = match Interrupts::watch() {
        Ok(interrupts) => interrupts,
        Err(error) => {
            return pause(&format!(
                "Update failed: {error}. Quip {current} is unchanged."
            ))
            .await;
        }
    };
    let owner = match Session::start(request.paths, false).await {
        Ok(Session::Owner(owner)) => owner,
        Ok(_) => {
            eprintln!("Another Quip is installing an update. Opening the chat on Quip {current}.");
            return None;
        }
        Err(error) => return pause(&format!("Update failed: {error}")).await,
    };
    let (installing, version) = match owner
        .progress
        .during(Phase::Checking, request.prepare(Some(offered)))
        .await
    {
        Ok(Prepared::Build(installing, version)) => (installing, version),
        Ok(Prepared::Busy) => {
            owner
                .finish(Err("Another Quip is installing an update.".into()))
                .await;
            eprintln!("Another Quip is installing an update. Opening the chat on Quip {current}.");
            return None;
        }
        Ok(Prepared::Replaced(version)) => {
            owner.finish(Ok(r#"{"state":"up_to_date"}"#)).await;
            // That release decides for itself whether to offer another.
            eprintln!("Quip {version} was installed from another terminal.");
            return Some(exec(&request.install.launcher, None));
        }
        Ok(Prepared::Unavailable) => {
            owner
                .finish(Err(format!(
                    "Quip {offered} is no longer available on crates.io."
                )))
                .await;
            return pause(&format!(
                "Quip {offered} is no longer available on crates.io. Quip {current} is unchanged."
            ))
            .await;
        }
        Err(error) => {
            owner.finish(Err(error.clone())).await;
            return pause(&format!(
                "Update failed: {error}. Quip {current} is unchanged."
            ))
            .await;
        }
    };
    owner
        .progress
        .record(format!("Updating Quip {current} -> {version}\n").as_bytes());
    let update = Update {
        request,
        version: &version,
        installing: &installing,
        progress: &owner.progress,
    };
    let outcome = update
        .run(&mut interrupts)
        .await
        .map(|service| Done::Installed(version.clone(), service));
    // Release the install lock before followers see the result. A failed
    // prompt can wait indefinitely for its user to press Enter.
    drop(installing);
    let report = match &outcome {
        Ok(done) => done.json().map_err(|error| error.to_string()),
        Err(Failure::Unchanged(message) | Failure::Stopped(message)) => Err(message.clone()),
        Err(Failure::SelfWait) => Err(update_cli::SELF_WAIT.to_owned()),
        Err(Failure::Cancelled) => Err(format!("Update cancelled. Quip {current} is unchanged.")),
    };
    owner.finish(report.as_deref().map_err(Clone::clone)).await;
    match outcome {
        Ok(Done::UpToDate) => None,
        Ok(Done::Installed(_, service)) => {
            match service {
                Service::Switched(_) => eprintln!("Quip {version} is ready."),
                Service::Absent => {
                    eprintln!("Quip {version} is installed. Restart your Quip daemon to use it.");
                }
                Service::Other => eprintln!(
                    "Quip {version} is installed. The Quip service runs a different Quip build, so it was not restarted."
                ),
            }
            Some(exec(&request.install.launcher, Some(current)))
        }
        Err(Failure::Unchanged(message)) => pause(&message).await,
        Err(Failure::SelfWait) => pause(update_cli::SELF_WAIT).await,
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

/// What `quip update` did.
#[derive(Debug)]
pub(super) enum Done {
    UpToDate,
    Installed(Version, Service),
}

impl Done {
    /// Whether the user service switched to the installed release.
    pub(super) fn switched(&self) -> bool {
        matches!(self, Self::Installed(_, Service::Switched(_)))
    }

    /// The result `quip update` prints: the service status when the service
    /// switched, as the Git updater prints it.
    pub(super) fn json(&self) -> serde_json::Result<String> {
        match self {
            Self::UpToDate => Ok(r#"{"state":"up_to_date"}"#.into()),
            Self::Installed(_, Service::Switched(status)) => serde_json::to_string_pretty(status),
            Self::Installed(version, Service::Absent) => Ok(serde_json::json!({
                "state": "installed",
                "version": version.to_string(),
            })
            .to_string()),
            Self::Installed(version, Service::Other) => Ok(serde_json::json!({
                "state": "installed",
                "version": version.to_string(),
                "service": "unchanged",
            })
            .to_string()),
        }
    }
}

/// `quip update`: check now, ignore a skipped version, and install the
/// newest release. Progress goes to stderr.
pub(super) async fn command(
    request: &Request<'_>,
    progress: &Progress,
) -> Result<Done, Box<dyn std::error::Error>> {
    let current = request.current;
    let (installing, version) = match progress
        .during(Phase::Checking, request.prepare(None))
        .await?
    {
        Prepared::Build(installing, version) => (installing, version),
        Prepared::Busy => return Err("another Quip is installing an update".into()),
        Prepared::Replaced(version) => {
            return Err(format!(
                "Quip {version} was installed from another terminal; run quip update again"
            )
            .into());
        }
        Prepared::Unavailable => return Ok(Done::UpToDate),
    };
    progress.write(format!("Updating Quip {current} -> {version}\n").as_bytes());
    let update = Update {
        request,
        version: &version,
        installing: &installing,
        progress,
    };
    match update.run(&mut Interrupts::watch()?).await {
        Ok(service) => Ok(Done::Installed(version, service)),
        Err(Failure::Cancelled) => {
            Err(format!("update cancelled; Quip {current} is unchanged").into())
        }
        Err(Failure::Unchanged(message) | Failure::Stopped(message)) => Err(message.into()),
        Err(Failure::SelfWait) => Err(update_cli::self_wait()),
    }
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
        let flags = [
            "--profile",
            "release",
            "--target",
            "aarch64-apple-darwin",
            "--no-default-features",
            "--features",
            "extra",
            "quip-cli@0.1.2",
        ];
        let root = Path::new("/r/root");
        let target = Path::new("/r/target");
        let build = arguments(&cargo, &version, Pass::Build, root, target);
        let expected = [
            "install",
            "--locked",
            "--root",
            "/r/root",
            "--target-dir",
            "/r/target",
        ];
        assert_eq!(build, [&expected[..], &flags[..]].concat());
        // The install over the launcher only copies the build, offline.
        let install = arguments(&cargo, &version, Pass::Install, root, target);
        assert_eq!(
            install,
            [
                &expected[..2],
                &["--offline"][..],
                &expected[2..],
                &flags[..]
            ]
            .concat()
        );
        let plain: CargoInstall =
            serde_json::from_value(serde_json::json!({ "bins": ["quip"] })).unwrap();
        let pre = Version::parse("1.0.0-beta.2").unwrap();
        assert_eq!(
            arguments(&plain, &pre, Pass::Build, Path::new("/a"), Path::new("/b"))
                .last()
                .unwrap(),
            "quip-cli@1.0.0-beta.2"
        );
    }

    #[test]
    fn a_release_can_update_only_the_launcher_from_its_own_chat() {
        assert!(matches!(
            Found::Ours.check_wait(true),
            Err(Failure::SelfWait)
        ));
        assert!(Found::Ours.check_wait(false).is_ok());
        assert!(Found::Other.check_wait(true).is_ok());
        assert!(Found::Absent.check_wait(true).is_ok());
    }

    #[test]
    fn the_service_follows_only_when_it_runs_the_launcher_build() {
        let ours = "a".repeat(64);
        let theirs = "b".repeat(64);
        let generation = |digest: &str| PathBuf::from(format!("/config/service/bin/{digest}/quip"));
        let mut status = status();
        status.executable = Some(generation(&ours));
        assert!(runs(&status, &ours));
        assert!(!runs(&status, &theirs));
        // A retry after a failed install over the launcher: the service
        // already runs the new build, and the launcher is the old one.
        status.executable = Some(generation(&theirs));
        status.previous_executable = Some(generation(&ours));
        assert!(runs(&status, &ours));
        status.previous_executable = None;
        assert!(!runs(&status, &ours));
        status.executable = None;
        assert!(!runs(&status, &ours));
        // A path that is not a generation names no digest.
        status.executable = Some(format!("/opt/{ours}").into());
        assert!(!runs(&status, &ours));
    }

    #[test]
    fn the_update_result_is_one_json_value() {
        let version = Version::parse("0.1.2").unwrap();
        let parse = |done: Done| -> serde_json::Value {
            serde_json::from_str(&done.json().unwrap()).unwrap()
        };
        assert_eq!(Done::UpToDate.json().unwrap(), r#"{"state":"up_to_date"}"#);
        assert_eq!(
            parse(Done::Installed(version.clone(), Service::Absent)),
            serde_json::json!({"state": "installed", "version": "0.1.2"})
        );
        assert_eq!(
            parse(Done::Installed(version.clone(), Service::Other)),
            serde_json::json!({"state": "installed", "version": "0.1.2", "service": "unchanged"})
        );
        let switched = parse(Done::Installed(
            version,
            Service::Switched(Box::new(status())),
        ));
        assert_eq!(switched["executable"], "/config/service/bin/digest/quip");
        assert_eq!(switched["manager_state"], "running");
    }

    #[test]
    fn a_cargo_stopped_by_ctrl_c_is_a_cancel() {
        let exited = |code: i32| ExitStatus::from_raw(code << 8);
        let killed = |signal: Signal| ExitStatus::from_raw(signal.as_raw());
        assert!(matches!(
            Step::failed(killed(Signal::INT), false),
            Step::Interrupted
        ));
        assert!(matches!(Step::failed(exited(101), true), Step::Interrupted));
        let Step::Exited(status) = Step::failed(exited(101), false) else {
            panic!("a failed build is not a cancel");
        };
        assert_eq!(
            Step::Exited(status).describe(),
            "cargo install exited with status 101"
        );
        assert!(matches!(
            Step::failed(killed(Signal::KILL), false),
            Step::Exited(_)
        ));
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

    /// The new binary may name its release alone, as 0.1.0 does, or with
    /// the build's commit, as later releases do; another release, extra
    /// lines or a malformed detail fail.
    #[test]
    fn the_new_binary_names_its_release_with_or_without_a_build_detail() {
        let version = Version::parse("0.2.0").unwrap();
        for accepted in [
            "quip 0.2.0\n",
            "quip 0.2.0 (unknown)\n",
            "quip 0.2.0 (7a1ba8403e19)\n",
            "quip 0.2.0 (distro build 3)\n",
        ] {
            assert!(
                reports_version(accepted.as_bytes(), &version),
                "{accepted:?}"
            );
        }
        for refused in [
            "quip 0.1.0\n",
            "quip 0.1.0 (unknown)\n",
            "quip 0.2.01 (unknown)\n",
            "quip 0.2.0-rc.1 (unknown)\n",
            "quip 0.2.0",
            "quip 0.2.0 (unknown)",
            "quip 0.2.0 ()\n",
            "quip 0.2.0 (unknown\n",
            "quip 0.2.0 unknown\n",
            "quip 0.2.0 (a\tb)\n",
            "quip 0.2.0 (unknown)\nextra\n",
            "quip 0.2.0\nquip 0.2.0\n",
            "qwen 0.2.0\n",
            "",
        ] {
            assert!(
                !reports_version(refused.as_bytes(), &version),
                "{refused:?}"
            );
        }
        assert!(!reports_version(b"quip 0.2.0 (\xff)\n", &version));
    }

    /// What this build's `quip --version` prints, which clap writes as the
    /// program name and `VERSION`, passes the check, with or without a Git
    /// checkout, so a later release keeps updating from this one.
    #[test]
    fn this_builds_version_line_passes_the_check() {
        let version = Version::parse(env!("CARGO_PKG_VERSION")).unwrap();
        let line = format!("quip {}\n", crate::VERSION.as_str());
        assert!(reports_version(line.as_bytes(), &version), "{line:?}");
        let registry = quip_runtime::BuildIdentity::from_parts(env!("CARGO_PKG_VERSION"), None);
        let line = format!("{registry}\n");
        assert_eq!(line, format!("quip {version} (unknown)\n"));
        assert!(reports_version(line.as_bytes(), &version), "{line:?}");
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
