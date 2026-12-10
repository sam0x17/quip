//! What a chat says when it finds no daemon.

use crate::TuiError;
use quip_runtime::{RuntimeError, RuntimePaths, binding};

/// Why a chat could not reach its daemon. A daemon would refuse a state
/// directory bound to other paths, so a missing daemon there names the
/// rebind command instead of suggesting a start.
pub(crate) fn daemon_unavailable(paths: &RuntimePaths, error: RuntimeError) -> TuiError {
    TuiError::Message(match binding::unreachable_mismatch(paths, &error) {
        Some(mismatch) => mismatch.to_string(),
        None => format!("{error}; start quip daemon run --endpoint URL in another terminal"),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io;

    #[test]
    fn a_missing_daemon_on_a_state_directory_bound_elsewhere_names_the_rebind_command() {
        let root = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(root.path()).unwrap();
        let state = root.join("state");
        std::fs::create_dir(&state).unwrap();
        let paths = RuntimePaths::new(&state, root.join("config")).unwrap();
        let message =
            |kind: io::ErrorKind| match daemon_unavailable(&paths, RuntimeError::Io(kind.into())) {
                TuiError::Message(message) => message,
                other => panic!("unexpected error {other}"),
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
}
