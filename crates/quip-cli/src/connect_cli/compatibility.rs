//! Negotiate before sending a directory, name or creation request. A
//! protocol refusal on the read-only probe is safe to wait out. Nothing
//! after the selection goes back through this loop.
use super::{Options, Result, STARTUP_TIMEOUT, Selection, automatic, refresh, socket_name};
use crate::update_cli::automatic::{self as updates, Status, Watch};
use quip_runtime::{
    Client, RuntimePaths,
    daemon_state::{is_connection_dropped, is_daemon_absent, rollback_start_failed},
};
use quip_types::{
    ClientAction, ClientRequest, CommandId, ErrorCode, PROTOCOL_VERSION, ServerResult,
};
use serde::{Deserialize, Serialize};
use std::{
    num::NonZeroU32,
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};
use tokio::{
    sync::watch,
    time::{Instant, sleep, timeout},
};

const RECORD: &str = "QUIP_CONNECT_PROBE_1 ";
const FAILED_RESTART: &str = "QUIP_CONNECT_FAILED_RESTART_1 ";
const WAIT_LIMIT: Duration = Duration::from_secs(10 * 60);
const RETRY: Duration = Duration::from_secs(5);

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Probe {
    probe_connect_v1: CommandId,
    // Set after a prior protocol reply. Only then can we recognize a
    // transient loss of this exact socket during an active installation.
    socket: Option<PathBuf>,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Report {
    id: CommandId,
    socket: PathBuf,
    version: NonZeroU32,
    // A daemon can briefly be absent while the service installs a build.
    daemon: Option<NonZeroU32>,
    status: Status,
    // Keep the original, strict probe record readable by older clients.
    #[serde(skip)]
    build: Option<String>,
    #[serde(skip)]
    failed_restart: bool,
}

pub(super) async fn serve(paths: &RuntimePaths, probe: Probe) -> Result<()> {
    let report = inspect(paths, probe).await?;
    // Older clients still need the build hint next to the final record.
    if report.failed_restart {
        println!("{FAILED_RESTART}{}", report.id);
    }
    if let Some(build) = &report.build {
        println!("{}{} {build}", refresh::BUILD, report.id);
    }
    println!("{RECORD}{}", serde_json::to_string(&report)?);
    Ok(())
}

async fn inspect(paths: &RuntimePaths, probe: Probe) -> Result<Report> {
    let socket = paths.socket();
    socket_name(&socket)?;
    if probe
        .socket
        .as_ref()
        .is_some_and(|expected| expected != &socket)
    {
        return Err("The remote Quip installation changed during login.".into());
    }
    // The service can stop between accepting the connection and answering
    // this read-only request. Never extend this exception to a selection.
    let profile = async {
        Client::connect(paths)
            .await?
            .exchange(ClientRequest {
                version: PROTOCOL_VERSION,
                request_id: CommandId::new(),
                action: ClientAction::GetDisplayProfile,
            })
            .await
    };
    let daemon = match profile.await {
        Ok(response) => {
            match response.result {
                Ok(ServerResult::DisplayProfile(_)) if response.version == PROTOCOL_VERSION => {}
                Err(error)
                    if error.code == ErrorCode::VersionMismatch
                        && response.version != PROTOCOL_VERSION => {}
                Err(error) => return Err(error.into()),
                _ => return Err("The daemon did not confirm its protocol.".into()),
            }
            Some(NonZeroU32::new(response.version).ok_or("Invalid daemon protocol.")?)
        }
        // A missing socket alone is not evidence of a protocol transition.
        Err(error)
            if probe.socket.is_some()
                && (is_daemon_absent(&error) || is_connection_dropped(&error))
                && updates::activity(paths) == Some(Status::Installing) =>
        {
            None
        }
        Err(error) => return Err(super::remote::connection_error(paths, &error).into()),
    };
    let status = if daemon.is_none() {
        Status::Installing
    } else {
        updates::status(paths)
    };
    Ok(Report {
        id: probe.probe_connect_v1,
        build: refresh::local_build().map(str::to_owned),
        failed_restart: failed_restart(paths, status),
        socket,
        version: NonZeroU32::new(PROTOCOL_VERSION).expect("nonzero Quip protocol"),
        daemon,
        status,
    })
}

fn parse(bytes: &[u8], id: CommandId) -> Result<Report> {
    let mut lines = std::str::from_utf8(bytes)?.lines().rev();
    let record = lines
        .next()
        .and_then(|line| line.strip_prefix(RECORD))
        .ok_or("Missing remote Quip protocol reply.")?;
    let mut report: Report = serde_json::from_str(record)?;
    if report.id != id || (report.daemon.is_none() && report.status != Status::Installing) {
        return Err("Unexpected remote Quip protocol reply.".into());
    }
    socket_name(&report.socket)?;
    let hint = lines.next();
    report.build = refresh::build_hint(hint, id);
    let prior = if report.build.is_some() {
        lines.next()
    } else {
        hint
    };
    // Presentation only. The strict status remains Installing on both sides
    // for compatibility checks, update scheduling and replacement safety.
    report.failed_restart = report.status == Status::Installing
        && prior.is_some_and(|line| line == format!("{FAILED_RESTART}{id}"));
    Ok(report)
}

async fn probe(options: &Options, control: &Path, socket: Option<PathBuf>) -> Result<Report> {
    let id = CommandId::new();
    let bytes = options
        .exchange(
            control,
            &Probe {
                probe_connect_v1: id,
                socket,
            },
        )
        .await?;
    parse(&bytes, id)
}

#[derive(Debug, PartialEq, Eq)]
enum Need {
    Ready,
    Local,
    Remote,
}

impl Report {
    fn need(&self) -> Need {
        let Some(daemon) = self.daemon else {
            return Need::Remote;
        };
        if self.version != daemon || self.version.get() < PROTOCOL_VERSION {
            Need::Remote
        } else if self.version.get() > PROTOCOL_VERSION {
            Need::Local
        } else {
            Need::Ready
        }
    }
}

fn failed_restart(paths: &RuntimePaths, status: Status) -> bool {
    status == Status::Installing && rollback_start_failed(paths)
}

fn phase(status: Status, failed_restart: bool) -> &'static str {
    match status {
        Status::Automatic => "waiting for the automatic update",
        Status::Building => "building Quip",
        Status::Queued => "update queued, waiting for idle",
        Status::Installing if failed_restart => "update recovery · daemon start failed",
        Status::Installing => "installing Quip",
        Status::AwaitingActivation => "waiting for operator activation",
        Status::Disabled => "automatic updates are disabled",
        Status::Pinned => "this installation is pinned or does not follow main",
        Status::Unmanaged => "this installation has no automatic updater",
    }
}

