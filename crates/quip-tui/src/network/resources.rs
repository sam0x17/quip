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
//! while the chat runs a turn. An ephemeral chat's therefore run on a
//! connection of their own, bound to the chat, while the worker sees a turn
//! running there and the daemon accepts the binding, and otherwise on the
//! worker's own connection, which waits as long as a side connection would.
//!
//! The newest read replaces an older one, and the newest reload an older
//! reload. A reload leaves a read in flight running, since the reload may
//! fail and bring no inventory: inventories are numbered in the order they
//! were asked for, and one older than an inventory already delivered is
//! dropped. A read that a successful reload overtakes therefore never
//! replaces the reload's inventory, while one whose reload failed still
//! arrives.
use super::*;
use std::sync::Arc;
use tokio::{sync::Mutex, task::JoinSet};

/// The daemon bounds skill discovery by its limits, and a read, or the
/// expansion of a `/skill:` command, which discovers skills too, may first
/// wait for one of the daemon's four resource workers.
pub(super) const REPLY_TIMEOUT: Duration = Duration::from_secs(30);
/// Why a reload failed when the daemon took longer than [`REPLY_TIMEOUT`].
pub(crate) const RELOAD_TIMED_OUT: &str = "the daemon did not answer within 30 seconds";
/// Why a read failed when the daemon took longer than [`REPLY_TIMEOUT`].
const READ_TIMED_OUT: &str = "the daemon did not send the chat's resources in time";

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
    order: Order,
    timeout: Duration,
}

