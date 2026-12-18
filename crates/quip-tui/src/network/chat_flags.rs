//! The chat flags a terminal client was started with: `--model`,
//! `--thinking`, `--name` and the tool flags, resolved once before the
//! terminal starts.
//!
//! The launch chat, the first chat the client shows, gets all of them, when
//! the launch opens it or the user chooses it in the startup picker. Each
//! root chat that `/new`, `/fork`, `/clone`, `/resume`, a picker choice or
//! `/import` opens later, or instead of a launch chat that could not be
//! opened, gets them again, all but the name, so every chat the user opens
//! runs with the tools, model and level the command line asked for. A
//! sub-agent chat opened from the picker, and any chat the agents panel or a
//! `/tree` move opens, keeps its own. The flags apply on the
//! connection that bound the chat and before it is shown, so its first chat
//! model state already has the flags' model and level. They apply even when
//! the command line gave none, because a chat opened without tool flags
//! keeps its saved tool selection and says so when that selection restricts
//! it.
//!
//! A chat whose tool selection the flags could not set is not shown, because
//! it could run with tools they exclude: its bind is tried again, as one
//! that fails is. A model, level or name that does not apply leaves the chat
//! shown with its selection set.
//!
//! What applying the flags reports waits with its chat until the chat is
//! shown, and then appears as warning lines after the history. Each line is
//! shown once per process, as the reference reports each diagnostic once: a
//! warning from resolving the flags by its text, and a line about one chat
//! by that chat and its text. So reopening a restricted chat names its
//! selection once, while every chat whose saved selection the flags replace
//! names the replacement in its own transcript, even when another chat's
//! read the same.

use super::{TuiError, Worker};
use quip_runtime::RuntimeError;
use quip_runtime::chat_setup::{self, ChatOrigin, PreparedSetup};
use quip_types::{Session, SessionId, ToolFlags};
use std::{
    collections::HashSet,
    time::{Duration, Instant},
};

/// Applying the flags reads and writes the chat's tool selection and
/// models, rereading and retrying each once after another client's change.
const APPLY_TIMEOUT: Duration = Duration::from_secs(10);

/// A refusal can last until the saved selection is repaired elsewhere.
/// Delay only this chat's next bind, keeping the worker free for input.
#[derive(Debug)]
struct ToolRetry {
    id: SessionId,
    delay: Duration,
    due: Instant,
}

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
    /// Warnings from resolving the flags, shown after the first chat the
    /// client shows.
    pub(super) launch_warnings: Vec<String>,
    /// Whether a chat the user opens before the launch chat is shown is the
    /// launch chat: while the launch's own step runs, and after it when that
    /// step showed the startup picker, whose choice is the launch chat.
    choice_is_launch: bool,
    retry: Option<ToolRetry>,
    /// A repair on this bind is verified, never replayed over a concurrent
    /// replacement. It survives backoff and reconnects until a fresh open.
    repair: Option<SessionId>,
    /// Every line shown, so that each is shown once.
    reported: HashSet<Reported>,
}

/// A line the flags gave that the client has shown.
#[derive(Debug, PartialEq, Eq, Hash)]
enum Reported {
    /// A warning from resolving the flags, by its text.
    Resolution(String),
    /// A warning applying the flags to the chat with this ID gave.
    Warning(SessionId, String),
    /// An error that kept a flag from the chat with this ID.
    Error(SessionId, String),
}

/// The chat the flags apply to next.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Target {
    /// The launch chat: the first chat the client shows, whichever it is,
    /// sub-agent chats included, as long as the launch opens it or the user
    /// chooses it in the startup picker. It alone gets the name.
    Launch,
    /// A chat the user chose to open after the launch chat. Only a root
    /// chat gets the flags.
    Chosen(SessionId),
}

