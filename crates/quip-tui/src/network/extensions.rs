//! Extension commands run on their own daemon connections. A command may wait
//! for an extension to start and answer, which can take far longer than the
//! chat worker's two-second request cycle. Closing a command's connection
//! cancels it in the daemon.
use super::*;
use tokio::task::JoinSet;

/// The daemon bounds each call by the extension's `timeout_seconds` (at most
/// ten minutes) plus startup and cancellation grace. Listing starts every
/// enabled extension in turn.
const REPLY_TIMEOUT: Duration = Duration::from_secs(15 * 60);

#[derive(Default)]
pub(super) struct Tasks {
    lists: JoinSet<()>,
    /// The chat and kind of the listing in `lists`.
    listing: Option<(SessionId, Listing)>,
    runs: JoinSet<()>,
    /// The chat and name of the command in `runs`.
    pub(super) running: Option<(SessionId, String)>,
}

/// Why the commands are listed, which says how their result is reported.
#[derive(Clone, Copy)]
enum Listing {
    /// A chat was opened or reloaded; `true` restarts its idle extension
    /// processes first.
    Opened(bool),
    /// The agent permissions changed, which can add or remove the commands
    /// of every extension.
    Refreshed,
}

impl Tasks {
    fn reap(&mut self) {
        while self.lists.try_join_next().is_some() {}
        while self.runs.try_join_next().is_some() {}
        if self.runs.is_empty() {
            self.running = None;
        }
    }
}

impl Worker {
    fn extension_target(&self, session_id: SessionId) -> Option<bool> {
        if self.anonymous.is_some() {
            return None;
        }
        self.attached
            .as_ref()
            .filter(|session| session.id == session_id)
            .map(|_| self.private_scope == Some(session_id))
    }

    /// Replaces any listing still in flight for an earlier chat or reload.
    /// `reload` restarts the chat's idle extension processes first.
    pub(super) fn list_extension_commands(&mut self, session_id: SessionId, reload: bool) {
        self.list(session_id, Listing::Opened(reload));
    }

    /// Lists the chat's commands again after the agent permissions changed,
    /// since extensions need full permissions. A listing in flight for
    /// opening or reloading the chat starts again as it was, so the chat
    /// still gets its report, now under the new permissions.
    pub(super) fn refresh_extension_commands(&mut self, session_id: SessionId) {
        self.extensions.reap();
        let listing = match self.extensions.listing {
            Some((listed, listing))
                if listed == session_id && !self.extensions.lists.is_empty() =>
            {
                listing
            }
            _ => Listing::Refreshed,
        };
        self.list(session_id, listing);
    }

    fn list(&mut self, session_id: SessionId, listing: Listing) {
        let Some(private) = self.extension_target(session_id) else {
            return;
        };
        self.extensions.reap();
        self.extensions.lists.abort_all();
        self.extensions.listing = Some((session_id, listing));
        let reload = matches!(listing, Listing::Opened(true));
        let paths = self.paths.clone();
        let updates = self.updates.clone();
        self.extensions.lists.spawn(async move {
            let result = match request(
                &paths,
                session_id,
                private,
                ClientAction::ListExtensionCommands { session_id, reload },
            )
            .await
            {
                Ok(ServerResult::ExtensionCommands(list)) => Ok(list),
                Ok(_) => Err("unexpected extension command list".to_owned()),
                Err(error) => {
                    Err(away_from_tui(&paths, &error).unwrap_or_else(|| error.to_string()))
                }
            };
            let update = match listing {
                Listing::Opened(_) => Update::ExtensionCommands { session_id, result },
                Listing::Refreshed => Update::ExtensionCommandsRefreshed { session_id, result },
            };
            let _ = updates.send(update).await;
        });
    }

