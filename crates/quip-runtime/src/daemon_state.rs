//! What a client says, and how long it waits, while no daemon answers.
//!
//! A user service stops the daemon and starts another for an update, `quip
//! restart` or a settings activation. Between the two no daemon listens on
//! the socket: in December 2026 an automatic update left it missing for 17
//! seconds while the new daemon launched its engine, and a chat open at the
//! time printed `No such file or directory (os error 2)`. The service writes
//! what it is doing to records under the config directory before each step,
//! so a client reads them to tell an update, a restart and a start from a
//! daemon that nobody will start, and waits for the first three.
//!
//! The reads never write and only probe lock files nonblocking.
//! They read the records as JSON values rather than the service's own types,
//! which a client-only build does not have; the service's tests pin the
//! fields read here.

pub use crate::paths::VerificationWait;
use crate::{Client, RuntimeError, RuntimePaths};
use quip_types::rpc::DaemonActivity;
use serde_json::Value;
use std::{
    fmt,
    fs::File,
    io::{self, Read},
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

/// The largest service record read. `owner.json` holds two rendered service
/// registrations, and `update.json` a whole manifest beside its candidate.
const MAX_RECORD_BYTES: u64 = 4 * 1024 * 1024;
/// How long one connection attempt may take. A daemon accepts at once; a
/// socket that hangs belongs to a daemon that is stuck, which waiting does
/// not fix.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(2);
/// How many digits of a Git revision a client shows.
const REVISION_DIGITS: usize = 8;

/// What the user service's records say about the daemon of these
/// directories while it does not answer.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DaemonTransition {
    /// `quip update` is installing a new build, and the service restarts the
    /// daemon with it. `revision` is the build's Git revision, cut to eight
    /// digits, when a source update built it.
    Updating { revision: Option<String> },
    /// The operator installed a generation with startup inhibited. Only the
    /// matching activation decision can start it.
    AwaitingActivation,
    /// The service is stopping or starting the daemon, as `quip restart`, a
    /// settings activation or a rollback does.
    Restarting,
    /// The service is installed and enabled, so its manager starts the
    /// daemon: at login, or again after it exited with an error.
    Starting,
    /// The service is installed but stopped, as `quip stop` leaves it.
    /// Nothing starts the daemon until `quip start`. A restart passes
    /// through this state for a moment between its stop and its start.
    Stopped,
    /// No user service is installed, so only a foreground `quip daemon run`
    /// serves these directories.
    NoService,
}

impl DaemonTransition {
    /// How long a client waits for a daemon in this state before it calls
    /// the daemon unavailable. An update or restart stops the old daemon
    /// within 30 seconds, gives the new one 30 seconds to answer, and on a
    /// failure takes as long again to bring the old build back, so a client
    /// waits two and a half minutes for one. A start can take as long as a
    /// managed engine's launch. A stopped service gets a few seconds, the
    /// moment a restart spends between its stop and its start. A missing
    /// service or an update awaiting an operator has no automatic start.
    pub fn patience(&self) -> Duration {
        match self {
            Self::Updating { .. } | Self::Restarting => Duration::from_secs(150),
            Self::Starting => Duration::from_secs(90),
            Self::Stopped => Duration::from_secs(5),
            Self::AwaitingActivation | Self::NoService => Duration::ZERO,
        }
    }

    /// The state as a terminal's progress row names it, without the
    /// trailing ellipsis: `Updating Quip to 1e0240e8`.
    pub fn label(&self) -> String {
        match self {
            Self::Updating {
                revision: Some(revision),
            } => format!("Updating Quip to {revision}"),
            Self::Updating { revision: None } => "Updating Quip".into(),
            Self::AwaitingActivation => "Awaiting activation by the approving operator".into(),
            Self::Restarting => "Restarting the daemon".into(),
            Self::Starting => "Starting the daemon".into(),
            Self::Stopped | Self::NoService => "Reconnecting to the daemon".into(),
        }
    }

    /// What to do once the wait has run out.
    pub fn advice(&self) -> &'static str {
        match self {
            Self::Updating { .. } | Self::Restarting | Self::Starting => {
                "the Quip daemon did not come back; run `quip doctor` to see why"
            }
            Self::Stopped => "the Quip daemon is stopped; run `quip start`",
            Self::AwaitingActivation => {
                "the Quip update is awaiting activation. The operator with the original approval and proof must finish it with `--activate-drained`"
            }
            Self::NoService => "start `quip daemon run --endpoint <chat-completions-url>` first",
        }
    }

    /// The state as a `connection_state` record of `quip rpc` names it:
    /// the service's activity and the revision an update installs. Without
    /// a service, neither.
    pub fn rpc_activity(&self) -> (Option<DaemonActivity>, Option<String>) {
        match self {
            Self::Updating { revision } => (Some(DaemonActivity::Updating), revision.clone()),
            Self::Restarting => (Some(DaemonActivity::Restarting), None),
            Self::Starting => (Some(DaemonActivity::Starting), None),
            Self::AwaitingActivation | Self::Stopped => (Some(DaemonActivity::Stopped), None),
            Self::NoService => (None, None),
        }
    }
}

