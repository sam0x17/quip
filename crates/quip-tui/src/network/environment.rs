//! What the worker tells the user about a chat's environment snapshot, and
//! `/env refresh`, which binds the chat to this terminal's environment.
//!
//! The attach warnings read only the snapshot file's metadata. `/env` loads
//! the snapshot to compare it with this process's environment by name; the
//! values are dropped here and only counts leave this module. A refresh
//! captures a new snapshot and deletes it again only after a refusal that
//! shows the change did not commit, as `quip session refresh-env` does.

use super::{
    After, Pending, TuiError, Update, Worker,
    directory::{definite, stale_revision},
    refusal,
};
use quip_runtime::EnvironmentStore;
use quip_types::{
    ClientAction, Command, CommandRequest, CommandResult, EnvironmentId, EnvironmentProblem,
    ErrorDetail, ProtocolError, Revision, Session, SessionId,
};
use std::{ffi::OsString, path::Path};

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

/// The status after a refresh refused for this terminal's `SHELL`.
pub(super) const INVALID_SHELL: &str =
    "This terminal's SHELL is not an existing absolute file; the environment was not refreshed.";

/// The status after a refresh refused twice because another client changed
/// the chat.
pub(super) const CHAT_CHANGED: &str = "Chat changed; run /env refresh again.";

/// What `/env` shows of a chat's environment, worked out in this client.
pub(crate) struct EnvironmentReport {
    /// The chat as read for the report.
    pub(crate) session: Session,
    pub(crate) snapshot: SnapshotState,
}

/// How a chat's snapshot compares with this terminal's environment. It holds
/// counts, never a variable's name or value.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum SnapshotState {
    /// The chat has no snapshot, such as an imported chat never bound.
    NotBound,
    /// The snapshot cannot be used: missing, not a private file of this
    /// user, or not one this build can read.
    Unusable(EnvironmentProblem),
    /// The snapshot's variables, and how many names this terminal adds,
    /// removes or sets to another value.
    Loaded { variables: usize, differing: usize },
}

/// How snapshot `environment` in state directory `state` compares with
/// `current` by name.
pub(crate) fn compare(
    state: &Path,
    environment: Option<EnvironmentId>,
    current: Vec<(OsString, OsString)>,
) -> SnapshotState {
    let Some(id) = environment else {
        return SnapshotState::NotBound;
    };
    match EnvironmentStore::open(state).and_then(|store| store.diff_names(id, current)) {
        Ok(diff) => SnapshotState::Loaded {
            variables: diff.snapshot,
            differing: diff.differing(),
        },
        Err(error) => SnapshotState::Unusable(EnvironmentStore::problem(&error)),
    }
}

/// A refresh being committed, with the snapshot captured for it.
pub(super) struct Refresh {
    session_id: SessionId,
    snapshot: EnvironmentId,
    /// The chat was read again once after a revision conflict.
    retried: bool,
    /// An attempt of the command being sent got no reply, so the daemon may
    /// have committed it.
    unanswered: bool,
}

impl Refresh {
    /// The command was sent and no reply came; it is sent again as is.
    pub(super) fn went_unanswered(&mut self) {
        self.unanswered = true;
    }
}

/// The status for a committed refresh. A running turn keeps the snapshot it
/// started with; a paused one resumes with the new one.
fn refreshed(session: &Session, descendants: usize, live_run: bool) -> String {
    let mut message = format!(
        "Environment refreshed (revision {}). {}",
        session.environment_revision(),
        if live_run {
            "It applies after the current turn."
        } else {
            "It applies from the next turn."
        }
    );
    if descendants > 0 {
        message.push_str(&format!(" Also updated {descendants} agent(s)."));
    }
    message
}

impl Worker {
    /// `/env`: the chat as the daemon has it now, and its snapshot compared
    /// with this process's environment.
    pub(super) async fn show_environment(&mut self, id: SessionId) -> Result<(), TuiError> {
        let session = self.session(id).await?;
        let (state, environment) = (self.paths.state.clone(), session.environment);
        let snapshot = tokio::task::spawn_blocking(move || {
            compare(&state, environment, EnvironmentStore::current_variables())
        })
        .await
        .map_err(|_| TuiError::Message("the environment comparison stopped".into()))?;
        self.emit(Update::Environment(Box::new(EnvironmentReport {
            session,
            snapshot,
        })))
        .await;
        Ok(())
    }

