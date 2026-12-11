//! A chat's resource inventory is read with a longer wait than the chat
//! worker's two-second request cycle. The daemon runs skill discovery for it,
//! which can take longer, and a request that times out on the worker's
//! connection drops that connection, and with it an ephemeral chat that no
//! running work holds.
//!
//! A persistent chat's inventory is read on its own daemon connection, as
//! extension commands and MCP views are, so the worker keeps answering
//! meanwhile. The daemon lets a connection other than the one that opened an
//! ephemeral chat bind it only while the chat runs a turn, so an ephemeral
//! chat's inventory is read on the worker's own connection, which waits as
//! long as a side connection would.
use super::*;
use tokio::task::JoinSet;

/// The daemon bounds skill discovery by its limits, and a read may first wait
/// for one of the daemon's four resource workers.
const REPLY_TIMEOUT: Duration = Duration::from_secs(30);

fn failed(diagnostic: String) -> ResourceInventory {
    ResourceInventory {
        diagnostics: vec![diagnostic],
        ..Default::default()
    }
}

#[derive(Default)]
pub(super) struct Reads {
    tasks: JoinSet<()>,
    /// The chat of the read in `tasks`, and whether it answers `/reload`.
    current: Option<(SessionId, bool)>,
}

impl Worker {
    /// Reads the attached chat's inventory, replacing any read still in
    /// flight. A replaced read that answered `/reload` passes that on, so the
    /// reload is still reported. An ephemeral chat's inventory is read before
    /// this returns.
    pub(super) async fn read_resources(&mut self, session_id: SessionId, reloaded: bool) {
        let Some(private) = self
            .attached
            .as_ref()
            .filter(|session| session.id == session_id)
            .map(|_| self.private_scope == Some(session_id))
        else {
            return;
        };
        let reads = &mut self.resources;
        while reads.tasks.try_join_next().is_some() {}
        let reloaded =
            reloaded || (!reads.tasks.is_empty() && reads.current == Some((session_id, true)));
        reads.tasks.abort_all();
        if private {
            reads.current = None;
            let action = ClientAction::GetSessionResources { session_id };
            let inventory = match self.ask_within(action, REPLY_TIMEOUT).await {
                Ok(ServerResult::SessionResources(inventory)) => inventory,
                Ok(_) => failed("unexpected resource inventory response".into()),
                Err(error) => failed(error.to_string()),
            };
            self.emit(Update::Resources {
                session_id,
                inventory,
                reloaded,
            })
            .await;
            return;
        }
        reads.current = Some((session_id, reloaded));
        let paths = self.paths.clone();
        let updates = self.updates.clone();
        reads.tasks.spawn(async move {
            let inventory = read(&paths, session_id).await.unwrap_or_else(failed);
            let _ = updates
                .send(Update::Resources {
                    session_id,
                    inventory,
                    reloaded,
                })
                .await;
        });
    }
}

async fn read(paths: &RuntimePaths, session_id: SessionId) -> Result<ResourceInventory, String> {
    let mut client = connect(paths).await.map_err(|error| error.to_string())?;
    let action = ClientAction::GetSessionResources { session_id };
    match tokio::time::timeout(REPLY_TIMEOUT, client.request(action)).await {
        Ok(Ok(ServerResult::SessionResources(inventory))) => Ok(inventory),
        Ok(Ok(_)) => Err("unexpected resource inventory response".into()),
        Ok(Err(error)) => Err(error.to_string()),
        Err(_) => Err("the daemon did not send the chat's resources in time".into()),
    }
}