impl VerificationWait {
    /// On a missing socket, check for a managed Mac startup that is
    /// verifying migrated models. Stop counting as soon as the service is
    /// stopped or the operator must act.
    pub fn observe(&mut self, paths: &RuntimePaths, state: &DaemonTransition, elapsed: Duration) {
        if matches!(
            state,
            DaemonTransition::Starting
                | DaemonTransition::Restarting
                | DaemonTransition::Updating { .. }
        ) && !paths.is_remote()
        {
            self.sample(paths, elapsed);
        } else {
            *self = Self::default();
        }
    }

    /// How long to wait for the observed state, including startup after
    /// the latest model check. This is safe to call while rendering.
    pub fn patience(&self, state: &DaemonTransition) -> Duration {
        state.patience() + self.extra()
    }
}

/// Reads what the user service of `paths` is doing. It never fails: a record
/// that cannot be read counts as missing, so the worst a damaged record does
/// is shorten or lengthen a client's wait.
pub fn daemon_transition(paths: &RuntimePaths) -> DaemonTransition {
    let service = paths.config.join("service");
    // An update keeps its record from before it stops the daemon until the
    // new one answers, or until it has put the old build back.
    if let Some(update) = read_record(&service.join("update.json")) {
        // A drained update publishes the launcher before a separate command
        // permits startup. Once activation begins the ordinary wait applies
        // again. Manual staging carries no source revision.
        if let Some(step) = update.pointer("/phase/drain/step").and_then(Value::as_str) {
            return if step == "published" {
                DaemonTransition::AwaitingActivation
            } else {
                DaemonTransition::Updating { revision: None }
            };
        }
        let revision = update
            .pointer("/candidate/executable")
            .and_then(Value::as_str)
            .and_then(|executable| generation_digest(Path::new(executable)))
            .and_then(|digest| source_revision(&paths.config, &digest));
        return DaemonTransition::Updating { revision };
    }
    let Some(owner) = read_record(&service.join("owner.json")) else {
        return DaemonTransition::NoService;
    };
    if owner
        .get("pending")
        .is_some_and(|pending| !pending.is_null())
        || ["setup.json", "chat-import.json"]
            .iter()
            .any(|record| service.join(record).exists())
    {
        return DaemonTransition::Restarting;
    }
    let flag = |name: &str| owner.pointer(&format!("/current/{name}")) == Some(&Value::Bool(true));
    match (flag("installed"), flag("enabled"), flag("inhibited")) {
        (true, true, false) => DaemonTransition::Starting,
        (true, _, _) => DaemonTransition::Stopped,
        (false, _, _) => DaemonTransition::NoService,
    }
}

/// Display hint only. The service recorded a failed restart of the previous
/// generation during rollback. Recovery can itself be in progress, so keep
/// the ordinary update waits and never infer failure from elapsed time.
pub fn rollback_start_failed(paths: &RuntimePaths) -> bool {
    if paths.is_remote() {
        return false;
    }
    let service = paths.config.join("service");
    let Some(owner) = read_record(&service.join("owner.json")) else {
        return false;
    };
    if owner["pending"] != "start_failed"
        || owner["current"]["enabled"].as_bool() != Some(false)
        || owner["current"]["inhibited"].as_bool() != Some(true)
    {
        return false;
    }
    let Some(generation) = owner["generation"].as_u64() else {
        return false;
    };
    read_record(&service.join("update.json")).is_some_and(|update| {
        update["phase"] == "restoring"
            && update["restart"].as_bool() == Some(true)
            && update["before"]["generation"].as_u64() == Some(generation)
    })
}

pub(crate) const BUILD_NOTICE: &str = "source-update-building.lock";

/// A best-effort local footer indicator. This file has no part in
/// serializing updates. A build that exits leaves no stale notice.
pub fn building_update(paths: &RuntimePaths) -> bool {
    notice_held(paths, BUILD_NOTICE)
}