    /// A move must never discard a snapshot, even after a refusal. Reuse
    /// the existing binding and use the displayed revision as the guard.
    pub(super) async fn move_chat(
        &mut self,
        id: SessionId,
        revision: Revision,
        path: std::path::PathBuf,
        draft: String,
    ) -> Result<(), TuiError> {
        let directory = tokio::task::spawn_blocking(move || {
            std::fs::canonicalize(path)
                .ok()
                .filter(|path| path.is_dir())
                .and_then(|path| path.into_os_string().into_string().ok())
        })
        .await
        .map_err(|_| TuiError::Message("Directory check stopped.".into()))?;
        let reject = |message: &str| Update::Error {
            message: message.to_owned(),
            draft: Some(draft.clone()),
        };
        let Some(cwd) = directory else {
            self.emit(reject(
                "Choose an existing, accessible directory with a UTF-8 path.",
            ))
            .await;
            return Ok(());
        };
        let moving_draft = self.blank_draft(id)
            && self.opened.is_some_and(|(owner, _)| owner == id)
            && self.pending.is_none()
            && self.pending_attach.is_none();
        let Some(chat) = self.attached.as_ref().filter(|s| {
            s.id == id
                && (self.private_scope.is_none() || moving_draft)
                && s.metadata_revision == revision
        }) else {
            self.emit(reject(
                "Chat changed. Check the current chat before using /move again.",
            ))
            .await;
            return Ok(());
        };
        if chat.parent_id.is_some() {
            self.emit(reject(
                "An agent's workspace is assigned by its parent chat.",
            ))
            .await;
            return Ok(());
        }
        if chat.cwd == cwd
            && chat
                .binding
                .as_ref()
                .is_none_or(|b| b.cwd_override.is_none())
        {
            self.emit(Update::MoveUnchanged(format!(
                "This chat is already in {cwd}."
            )))
            .await;
            return Ok(());
        }
        if moving_draft {
            match self.moved_preview(&cwd, &chat.name).await {
                Ok((client, target, creation)) => {
                    let owner = self.client.replace(client);
                    self.retain_draft(id, owner, Some(draft));
                    self.private_scope = Some(target);
                    self.opened = Some((target, creation));
                    self.fresh.id = Some(target);
                    self.trust.moved_draft(target);
                    self.directory.moved = Some((target, cwd, false));
                    return self.attach(target).await;
                }
                Err(error) => {
                    self.emit(reject(&format!("Could not move the draft. {error}")))
                        .await;
                    return Ok(());
                }
            }
        }
        let Some(environment) = chat.environment else {
            self.emit(reject(NOT_BOUND)).await;
            return Ok(());
        };
        self.pending = Some(Pending {
            action: ClientAction::SessionEnvironment(Box::new(CommandRequest::new(
                Command::RefreshSessionEnvironment {
                    session_id: id,
                    expected_revision: revision,
                    environment,
                    cwd: Some(cwd.clone()),
                    descendants: false,
                },
            ))),
            after: After::Move {
                session_id: id,
                environment,
                cwd,
                draft,
            },
        });
        self.finish_pending().await
    }

    /// `/env refresh`: capture this process's environment and bind the chat
    /// to it, with the agent chats that share its snapshot, from its next
    /// turn. The chat is read again first for its revision.
    pub(super) async fn refresh_environment(&mut self, id: SessionId) -> Result<(), TuiError> {
        if self.private_scope.is_some() {
            self.emit(Update::Error {
                message: "Only saved chats can refresh their environment.".into(),
                draft: None,
            })
            .await;
            return Ok(());
        }
        let session = self.session(id).await?;
        let snapshot =
            EnvironmentStore::open(&self.paths.state).and_then(|store| store.capture_current())?;
        self.commit_refresh(
            Refresh {
                session_id: id,
                snapshot,
                retried: false,
                unanswered: false,
            },
            session.metadata_revision,
        )
        .await
    }

    async fn commit_refresh(
        &mut self,
        refresh: Refresh,
        expected_revision: Revision,
    ) -> Result<(), TuiError> {
        self.stage_refresh(refresh, expected_revision);
        self.finish_pending().await
    }

    /// Makes the refresh command pending.
    fn stage_refresh(&mut self, mut refresh: Refresh, expected_revision: Revision) {
        // Each call sends a new command.
        refresh.unanswered = false;
        let action = ClientAction::SessionEnvironment(Box::new(CommandRequest::new(
            Command::RefreshSessionEnvironment {
                session_id: refresh.session_id,
                expected_revision,
                environment: refresh.snapshot,
                cwd: None,
                descendants: true,
            },
        )));
        self.pending = Some(Pending {
            action,
            after: After::Refresh(Box::new(refresh)),
        });
    }

