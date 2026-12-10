//! Edit patches, fetched by a task of their own on their own daemon
//! connections, so the worker's 250 ms refresh never waits for them. At most
//! two are in flight, taken in the order the terminal asks: edits on screen
//! first, then the rest of the window, newest first. Each is converted for
//! display here, off the terminal's thread. Failures are quiet: the edit
//! keeps showing that its diff is loading, and is asked for again.

use super::{Update, Worker, connect, exchange};
use crate::{
    TuiError,
    transcript::{DiffView, EditFile},
};
use quip_runtime::{Client, RuntimeError, RuntimePaths};
use quip_types::{ClientAction, ErrorCode, ServerResult, SessionId, ToolInvocationId};
use std::{
    collections::{HashMap, HashSet, VecDeque},
    sync::Arc,
    time::Duration,
};
use tokio::{
    sync::{mpsc, watch},
    task::{JoinHandle, JoinSet},
    time::Instant,
};

/// Requests in flight at once, each on its own connection.
pub(crate) const MAX_IN_FLIGHT: usize = 2;
/// Patch bytes one request asks for. An edit displays at most 50 KiB.
pub(crate) const MAX_PATCH_BYTES: u32 = 256 * 1024;
/// A failed request is tried again after this long.
const RETRY_DELAY: Duration = Duration::from_secs(1);
/// A moved patch is read from a blob the daemon verifies first.
const REPLY_TIMEOUT: Duration = Duration::from_secs(30);

/// A chat and whether its connections must bind to it (ephemeral chats).
type Scope = (SessionId, bool);

#[derive(Clone, Default)]
struct Wanted {
    scope: Option<Scope>,
    tool_ids: Vec<ToolInvocationId>,
    /// The serial of the last answer the terminal took in.
    seen: u64,
    /// Bumped when the worker reconnects: the daemon may have changed.
    epoch: u64,
}

/// The worker's handle on the patch task, which starts with the first list.
#[derive(Default)]
pub(super) struct Patches {
    wanted: Option<watch::Sender<Wanted>>,
    task: Option<JoinHandle<()>>,
}

impl Drop for Patches {
    fn drop(&mut self) {
        if let Some(task) = self.task.take() {
            task.abort();
        }
    }
}

impl Patches {
    /// The daemon may have been replaced: patches are worth asking for again.
    pub(super) fn reconnected(&mut self) {
        if let Some(wanted) = &self.wanted {
            wanted.send_modify(|wanted| wanted.epoch += 1);
        }
    }

    /// Stop fetching for the chat the worker left.
    pub(super) fn forget(&mut self) {
        if let Some(wanted) = &self.wanted {
            wanted.send_modify(|wanted| {
                wanted.scope = None;
                wanted.tool_ids.clear();
            });
        }
    }
}

impl Worker {
    /// Replace the list of patches to fetch for the attached chat. `seen` is
    /// the serial of the last answer the terminal took in.
    pub(super) fn want_patches(
        &mut self,
        session_id: SessionId,
        tool_ids: Vec<ToolInvocationId>,
        seen: u64,
    ) {
        if self
            .attached
            .as_ref()
            .is_none_or(|session| session.id != session_id)
        {
            return;
        }
        let scope = (session_id, self.private_scope == Some(session_id));
        let (paths, updates) = (&self.paths, &self.updates);
        let patches = &mut self.patches;
        let wanted = patches.wanted.get_or_insert_with(|| {
            let (sender, receiver) = watch::channel(Wanted::default());
            patches.task = Some(tokio::spawn(fetch(
                paths.clone(),
                updates.clone(),
                receiver,
            )));
            sender
        });
        wanted.send_modify(|wanted| {
            wanted.scope = Some(scope);
            wanted.tool_ids = tool_ids;
            wanted.seen = seen;
        });
    }
}

type Done = (
    Option<Client>,
    Scope,
    ToolInvocationId,
    Result<ServerResult, TuiError>,
);

