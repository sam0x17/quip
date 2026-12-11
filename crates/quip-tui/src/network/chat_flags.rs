//! The chat flags a terminal client was started with: `--model`,
//! `--thinking`, `--name` and the tool flags, resolved once before the
//! terminal starts.
//!
//! The launch chat, the first chat the client shows, gets all of them, on
//! the connection that bound it and before it is shown, so its first chat
//! model state already has the flags' model and level. The flags apply even
//! when the command line gave none, because a chat opened without tool
//! flags keeps its saved tool selection and says so when that selection
//! restricts it.
//!
//! What applying the flags reports waits with its chat until the chat is
//! shown, and then appears as warning lines after the history.

use super::{TuiError, Worker};
use quip_runtime::RuntimeError;
use quip_runtime::chat_setup::{self, ChatOrigin, PreparedSetup};
use quip_types::{Session, SessionId, ToolFlags};
use std::time::Duration;

/// Applying the flags reads and writes the chat's tool selection and
/// models, rereading and retrying each once after another client's change.
const APPLY_TIMEOUT: Duration = Duration::from_secs(10);

/// The flags and the chat they apply to next. The default applies them to
/// no chat.
#[derive(Debug, Default)]
pub(super) struct ChatFlags {
    /// The flags, resolved once for the process.
    pub(super) setup: PreparedSetup,
    /// The chat the flags apply to when it is next bound. It stays set
    /// until a chat is shown, so a bind that fails first applies them again
    /// when it is retried.
    pub(super) target: Option<Target>,
    /// The chat this client created with the flags' tool selection, in the
    /// command that created it, so applying the flags to it skips the
    /// selection.
    pub(super) created: Option<SessionId>,
    /// What applying the flags reported for the chat with this ID that it
    /// has not shown yet. A bind that fails after the flags applied applies
    /// them again when it is retried and finds nothing more to report, so the
    /// warnings wait here until the chat is shown.
    pub(super) held: Option<(SessionId, Vec<String>)>,
}

/// The chat the flags apply to next.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Target {
    /// The launch chat: the first chat the client shows, whichever it is,
    /// sub-agent chats included. It alone gets the name.
    Launch,
}

/// How the flags apply to a bound chat.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Application {
    /// The launch chat, which alone gets the name.
    pub(super) launch: bool,
    origin: ChatOrigin,
}

impl ChatFlags {
    /// The flags of a client that has shown no chat yet, for its launch
    /// chat.
    pub(super) fn launch(setup: PreparedSetup) -> Self {
        Self {
            setup,
            target: Some(Target::Launch),
            ..Self::default()
        }
    }

    /// The tool selection a chat this client creates gets in the command
    /// that creates it, while the flags have yet to apply to the launch
    /// chat.
    pub(super) fn creation_tools(&self) -> Option<ToolFlags> {
        self.target
            .is_some()
            .then(|| self.setup.tools.clone())
            .flatten()
    }

    /// The client created the chat `id` with [`ChatFlags::creation_tools`].
    pub(super) fn created(&mut self, id: SessionId) {
        self.created = Some(id);
    }

    /// How the flags apply to the bound chat `session`, or `None` when they
    /// are not meant for it.
    pub(super) fn application(&self, session: &Session) -> Option<Application> {
        let launch = match self.target? {
            Target::Launch => true,
        };
        let origin = if self.created == Some(session.id) {
            ChatOrigin::Created
        } else {
            ChatOrigin::Existing
        };
        Some(Application { launch, origin })
    }

    /// Keeps `warnings` for the chat `session_id` until it is shown, after
    /// those an earlier attempt to show it kept, each text once. Warnings
    /// kept for another chat are dropped: that chat was not shown.
    fn hold(&mut self, session_id: SessionId, warnings: Vec<chat_setup::Diagnostic>) {
        let mut held = match self.held.take() {
            Some((owner, held)) if owner == session_id => held,
            _ => Vec::new(),
        };
        for warning in warnings {
            if !held.contains(&warning.message) {
                held.push(warning.message);
            }
        }
        self.held = (!held.is_empty()).then_some((session_id, held));
    }

    /// The chat `session_id` is shown, so the flags are done with it, and
    /// with any chat they were meant for and that was not shown. Returns
    /// the warnings to show after it.
    pub(super) fn shown(&mut self, session_id: SessionId) -> Vec<String> {
        self.target = None;
        self.created = None;
        self.held
            .take()
            .filter(|(owner, _)| *owner == session_id)
            .map(|(_, warnings)| warnings)
            .unwrap_or_default()
    }
}

impl Worker {
    /// Applies the flags to the just-bound chat `session_id` as
    /// `application` says, on the connection that bound it. The warnings to
    /// show, such as a saved tool selection the flags replaced or the chat
    /// keeps, wait until the chat is shown, also when a later step fails.
    pub(super) async fn apply_chat_flags(
        &mut self,
        session_id: SessionId,
        application: Application,
    ) -> Result<(), TuiError> {
        let Some(client) = self.client.as_mut() else {
            return Err(TuiError::Message(
                "the daemon connection closed before the chat flags applied".into(),
            ));
        };
        let mut warnings = Vec::new();
        let applied = tokio::time::timeout(
            APPLY_TIMEOUT,
            chat_setup::apply(
                client,
                session_id,
                &self.chat_flags.setup,
                application.launch,
                application.origin,
                &mut warnings,
            ),
        )
        .await
        .map_err(|_| TuiError::Message("daemon response timed out; reconnecting".into()))
        .and_then(|result| result.map_err(TuiError::from));
        self.chat_flags.hold(session_id, warnings);
        if applied
            .as_ref()
            .is_err_and(|error| !matches!(error, TuiError::Runtime(RuntimeError::Remote(_))))
        {
            self.client = None;
        }
        applied
    }
}