#[derive(Debug, PartialEq, Eq)]
pub(super) enum Decision {
    Open(Option<PathBuf>),
    Replace,
}

pub(super) async fn negotiate(
    local: &RuntimePaths,
    options: &Options,
    control: &Path,
    has_draft: bool,
) -> Result<Decision> {
    let mut requested = false;
    wait(
        has_draft,
        options.bound_socket.clone(),
        async |socket| probe(options, control, socket).await,
        async |socket| {
            let check = automatic::Packet {
                check_update_v1: socket,
            };
            let bytes = options.exchange(control, &check).await?;
            automatic::next_check(&bytes)
                .ok_or_else(|| "Remote Quip did not confirm its update check.".into())
        },
        || {
            if crate::reopen::replacement(local).is_some() {
                return None;
            }
            let status = updates::status(local);
            if !requested && status == Status::Automatic {
                requested = true;
                updates::remote_changed(local);
            }
            Some((status, failed_restart(local, status)))
        },
    )
    .await
}

// Neither callback can submit a selection. The local verifier returns
// None only when there is an installed replacement ready to take over.
async fn wait(
    has_draft: bool,
    expected: Option<PathBuf>,
    mut inspect: impl AsyncFnMut(Option<PathBuf>) -> Result<Report>,
    mut check: impl AsyncFnMut(PathBuf) -> Result<Duration>,
    mut waiting_local: impl FnMut() -> Option<(Status, bool)>,
) -> Result<Decision> {
    let started = Instant::now();
    let mut socket = expected;
    let mut next_check = started;
    let mut last = None;
    let mut reported = started;
    loop {
        let report = match timeout(STARTUP_TIMEOUT, inspect(socket.clone())).await {
            Ok(Ok(report)) => report,
            // Older __connect helpers reject unknown fields before resolving
            // a chat. Allow their ordinary, version-checked selection once.
            Ok(Err(error)) if socket.is_none() && legacy(&error.to_string()) => {
                return Ok(Decision::Open(None));
            }
            Ok(Err(error)) => return Err(error),
            Err(_) => return Err("Remote Quip did not answer the protocol check in time.".into()),
        };
        if socket.is_none() && report.daemon.is_none() {
            return Err("The remote daemon did not confirm its protocol.".into());
        }
        if socket.get_or_insert_with(|| report.socket.clone()) != &report.socket {
            return Err("The remote Quip installation changed during login.".into());
        }
        let need = report.need();
        let (machine, status, failed_restart) = match need {
            Need::Ready => return Ok(Decision::Open(socket)),
            Need::Local => {
                let Some((status, failed_restart)) = waiting_local() else {
                    return Ok(Decision::Replace);
                };
                ("Local Quip", status, failed_restart)
            }
            Need::Remote => ("Remote Quip", report.status, report.failed_restart),
        };
        let label = phase(status, failed_restart);
        if matches!(
            status,
            Status::Pinned | Status::Disabled | Status::Unmanaged | Status::AwaitingActivation
        ) {
            return Err(format!(
                "{machine} is incompatible and {label}. Install compatible versions on both machines."
            )
            .into());
        }
        let elapsed = started.elapsed();
        if elapsed >= WAIT_LIMIT {
            return Err(format!("{machine} is still incompatible after {} minutes. Check the update with `quip doctor` on that machine.", WAIT_LIMIT.as_secs() / 60).into());
        }
        if last != Some((machine, label)) || reported.elapsed() >= Duration::from_secs(30) {
            let cancel = if has_draft {
                "Draft retained. Ctrl+C to discard and close."
            } else {
                "Ctrl+C to cancel."
            };
            eprintln!(
                "{machine} · {label} · {}s elapsed · {cancel}",
                elapsed.as_secs()
            );
            last = Some((machine, label));
            reported = Instant::now();
        }
        if need == Need::Remote
            && Instant::now() >= next_check
            && matches!(status, Status::Automatic | Status::Queued)
        {
            let delay = timeout(STARTUP_TIMEOUT, check(report.socket))
                .await
                .map_err(|_| "Remote Quip did not confirm its update check in time.")??;
            next_check = Instant::now() + delay;
        }
        sleep(RETRY).await;
    }
}