impl Default for Reads {
    fn default() -> Self {
        Self {
            reads: JoinSet::new(),
            reloads: JoinSet::new(),
            order: Order::default(),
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

/// Numbers reads and reloads in the order they were asked for.
#[derive(Default)]
struct Order {
    /// The number the last read or reload took.
    last: u64,
    /// The number of the newest inventory delivered.
    delivered: Arc<Mutex<u64>>,
}

impl Order {
    fn next(&mut self) -> Delivery {
        self.last += 1;
        Delivery {
            number: self.last,
            delivered: Arc::clone(&self.delivered),
        }
    }
}

/// Sends one read's or reload's answer in order.
struct Delivery {
    number: u64,
    delivered: Arc<Mutex<u64>>,
}

impl Delivery {
    /// Sends a read's inventory, unless a newer one arrived first.
    async fn inventory(
        self,
        updates: &mpsc::Sender<Update>,
        session_id: SessionId,
        inventory: ResourceInventory,
    ) {
        let mut delivered = self.delivered.lock().await;
        if *delivered < self.number {
            *delivered = self.number;
            let _ = updates
                .send(Update::Resources {
                    session_id,
                    inventory,
                })
                .await;
        }
    }

    /// Sends a reload's answer, which the terminal always waits for. A
    /// reload that succeeded brings an inventory newer than that of every
    /// read asked for before it.
    async fn reload(
        self,
        updates: &mpsc::Sender<Update>,
        session_id: SessionId,
        result: Result<ResourceReload, String>,
    ) {
        let mut delivered = self.delivered.lock().await;
        if result.is_ok() {
            *delivered = (*delivered).max(self.number);
        }
        let _ = updates.send(Update::Reloaded { session_id, result }).await;
    }
}

/// Where a chat's inventory read or reload is asked.
enum Route {
    /// The worker's own connection, which holds an idle ephemeral chat.
    Worker,
    /// A connection of its own: a new one for a persistent chat, which needs
    /// no binding, or one already bound to an ephemeral chat that runs a
    /// turn.
    Side(Option<Client>),
}

impl Worker {
    /// Where to ask for `session_id`, or `None` when it is not the attached
    /// chat.
    async fn resource_route(&self, session_id: SessionId) -> Option<Route> {
        self.attached
            .as_ref()
            .filter(|session| session.id == session_id)?;
        if self.anonymous == Some(session_id) {
            return Some(Route::Worker);
        }
        if self.private_scope != Some(session_id) {
            return Some(Route::Side(None));
        }
        let running = self.run.as_ref().is_some_and(|run| {
            run.session_id == session_id
                && matches!(run.state, RunState::Running | RunState::Waiting)
        });
        // The turn may have ended since the worker last looked, so the
        // daemon has the last word.
        if running
            && let Ok(client) = extensions::side_connection(&self.paths, session_id, true).await
        {
            return Some(Route::Side(Some(client)));
        }
        Some(Route::Worker)
    }

    /// Reads the attached chat's inventory, replacing any read still in
    /// flight. On the worker's own connection the inventory is read before
    /// this returns.
    pub(super) async fn read_resources(&mut self, session_id: SessionId) {
        let Some(route) = self.resource_route(session_id).await else {
            return;
        };
        self.resources.reads.abort_all();
        while self.resources.reads.try_join_next().is_some() {}
        let timeout = self.resources.timeout;
        let delivery = self.resources.order.next();
        let action = ClientAction::GetSessionResources { session_id };
        let Route::Side(client) = route else {
            let inventory = inventory(self.ask_worker(action, timeout).await);
            delivery
                .inventory(&self.updates, session_id, inventory)
                .await;
            return;
        };
        let paths = self.paths.clone();
        let updates = self.updates.clone();
        self.resources.reads.spawn(async move {
            let inventory = inventory(side_request(&paths, client, action, timeout).await);
            delivery.inventory(&updates, session_id, inventory).await;
        });
    }

    /// `/reload` for the attached chat: restarts its extensions, as before,
    /// and asks the daemon to reload its resources, replacing any reload
    /// still in flight. The answer arrives as [`Update::Reloaded`], also
    /// when the chat is no longer attached, so the terminal never waits for
    /// one that was not sent. On the worker's own connection it is answered
    /// before this returns.
    pub(super) async fn reload_resources(&mut self, session_id: SessionId) {
        let Some(route) = self.resource_route(session_id).await else {
            self.emit(Update::Reloaded {
                session_id,
                result: Err("the chat is no longer open".into()),
            })
            .await;
            return;
        };
        self.resources.reloads.abort_all();
        while self.resources.reloads.try_join_next().is_some() {}
        self.list_extension_commands(session_id, true);
        let timeout = self.resources.timeout;
        let delivery = self.resources.order.next();
        let action = ClientAction::ReloadSessionResources { session_id };
        let Route::Side(client) = route else {
            let result = reloaded(self.ask_worker(action, timeout).await);
            delivery.reload(&self.updates, session_id, result).await;
            return;
        };
        let paths = self.paths.clone();
        let updates = self.updates.clone();
        self.resources.reloads.spawn(async move {
            let result = reloaded(side_request(&paths, client, action, timeout).await);
            delivery.reload(&updates, session_id, result).await;
        });
    }

    /// Asks on the worker's own connection, which holds an idle ephemeral
    /// chat. Reopening and binding that connection fail on their own
    /// two-second limits, long before `timeout`, so only a reply that keeps
    /// the daemon busy reaches it. Then the connection closes, since the
    /// reply may still come.
    async fn ask_worker(
        &mut self,
        action: ClientAction,
        timeout: Duration,
    ) -> Result<ServerResult, Failure> {
        // The connection's own limit is later, so `timeout` ends a slow
        // reply here.
        let limit = timeout.saturating_mul(2);
        match tokio::time::timeout(timeout, self.ask_within(action, limit)).await {
            Ok(Ok(result)) => Ok(result),
            // While the daemon is away the read says what the service does.
            Ok(Err(error)) => Err(Failure::Said(match self.away(&error).await {
                Some(away) => away,
                None => match error {
                    TuiError::Runtime(RuntimeError::Remote(error)) => refusal(&error),
                    error => error.to_string(),
                },
            })),
            Err(_) => {
                self.client = None;
                Err(Failure::TimedOut)
            }
        }
    }
}

fn inventory(result: Result<ServerResult, Failure>) -> ResourceInventory {
    match result {
        Ok(ServerResult::SessionResources(inventory)) => inventory,
        Ok(_) => failed("unexpected resource inventory response".into()),
        Err(Failure::TimedOut) => failed(READ_TIMED_OUT.into()),
        Err(Failure::Said(message)) => failed(message),
    }
}

fn reloaded(result: Result<ServerResult, Failure>) -> Result<ResourceReload, String> {
    match result {
        Ok(ServerResult::ResourcesReloaded(reload)) => Ok(*reload),
        Ok(_) => Err("unexpected resource reload response".into()),
        Err(Failure::TimedOut) => Err(RELOAD_TIMED_OUT.into()),
        Err(Failure::Said(message)) => Err(message),
    }
}

/// Why a request failed.
enum Failure {
    /// The daemon took longer than the request's wait.
    TimedOut,
    /// The connection failed, or the daemon refused the request.
    Said(String),
}

/// One request on a connection of its own, which the reply or the wait ends:
/// `client` when it is already bound to an ephemeral chat, or else a new
/// connection.
async fn side_request(
    paths: &RuntimePaths,
    client: Option<Client>,
    action: ClientAction,
    timeout: Duration,
) -> Result<ServerResult, Failure> {
    let mut client = match client {
        Some(client) => client,
        None => connect(paths).await.map_err(|error| {
            Failure::Said(away_from_tui(paths, &error).unwrap_or_else(|| error.to_string()))
        })?,
    };
    match tokio::time::timeout(timeout, client.request(action)).await {
        Ok(Ok(result)) => Ok(result),
        // While the daemon is away the read says what the service does.
        Ok(Err(error)) => Err(Failure::Said(away_from(paths, &error).unwrap_or_else(
            || match error {
                RuntimeError::Remote(error) => refusal(&error),
                error => error.to_string(),
            },
        ))),
        Err(_) => Err(Failure::TimedOut),
    }
}
