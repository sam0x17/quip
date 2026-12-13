//! The CLI-wide exit codes, shared by every command.
//!
//! Print mode keeps its own meanings for 2 to 5 (paused, blocked,
//! interrupted, cancelled); 3 means blocked or unusable everywhere. Every
//! command that needs a running daemon exits 8 (`Unreachable`) when none
//! answers.

use crate::print::PrintExitError;
use quip_models::{download::DownloadError, mirror::FetchError};
use quip_runtime::daemon_state::{DaemonTransition, daemon_transition};
use quip_runtime::{Client, RuntimeError, RuntimePaths};
use quip_types::{ErrorCode, ProtocolError};
use std::{error::Error, fmt, io};

/// Process exit codes. `AuthRejected` is reserved for external providers.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[allow(dead_code)]
pub enum ExitCode {
    /// Done.
    Ok,
    /// An error, with a message on stderr.
    Error,
    /// A usage error (clap); in print mode, the run paused.
    Usage,
    /// Blocked or unusable: the daemon refused, the target cannot be used,
    /// or Pirate Face lists a model only for signed-in users.
    Blocked,
    /// Print mode only: the run was interrupted.
    Interrupted,
    /// Print mode only: the run was cancelled.
    Cancelled,
    /// A choice is needed and there is no TTY or `--yes`.
    ChoiceNeeded,
    /// Not found: an external store, a session id, a file, or a model file
    /// Pirate Face does not mirror.
    NotFound,
    /// A provider endpoint or the daemon is unreachable, or no source could
    /// serve a model download.
    Unreachable,
    /// A provider rejected the credentials.
    AuthRejected,
    /// This client received Ctrl-C.
    CtrlC,
    HungUp,
    Terminated,
}

impl ExitCode {
    #[cfg(test)]
    pub const ALL: [Self; 13] = [
        Self::Ok,
        Self::Error,
        Self::Usage,
        Self::Blocked,
        Self::Interrupted,
        Self::Cancelled,
        Self::ChoiceNeeded,
        Self::NotFound,
        Self::Unreachable,
        Self::AuthRejected,
        Self::CtrlC,
        Self::HungUp,
        Self::Terminated,
    ];

    pub fn code(self) -> i32 {
        match self {
            Self::Ok => 0,
            Self::Error => 1,
            Self::Usage => 2,
            Self::Blocked => 3,
            Self::Interrupted => 4,
            Self::Cancelled => 5,
            Self::ChoiceNeeded => 6,
            Self::NotFound => 7,
            Self::Unreachable => 8,
            Self::AuthRejected => 9,
            Self::CtrlC => 130,
            Self::HungUp => 129,
            Self::Terminated => 143,
        }
    }
}

/// An error that ends the process with a chosen exit code. `main` prints the
/// message after `quip: ` and exits with the code.
#[derive(Debug)]
pub struct CliExit {
    code: ExitCode,
    message: String,
}

impl CliExit {
    pub fn new(code: ExitCode, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
        }
    }

    pub fn code(&self) -> ExitCode {
        self.code
    }
}