pub(crate) fn notice_held(paths: &RuntimePaths, name: &str) -> bool {
    use rustix::fs::{Mode, OFlags, open};
    use std::os::unix::fs::MetadataExt;
    let Ok(fd) = open(
        paths.config.join(name),
        OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC,
        Mode::empty(),
    ) else {
        return false;
    };
    let file = File::from(fd);
    file.metadata()
        .is_ok_and(|meta| meta.is_file() && meta.mode() & 0o777 == 0o600 && meta.nlink() == 1)
        && matches!(
            file.try_lock_shared(),
            Err(std::fs::TryLockError::WouldBlock)
        )
}

/// An update `quip update` built and staged that waits for the daemon to be
/// free: the service restarts the daemon with it once no turn runs.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct QueuedUpdate {
    /// The build's Git revision, cut to eight digits, when a source update
    /// built it.
    pub revision: Option<String>,
}

/// The update queued for the user service of `paths`, if one is. A queue
/// that cannot be read has none.
pub fn queued_update(paths: &RuntimePaths) -> Option<QueuedUpdate> {
    let queue = read_record(&paths.config.join("pending-update.json"))?;
    if queue.get("pending") != Some(&Value::Bool(true)) {
        return None;
    }
    let revision = queue
        .pointer("/latest/sha256")
        .and_then(Value::as_str)
        .filter(|digest| is_digest(digest))
        .and_then(|digest| source_revision(&paths.config, digest));
    Some(QueuedUpdate { revision })
}

/// Whether `error` says that no daemon listens at the socket: none was
/// started, or the service is between stopping one and starting the next.
pub fn is_daemon_absent(error: &RuntimeError) -> bool {
    matches!(error, RuntimeError::Io(error)
        if matches!(error.kind(), io::ErrorKind::NotFound | io::ErrorKind::ConnectionRefused))
}

/// Whether `error` says that the daemon dropped an open connection, as one
/// does when it stops. A daemon older than its client also closes a
/// connection whose request it cannot read, so one drop alone does not
/// prove that the daemon has gone.
pub fn is_connection_dropped(error: &RuntimeError) -> bool {
    matches!(error, RuntimeError::Io(error) if matches!(
        error.kind(),
        io::ErrorKind::UnexpectedEof
            | io::ErrorKind::BrokenPipe
            | io::ErrorKind::ConnectionReset
            | io::ErrorKind::ConnectionAborted
    ))
}

/// Whether `error` is the daemon refusing new work because it drains to
/// stop, as for an update. Nothing was accepted; the same command ID can go
/// to the daemon that starts next.
pub fn is_draining(error: &RuntimeError) -> bool {
    matches!(error, RuntimeError::Remote(error) if quip_types::is_shutdown_refusal(error))
}

/// No daemon answered within the patience of the last state seen.
#[derive(Debug)]
pub struct DaemonUnavailable {
    /// The last connection error, which names the socket.
    pub error: RuntimeError,
    /// The service's state when the wait ended.
    pub transition: DaemonTransition,
    /// How long the client waited.
    pub waited: Duration,
}

impl fmt::Display for DaemonUnavailable {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}; {}", self.error, self.transition.advice())
    }
}

impl std::error::Error for DaemonUnavailable {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(&self.error)
    }
}

/// The delays between connection attempts while a client waits: a tenth of
/// a second, doubling to at most one second.
#[derive(Clone, Copy, Debug)]
pub struct Backoff(Duration);

impl Default for Backoff {
    fn default() -> Self {
        Self(Duration::from_millis(100))
    }
}

impl Backoff {
    /// The next delay, after which the one following it doubles.
    pub fn next_delay(&mut self) -> Duration {
        let delay = self.0;
        self.0 = (self.0 * 2).min(Duration::from_secs(1));
        delay
    }
}

/// One client's wait for a daemon that went away: how long it has waited,
/// the delay before its next attempt and the state it last showed.
/// [`connect_waiting`] uses it; a client that reports the states
/// asynchronously, as print mode's JSON records, drives one itself.
#[derive(Debug)]
pub struct DaemonWait {
    started: Instant,
    backoff: Backoff,
    shown: Option<DaemonTransition>,
    dropped: bool,
    verification: VerificationWait,
}

impl Default for DaemonWait {
    fn default() -> Self {
        Self {
            started: Instant::now(),
            backoff: Backoff::default(),
            shown: None,
            dropped: false,
            verification: Default::default(),
        }
    }
}

/// What a client does after a failed request while it waits for a daemon.
#[derive(Debug, PartialEq, Eq)]
pub struct WaitStep {
    /// A state to show, when it differs from the one shown last.
    pub show: Option<DaemonTransition>,
    /// How long to wait before the next attempt.
    pub delay: Duration,
}

