//! Negotiate before sending a directory, name or creation request. A
//! protocol refusal on the read-only probe is safe to wait out. Nothing
//! after the selection goes back through this loop.
use super::{Options, Result, STARTUP_TIMEOUT, Selection, automatic, socket_name};
use crate::update_cli::automatic::{self as updates, Status, Watch};
use quip_runtime::{
    Client, RuntimePaths,
    daemon_state::{is_connection_dropped, is_daemon_absent},
};
use quip_types::{
    ClientAction, ClientRequest, CommandId, ErrorCode, PROTOCOL_VERSION, ServerResult,
};
use serde::{Deserialize, Serialize};
use std::{
    num::NonZeroU32,
    path::{Path, PathBuf},
    time::Duration,
};
use tokio::{
    sync::watch,
    time::{Instant, sleep, timeout},
};

const RECORD: &str = "QUIP_CONNECT_PROBE_1 ";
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
}

pub(super) async fn serve(paths: &RuntimePaths, probe: Probe) -> Result<()> {
    let report = inspect(paths, probe).await?;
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
    Ok(Report {
        id: probe.probe_connect_v1,
        socket,
        version: NonZeroU32::new(PROTOCOL_VERSION).expect("nonzero Quip protocol"),
        daemon,
        status: if daemon.is_none() {
            Status::Installing
        } else {
            updates::status(paths)
        },
    })
}

fn parse(bytes: &[u8], id: CommandId) -> Result<Report> {
    let record = std::str::from_utf8(bytes)?
        .lines()
        .next_back()
        .and_then(|line| line.strip_prefix(RECORD))
        .ok_or("Missing remote Quip protocol reply.")?;
    let report: Report = serde_json::from_str(record)?;
    if report.id != id || (report.daemon.is_none() && report.status != Status::Installing) {
        return Err("Unexpected remote Quip protocol reply.".into());
    }
    socket_name(&report.socket)?;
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

fn phase(status: Status) -> &'static str {
    match status {
        Status::Automatic => "waiting for the automatic update",
        Status::Building => "building Quip",
        Status::Queued => "update queued, waiting for idle",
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
    wait(
        has_draft,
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
            crate::reopen::replacement(local)
                .is_none()
                .then(|| updates::status(local))
        },
    )
    .await
}

// Neither callback can submit a selection. The local verifier returns
// None only when there is an installed replacement ready to take over.
async fn wait(
    has_draft: bool,
    mut inspect: impl AsyncFnMut(Option<PathBuf>) -> Result<Report>,
    mut check: impl AsyncFnMut(PathBuf) -> Result<Duration>,
    mut waiting_local: impl FnMut() -> Option<Status>,
) -> Result<Decision> {
    let started = Instant::now();
    let mut socket = None;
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
        let (machine, status) = match need {
            Need::Ready => return Ok(Decision::Open(socket)),
            Need::Local => {
                let Some(status) = waiting_local() else {
                    return Ok(Decision::Replace);
                };
                ("Local Quip", status)
            }
            Need::Remote => ("Remote Quip", report.status),
        };
        if matches!(
            status,
            Status::Pinned | Status::Disabled | Status::Unmanaged | Status::AwaitingActivation
        ) {
            return Err(format!(
                "{machine} is incompatible and {}. Install compatible versions on both machines.",
                phase(status)
            )
            .into());
        }
        let elapsed = started.elapsed();
        if elapsed >= WAIT_LIMIT {
            return Err(format!("{machine} is still incompatible after {} minutes. Check the update with `quip doctor` on that machine.", WAIT_LIMIT.as_secs() / 60).into());
        }
        if last != Some((machine, status)) || reported.elapsed() >= Duration::from_secs(30) {
            let cancel = if has_draft {
                "Draft retained. Ctrl+C to discard and close."
            } else {
                "Ctrl+C to cancel."
            };
            eprintln!(
                "{machine} · {} · {}s elapsed · {cancel}",
                phase(status),
                elapsed.as_secs()
            );
            last = Some((machine, status));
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

fn notice(local: Option<Status>, remote: Option<Status>) -> Option<String> {
    match (local, remote) {
        (None, None) => None,
        (Some(here), None) => Some(format!("Local · {}", phase(here))),
        (None, Some(there)) => Some(format!("Remote · {}", phase(there))),
        (Some(here), Some(there)) => Some(format!(
            "Local · {} · Remote · {}",
            phase(here),
            phase(there)
        )),
    }
}

/// A healthy chat never depends on this observer. Read-only checks use
/// the existing master in batch mode. Drop stale notices on failure.
pub(super) fn watch(
    local: &RuntimePaths,
    options: &Options,
    control: &Path,
    socket: &Path,
    probed: bool,
) -> (Watch, watch::Receiver<Option<String>>) {
    let local = local.clone();
    let mut options = options.clone();
    options.resume(None);
    let control = control.to_owned();
    let socket = socket.to_owned();
    let (tx, rx) = watch::channel(None);
    let observer = Watch::start(RETRY, move || {
        let local = local.clone();
        let options = options.clone();
        let control = control.clone();
        let socket = socket.clone();
        let tx = tx.clone();
        async move {
            let report = if probed {
                timeout(
                    Duration::from_secs(10),
                    probe(&options, &control, Some(socket.clone())),
                )
                .await
                .ok()
                .and_then(Result::ok)
                .filter(|report| report.socket == socket)
            } else {
                None
            };
            let remote = report.as_ref().and_then(|report| {
                matches!(
                    report.status,
                    Status::Building
                        | Status::Queued
                        | Status::Installing
                        | Status::AwaitingActivation
                )
                .then_some(report.status)
            });
            let local = tokio::task::spawn_blocking(move || {
                if report.is_some_and(|report| report.need() == Need::Local) {
                    Some(updates::status(&local))
                } else {
                    updates::activity(&local)
                }
            })
            .await
            .ok()
            .flatten();
            let next = notice(local, remote);
            let busy = next.is_some();
            tx.send_if_modified(|previous| {
                if *previous == next {
                    return false;
                }
                *previous = next;
                true
            });
            if busy { RETRY } else { Duration::from_secs(30) }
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
            async |_| Ok(report(PROTOCOL_VERSION + 1, Status::Pinned)),
            async |_| panic!("remote must not change"),
            || statuses.next().unwrap(),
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
                async |_| Ok(report(version, status)),
                async |_| panic!("no update allowed"),
                || Some(status),
            )
            .await
            .unwrap_err()
            .to_string();
            assert!(error.contains(machine) && error.contains(phase(status)));
            assert_eq!(started.elapsed(), Duration::ZERO);
        }
        let started = Instant::now();
        let result = wait(
            false,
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
        let text = notice(Some(Status::Building), Some(Status::Queued)).unwrap();
        assert!(text.contains("Local · building") && text.contains("Remote · update queued"));
        assert_eq!(notice(None, None), None);
    }
}