    /// Runs one command at a time; its outcome arrives as an update.
    pub(super) async fn run_extension_command(&mut self, request: ExtensionCommandRequest) {
        self.extensions.reap();
        let session_id = request.session_id;
        let command = request.command.clone();
        let refusal = match self.extension_target(session_id) {
            None => "The active chat changed before the command started.",
            Some(_) if !self.extensions.runs.is_empty() => {
                "An extension command is still running. Press Escape to cancel it."
            }
            Some(private) => {
                let paths = self.paths.clone();
                let updates = self.updates.clone();
                self.extensions.running = Some((session_id, command.clone()));
                self.extensions.runs.spawn(async move {
                    let refused = Refused::Extension(request.clone());
                    let reply = self::request(
                        &paths,
                        session_id,
                        private,
                        ClientAction::RunExtensionCommand(Box::new(request)),
                    )
                    .await;
                    // While the daemon is away the command says what the
                    // service does; a draining daemon ran nothing.
                    let away = reply
                        .as_ref()
                        .err()
                        .and_then(|error| away_from_tui(&paths, error));
                    let result = match reply {
                        Err(_) if away.is_some() => Err(away.unwrap_or_default()),
                        Ok(ServerResult::ExtensionCommand(outcome)) => Ok(*outcome),
                        Ok(_) => Err("unexpected extension command response".to_owned()),
                        Err(TuiError::Runtime(RuntimeError::Remote(error))) => {
                            match super::directory::refused_question(
                                &error,
                                private || paths.is_remote(),
                                refused,
                            ) {
                                Some(question) => {
                                    let _ = updates
                                        .send(Update::DirectoryMissing(Box::new(question)))
                                        .await;
                                    return;
                                }
                                None => Err(super::environment::unavailable(&error)
                                    .unwrap_or_else(|| error.to_string())),
                            }
                        }
                        Err(error) => Err(error.to_string()),
                    };
                    let _ = updates
                        .send(Update::ExtensionCommand {
                            session_id,
                            command,
                            result,
                        })
                        .await;
                });
                return;
            }
        };
        self.emit(Update::ExtensionCommand {
            session_id,
            command,
            result: Err(refusal.into()),
        })
        .await;
    }

    /// Cancels the running command unless it belongs to `next`, the chat the
    /// worker is about to show. A command left behind in another chat could be
    /// neither cancelled nor replaced, so leaving a chat (opening another one,
    /// or deleting it) cancels its command. Dropping the task set aborts the
    /// task and closes its connection, which cancels the command in the daemon.
    pub(super) fn leave_extension_command(&mut self, next: Option<SessionId>) {
        if self
            .extensions
            .running
            .as_ref()
            .is_some_and(|(owner, _)| Some(*owner) != next)
        {
            self.extensions.runs = JoinSet::new();
            self.extensions.running = None;
        }
    }

    /// Drops the running command's connection. The daemon cancels the command
    /// and stops an extension that does not answer within its grace period.
    pub(super) async fn cancel_extension_command(&mut self, session_id: SessionId) {
        self.extensions.reap();
        let Some((running, command)) = self.extensions.running.take() else {
            return;
        };
        if running != session_id {
            self.extensions.running = Some((running, command));
            return;
        }
        self.extensions.runs.abort_all();
        while self.extensions.runs.join_next().await.is_some() {}
        self.emit(Update::ExtensionCommandCancelled {
            session_id,
            command,
        })
        .await;
    }
}

/// A new connection for one of a chat's own requests. An ephemeral chat's
/// content is reachable only on a connection bound to it.
pub(super) async fn side_connection(
    paths: &RuntimePaths,
    session_id: SessionId,
    private: bool,
) -> Result<Client, TuiError> {
    let mut client = connect(paths).await?;
    if private {
        let bound = exchange(&mut client, ClientAction::BindSession { session_id }).await?;
        if !matches!(bound, ServerResult::BoundSession { session, ephemeral: true } if session.id == session_id)
        {
            return Err(TuiError::Message("ephemeral session is unavailable".into()));
        }
    }
    Ok(client)
}

async fn request(
    paths: &RuntimePaths,
    session_id: SessionId,
    private: bool,
    action: ClientAction,
) -> Result<ServerResult, TuiError> {
    own_connection(
        paths,
        session_id,
        private,
        action,
        REPLY_TIMEOUT,
        "the daemon did not answer the extension command",
    )
    .await
}

/// Sends `action` for `session_id` on a new connection, bound to the chat
/// when it is private, and waits up to `limit` for the reply.
pub(super) async fn own_connection(
    paths: &RuntimePaths,
    session_id: SessionId,
    private: bool,
    action: ClientAction,
    limit: Duration,
    late: &'static str,
) -> Result<ServerResult, TuiError> {
    let mut client = side_connection(paths, session_id, private).await?;
    tokio::time::timeout(limit, client.request(action))
        .await
        .map_err(|_| TuiError::Message(late.into()))?
        .map_err(Into::into)
}