impl DaemonWait {
    /// Judges a failed request. A missing daemon, or one that drains to
    /// stop, is waited for until the patience of the state read now has
    /// passed since the wait began; a daemon that drains is restarting,
    /// whatever its records say. A dropped connection is tried again once
    /// at once, since only the next attempt tells a daemon that has gone
    /// from one that closed this connection. Any other error ends the wait.
    pub fn failed(
        &mut self,
        paths: &RuntimePaths,
        error: RuntimeError,
    ) -> Result<WaitStep, Box<DaemonUnavailableOr>> {
        self.failed_after(paths, error, self.started.elapsed())
    }

    fn failed_after(
        &mut self,
        paths: &RuntimePaths,
        error: RuntimeError,
        waited: Duration,
    ) -> Result<WaitStep, Box<DaemonUnavailableOr>> {
        if is_connection_dropped(&error) && !self.dropped && self.shown.is_none() {
            self.dropped = true;
            return Ok(WaitStep {
                show: None,
                delay: Duration::ZERO,
            });
        }
        let draining = is_draining(&error);
        if !(is_daemon_absent(&error) || draining || is_connection_dropped(&error)) {
            return Err(Box::new(DaemonUnavailableOr::Other(error)));
        }
        let mut transition = daemon_transition(paths);
        if draining
            && matches!(
                transition,
                DaemonTransition::Starting
                    | DaemonTransition::Stopped
                    | DaemonTransition::NoService
            )
        {
            transition = DaemonTransition::Restarting;
        }
        // A daemon that keeps closing connections while its service is not
        // replacing it is running and refusing this client, as a daemon too
        // old to read the request does: waiting would not help.
        let refusing = is_connection_dropped(&error)
            && self.shown.is_none()
            && !matches!(
                transition,
                DaemonTransition::Updating { .. } | DaemonTransition::Restarting
            );
        let patience = if is_daemon_absent(&error) {
            self.verification.observe(paths, &transition, waited);
            self.verification.patience(&transition)
        } else {
            transition.patience()
        };
        if refusing || waited >= patience {
            return Err(Box::new(DaemonUnavailableOr::Unavailable(
                DaemonUnavailable {
                    error,
                    transition,
                    waited,
                },
            )));
        }
        let show = (self.shown.as_ref() != Some(&transition)).then(|| transition.clone());
        self.shown = Some(transition);
        Ok(WaitStep {
            show,
            delay: self.backoff.next_delay(),
        })
    }

    /// Whether the wait has shown a state, so a client can say when the
    /// daemon is back.
    pub fn showed(&self) -> bool {
        self.shown.is_some()
    }
}

/// Connects to the daemon at `paths`, with an attempt that takes more than
/// two seconds failing as `TimedOut`.
pub async fn connect_once(paths: &RuntimePaths) -> Result<Client, RuntimeError> {
    tokio::time::timeout(CONNECT_TIMEOUT, Client::connect(paths))
        .await
        .unwrap_or_else(|_| {
            Err(RuntimeError::Io(io::Error::new(
                io::ErrorKind::TimedOut,
                format!(
                    "timed out connecting to the Quip daemon at {}",
                    paths.socket().display()
                ),
            )))
        })
}

/// Connects to the daemon, waiting while the user service updates, restarts
/// or starts it. `observe` is called once for each state the wait passes
/// through, before its first retry in that state, so a client can say what
/// it waits for. A failure other than a missing daemon, including an
/// attempt that takes more than two seconds, returns at once. A missing
/// daemon returns [`DaemonUnavailable`] once it has been missing for the
/// [`patience`](DaemonTransition::patience) of the state last read, which
/// without a service is at once. While a managed Mac daemon verifies
/// migrated model files, this wait can extend by up to ten minutes.
pub async fn connect_waiting(
    paths: &RuntimePaths,
    mut observe: impl FnMut(&DaemonTransition),
) -> Result<Client, Box<DaemonUnavailableOr>> {
    let mut wait = DaemonWait::default();
    loop {
        let error = match connect_once(paths).await {
            Ok(client) => return Ok(client),
            Err(error) if is_daemon_absent(&error) => error,
            Err(error) => return Err(Box::new(DaemonUnavailableOr::Other(error))),
        };
        let step = wait.failed(paths, error)?;
        if let Some(state) = &step.show {
            observe(state);
        }
        tokio::time::sleep(step.delay).await;
    }
}

/// Why [`connect_waiting`] returned without a connection.
#[derive(Debug)]
pub enum DaemonUnavailableOr {
    /// No daemon answered in time.
    Unavailable(DaemonUnavailable),
    /// Connecting failed another way, such as a socket of another user.
    Other(RuntimeError),
}

