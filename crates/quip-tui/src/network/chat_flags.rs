//! The chat flags a terminal client was started with: `--model`,
//! `--thinking`, `--name` and the tool flags, resolved once before the
//! terminal starts.
//!
//! The launch chat, the first chat the client shows, gets all of them. Each
//! root chat that `/new`, `/fork`, `/clone`, `/resume`, a picker choice or
//! `/import` opens later gets them again, all but the name, so every chat the
//! user opens runs with the tools, model and level the command line asked
//! for. A sub-agent chat opened from the picker, and any chat the agents
//! panel or a `/tree` move opens, keeps its own. The flags apply on the
//! connection that bound the chat and before it is shown, so its first chat
//! model state already has the flags' model and level. They apply even when
//! the command line gave none, because a chat opened without tool flags
//! keeps its saved tool selection and says so when that selection restricts
//! it.
//!
//! What applying the flags reports waits with its chat until the chat is
//! shown, and then appears as warning lines after the history. A warning
//! with the text of one already shown in this process is not shown again.

use super::{TuiError, Worker};
use quip_runtime::RuntimeError;
use quip_runtime::chat_setup::{self, ChatOrigin, PreparedSetup};
use quip_types::{Session, SessionId, ToolFlags};
use std::{collections::HashSet, time::Duration};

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
    /// Warnings from resolving the flags, shown after the launch chat.
    pub(super) launch_warnings: Vec<String>,
    /// The text of every warning shown, so that each is shown once.
    pub(super) reported: HashSet<String>,
}

/// The chat the flags apply to next.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Target {
    /// The launch chat: the first chat the client shows, whichever it is,
    /// sub-agent chats included. It alone gets the name.
    Launch,
    /// A chat the user chose to open after the launch chat. Only a root
    /// chat gets the flags.
    Chosen(SessionId),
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
    /// chat, with the warnings resolving them gave, which that chat shows
    /// first.
    pub(super) fn launch(setup: PreparedSetup, warnings: Vec<String>) -> Self {
        Self {
            setup,
            target: Some(Target::Launch),
            launch_warnings: warnings,
            ..Self::default()
        }
    }

    /// The tool selection a chat this client creates for the launch or for
    /// `/new` gets in the command that creates it.
    pub(super) fn creation_tools(&self) -> Option<ToolFlags> {
        self.setup.tools.clone()
    }

    /// The user chose to open the chat `id`: `/resume`, a picker choice, or
    /// the chat `/fork`, `/clone` or `/import` made. Until the launch chat
    /// is shown, the chosen chat is the launch chat.
    pub(super) fn chosen(&mut self, id: SessionId) {
        if self.target != Some(Target::Launch) {
            self.target = Some(Target::Chosen(id));
        }
    }

    /// The client created the chat `id` with [`ChatFlags::creation_tools`],
    /// for the launch or for `/new`, and opens it.
    pub(super) fn created(&mut self, id: SessionId) {
        self.created = Some(id);
        self.chosen(id);
    }

    /// The chat `from`, whose directory is gone, was replaced by the chat
    /// `to` that the user's answer made in another directory, so the flags
    /// meant for `from` apply to `to`.
    pub(super) fn replaced(&mut self, from: SessionId, to: SessionId) {
        if self.target == Some(Target::Chosen(from)) {
            self.target = Some(Target::Chosen(to));
        }
    }

    /// How the flags apply to the bound chat `session`, or `None` when they
    /// are not meant for it.
    pub(super) fn application(&self, session: &Session) -> Option<Application> {
        let launch = match self.target? {
            Target::Launch => true,
            Target::Chosen(id) if id == session.id && session.parent_id.is_none() => false,
            Target::Chosen(_) => return None,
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
    /// the warnings to show after it, without those shown before.
    pub(super) fn shown(&mut self, session_id: SessionId) -> Vec<String> {
        let mut warnings = if self.target.take() == Some(Target::Launch) {
            std::mem::take(&mut self.launch_warnings)
        } else {
            Vec::new()
        };
        self.created = None;
        if let Some((_, held)) = self.held.take().filter(|(owner, _)| *owner == session_id) {
            warnings.extend(held);
        }
        warnings.retain(|warning| self.reported.insert(warning.clone()));
        warnings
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