fn legacy(error: &str) -> bool {
    error.strip_prefix("SSH could not open Quip. quip: unknown field `probe_connect_v1`, expected one of `version`, `dir`, `chat`, `new` at line 1 column ")
        .is_some_and(|column| column.parse::<u32>().is_ok())
}

// Bind the single selection to the installation that answered the probe.
// A replacement helper may reject it but cannot silently route it elsewhere.
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Open<S = Selection> {
    select_connect_v1: S,
    socket: PathBuf,
}

impl Open {
    pub(super) fn selection(self, paths: &RuntimePaths) -> Result<Selection> {
        if self.socket != paths.socket() {
            return Err("The remote installation changed before opening the chat.".into());
        }
        Ok(self.select_connect_v1)
    }
}

pub(super) async fn select(
    options: &Options,
    control: &Path,
    selection: &Selection,
    expected: Option<PathBuf>,
) -> Result<super::Endpoint> {
    let bytes = if let Some(socket) = &expected {
        options
            .exchange(
                control,
                &Open {
                    select_connect_v1: selection,
                    socket: socket.clone(),
                },
            )
            .await?
    } else {
        options.exchange(control, selection).await?
    };
    let endpoint = super::parse_endpoint(&bytes)?;
    if expected.is_some_and(|socket| endpoint.socket != socket) {
        return Err("The remote Quip installation changed while opening the chat.".into());
    }
    selection.check_target(endpoint.session)?;
    Ok(endpoint)
}