async fn fetch(
    paths: RuntimePaths,
    updates: mpsc::Sender<Update>,
    mut wanted: watch::Receiver<Wanted>,
) {
    let mut current = Wanted::default();
    let mut queue = VecDeque::new();
    let mut in_flight = HashSet::new();
    // Patches answered, by serial, that the terminal has not yet taken in.
    // The watch channel keeps only the latest list, so a patch the terminal
    // took in and then dropped from its cache may be listed again before
    // this task sees a list without it. The serial the terminal has seen
    // tells the two apart.
    let mut answered = HashMap::new();
    let mut serial = 0_u64;
    let mut requests: JoinSet<Done> = JoinSet::new();
    let mut idle: Vec<Client> = Vec::new();
    let mut unsupported = false;
    let mut paused_until: Option<Instant> = None;
    loop {
        if paused_until.is_some_and(|until| until <= Instant::now()) {
            paused_until = None;
        }
        while paused_until.is_none() && !unsupported && requests.len() < MAX_IN_FLIGHT {
            let (Some(scope), Some(tool_id)) = (current.scope, queue.pop_front()) else {
                break;
            };
            in_flight.insert(tool_id);
            let (client, paths) = (idle.pop(), paths.clone());
            requests.spawn(async move {
                let (client, result) = request(&paths, client, scope, tool_id).await;
                (client, scope, tool_id, result)
            });
        }
        tokio::select! {
            changed = wanted.changed() => {
                if changed.is_err() {
                    break;
                }
                let next = wanted.borrow_and_update().clone();
                if next.epoch != current.epoch {
                    idle.clear();
                    if std::mem::take(&mut unsupported) {
                        let _ = updates.send(Update::ToolPatchSupport(true)).await;
                    }
                }
                if next.scope != current.scope {
                    idle.clear();
                    answered.clear();
                }
                answered.retain(|tool_id, answer| {
                    *answer > next.seen && next.tool_ids.contains(tool_id)
                });
                queue = next
                    .tool_ids
                    .iter()
                    .filter(|tool_id| {
                        !in_flight.contains(*tool_id) && !answered.contains_key(*tool_id)
                    })
                    .copied()
                    .collect();
                current = next;
            }
            Some(done) = requests.join_next(), if !requests.is_empty() => {
                let Ok((client, scope, tool_id, result)) = done else {
                    continue;
                };
                in_flight.remove(&tool_id);
                if let Some(client) = client.filter(|_| Some(scope) == current.scope) {
                    idle.push(client);
                }
                let view = match result {
                    Ok(ServerResult::ToolPatch { patch, truncated, blob, display }) => patch.map(|patch| {
                        Arc::new(DiffView::new(
                            &patch,
                            truncated,
                            blob.as_ref().map(|blob| blob.sha256.as_str()),
                            display.as_ref().and_then(EditFile::from_display),
                        ))
                    }),
                    Err(TuiError::Runtime(RuntimeError::Remote(error)))
                        if matches!(error.code, ErrorCode::InvalidRequest | ErrorCode::VersionMismatch) =>
                    {
                        unsupported = true;
                        queue.clear();
                        let _ = updates.send(Update::ToolPatchSupport(false)).await;
                        continue;
                    }
                    // The daemon has no such call, or answered oddly.
                    Err(TuiError::Runtime(RuntimeError::Remote(error)))
                        if error.code == ErrorCode::NotFound => None,
                    Ok(_) => None,
                    // Busy, a lost connection or a timeout: ask again later.
                    Err(_) => {
                        if current.tool_ids.contains(&tool_id) {
                            queue.push_back(tool_id);
                        }
                        paused_until = Some(Instant::now() + RETRY_DELAY);
                        continue;
                    }
                };
                serial += 1;
                if Some(scope) == current.scope {
                    answered.insert(tool_id, serial);
                }
                let _ = updates
                    .send(Update::ToolPatch {
                        tool_id,
                        view,
                        serial,
                    })
                    .await;
            }
            _ = tokio::time::sleep_until(paused_until.unwrap_or_else(Instant::now)), if paused_until.is_some() => {}
        }
    }
}

/// A connection for the chat's patches, bound to it when it is ephemeral.
async fn open(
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

/// One request, on `client` or a new connection. The connection is kept
/// unless it failed.
async fn request(
    paths: &RuntimePaths,
    client: Option<Client>,
    (session_id, private): Scope,
    tool_id: ToolInvocationId,
) -> (Option<Client>, Result<ServerResult, TuiError>) {
    let mut client = match client {
        Some(client) => client,
        None => match open(paths, session_id, private).await {
            Ok(client) => client,
            Err(error) => return (None, Err(error)),
        },
    };
    let result = tokio::time::timeout(
        REPLY_TIMEOUT,
        client.request(ClientAction::GetToolPatch {
            tool_id,
            max_bytes: MAX_PATCH_BYTES,
        }),
    )
    .await
    .map_err(|_| TuiError::Message("the daemon did not send the patch in time".into()))
    .and_then(|result| result.map_err(Into::into));
    let keep = matches!(
        &result,
        Ok(_) | Err(TuiError::Runtime(RuntimeError::Remote(_)))
    );
    (keep.then_some(client), result)
}