impl fmt::Display for CliExit {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl Error for CliExit {}

/// What a command that needs the daemon reports when none is running.
pub const NO_DAEMON: &str =
    "quip daemon is unavailable; start `quip daemon run --endpoint <chat-completions-url>` first";

/// Whether connecting failed because no daemon listens at the socket.
pub fn is_no_daemon(error: &RuntimeError) -> bool {
    matches!(error, RuntimeError::Io(error)
        if matches!(error.kind(), io::ErrorKind::NotFound | io::ErrorKind::ConnectionRefused))
}

/// A connection error as a command reports it: no daemon listening exits 8.
/// A daemon would refuse a state directory bound to other paths, so a
/// missing daemon there names the rebind command instead of a start.
pub fn connect_error(paths: &RuntimePaths, error: RuntimeError) -> Box<dyn Error> {
    if let Some(mismatch) = quip_runtime::binding::unreachable_mismatch(paths, &error) {
        return Box::new(CliExit::new(ExitCode::Unreachable, mismatch.to_string()));
    }
    if !is_no_daemon(&error) {
        return Box::new(error);
    }
    // A daemon that a user service runs is started with the service, not
    // in the foreground.
    match daemon_transition(paths) {
        DaemonTransition::NoService => Box::new(CliExit::new(ExitCode::Unreachable, NO_DAEMON)),
        transition => Box::new(CliExit::new(
            ExitCode::Unreachable,
            format!("{error}; {}", transition.advice()),
        )),
    }
}

/// Connects to the running daemon; with none listening, the error exits 8.
pub async fn connect(paths: &RuntimePaths) -> Result<Client, Box<dyn Error>> {
    Client::connect(paths)
        .await
        .map_err(|error| connect_error(paths, error))
}

/// A daemon's refusal as a command exits with it: 7 for an unknown chat or
/// snapshot, 3 when the request cannot be used, as when it is invalid, stale
/// or unreadable to the daemon, and 1 when the daemon is busy or failed. The
/// message is the daemon's, without its error code.
pub fn refusal(error: ProtocolError) -> Box<dyn Error> {
    let code = match error.code {
        ErrorCode::NotFound => ExitCode::NotFound,
        ErrorCode::InvalidRequest | ErrorCode::Conflict | ErrorCode::VersionMismatch => {
            ExitCode::Blocked
        }
        ErrorCode::Busy | ErrorCode::Internal => ExitCode::Error,
    };
    CliExit::new(code, error.message).into()
}

/// The exit code for an error returned from a command.
pub fn code_for(error: &(dyn Error + 'static)) -> ExitCode {
    if let Some(exit) = error.downcast_ref::<CliExit>() {
        return exit.code();
    }
    if let Some(quip_tui::TuiError::Unreachable(_)) = error.downcast_ref::<quip_tui::TuiError>() {
        return ExitCode::Unreachable;
    }
    if let Some(print) = error.downcast_ref::<PrintExitError>() {
        return print.exit_code();
    }
    if let Some(fetch) = error.downcast_ref::<FetchError>() {
        return fetch_code(fetch);
    }
    if matches!(
        error.downcast_ref::<DownloadError>(),
        Some(DownloadError::Cancelled)
    ) {
        return ExitCode::CtrlC;
    }
    ExitCode::Error
}

/// The exit code of a model download, which may have continued from the
/// Pirate Face swarm.
pub fn fetch_code(error: &FetchError) -> ExitCode {
    match error {
        FetchError::Cancelled
        | FetchError::Source {
            error: DownloadError::Cancelled,
            ..
        } => ExitCode::CtrlC,
        FetchError::NotMirrored { .. } => ExitCode::NotFound,
        FetchError::LicenceRequired { .. } => ExitCode::Blocked,
        // Hugging Face failed with the fallback off, Pirate Face is down, or
        // the swarm sent nothing: no source could serve the files.
        FetchError::Source {
            reason: Some(_), ..
        }
        | FetchError::MirrorUnavailable { .. }
        | FetchError::NoPeers { .. }
        | FetchError::Stalled { .. } => ExitCode::Unreachable,
        // Integrity failures, local errors and Hugging Face failures that do
        // not allow a mirror.
        FetchError::Source { reason: None, .. }
        | FetchError::MirrorIntegrity { .. }
        | FetchError::DuplicateContent { .. }
        | FetchError::Swarm(_) => ExitCode::Error,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use quip_types::RunState;

    #[test]
    fn codes_match_the_documented_table() {
        let codes: Vec<i32> = ExitCode::ALL.iter().map(|code| code.code()).collect();
        assert_eq!(codes, [0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 130, 129, 143]);
    }

    #[test]
    fn a_daemon_refusal_exits_by_its_code_with_its_message() {
        for (code, exit) in [
            (ErrorCode::NotFound, ExitCode::NotFound),
            (ErrorCode::InvalidRequest, ExitCode::Blocked),
            (ErrorCode::Conflict, ExitCode::Blocked),
            (ErrorCode::VersionMismatch, ExitCode::Blocked),
            (ErrorCode::Busy, ExitCode::Error),
            (ErrorCode::Internal, ExitCode::Error),
        ] {
            let refused = refusal(ProtocolError::new(code, "refused"));
            assert_eq!(code_for(refused.as_ref()), exit, "{code:?}");
            assert_eq!(refused.to_string(), "refused");
        }
    }

    #[test]
    fn every_cli_exit_keeps_its_code() {
        for code in ExitCode::ALL {
            let error: Box<dyn Error> = Box::new(CliExit::new(code, "message"));
            assert_eq!(code_for(error.as_ref()), code);
            assert_eq!(error.to_string(), "message");
        }
    }

    #[test]
    fn print_states_keep_their_print_mode_codes() {
        let cases = [
            (Some(RunState::Completed), false, ExitCode::Ok),
            (Some(RunState::Paused), false, ExitCode::Usage),
            (Some(RunState::Blocked), false, ExitCode::Blocked),
            (Some(RunState::Interrupted), false, ExitCode::Interrupted),
            (Some(RunState::Cancelled), false, ExitCode::Cancelled),
            (Some(RunState::Running), false, ExitCode::Error),
            (Some(RunState::Waiting), false, ExitCode::Error),
            (None, false, ExitCode::Error),
            (None, true, ExitCode::CtrlC),
            (Some(RunState::Completed), true, ExitCode::CtrlC),
        ];
        for (state, user_interrupt, expected) in cases {
            let error: Box<dyn Error> = Box::new(PrintExitError::for_test(state, user_interrupt));
            assert_eq!(
                code_for(error.as_ref()),
                expected,
                "{state:?} {user_interrupt}"
            );
        }
    }

    /// Runtime paths in a fresh temporary directory, with no binding yet.
    fn unbound_paths() -> (tempfile::TempDir, std::path::PathBuf, RuntimePaths) {
        let directory = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(directory.path()).unwrap();
        let state = root.join("state");
        std::fs::create_dir(&state).unwrap();
        let paths = RuntimePaths::new(&state, root.join("config")).unwrap();
        (directory, root, paths)
    }

    #[test]
    fn no_daemon_exits_8_and_other_connection_errors_exit_1() {
        let (_directory, _root, paths) = unbound_paths();
        for kind in [io::ErrorKind::NotFound, io::ErrorKind::ConnectionRefused] {
            let error = connect_error(&paths, RuntimeError::Io(kind.into()));
            assert_eq!(code_for(error.as_ref()), ExitCode::Unreachable);
            assert_eq!(error.to_string(), NO_DAEMON);
        }
        let denied = connect_error(
            &paths,
            RuntimeError::Io(io::ErrorKind::PermissionDenied.into()),
        );
        assert_eq!(code_for(denied.as_ref()), ExitCode::Error);
        let foreign = connect_error(&paths, RuntimeError::ForeignPeer);
        assert_eq!(code_for(foreign.as_ref()), ExitCode::Error);
        // A file that is missing is not a missing daemon.
        let missing: Box<dyn Error> = Box::new(RuntimeError::Io(io::ErrorKind::NotFound.into()));
        assert_eq!(code_for(missing.as_ref()), ExitCode::Error);
        let chat: Box<dyn Error> = Box::new(quip_tui::TuiError::Unreachable("gone".into()));
        assert_eq!(code_for(chat.as_ref()), ExitCode::Unreachable);
    }

    #[test]
    fn model_downloads_exit_with_the_documented_codes() {
        use quip_models::{
            download::{FallbackReason, TransportFailure},
            mirror::{
                api::Outage,
                plan::LicenceGate,
                swarm::{IntegrityCause, NoPeersDetail, SwarmError},
            },
        };
        use std::time::Duration;
        let reason = || FallbackReason::AuthenticationRequired {
            host: "huggingface.co".into(),
            status: 403,
            redirected: false,
            failures: 1,
        };
        let cases = [
            (FetchError::Cancelled, ExitCode::CtrlC),
            (
                FetchError::Source {
                    reason: None,
                    error: DownloadError::Cancelled,
                },
                ExitCode::CtrlC,
            ),
            (
                FetchError::NotMirrored {
                    model: "m".into(),
                    reason: reason(),
                    missing: Vec::new(),
                    found_in: Vec::new(),
                },
                ExitCode::NotFound,
            ),
            (
                FetchError::LicenceRequired {
                    repository: "org/model".into(),
                    gate: LicenceGate::NoTorrent,
                },
                ExitCode::Blocked,
            ),
            (
                FetchError::Source {
                    reason: Some(reason()),
                    error: DownloadError::HttpStatus(403),
                },
                ExitCode::Unreachable,
            ),
            (
                FetchError::MirrorUnavailable {
                    reason: reason(),
                    outage: Outage::Transport(TransportFailure::Dns),
                },
                ExitCode::Unreachable,
            ),
            (
                FetchError::NoPeers {
                    model: "m".into(),
                    detail: NoPeersDetail::NoneFound,
                    listed_seeders: 0,
                    waited: Duration::from_secs(120),
                },
                ExitCode::Unreachable,
            ),
            (
                FetchError::Stalled {
                    model: "m".into(),
                    live: 1,
                    seeders: 0,
                    available: 1,
                    total: 2,
                    waited: Duration::from_secs(600),
                },
                ExitCode::Unreachable,
            ),
            (
                FetchError::Source {
                    reason: None,
                    error: DownloadError::DigestMismatch,
                },
                ExitCode::Error,
            ),
            (
                FetchError::Source {
                    reason: None,
                    error: DownloadError::HttpStatus(404),
                },
                ExitCode::Error,
            ),
            (
                FetchError::MirrorIntegrity {
                    path: "a.bin".into(),
                    repository: "org/model".into(),
                    infohash: "0".repeat(40),
                    cause: IntegrityCause::DigestMismatch,
                    kept: 0,
                    unlisted: None,
                },
                ExitCode::Error,
            ),
            (
                FetchError::DuplicateContent {
                    model: "m".into(),
                    first: "a".into(),
                    second: "b".into(),
                },
                ExitCode::Error,
            ),
            (
                FetchError::Swarm(SwarmError::Session("no address family".into())),
                ExitCode::Error,
            ),
        ];
        for (error, expected) in cases {
            let message = error.to_string();
            let error: Box<dyn Error> = Box::new(error);
            assert_eq!(code_for(error.as_ref()), expected, "{message}");
        }
    }

    #[test]
    fn a_missing_daemon_on_a_state_directory_bound_elsewhere_exits_8_with_the_rebind_command() {
        let (_directory, root, paths) = unbound_paths();
        // binding.json written by a daemon whose state directory was elsewhere.
        std::fs::write(
            paths.state.join("binding.json"),
            serde_json::json!({
                "application": "quip",
                "version": 1,
                "state": root.join("old-state"),
                "config": root.join("config"),
            })
            .to_string(),
        )
        .unwrap();
        let rebind = format!(
            "If you moved it, stop Quip and run: quip --state-dir {} --config-dir {} daemon \
             rebind --offline",
            paths.state.display(),
            root.join("config").display()
        );
        for kind in [io::ErrorKind::NotFound, io::ErrorKind::ConnectionRefused] {
            let error = connect_error(&paths, RuntimeError::Io(kind.into()));
            assert_eq!(code_for(error.as_ref()), ExitCode::Unreachable);
            assert!(error.to_string().ends_with(&rebind), "{error}");
        }
        // A daemon this user cannot reach is not missing.
        let denied = connect_error(
            &paths,
            RuntimeError::Io(io::ErrorKind::PermissionDenied.into()),
        );
        assert_eq!(code_for(denied.as_ref()), ExitCode::Error);
    }

    #[test]
    fn other_errors_exit_1_and_a_cancelled_download_exits_130() {
        let plain: Box<dyn Error> = "plain".into();
        assert_eq!(code_for(plain.as_ref()), ExitCode::Error);
        let cancelled: Box<dyn Error> = Box::new(quip_models::download::DownloadError::Cancelled);
        assert_eq!(code_for(cancelled.as_ref()), ExitCode::CtrlC);
    }
}
