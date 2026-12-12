//! What a chat says when it finds no daemon.

use crate::TuiError;
use quip_runtime::daemon_state::{self, DaemonTransition, DaemonUnavailableOr};
use quip_runtime::{RuntimeError, RuntimePaths, binding};
use std::io;

/// Why a chat could not reach its daemon. No daemon listening is
/// `Unreachable` (exit 8). A daemon would refuse a state directory bound to
/// other paths, so a missing daemon there names the rebind command instead
/// of suggesting a start.
pub(crate) fn daemon_unavailable(paths: &RuntimePaths, error: RuntimeError) -> TuiError {
    if let Some(mismatch) = binding::unreachable_mismatch(paths, &error) {
        return TuiError::Unreachable(mismatch.to_string());
    }
    if let Some(advice) = service_advice(paths, &error) {
        return TuiError::Unreachable(format!("{error}; {advice}"));
    }
    let missing = matches!(&error, RuntimeError::Io(io)
        if matches!(io.kind(), io::ErrorKind::NotFound | io::ErrorKind::ConnectionRefused));
    let message = format!("{error}; start quip daemon run --endpoint URL in another terminal");
    if missing {
        TuiError::Unreachable(message)
    } else {
        TuiError::Message(message)
    }
}

/// A launch that waited for the daemon and gave up: an installed service
/// says what to do with it, and only a missing service suggests a
/// foreground daemon.
pub(crate) fn launch_unavailable(paths: &RuntimePaths, error: DaemonUnavailableOr) -> TuiError {
    let error = error.into_runtime();
    // A daemon that does not accept within the attempt's limit is
    // unreachable too (exit 8).
    if matches!(&error, RuntimeError::Io(io) if io.kind() == io::ErrorKind::TimedOut) {
        return TuiError::Unreachable(format!(
            "{error}; start quip daemon run --endpoint URL in another terminal"
        ));
    }
    daemon_unavailable(paths, error)
}

/// What to do about a missing daemon that a user service should run, or
/// `None` without a service or for another error.
fn service_advice(paths: &RuntimePaths, error: &RuntimeError) -> Option<&'static str> {
    if !daemon_state::is_daemon_absent(error) {
        return None;
    }
    match daemon_state::daemon_transition(paths) {
        DaemonTransition::NoService => None,
        transition => Some(transition.advice()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_missing_daemon_on_a_state_directory_bound_elsewhere_exits_8_with_the_rebind_command() {
        let root = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(root.path()).unwrap();
        let state = root.join("state");
        std::fs::create_dir(&state).unwrap();
        let paths = RuntimePaths::new(&state, root.join("config")).unwrap();
        // No daemon listening exits 8 (`Unreachable`); any other error 1.
        let message =
            |kind: io::ErrorKind| match daemon_unavailable(&paths, RuntimeError::Io(kind.into())) {
                TuiError::Unreachable(message) if kind != io::ErrorKind::PermissionDenied => {
                    message
                }
                TuiError::Message(message) if kind == io::ErrorKind::PermissionDenied => message,
                other => panic!("unexpected error {other:?} for {kind:?}"),
            };
        let start = |problem: &str| {
            format!("{problem}; start quip daemon run --endpoint URL in another terminal")
        };
        let refused = io::Error::from(io::ErrorKind::ConnectionRefused).to_string();
        assert_eq!(message(io::ErrorKind::ConnectionRefused), start(&refused));

        // binding.json written by a daemon whose state directory was elsewhere.
        std::fs::write(
            state.join("binding.json"),
            serde_json::json!({
                "application": "quip",
                "version": 1,
                "state": root.join("old-state"),
                "config": root.join("config"),
            })
            .to_string(),
        )
        .unwrap();
        for kind in [io::ErrorKind::NotFound, io::ErrorKind::ConnectionRefused] {
            let text = message(kind);
            assert!(
                text.ends_with(&format!(
                    "If you moved it, stop Quip and run: quip --state-dir {} --config-dir {} \
                     daemon rebind --offline",
                    state.display(),
                    root.join("config").display()
                )),
                "{text}"
            );
        }
        // A daemon this user cannot reach is not missing.
        let denied = io::Error::from(io::ErrorKind::PermissionDenied).to_string();
        assert_eq!(message(io::ErrorKind::PermissionDenied), start(&denied));
    }

    #[test]
    fn a_missing_daemon_of_an_installed_service_says_what_to_do_with_the_service() {
        let root = tempfile::tempdir().unwrap();
        let paths =
            RuntimePaths::new(root.path().join("state"), root.path().join("config")).unwrap();
        let service = paths.config.join("service");
        std::fs::create_dir_all(&service).unwrap();
        let owner = |enabled: bool| {
            std::fs::write(
                service.join("owner.json"),
                serde_json::json!({
                    "current": {"installed": true, "enabled": enabled, "inhibited": !enabled},
                    "pending": null,
                })
                .to_string(),
            )
            .unwrap();
        };
        let missing = || RuntimeError::Io(io::ErrorKind::NotFound.into());
        let message = |error| match daemon_unavailable(&paths, error) {
            TuiError::Unreachable(message) => message,
            other => panic!("unexpected error {other:?}"),
        };
        owner(false);
        assert!(
            message(missing()).ends_with("; the Quip daemon is stopped; run `quip start`"),
            "{}",
            message(missing())
        );
        owner(true);
        assert!(
            message(missing())
                .ends_with("; the Quip daemon did not come back; run `quip doctor` to see why"),
            "{}",
            message(missing())
        );
        let timed_out = DaemonUnavailableOr::Other(RuntimeError::Io(io::Error::new(
            io::ErrorKind::TimedOut,
            "timed out connecting to the Quip daemon at /state/daemon.sock",
        )));
        assert!(matches!(
            launch_unavailable(&paths, timed_out),
            TuiError::Unreachable(message) if message == "timed out connecting to the Quip daemon at /state/daemon.sock; start quip daemon run --endpoint URL in another terminal"
        ));
    }
}