fn notice(local: Option<&str>, remote: Option<&str>) -> Option<String> {
    match (local, remote) {
        (None, None) => None,
        (Some(here), None) => Some(format!("Local · {here}")),
        (None, Some(there)) => Some(format!("Remote · {there}")),
        (Some(here), Some(there)) => Some(format!("Local · {here} · Remote · {there}")),
    }
}

/// A voluntary handoff needs fresh evidence on both ends. The terminal
/// runs this callback off its event loop only when the editor is idle.
/// A required protocol upgrade still uses the ordinary local verifier.
pub(super) fn verifier(
    local: &RuntimePaths,
    options: &Options,
    control: &Path,
    failed: Option<PathBuf>,
) -> quip_tui::ClientVerifier {
    let local = local.clone();
    let mut options = options.clone();
    options.resume(None);
    let control = control.to_owned();
    Arc::new(move || {
        let socket = options.bound_socket.as_ref()?;
        let executable = crate::reopen::replacement(&local)?;
        if failed.as_ref() == Some(&executable) {
            return None;
        }
        let ready = tokio::runtime::Handle::current().block_on(async {
            refresh::compatible(&executable).await
                && current(&options, &control, socket)
                    .await
                    .is_some_and(|report| report.ready_for_refresh())
        });
        // The remote check can take seconds. Do not leave a working
        // editor if the local installation has moved on in the meantime.
        (ready && crate::reopen::replacement(&local).as_ref() == Some(&executable))
            .then_some(executable)
    })
}

impl Report {
    fn ready_for_refresh(&self) -> bool {
        self.need() == Need::Ready && self.status != Status::Installing
    }
}

async fn current(options: &Options, control: &Path, socket: &Path) -> Option<Report> {
    timeout(
        Duration::from_secs(10),
        probe(options, control, Some(socket.to_owned())),
    )
    .await
    .ok()?
    .ok()
    .filter(|report| report.socket == socket)
}