/// The part of the flags that did not apply to a chat.
#[derive(Debug)]
pub(super) enum FlagsFailure {
    /// The tool selection, so the chat must not be shown.
    Tools(TuiError),
    /// The model, level or name, or a reset superseded by another client.
    /// The chat can open safely but any launch prompt stays in the editor.
    Later(TuiError),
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
            choice_is_launch: true,
            ..Self::default()
        }
    }

    /// The launch's own step returned. It opened or created the chat the
    /// command line asked for, or will after a retry or a question about its
    /// directory, or it could not, or it showed the startup picker. Only in
    /// the startup picker is a chat the user opens the launch chat.
    pub(super) fn launch_step_done(&mut self, picker: bool) {
        self.choice_is_launch = picker;
    }

    /// The user opens a chat: `/new`, `/resume`, a picker choice, `/import`,
    /// `/fork` or `/clone`. Unless that is the startup picker's choice, a
    /// launch chat not shown by now could not be opened, and the launch is
    /// over: the name, which applies only to the chat chosen at startup,
    /// applies to no chat, and the chat the user opens gets the other flags.
    pub(super) fn user_opens(&mut self) {
        if self.target == Some(Target::Launch) && !self.choice_is_launch {
            self.target = None;
        }
    }

    /// The tool selection a chat this client creates for the launch or for
    /// `/new` gets in the command that creates it.
    pub(super) fn creation_tools(&self) -> Option<ToolFlags> {
        self.setup.tools.clone()
    }

    /// The name a chat this client creates gets in the command that creates
    /// it: the flags' name for the launch chat, and none for a later one.
    pub(super) fn creation_name(&self) -> String {
        match self.target {
            Some(Target::Launch) => self.setup.name.clone().unwrap_or_default(),
            _ => String::new(),
        }
    }

    /// Whether the chat the user opens next is the launch chat: a choice in
    /// the startup picker before any chat was shown.
    pub(super) fn opens_launch_chat(&self) -> bool {
        self.target == Some(Target::Launch) && self.choice_is_launch
    }

    /// The user chose to open the chat `id`: `/resume`, a picker choice, or
    /// the chat `/fork`, `/clone` or `/import` made. A choice in the startup
    /// picker is the launch chat.
    pub(super) fn chosen(&mut self, id: SessionId) {
        self.user_opens();
        self.open(id);
    }

    /// The client created the chat `id` with [`ChatFlags::creation_tools`],
    /// for the launch or for `/new`, and opens it.
    pub(super) fn created(&mut self, id: SessionId) {
        self.created = Some(id);
        self.open(id);
    }

    /// The flags apply to the chat `id` next, unless the launch chat, which
    /// it then is, is still to be shown.
    fn open(&mut self, id: SessionId) {
        self.retry = None;
        self.repair = None;
        if self.target != Some(Target::Launch) {
            self.target = Some(Target::Chosen(id));
        }
    }

    /// Keep a transient refusal short, but avoid re-reading a broken
    /// selection on every 250 ms refresh, including the first immediate tick.
    pub(super) fn tools_failed(&mut self, id: SessionId, now: Instant) {
        let delay = match &self.retry {
            Some(last) if last.id == id => (last.delay * 2).min(Duration::from_secs(4)),
            _ => Duration::from_millis(500),
        };
        self.retry = Some(ToolRetry {
            id,
            delay,
            due: now + delay,
        });
    }

    pub(super) fn waiting_for_tools(&self, pending: Option<SessionId>, now: Instant) -> bool {
        self.retry
            .as_ref()
            .is_some_and(|retry| Some(retry.id) == pending && now < retry.due)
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

    pub(super) fn clear_target(&mut self) {
        self.target = None;
        self.created = None;
        self.retry = None;
        self.repair = None;
    }

    /// The chat `session_id` is shown, so the flags are done with it, and
    /// with any chat they were meant for and that was not shown. Returns
    /// the warnings to show after it, without those shown before: the
    /// resolution's warnings once in the process, and the chat's own once
    /// for that chat.
    pub(super) fn shown(&mut self, session_id: SessionId) -> Vec<String> {
        // The first chat shown has them, also when it is not the launch
        // chat, which could not be opened.
        let resolution = std::mem::take(&mut self.launch_warnings);
        self.clear_target();
        let held = self
            .held
            .take()
            .filter(|(owner, _)| *owner == session_id)
            .map(|(_, held)| held)
            .unwrap_or_default();
        let lines = resolution
            .into_iter()
            .map(|warning| (Reported::Resolution(warning.clone()), warning))
            .chain(
                held.into_iter()
                    .map(|warning| (Reported::Warning(session_id, warning.clone()), warning)),
            );
        lines
            .filter_map(|(key, warning)| self.reported.insert(key).then_some(warning))
            .collect()
    }

    /// Whether `error`, which kept a flag from the chat `session_id`, is
    /// still to be shown in it: one shown for that chat before is not.
    pub(super) fn unreported_error(&mut self, session_id: SessionId, error: &str) -> bool {
        self.reported
            .insert(Reported::Error(session_id, error.to_owned()))
    }
}