    /// The daemon refused the refresh. A chat another client changed is read
    /// again and tried once more. Any other refusal is final, and deletes the
    /// new snapshot unless the refresh may have committed after all. True
    /// when a new attempt is pending, for the caller to send.
    pub(super) async fn refresh_refused(
        &mut self,
        mut refresh: Refresh,
        error: ProtocolError,
    ) -> Result<bool, TuiError> {
        let definite = definite(&error, refresh.unanswered);
        if definite && stale_revision(&error) && !refresh.retried {
            match self.session(refresh.session_id).await {
                Ok(session) => {
                    refresh.retried = true;
                    self.stage_refresh(refresh, session.metadata_revision);
                    return Ok(true);
                }
                Err(error) => {
                    self.discard_snapshot(refresh.snapshot);
                    self.error(error, None).await;
                    return Ok(false);
                }
            }
        }
        let message = if !definite {
            // The chat may be bound to the snapshot now: purge removes it
            // once nothing uses it.
            format!(
                "{}. The refresh may have committed; check /env before refreshing again.",
                refusal(&error).trim_end_matches('.')
            )
        } else {
            self.discard_snapshot(refresh.snapshot);
            if stale_revision(&error) {
                CHAT_CHANGED.into()
            } else if matches!(
                error.detail,
                Some(ErrorDetail::EnvironmentUnavailable {
                    problem: EnvironmentProblem::InvalidShell,
                    ..
                })
            ) {
                INVALID_SHELL.into()
            } else {
                refusal(&error)
            }
        };
        self.emit(Update::Error {
            message,
            draft: None,
        })
        .await;
        Ok(false)
    }

    /// The refresh committed. The chat shown takes the new binding at once,
    /// and the status says when it applies.
    pub(super) async fn refresh_done(
        &mut self,
        refresh: Refresh,
        result: CommandResult,
    ) -> Result<(), TuiError> {
        let CommandResult::EnvironmentBound {
            session,
            descendants,
            live_run,
        } = result
        else {
            return Err(TuiError::Message(
                "daemon receipt does not match the requested operation".into(),
            ));
        };
        if session.id != refresh.session_id {
            return Err(TuiError::Message(
                "daemon receipt does not match the requested operation".into(),
            ));
        }
        let message = refreshed(&session, descendants.len(), live_run);
        if self
            .attached
            .as_ref()
            .is_some_and(|attached| attached.id == session.id)
        {
            #[cfg(test)]
            {
                self.review_lifetime = None;
            }
            self.attached = Some(session.clone());
            self.emit(Update::Session(session)).await;
        }
        self.emit(Update::EnvironmentRefreshed(message)).await;
        Ok(())
    }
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

    #[test]
    fn a_snapshot_is_compared_with_an_environment_by_name() {
        let directory = tempfile::tempdir().unwrap();
        std::fs::set_permissions(directory.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
        let store = EnvironmentStore::open(directory.path()).unwrap();
        let pairs = |pairs: &[(&str, &str)]| -> Vec<(std::ffi::OsString, std::ffi::OsString)> {
            pairs
                .iter()
                .map(|(name, value)| (name.into(), value.into()))
                .collect()
        };
        let snapshot = store
            .save(pairs(&[
                ("KEPT", "1"),
                ("CHANGED", "old"),
                ("REMOVED", "x"),
            ]))
            .unwrap();
        let current = pairs(&[("KEPT", "1"), ("CHANGED", "new"), ("ADDED", "y")]);
        assert_eq!(
            compare(directory.path(), Some(snapshot), current.clone()),
            SnapshotState::Loaded {
                variables: 3,
                differing: 3,
            }
        );
        assert_eq!(
            compare(directory.path(), None, current.clone()),
            SnapshotState::NotBound
        );
        let path = directory
            .path()
            .join("environments")
            .join(format!("{snapshot}.json"));
        std::fs::write(&path, b"{").unwrap();
        assert_eq!(
            compare(directory.path(), Some(snapshot), current.clone()),
            SnapshotState::Unusable(EnvironmentProblem::Invalid)
        );
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
        assert_eq!(
            compare(directory.path(), Some(snapshot), current),
            SnapshotState::Unusable(EnvironmentProblem::Unreadable)
        );
    }
}