/// A healthy chat never depends on this observer. Read-only checks use
/// the existing master in batch mode. Drop stale notices on failure.
pub(super) fn watch(
    local: &RuntimePaths,
    options: &Options,
    control: &Path,
) -> (Watch, watch::Receiver<Option<String>>) {
    let local = local.clone();
    let mut options = options.clone();
    options.resume(None);
    let control = control.to_owned();
    let (tx, rx) = watch::channel(None);
    let observer = Watch::task(async move {
        let mut delay = RETRY;
        let mut changes = refresh::Changes::default();
        loop {
            sleep(delay).await;
            let report = match &options.bound_socket {
                Some(socket) => current(&options, &control, socket).await,
                None => None,
            };
            let remote = report.as_ref().and_then(|report| {
                matches!(
                    report.status,
                    Status::Building
                        | Status::Queued
                        | Status::Installing
                        | Status::AwaitingActivation
                )
                .then_some(phase(report.status, report.failed_restart))
            });
            let needs_local = report.as_ref().is_some_and(|r| r.need() == Need::Local);
            let changed = report.as_ref().is_some_and(|r| {
                r.daemon == Some(r.version)
                    && r.status != Status::Installing
                    && changes.observe(r.build.as_deref(), needs_local, refresh::local_build())
            });
            let here = local.clone();
            let Ok((status, local_label, checked)) = tokio::task::spawn_blocking(move || {
                let status = if needs_local || changed {
                    Some(updates::status(&here))
                } else {
                    updates::activity(&here)
                };
                let checked =
                    changed && status == Some(Status::Automatic) && updates::remote_changed(&here);
                let label = status
                    .filter(|s| needs_local || *s != Status::Automatic)
                    .map(|s| phase(s, failed_restart(&here, s)));
                (status, label, checked)
            })
            .await
            else {
                break;
            };
            if changed
                && !matches!(
                    status,
                    Some(Status::Building | Status::Queued | Status::Installing)
                )
            {
                changes.attempted(!checked && status == Some(Status::Automatic));
            }
            let next = if checked {
                Some("Remote Quip updated · checking for a local update…".into())
            } else {
                notice(local_label, remote)
            };
            delay = if next.is_some() {
                RETRY
            } else {
                Duration::from_secs(30)
            };
            tx.send_if_modified(|previous| {
                if *previous == next {
                    return false;
                }
                *previous = next;
                true
            });
        }
    });
    (observer, rx)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fake_daemon;
    use quip_types::ProtocolError;

    fn report(version: u32, status: Status) -> Report {
        let version = NonZeroU32::new(version).unwrap();
        Report {
            id: CommandId::new(),
            build: None,
            failed_restart: false,
            socket: "/remote/daemon.sock".into(),
            version,
            daemon: Some(version),
            status,
        }
    }

    #[tokio::test]
    async fn a_probe_only_reads_the_profile_and_never_selects_or_checks_for_updates() {
        let (_root, paths) = fake_daemon::paths();
        let daemon = fake_daemon::serve(&paths, |action| {
            assert!(matches!(action, ClientAction::GetDisplayProfile));
            Ok(ServerResult::DisplayProfile(None))
        });
        let id = CommandId::new();
        let probe = Probe {
            probe_connect_v1: id,
            socket: None,
        };
        let bytes = serde_json::to_vec(&probe).unwrap();
        assert!(serde_json::from_slice::<Selection>(&bytes).is_err());
        assert!(serde_json::from_slice::<automatic::Packet>(&bytes).is_err());
        assert!(serde_json::from_slice::<Open>(&bytes).is_err());
        let mut forged = serde_json::to_value(&probe).unwrap();
        forged["new"] = true.into();
        assert!(serde_json::from_value::<Probe>(forged).is_err());
        let result = inspect(&paths, probe).await.unwrap();
        assert_eq!(result.id, id);
        assert_eq!(result.need(), Need::Ready);
        assert_eq!(result.status, Status::Unmanaged);
        assert_eq!(daemon.await.unwrap().len(), 1);
        assert!(!paths.config.exists());
    }

    #[tokio::test]
    async fn a_missing_daemon_keeps_recovery_advice_until_a_mismatch_was_confirmed() {
        let (_root, paths) = fake_daemon::paths();
        let service = paths.config.join("service");
        std::fs::create_dir_all(&service).unwrap();
        std::fs::write(service.join("update.json"), r#"{"phase":"applying"}"#).unwrap();
        let request = |socket| Probe {
            probe_connect_v1: CommandId::new(),
            socket,
        };
        let error = inspect(&paths, request(None))
            .await
            .unwrap_err()
            .to_string();
        assert!(error.contains("quip daemon status"));
        assert!(
            inspect(&paths, request(Some("/other/daemon.sock".into())))
                .await
                .is_err()
        );
        let reply = inspect(&paths, request(Some(paths.socket())))
            .await
            .unwrap();
        assert_eq!(reply.status, Status::Installing);
        assert_eq!(reply.daemon, None);
    }

    #[tokio::test]
    async fn a_dropped_profile_read_only_waits_for_a_confirmed_installation() {
        use tokio::io::{AsyncBufReadExt, BufReader};

        for (known_socket, installing) in [(true, false), (false, true), (true, true)] {
            let (_root, paths) = fake_daemon::paths();
            if installing {
                let service = paths.config.join("service");
                std::fs::create_dir_all(&service).unwrap();
                std::fs::write(service.join("update.json"), r#"{"phase":"applying"}"#).unwrap();
            }
            let socket = paths.socket();
            let daemon = tokio::net::UnixListener::bind(&socket).unwrap();
            let disconnected = tokio::spawn(async move {
                let (stream, _) = daemon.accept().await.unwrap();
                let mut line = String::new();
                BufReader::new(stream).read_line(&mut line).await.unwrap();
                let request: ClientRequest = serde_json::from_str(&line).unwrap();
                assert!(matches!(request.action, ClientAction::GetDisplayProfile));
            });
            let probe = Probe {
                probe_connect_v1: CommandId::new(),
                socket: known_socket.then_some(socket),
            };
            let result = inspect(&paths, probe).await;
            disconnected.await.unwrap();
            if known_socket && installing {
                let reply = result.unwrap();
                assert_eq!(reply.daemon, None);
                assert_eq!(reply.status, Status::Installing);
            } else {
                assert!(result.is_err());
            }
        }
    }

    #[tokio::test]
    async fn a_generic_daemon_error_is_never_interpreted_as_a_version_gap() {
        let (_root, paths) = fake_daemon::paths();
        let daemon = fake_daemon::serve(&paths, |_| {
            Err(ProtocolError::new(
                ErrorCode::InvalidRequest,
                "version mismatch",
            ))
        });
        let probe = Probe {
            probe_connect_v1: CommandId::new(),
            socket: None,
        };
        assert!(inspect(&paths, probe).await.is_err());
        assert_eq!(daemon.await.unwrap().len(), 1);
    }

    #[test]
    fn protocol_reply_requires_a_correlated_last_record_and_a_safe_socket() {
        let mut reply = report(PROTOCOL_VERSION, Status::Disabled);
        let id = reply.id;
        let record = |reply: &Report| {
            format!(
                "banner\n{RECORD}{}\n",
                serde_json::to_string(reply).unwrap()
            )
        };
        let valid = record(&reply);
        assert_eq!(parse(valid.as_bytes(), id).unwrap().need(), Need::Ready);
        assert!(parse(valid.as_bytes(), CommandId::new()).is_err());
        assert!(parse(format!("{valid}trailing\n").as_bytes(), id).is_err());
        assert!(parse(b"", id).is_err());
        let mut forged = serde_json::to_value(&reply).unwrap();
        forged["executable"] = "/tmp/quip".into();
        assert!(parse(format!("{RECORD}{forged}").as_bytes(), id).is_err());
        reply.daemon = None;
        assert!(parse(record(&reply).as_bytes(), id).is_err());
        reply.status = Status::Installing;
        assert_eq!(
            parse(record(&reply).as_bytes(), id).unwrap().need(),
            Need::Remote
        );
        reply.socket = "localhost:bad".into();
        assert!(parse(record(&reply).as_bytes(), id).is_err());
    }

    #[test]
    fn build_hints_are_optional_correlated_and_outside_the_strict_probe() {
        let mut response = report(PROTOCOL_VERSION, Status::Automatic);
        let id = response.id;
        let commit = "a".repeat(40);
        response.build = Some(commit.clone());
        let record = format!("{RECORD}{}\n", serde_json::to_string(&response).unwrap());
        assert_eq!(parse(record.as_bytes(), id).unwrap().build, None);
        let with_hint = |request, value: &str| {
            let bytes = format!("banner\n{}{request} {value}\n{record}", refresh::BUILD);
            parse(bytes.as_bytes(), id).unwrap().build
        };
        assert_eq!(with_hint(id, &commit), Some(commit.clone()));
        assert_eq!(with_hint(CommandId::new(), &commit), None);
        assert_eq!(with_hint(id, "main"), None);
        assert_eq!(with_hint(id, "/local/quip"), None);
        assert_eq!(with_hint(id, &"x".repeat(40)), None);
        assert_eq!(with_hint(id, &format!("{commit} extra")), None);
    }

    #[test]
    fn voluntary_refresh_needs_a_compatible_daemon_and_helper() {
        let mut observed = report(PROTOCOL_VERSION, Status::Disabled);
        assert!(observed.ready_for_refresh());
        observed.status = Status::Installing;
        assert!(!observed.ready_for_refresh());
        observed.status = Status::Automatic;
        observed.daemon = None;
        assert!(!observed.ready_for_refresh());
        observed.daemon = NonZeroU32::new(PROTOCOL_VERSION + 1);
        assert!(!observed.ready_for_refresh());
        observed.version = observed.daemon.unwrap();
        assert!(!observed.ready_for_refresh());
    }

    #[tokio::test]
    async fn a_failed_restart_hint_labels_the_right_host_without_permitting_refresh() {
        let (_root, paths) = fake_daemon::paths();
        let service = paths.config.join("service");
        std::fs::create_dir_all(&service).unwrap();
        std::fs::write(
            service.join("update.json"),
            r#"{"phase":"restoring","restart":true,"before":{"generation":4}}"#,
        )
        .unwrap();
        std::fs::write(
            service.join("owner.json"),
            r#"{"generation":4,"pending":"start_failed","current":{"enabled":false,"inhibited":true}}"#,
        )
        .unwrap();
        let daemon = fake_daemon::serve(&paths, |action| {
            assert!(matches!(action, ClientAction::GetDisplayProfile));
            Ok(ServerResult::DisplayProfile(None))
        });
        let id = CommandId::new();
        let probe = Probe {
            probe_connect_v1: id,
            socket: Some(paths.socket()),
        };
        let reply = inspect(&paths, probe).await.unwrap();
        assert_eq!(daemon.await.unwrap().len(), 1);
        assert_eq!(reply.need(), Need::Ready);
        assert!(reply.failed_restart);
        let record = format!("{RECORD}{}\n", serde_json::to_string(&reply).unwrap());
        let old = parse(record.as_bytes(), id).unwrap();
        assert_eq!(old.status, Status::Installing);
        assert!(!old.failed_restart && !old.ready_for_refresh());
        let wrong = format!("{FAILED_RESTART}{}\n{record}", CommandId::new());
        assert!(!parse(wrong.as_bytes(), id).unwrap().failed_restart);
        for build in [
            String::new(),
            format!("{}{id} {}\n", refresh::BUILD, "a".repeat(40)),
        ] {
            let wire = format!("{FAILED_RESTART}{id}\n{build}{record}");
            let parsed = parse(wire.as_bytes(), id).unwrap();
            assert_eq!(parsed.build.is_some(), !build.is_empty());
            assert!(parsed.failed_restart && !parsed.ready_for_refresh());
            let failure = phase(parsed.status, parsed.failed_restart);
            let normal = phase(Status::Installing, false);
            assert_eq!(
                notice(Some(normal), Some(failure)).unwrap(),
                "Local · installing Quip · Remote · update recovery · daemon start failed"
            );
            assert_eq!(
                notice(Some(failure), None).unwrap(),
                "Local · update recovery · daemon start failed"
            );
        }
    }

    #[tokio::test(start_paused = true)]
    async fn a_handoff_never_switches_installations_or_retries_as_a_legacy_selection() {
        let expected = PathBuf::from("/original/daemon.sock");
        for legacy in [true, false] {
            let result = wait(
                true,
                Some(expected.clone()),
                async |socket| {
                    assert_eq!(socket.as_ref(),Some(&expected));
                    if legacy {
                        Err("SSH could not open Quip. quip: unknown field `probe_connect_v1`, expected one of `version`, `dir`, `chat`, `new` at line 1 column 19".into())
                    } else {
                        Ok(report(PROTOCOL_VERSION, Status::Automatic))
                    }
                },
                async |_| panic!("no verified destination"),
                || panic!("no local change"),
            ).await;
            assert!(result.is_err());
        }
    }

    #[test]
    fn a_new_selection_is_bound_to_the_probed_socket_and_protocol() {
        let paths = RuntimePaths::new("/state", "/config").unwrap();
        let request = Open {
            select_connect_v1: Selection {
                version: PROTOCOL_VERSION,
                dir: Some("~/private".into()),
                chat: Some("exact name".into()),
                new: true,
            },
            socket: paths.socket(),
        };
        let packet = serde_json::to_vec(&request).unwrap();
        assert!(serde_json::from_slice::<Probe>(&packet).is_err());
        assert!(serde_json::from_slice::<Selection>(&packet).is_err());
        let read = || serde_json::from_slice::<Open>(&packet).unwrap();
        let other = RuntimePaths::new("/other", "/config").unwrap();
        assert!(read().selection(&other).is_err());
        let mut target = read().selection(&paths).unwrap();
        assert!(target.new);
        assert_eq!(target.chat.as_deref(), Some("exact name"));
        target.version -= 1;
        assert!(target.validate().is_err());
    }

    #[tokio::test(start_paused = true)]
    async fn remote_catches_up_before_a_single_selection_can_be_sent() {
        let mut responses = [
            report(PROTOCOL_VERSION - 1, Status::Automatic),
            report(PROTOCOL_VERSION - 1, Status::Automatic),
            report(PROTOCOL_VERSION - 1, Status::Building),
            report(PROTOCOL_VERSION - 1, Status::Queued),
            report(PROTOCOL_VERSION, Status::Installing),
            report(PROTOCOL_VERSION, Status::Disabled),
        ];
        responses[4].daemon = None;
        let mut responses = responses.into_iter();
        let mut checks = 0;
        let result = wait(
            false,
            None,
            async |socket| {
                if responses.len() == 6 {
                    assert_eq!(socket, None);
                } else {
                    assert_eq!(socket, Some(PathBuf::from("/remote/daemon.sock")));
                }
                Ok(responses.next().unwrap())
            },
            async |path| {
                assert_eq!(path, Path::new("/remote/daemon.sock"));
                checks += 1;
                Ok(Duration::from_secs(300))
            },
            || panic!("local client already current"),
        )
        .await
        .unwrap();
        assert_eq!(checks, 1);
        assert_eq!(result, Decision::Open(Some("/remote/daemon.sock".into())));
        assert!(responses.next().is_none());
    }

    #[tokio::test(start_paused = true)]
    async fn a_newer_remote_only_waits_for_the_local_verified_replacement() {
        let mut statuses = [Some(Status::Building), Some(Status::Installing), None].into_iter();
        let result = wait(
            true,
            None,
            async |_| Ok(report(PROTOCOL_VERSION + 1, Status::Pinned)),
            async |_| panic!("remote must not change"),
            || statuses.next().unwrap().map(|s| (s, false)),
        )
        .await
        .unwrap();
        assert_eq!(result, Decision::Replace);
        assert!(statuses.next().is_none());
    }

    #[tokio::test(start_paused = true)]
    async fn disabled_or_pinned_hosts_fail_promptly_and_waiting_is_bounded() {
        for (version, status, machine) in [
            (PROTOCOL_VERSION - 1, Status::Disabled, "Remote"),
            (PROTOCOL_VERSION + 1, Status::Pinned, "Local"),
            (PROTOCOL_VERSION - 1, Status::Unmanaged, "Remote"),
            (PROTOCOL_VERSION - 1, Status::AwaitingActivation, "Remote"),
        ] {
            let started = Instant::now();
            let error = wait(
                false,
                None,
                async |_| Ok(report(version, status)),
                async |_| panic!("no update allowed"),
                || Some((status, false)),
            )
            .await
            .unwrap_err()
            .to_string();
            assert!(error.contains(machine) && error.contains(phase(status, false)));
            assert_eq!(started.elapsed(), Duration::ZERO);
        }
        let started = Instant::now();
        let result = wait(
            false,
            None,
            async |_| Ok(report(PROTOCOL_VERSION - 1, Status::Building)),
            async |_| panic!("already building"),
            || panic!("local client already current"),
        )
        .await;
        assert!(result.is_err());
        assert_eq!(started.elapsed(), WAIT_LIMIT);
    }

    #[tokio::test(start_paused = true)]
    async fn a_lost_reply_never_retries_or_falls_back_to_a_legacy_selection() {
        for check in [true, false] {
            let mut attempts = 0;
            let result = wait(
                false,
                None,
                async |_| {
                    attempts += 1;
                    assert_eq!(attempts, 1);
                    if check {
                        Ok(report(PROTOCOL_VERSION - 1, Status::Automatic))
                    } else {
                        Err("no reply".into())
                    }
                },
                async |_| Err("no reply".into()),
                || panic!("no confirmed newer remote"),
            )
            .await;
            assert!(result.is_err());
        }
    }

    #[test]
    fn only_the_legacy_selector_refusal_allows_legacy_connect() {
        let probe = serde_json::to_vec(&Probe {
            probe_connect_v1: CommandId::new(),
            socket: None,
        })
        .unwrap();
        let refusal = serde_json::from_slice::<Selection>(&probe).unwrap_err();
        let error = format!("SSH could not open Quip. quip: {refusal}");
        assert!(legacy(&error), "{error}");
        assert!(!legacy(&format!("{error}\nextra")));
        assert!(!legacy(
            "the local and remote Quip versions are incompatible"
        ));
        assert!(!legacy("Missing remote Quip protocol reply."));
    }

    #[test]
    fn notices_use_local_labels_and_clear_after_the_update() {
        let text = notice(
            Some(phase(Status::Building, false)),
            Some(phase(Status::Queued, false)),
        )
        .unwrap();
        assert!(text.contains("Local · building") && text.contains("Remote · update queued"));
        assert_eq!(notice(None, None), None);
    }
}