impl fmt::Display for DaemonUnavailableOr {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Unavailable(unavailable) => unavailable.fmt(f),
            Self::Other(error) => error.fmt(f),
        }
    }
}

impl std::error::Error for DaemonUnavailableOr {}

impl DaemonUnavailableOr {
    /// The connection error, which still names the socket and keeps its
    /// kind for callers that classify it.
    pub fn into_runtime(self) -> RuntimeError {
        match self {
            Self::Unavailable(unavailable) => unavailable.error,
            Self::Other(error) => error,
        }
    }
}

/// A short description of how long a wait has lasted: `9s`, `1m 12s`.
pub fn elapsed_label(elapsed: Duration) -> String {
    let seconds = elapsed.as_secs();
    if seconds < 60 {
        format!("{seconds}s")
    } else if seconds < 3600 {
        format!("{}m {}s", seconds / 60, seconds % 60)
    } else {
        format!("{}h {}m", seconds / 3600, seconds / 60 % 60)
    }
}

/// The digest directory of a service generation's executable,
/// `.../service/bin/<sha256>/quip`.
fn generation_digest(executable: &Path) -> Option<String> {
    let digest = executable.parent()?.file_name()?.to_str()?;
    is_digest(digest).then(|| digest.to_owned())
}

fn is_digest(text: &str) -> bool {
    text.len() == 64
        && text
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
}

/// The Git revision a source update recorded for the build with `digest`,
/// cut to eight digits.
fn source_revision(config: &Path, digest: &str) -> Option<String> {
    let path: PathBuf = config.join(format!("source-update-{digest}.rev"));
    let mut text = String::new();
    File::open(path)
        .ok()?
        .take(256)
        .read_to_string(&mut text)
        .ok()?;
    let revision = text.trim();
    (revision.len() >= REVISION_DIGITS && revision.bytes().all(|byte| byte.is_ascii_hexdigit()))
        .then(|| revision[..REVISION_DIGITS].to_ascii_lowercase())
}

