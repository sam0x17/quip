//! A chat's resource inventory, and `/reload`, wait longer than the chat
//! worker's two-second request cycle. The daemon runs skill discovery for
//! both, which can take longer, and a request that times out on the worker's
//! connection drops that connection, and with it an ephemeral chat that no
//! running work holds.
//!
//! For a persistent chat both run on daemon connections of their own, as
//! extension commands and MCP views do, so the worker keeps answering
//! meanwhile and neither waits for a pending chat command. The daemon lets a
//! connection other than the one that opened an ephemeral chat bind it only
//! while the chat runs a turn, so an ephemeral chat's are sent on the
//! worker's own connection, which waits as long as a side connection would.
//!
//! The newest read replaces an older one, and a reload replaces both an
//! older reload and a read, since it brings the inventory too. A read that
//! starts during a reload still runs: it asked later, so its inventory is at
//! least as new.
use super::*;
use tokio::task::JoinSet;

/// The daemon bounds skill discovery by its limits, and a read may first wait
/// for one of the daemon's four resource workers.
const REPLY_TIMEOUT: Duration = Duration::from_secs(30);
/// Why a reload failed when the daemon took longer than [`REPLY_TIMEOUT`].
pub(crate) const RELOAD_TIMED_OUT: &str = "the daemon did not answer within 30 seconds";

fn failed(diagnostic: String) -> ResourceInventory {
    ResourceInventory {
        diagnostics: vec![diagnostic],
        ..Default::default()
    }
}

pub(super) struct Reads {
    /// The newest inventory read on a connection of its own.
    reads: JoinSet<()>,
    /// The newest reload on a connection of its own.
    reloads: JoinSet<()>,
    timeout: Duration,
}

impl Default for Reads {
    fn default() -> Self {
        Self {
            reads: JoinSet::new(),
            reloads: JoinSet::new(),
            timeout: REPLY_TIMEOUT,
        }
    }
}

#[cfg(test)]
impl Reads {
    /// A shorter wait for tests; requests started earlier keep their own.
    pub(super) fn set_timeout(&mut self, timeout: Duration) {
        self.timeout = timeout;
    }
}

impl Worker {
    /// The attached chat, if it is `session_id`, and whether it is
    /// ephemeral.
    fn resource_target(&self, session_id: SessionId) -> Option<bool> {
        self.attached
            .as_ref()
            .filter(|session| session.id == session_id)
            .map(|_| self.private_scope == Some(session_id))
    }

    /// Reads the attached chat's inventory, replacing any read still in
    /// flight. An ephemeral chat's inventory is read before this returns.
    pub(super) async fn read_resources(&mut self, session_id: SessionId) {
        let Some(private) = self.resource_target(session_id) else {
            return;
        };
        let timeout = self.resources.timeout;
        self.resources.reads.abort_all();
        while self.resources.reads.try_join_next().is_some() {}
        let action = ClientAction::GetSessionResources { session_id };
        if private {
            let inventory = match self.ask_within(action, timeout).await {
                Ok(ServerResult::SessionResources(inventory)) => inventory,
                Ok(_) => failed("unexpected resource inventory response".into()),
                Err(error) => failed(error.to_string()),
            };
            self.emit(Update::Resources {
                session_id,
                inventory,
            })
            .await;
            return;
        }
        let paths = self.paths.clone();
        let updates = self.updates.clone();
        self.resources.reads.spawn(async move {
            let inventory = match side_request(&paths, action, timeout).await {
                Ok(ServerResult::SessionResources(inventory)) => inventory,
                Ok(_) => failed("unexpected resource inventory response".into()),
                Err(Failure::TimedOut) => {
                    failed("the daemon did not send the chat's resources in time".into())
                }
                Err(Failure::Said(message)) => failed(message),
            };
            let _ = updates
                .send(Update::Resources {
                    session_id,
                    inventory,
                })
                .await;
        });
    }

    /// `/reload` for the attached chat: restarts its extensions, as before,
    /// and asks the daemon to reload its resources, replacing any read or
    /// reload still in flight. The answer arrives as [`Update::Reloaded`],
    /// also when the chat is no longer attached, so the terminal never waits
    /// for one that was not sent. An ephemeral chat's reload is answered
    /// before this returns.
    pub(super) async fn reload_resources(&mut self, session_id: SessionId) {
        let Some(private) = self.resource_target(session_id) else {
            self.emit(Update::Reloaded {
                session_id,
                result: Err("the chat is no longer open".into()),
            })
            .await;
            return;
        };
        let timeout = self.resources.timeout;
        for tasks in [&mut self.resources.reads, &mut self.resources.reloads] {
            tasks.abort_all();
            while tasks.try_join_next().is_some() {}
        }
        self.list_extension_commands(session_id, true);
        let action = ClientAction::ReloadSessionResources { session_id };
        if private {
            let result = match self.ask_within(action, timeout).await {
                Ok(result) => reloaded(result),
                Err(TuiError::Runtime(RuntimeError::Remote(error))) => Err(refusal(&error)),
                Err(TuiError::Message(message)) if message == TIMED_OUT => {
                    Err(RELOAD_TIMED_OUT.into())
                }
                Err(error) => Err(error.to_string()),
            };
            self.emit(Update::Reloaded { session_id, result }).await;
            return;
        }
        let paths = self.paths.clone();
        let updates = self.updates.clone();
        self.resources.reloads.spawn(async move {
            let result = match side_request(&paths, action, timeout).await {
                Ok(result) => reloaded(result),
                Err(Failure::TimedOut) => Err(RELOAD_TIMED_OUT.into()),
                Err(Failure::Said(message)) => Err(message),
            };
            let _ = updates.send(Update::Reloaded { session_id, result }).await;
        });
    }
}

fn reloaded(result: ServerResult) -> Result<ResourceReload, String> {
    match result {
        ServerResult::ResourcesReloaded(reload) => Ok(*reload),
        _ => Err("unexpected resource reload response".into()),
    }
}

/// Why a request on a connection of its own failed.
enum Failure {
    /// The daemon took longer than the request's wait.
    TimedOut,
    /// The connection failed, or the daemon refused the request.
    Said(String),
}

/// One request on a new connection, which the reply or the wait ends. A
/// persistent chat needs no binding.
async fn side_request(
    paths: &RuntimePaths,
    action: ClientAction,
    timeout: Duration,
) -> Result<ServerResult, Failure> {
    let mut client = connect(paths)
        .await
        .map_err(|error| Failure::Said(error.to_string()))?;
    match tokio::time::timeout(timeout, client.request(action)).await {
        Ok(Ok(result)) => Ok(result),
        Ok(Err(RuntimeError::Remote(error))) => Err(Failure::Said(refusal(&error))),
        Ok(Err(error)) => Err(Failure::Said(error.to_string())),
        Err(_) => Err(Failure::TimedOut),
    }
}
