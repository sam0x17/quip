//! What the worker tells the user about a chat's environment snapshot. Only
//! the snapshot file's metadata is read here, never its values.

use quip_runtime::EnvironmentStore;
use quip_types::Session;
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

#[cfg(test)]
mod tests {
    use super::*;
    use quip_types::{BranchId, EnvironmentId, SessionId};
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
}
