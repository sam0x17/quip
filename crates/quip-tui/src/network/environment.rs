//! What the worker tells the user about a chat's environment snapshot. Only
//! the snapshot file's metadata is read here, never its values.

use quip_runtime::EnvironmentStore;
use quip_types::{ErrorDetail, ProtocolError, Session};
use std::path::Path;

/// The status for a persistent chat with no environment, such as an
/// imported chat never bound.
pub(super) const NOT_BOUND: &str =
    "This chat has no captured environment. Use /env refresh to bind this terminal's environment.";

/// The status for a persistent chat whose snapshot file is gone.
pub(super) const SNAPSHOT_MISSING: &str = "This chat's environment snapshot is missing. Use /env refresh to capture this terminal's environment.";

/// The status shown once a persistent chat is shown when nothing can run in
/// it until it is bound to an environment again. A snapshot that exists but
/// cannot be used is left to the first turn, whose refusal says why.
pub(super) fn attach_warning(state: &Path, session: &Session) -> Option<&'static str> {
    match session.environment {
        None => Some(NOT_BOUND),
        Some(id) if EnvironmentStore::is_missing(state, id) => Some(SNAPSHOT_MISSING),
        Some(_) => None,
    }
}

/// The daemon's message for a command refused because the chat's snapshot
/// cannot be used. It names the recovery, so it is shown as it is, without
/// the error code. `None` for any other refusal.
pub(super) fn unavailable(error: &ProtocolError) -> Option<String> {
    matches!(
        error.detail,
        Some(ErrorDetail::EnvironmentUnavailable { .. })
    )
    .then(|| error.message.clone())
}

#[cfg(test)]
mod tests {
    use super::*;
    use quip_types::{BranchId, EnvironmentId, EnvironmentProblem, ErrorCode, SessionId};
    use std::os::unix::fs::PermissionsExt;

    #[test]
    fn a_chat_without_a_usable_snapshot_file_is_named_and_others_are_not() {
        let directory = tempfile::tempdir().unwrap();
        std::fs::set_permissions(directory.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
        let state = directory.path();
        let id = SessionId::new();
        let mut session = Session {
            id,
            root_id: id,
            parent_id: None,
            copied_from: None,
            cwd: "/".into(),
            name: "chat".into(),
            environment: None,
            active_branch: BranchId::new(),
            metadata_revision: 1,
            created_at: 1,
            updated_at: 1,
            archived: false,
            binding: None,
        };
        assert_eq!(attach_warning(state, &session), Some(NOT_BOUND));
        session.environment = Some(EnvironmentId::new());
        assert_eq!(attach_warning(state, &session), Some(SNAPSHOT_MISSING));
        let store = EnvironmentStore::open(state).unwrap();
        let id = store.save([("KEY".into(), "value".into())]).unwrap();
        session.environment = Some(id);
        assert_eq!(attach_warning(state, &session), None);
        store.discard(id).unwrap();
        assert_eq!(attach_warning(state, &session), Some(SNAPSHOT_MISSING));
    }

    #[test]
    fn only_an_environment_refusal_is_shown_without_its_code() {
        let message = "This chat has no captured environment. Run /env refresh in the TUI or `quip session refresh-env ID`.";
        let error = ProtocolError::new(ErrorCode::InvalidRequest, message);
        assert_eq!(unavailable(&error), None);
        let error = error.with_detail(ErrorDetail::EnvironmentUnavailable {
            session_id: SessionId::new(),
            environment: None,
            problem: EnvironmentProblem::NotBound,
        });
        assert_eq!(unavailable(&error).as_deref(), Some(message));
    }
}