fn read_record(path: &Path) -> Option<Value> {
    let file = File::open(path).ok()?;
    if file.metadata().ok()?.len() > MAX_RECORD_BYTES {
        return None;
    }
    let mut bytes = Vec::new();
    file.take(MAX_RECORD_BYTES).read_to_end(&mut bytes).ok()?;
    serde_json::from_slice(&bytes).ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::framing;
    use serde_json::json;
    use std::fs;
    use tokio::{io::BufReader, net::UnixListener};

    const DIGEST: &str = "b3eb849f5e13ec24cda96b188bc5336383677b16ea47004a5307f33457dbc899";

    fn directories() -> (tempfile::TempDir, RuntimePaths) {
        let root = tempfile::tempdir().unwrap();
        let paths =
            RuntimePaths::new(root.path().join("state"), root.path().join("config")).unwrap();
        fs::create_dir_all(paths.config.join("service")).unwrap();
        fs::create_dir_all(&paths.state).unwrap();
        (root, paths)
    }

    fn owner(paths: &RuntimePaths, pending: Value, enabled: bool, inhibited: bool) {
        fs::write(
            paths.config.join("service/owner.json"),
            json!({
                "application": "quip",
                "version": 1,
                "generation": 4,
                "current": {
                    "executable": paths.config.join("service/bin").join(DIGEST).join("quip"),
                    "contents": "<plist/>",
                    "digest": "d",
                    "installed": true,
                    "enabled": enabled,
                    "inhibited": inhibited,
                },
                "previous": null,
                "pending": pending,
                "shutdown_ticket": null,
            })
            .to_string(),
        )
        .unwrap();
    }

    #[test]
    fn only_a_failed_rollback_restart_changes_the_update_notice() {
        let (_root, paths) = directories();
        let marker = paths.config.join("service/update.json");
        let write = |phase: &str, generation: u64| {
            fs::write(
                &marker,
                json!({"phase":phase, "restart":true, "before":{"generation":generation}})
                    .to_string(),
            )
            .unwrap();
        };
        write("restoring", 4);
        owner(&paths, json!("starting"), true, false);
        assert!(!rollback_start_failed(&paths));
        owner(&paths, json!("start_failed"), false, true);
        assert!(rollback_start_failed(&paths));
        assert_eq!(
            daemon_transition(&paths),
            DaemonTransition::Updating { revision: None }
        );
        write("restoring", 3);
        assert!(!rollback_start_failed(&paths));
        write("applying", 4);
        assert!(!rollback_start_failed(&paths));
        fs::remove_file(marker).unwrap();
        assert!(!rollback_start_failed(&paths));
    }

    #[test]
    fn the_service_records_name_the_transition() {
        let (_root, paths) = directories();
        assert_eq!(daemon_transition(&paths), DaemonTransition::NoService);

        owner(&paths, Value::Null, true, false);
        assert_eq!(daemon_transition(&paths), DaemonTransition::Starting);
        owner(&paths, Value::Null, false, true);
        assert_eq!(daemon_transition(&paths), DaemonTransition::Stopped);
        for pending in ["stopping", "committing_stop", "starting", "start_failed"] {
            owner(&paths, json!(pending), false, true);
            assert_eq!(
                daemon_transition(&paths),
                DaemonTransition::Restarting,
                "{pending}"
            );
        }
        owner(&paths, Value::Null, true, false);
        fs::write(paths.config.join("service/setup.json"), "{}").unwrap();
        assert_eq!(daemon_transition(&paths), DaemonTransition::Restarting);
        fs::remove_file(paths.config.join("service/setup.json")).unwrap();

        // An update names the revision its source update recorded for the
        // candidate, whatever step the manifest is at.
        let update = json!({
            "version": 1,
            "candidate": {
                "executable": paths.config.join("service/bin").join(DIGEST).join("quip"),
            },
        });
        fs::write(paths.config.join("service/update.json"), update.to_string()).unwrap();
        assert_eq!(
            daemon_transition(&paths),
            DaemonTransition::Updating { revision: None }
        );
        fs::write(
            paths.config.join(format!("source-update-{DIGEST}.rev")),
            "1E0240E8BF3D5156D7F26D8D4D7CBFC599012A06\n",
        )
        .unwrap();
        owner(&paths, json!("starting"), true, false);
        let updating = daemon_transition(&paths);
        assert_eq!(
            updating,
            DaemonTransition::Updating {
                revision: Some("1e0240e8".into())
            }
        );
        assert_eq!(updating.label(), "Updating Quip to 1e0240e8");

        // A damaged record counts as missing.
        fs::write(paths.config.join("service/update.json"), "{").unwrap();
        assert_eq!(daemon_transition(&paths), DaemonTransition::Restarting);
    }

    #[test]
    fn a_published_drain_ends_the_wait_until_the_operator_activates_it() {
        let (_root, paths) = directories();
        let step = |step| {
            let update = json!({
                "phase": {"drain": {"step": step, "approval": "private"}},
                "candidate": {"executable": paths.config.join("service/bin").join(DIGEST).join("quip")},
            });
            fs::write(paths.config.join("service/update.json"), update.to_string()).unwrap();
        };
        fs::write(
            paths.config.join(format!("source-update-{DIGEST}.rev")),
            "12345678",
        )
        .unwrap();
        let absent = || RuntimeError::Io(io::ErrorKind::NotFound.into());
        let updating = DaemonTransition::Updating { revision: None };
        let mut wait = DaemonWait::default();
        step("install");
        assert_eq!(
            wait.failed(&paths, absent()).unwrap().show,
            Some(updating.clone())
        );
        step("published");
        let transition = daemon_transition(&paths);
        assert_eq!(transition, DaemonTransition::AwaitingActivation);
        assert_eq!(transition.patience(), Duration::ZERO);
        assert_eq!(
            transition.rpc_activity(),
            (Some(DaemonActivity::Stopped), None)
        );
        for mut client in [wait, DaemonWait::default()] {
            let error = client.failed(&paths, absent()).unwrap_err().to_string();
            assert!(error.contains("awaiting activation"), "{error}");
            assert!(error.contains("original approval and proof"), "{error}");
            assert!(!error.contains("private") && !error.contains("quip start"));
        }
        step("starting");
        assert_eq!(daemon_transition(&paths), updating);
    }

    #[test]
    fn a_queued_update_names_its_revision_until_it_is_applied() {
        let (_root, paths) = directories();
        assert_eq!(queued_update(&paths), None);
        let queue = |pending: bool| {
            fs::write(
                paths.config.join("pending-update.json"),
                json!({
                    "version": 1,
                    "latest": {"id": "01a26689-c6d9-7405-a721-a79f15d88d7c", "sha256": DIGEST},
                    "pending": pending,
                })
                .to_string(),
            )
            .unwrap();
        };
        queue(true);
        assert_eq!(queued_update(&paths), Some(QueuedUpdate { revision: None }));
        fs::write(
            paths.config.join(format!("source-update-{DIGEST}.rev")),
            "1e0240e8bf3d5156d7f26d8d4d7cbfc599012a06\n",
        )
        .unwrap();
        assert_eq!(
            queued_update(&paths),
            Some(QueuedUpdate {
                revision: Some("1e0240e8".into())
            })
        );
        queue(false);
        assert_eq!(queued_update(&paths), None);
    }

    #[test]
    fn each_state_waits_its_own_time_and_says_what_to_do_after() {
        let updating = DaemonTransition::Updating { revision: None };
        assert_eq!(updating.patience(), Duration::from_secs(150));
        assert_eq!(
            DaemonTransition::Restarting.patience(),
            Duration::from_secs(150)
        );
        assert_eq!(
            DaemonTransition::Starting.patience(),
            Duration::from_secs(90)
        );
        assert_eq!(DaemonTransition::Stopped.patience(), Duration::from_secs(5));
        assert_eq!(DaemonTransition::NoService.patience(), Duration::ZERO);
        assert_eq!(updating.label(), "Updating Quip");
        assert_eq!(
            DaemonTransition::Stopped.advice(),
            "the Quip daemon is stopped; run `quip start`"
        );
        assert_eq!(elapsed_label(Duration::from_millis(9_900)), "9s");
        assert_eq!(elapsed_label(Duration::from_secs(72)), "1m 12s");
        assert_eq!(elapsed_label(Duration::from_secs(3_720)), "1h 2m");
        let mut backoff = Backoff::default();
        let delays: Vec<_> = (0..6).map(|_| backoff.next_delay().as_millis()).collect();
        assert_eq!(delays, [100, 200, 400, 800, 1000, 1000]);
    }

    #[tokio::test]
    async fn a_missing_socket_names_the_operation_and_the_path() {
        let (_root, paths) = directories();
        let Err(error) = Client::connect(&paths).await else {
            panic!("no daemon listens");
        };
        assert!(is_daemon_absent(&error), "{error:?}");
        assert_eq!(
            error.to_string(),
            format!(
                "could not connect to the Quip daemon at {}: {}",
                paths.socket().display(),
                io::Error::from_raw_os_error(rustix::io::Errno::NOENT.raw_os_error())
            )
        );
    }

    #[tokio::test]
    async fn a_dropped_connection_names_the_socket() {
        let (_root, paths) = directories();
        let listener = UnixListener::bind(paths.socket()).unwrap();
        let daemon = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut stream = BufReader::new(stream);
            // Read the request, then stop without answering.
            framing::read_frame(&mut stream).await.unwrap().unwrap();
        });
        let mut client = Client::connect(&paths).await.unwrap();
        let error = client
            .request(quip_types::ClientAction::Status)
            .await
            .unwrap_err();
        daemon.await.unwrap();
        assert!(is_connection_dropped(&error), "{error:?}");
        assert!(!is_daemon_absent(&error));
        assert!(
            error.to_string().starts_with(&format!(
                "the Quip daemon at {} closed the connection without a reply",
                paths.socket().display()
            )),
            "{error}"
        );
    }

    #[tokio::test]
    async fn a_client_waits_through_a_restart_and_connects_to_the_next_daemon() {
        let (_root, paths) = directories();
        owner(&paths, json!("starting"), true, false);
        let socket = paths.socket();
        let daemon = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(400)).await;
            let listener = UnixListener::bind(socket).unwrap();
            listener.accept().await.unwrap()
        });
        let mut seen = Vec::new();
        let client = connect_waiting(&paths, |state| seen.push(state.clone())).await;
        assert!(client.is_ok());
        daemon.await.unwrap();
        assert_eq!(seen, [DaemonTransition::Restarting]);
    }

    #[tokio::test]
    async fn without_a_service_a_missing_daemon_is_reported_at_once() {
        let (_root, paths) = directories();
        let started = Instant::now();
        let mut seen = Vec::new();
        let Err(error) = connect_waiting(&paths, |state| seen.push(state.clone())).await else {
            panic!("no daemon listens");
        };
        assert!(started.elapsed() < Duration::from_secs(1));
        assert!(seen.is_empty());
        let DaemonUnavailableOr::Unavailable(unavailable) = *error else {
            panic!("a missing daemon is unavailable");
        };
        assert_eq!(unavailable.transition, DaemonTransition::NoService);
        assert!(
            unavailable
                .to_string()
                .ends_with("; start `quip daemon run --endpoint <chat-completions-url>` first"),
            "{unavailable}"
        );
    }

    #[tokio::test]
    async fn a_stopped_service_is_reported_after_a_short_grace() {
        let (_root, paths) = directories();
        owner(&paths, Value::Null, false, true);
        let started = Instant::now();
        let Err(error) = connect_waiting(&paths, |_| {}).await else {
            panic!("no daemon listens");
        };
        let waited = started.elapsed();
        assert!(waited >= Duration::from_secs(5), "{waited:?}");
        assert!(waited < Duration::from_secs(8), "{waited:?}");
        assert!(
            error
                .to_string()
                .ends_with("; the Quip daemon is stopped; run `quip start`"),
            "{error}"
        );
    }

    #[test]
    fn a_live_model_check_extends_only_an_expected_local_start_and_leaves_bounded_grace() {
        use std::os::unix::fs::OpenOptionsExt;

        let (_root, paths) = directories();
        let file = fs::File::options()
            .create_new(true)
            .write(true)
            .mode(0o600)
            .open(paths.config.join(crate::paths::MODEL_VERIFICATION_LOCK))
            .unwrap();
        let missing = || RuntimeError::Io(io::ErrorKind::NotFound.into());
        let elapsed = Duration::from_secs;
        let mut wait = DaemonWait::default();
        owner(&paths, Value::Null, true, false);
        assert!(wait.failed_after(&paths, missing(), elapsed(100)).is_err());
        file.try_lock().unwrap();
        let mut remote = paths.clone();
        remote.remote = true;
        assert!(wait.failed_after(&remote, missing(), elapsed(100)).is_err());
        let step = wait.failed_after(&paths, missing(), elapsed(100)).unwrap();
        assert_eq!(step.show, Some(DaemonTransition::Starting));
        let mut stuck = DaemonWait::default();
        assert!(stuck.failed_after(&paths, missing(), elapsed(600)).is_ok());
        assert!(stuck.failed_after(&paths, missing(), elapsed(690)).is_err());
        owner(&paths, Value::Null, false, true);
        assert!(stuck.failed_after(&paths, missing(), elapsed(101)).is_err());
        owner(&paths, Value::Null, true, false);
        drop(file);
        assert!(wait.failed_after(&paths, missing(), elapsed(110)).is_ok());
        assert!(wait.failed_after(&paths, missing(), elapsed(190)).is_err());
    }

    #[test]
    fn a_wait_shows_each_state_once_and_tries_a_dropped_connection_again_at_once() {
        let (_root, paths) = directories();
        let dropped = || RuntimeError::Io(io::ErrorKind::UnexpectedEof.into());
        let missing = || RuntimeError::Io(io::ErrorKind::NotFound.into());
        let draining = || {
            RuntimeError::Remote(quip_types::ProtocolError::new(
                quip_types::ErrorCode::Busy,
                quip_types::SHUTDOWN_ADMISSION_CLOSED,
            ))
        };
        owner(&paths, Value::Null, true, false);
        let mut wait = DaemonWait::default();
        // A first drop is tried again at once, showing nothing.
        assert_eq!(
            wait.failed(&paths, dropped()).unwrap(),
            WaitStep {
                show: None,
                delay: Duration::ZERO
            }
        );
        // A draining daemon is restarting, whatever its records say.
        let step = wait.failed(&paths, draining()).unwrap();
        assert_eq!(step.show, Some(DaemonTransition::Restarting));
        assert_eq!(step.delay, Duration::from_millis(100));
        assert!(wait.showed());
        // The same state is not shown again; a new one is.
        owner(&paths, json!("starting"), true, false);
        assert_eq!(wait.failed(&paths, missing()).unwrap().show, None);
        owner(&paths, Value::Null, true, false);
        assert_eq!(
            wait.failed(&paths, missing()).unwrap().show,
            Some(DaemonTransition::Starting)
        );
        // Another error ends the wait.
        let other = wait.failed(&paths, RuntimeError::ForeignPeer).unwrap_err();
        assert!(matches!(
            *other,
            DaemonUnavailableOr::Other(RuntimeError::ForeignPeer)
        ));

        // A second drop is waited for only while the service replaces the
        // daemon.
        let (_root, paths) = directories();
        owner(&paths, Value::Null, true, false);
        let mut wait = DaemonWait::default();
        wait.failed(&paths, dropped()).unwrap();
        let unavailable = wait.failed(&paths, dropped()).unwrap_err();
        assert!(matches!(*unavailable, DaemonUnavailableOr::Unavailable(_)));
        owner(&paths, json!("stopping"), true, false);
        let mut wait = DaemonWait::default();
        wait.failed(&paths, dropped()).unwrap();
        assert_eq!(
            wait.failed(&paths, dropped()).unwrap().show,
            Some(DaemonTransition::Restarting)
        );
    }
}