impl Worker {
    /// Applies the flags to the just-bound chat `session_id` as
    /// `application` says, on the connection that bound it, the tool
    /// selection first. The warnings to show, such as a saved tool selection
    /// the flags replaced or the chat keeps, wait until the chat is shown,
    /// also when a later step fails.
    pub(super) async fn apply_chat_flags(
        &mut self,
        session_id: SessionId,
        application: Application,
    ) -> Result<(), FlagsFailure> {
        let Some(client) = self.client.as_mut() else {
            return Err(FlagsFailure::Tools(TuiError::Message(
                "the daemon connection closed before the chat flags applied".into(),
            )));
        };
        let setup = &self.chat_flags.setup;
        let deadline = tokio::time::Instant::now() + APPLY_TIMEOUT;
        let mut warnings = Vec::new();
        let tools = chat_setup::bind_tool_flags(
            client,
            session_id,
            setup,
            application.origin,
            &mut warnings,
            &mut self.chat_flags.repair,
        );
        let applied = match within(deadline, tools).await {
            Ok(false) => {
                self.chat_flags.hold(session_id, warnings);
                return Err(FlagsFailure::Later(TuiError::Message(
                    "Could not confirm the tool reset. Review the saved selection before continuing.".into(),
                )));
            }
            // A launch chat this client created has the name already.
            Ok(true) => {
                self.chat_flags.retry = None;
                within(
                    deadline,
                    chat_setup::apply_model_and_name(
                        client,
                        session_id,
                        setup,
                        application.launch && application.origin == ChatOrigin::Existing,
                    ),
                )
                .await
                .map_err(FlagsFailure::Later)
            }
            Err(error) => Err(FlagsFailure::Tools(error)),
        };
        self.chat_flags.hold(session_id, warnings);
        if let Err(FlagsFailure::Tools(error) | FlagsFailure::Later(error)) = &applied
            && !matches!(error, TuiError::Runtime(RuntimeError::Remote(_)))
        {
            self.client = None;
        }
        applied
    }

    /// Gives the just-bound chat `session_id` the trust decision of
    /// `--approve` (`trusted`) or `--no-approve`, on the connection that
    /// bound it, before its trust is read.
    pub(super) async fn apply_trust_flags(
        &mut self,
        session_id: SessionId,
        trusted: bool,
    ) -> Result<(), TuiError> {
        let Some(client) = self.client.as_mut() else {
            return Err(TuiError::Message(
                "the daemon connection closed before the trust flags applied".into(),
            ));
        };
        let setup = PreparedSetup {
            approve: Some(trusted),
            ..PreparedSetup::default()
        };
        let deadline = tokio::time::Instant::now() + APPLY_TIMEOUT;
        let applied = within(
            deadline,
            chat_setup::apply_model_and_name(client, session_id, &setup, false),
        )
        .await;
        if applied
            .as_ref()
            .is_err_and(|error| !matches!(error, TuiError::Runtime(RuntimeError::Remote(_))))
        {
            self.client = None;
        }
        applied
    }
}

/// Runs one step of applying the flags, which must end by `deadline`.
async fn within<T>(
    deadline: tokio::time::Instant,
    step: impl Future<Output = quip_runtime::Result<T>>,
) -> Result<T, TuiError> {
    tokio::time::timeout_at(deadline, step)
        .await
        .map_err(|_| TuiError::Message("daemon response timed out; reconnecting".into()))?
        .map_err(TuiError::from)
}
