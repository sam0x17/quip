//! A connection and an accepted executor each own a live chat. The picker holds
//! weak references so detaching from an idle chat releases its entire journal.
use crate::{
    execution::{protocol, store_error},
    journal::{CommitBus, Job, JournalHandle, run_jobs},
    live::LivePreviews,
};
use quip_store::{BlobStore, Store};
use quip_tools::native::Cancellation;
use quip_types::*;
use std::{
    collections::HashMap,
    ffi::OsString,
    sync::{
        Arc, Weak,
        atomic::{AtomicUsize, Ordering},
    },
    time::{Duration, Instant},
};
use tokio::sync::{Mutex, mpsc};

type Reply<T> = Result<T, ProtocolError>;

const PREVIEW_LEASE: Duration = Duration::from_secs(10);

/// The client can withdraw while the journal check is in flight. Only
/// Checking can become Ready, and only one check holds the promotion lock.
/// A write on any connection makes this lifetime permanently ineligible.
#[derive(Default)]
enum Preview {
    #[default]
    Held,
    Checking,
    Ready(Instant),
    Used,
}

pub(crate) struct EphemeralChat {
    pub id: SessionId,
    /// Private process and cache identity for this lifetime. A later chat
    /// can reuse the user-visible ID while idle tools are still closing.
    pub lifetime: SessionId,
    pub journal: JournalHandle,
    pub blobs: Arc<BlobStore>,
    pub previews: LivePreviews,
    pub summaries: crate::execution::SummaryHistory,
    pub environment: Vec<(OsString, OsString)>,
    /// The chat's project trust grant, "this session only": kept in memory
    /// and gone with the chat.
    pub trust_grant: crate::trust::GrantCell,
    creation: CommandId,
    created_through: EventSequence,
    preview: std::sync::Mutex<Preview>,
    /// Serialize first sends before the project scan. Bound mutations
    /// share access until their result, so the snapshot stays current.
    pub(crate) promotion: Arc<tokio::sync::RwLock<()>>,
    /// The serialized supervisor may promote this lifetime only once.
    pub(crate) promoted: std::sync::atomic::AtomicBool,
    active: AtomicUsize,
    /// Only the serialized supervisor may cancel or launch a shell.
    /// Keep late retries fenced for the lifetime of the unsaved draft.
    cancelled_shells: std::sync::Mutex<std::collections::HashSet<CommandId>>,
    // Only an anonymous chat belongs to one connection. A running turn
    // can retain its journal while the cancellation settles, never its owner.
    disconnect: Option<Cancellation>,
}

impl EphemeralChat {
    pub fn promoted(&self) -> bool {
        self.promoted.load(Ordering::Acquire)
    }

    pub fn is_anonymous(&self) -> bool {
        self.disconnect.is_some()
    }

    pub fn cancellation(chat: Option<&Arc<Self>>) -> Cancellation {
        chat.and_then(|chat| chat.disconnect.as_ref())
            .map(Cancellation::child_token)
            .unwrap_or_default()
    }

    pub(crate) fn touch(&self) {
        *self.preview.lock().expect("preview permission") = Preview::Used;
    }

    fn blocks_update(&self, now: Instant) -> bool {
        !self.promoted()
            && (self.is_anonymous()
                || self.active()
                || !self
                    .preview
                    .try_lock()
                    .is_ok_and(|state| matches!(*state, Preview::Ready(until) if now < until)))
    }

    pub(crate) async fn preview_update(
        &self,
        id: SessionId,
        creation: CommandId,
        allow: bool,
    ) -> Reply<ServerResult> {
        let stale = || {
            protocol(
                ErrorCode::Conflict,
                "This is not an untouched local preview.",
            )
        };
        if self.id != id || self.creation != creation || self.is_anonymous() || self.promoted() {
            return Err(stale());
        }
        if !allow {
            let mut state = self.preview.lock().expect("preview permission");
            if !matches!(*state, Preview::Used) {
                *state = Preview::Held;
            }
            return Ok(ServerResult::PreviewUpdate);
        }

        // Never queue behind a first send or bound mutation. The short
        // admission permit covers validation, not the resulting lease.
        let _idle = self.promotion.try_write().map_err(|_| stale())?;
        let until = Instant::now() + PREVIEW_LEASE;
        {
            let mut state = self.preview.lock().expect("preview permission");
            if self.promoted() || self.active() || matches!(*state, Preview::Used) {
                return Err(stale());
            }
            *state = Preview::Checking;
        }
        let created_through = self.created_through;
        let empty = self
            .journal
            .call(move |store| {
                let session = store.get_session(id)?;
                let branch = store.get_branch(session.active_branch)?;
                Ok(session.root_id == id
                    && session.parent_id.is_none()
                    && session.metadata_revision == 0
                    && !session.archived
                    && branch.session_id == id
                    && branch.head.is_none()
                    && branch.context_revision == 0
                    && store.last_event_sequence()? == created_through
                    && store.list_runs(None, None, 1)?.is_empty()
                    && !store.has_running_jobs()?)
            })
            .await
            .map_err(store_error)?;
        let mut state = self.preview.lock().expect("preview permission");
        if !empty || !matches!(*state, Preview::Checking) || Instant::now() >= until {
            return Err(stale());
        }
        *state = Preview::Ready(until);
        Ok(ServerResult::PreviewUpdate)
    }

    pub fn set_active(&self, active: bool) {
        if active {
            self.touch();
            self.active.fetch_add(1, Ordering::AcqRel);
        } else {
            self.active.fetch_sub(1, Ordering::AcqRel);
        }
    }

    pub fn cancel_first_shell(&self, id: CommandId) {
        self.cancelled_shells
            .lock()
            .expect("draft shell cancellations")
            .insert(id);
    }

    pub fn shell_cancelled(&self, id: CommandId) -> bool {
        self.cancelled_shells
            .lock()
            .expect("draft shell cancellations")
            .contains(&id)
    }

    pub fn active(&self) -> bool {
        self.disconnect.is_none() && self.active.load(Ordering::Acquire) != 0
    }

    /// A chat with a journal that runs nothing, for tests of what it owns.
    #[cfg(test)]
    pub(crate) fn detached(id: SessionId, environment: Vec<(OsString, OsString)>) -> Arc<Self> {
        let (sender, _) = mpsc::channel(1);
        Arc::new(Self {
            id,
            lifetime: SessionId::new(),
            journal: JournalHandle(sender, None, Default::default(), Default::default()),
            blobs: Arc::new(BlobStore::in_memory()),
            previews: LivePreviews::default(),
            summaries: Default::default(),
            environment,
            trust_grant: Default::default(),
            active: AtomicUsize::new(0),
            cancelled_shells: Default::default(),
            creation: CommandId::new(),
            created_through: 0,
            preview: Default::default(),
            promotion: Default::default(),
            promoted: Default::default(),
            disconnect: None,
        })
    }
}

/// One connection owns its anonymous chat. Rebinding to the same chat
/// keeps the owner. Switching away or dropping the connection cancels it.
#[derive(Default)]
pub(crate) struct Binding(Option<Arc<EphemeralChat>>);

impl Binding {
    pub fn current(&self) -> &Option<Arc<EphemeralChat>> {
        &self.0
    }

    pub fn bind(&mut self, chat: Option<Arc<EphemeralChat>>) {
        if let Some(previous) = self.0.take()
            && let Some(token) = &previous.disconnect
            && !chat
                .as_ref()
                .is_some_and(|next| Arc::ptr_eq(next, &previous))
        {
            token.cancel();
        }
        self.0 = chat;
    }
}

impl Drop for Binding {
    fn drop(&mut self) {
        self.bind(None);
    }
}

enum Opening {
    Ephemeral,
    Anonymous(Option<Box<(Store, BlobStore, CommandOutcome)>>),
}

#[derive(Clone, Default)]
pub(crate) struct EphemeralChats(Arc<Mutex<HashMap<SessionId, Weak<EphemeralChat>>>>);

impl EphemeralChats {
    /// A service update cannot hand an in-memory journal to a new
    /// daemon. Admission is closed before this check and a concurrent
    /// open holds an admission permit. Never wait on an opening chat
    /// from the lifecycle loop.
    pub(crate) fn blocks_update(&self) -> bool {
        let Ok(chats) = self.0.try_lock() else {
            return true;
        };
        chats
            .values()
            .filter_map(Weak::upgrade)
            .any(|chat| chat.blocks_update(Instant::now()))
    }

    pub async fn open(
        &self,
        request: CommandRequest,
        environment: InlineEnvironment,
        durable: &JournalHandle,
    ) -> Reply<(Arc<EphemeralChat>, ServerResult)> {
        self.install(request, environment, durable, Opening::Ephemeral)
            .await
    }

    pub async fn open_anonymous(
        &self,
        request: CommandRequest,
        environment: InlineEnvironment,
        branch: Option<Branch>,
        current: Option<&Arc<EphemeralChat>>,
        services: &crate::transfer::TransferServices,
    ) -> Reply<(Arc<EphemeralChat>, ServerResult)> {
        // Copy from the journal this connection is using. A separate
        // read-only snapshot keeps the durable journal free during the copy.
        let copy = if let Some(branch) = branch {
            let create = request.clone();
            let copied = if let Some(chat) = current {
                if branch.session_id != chat.id {
                    return Err(protocol(
                        ErrorCode::Conflict,
                        "anonymous source is not the current conversation",
                    ));
                }
                let blobs = chat.blobs.clone();
                chat.journal
                    .call(move |store| {
                        store.anonymous_copy(&branch, create, &blobs, crate::now_ms())
                    })
                    .await
                    .map_err(store_error)?
            } else {
                let database = services.database.clone();
                let blobs = services.blobs.clone();
                crate::transfer::blocking(&services.permits, move || {
                    let store = Store::open_snapshot(database).map_err(store_error)?;
                    store
                        .anonymous_copy(&branch, create, &blobs, crate::now_ms())
                        .map_err(store_error)
                })
                .await?
            };
            Some(Box::new(copied))
        } else {
            None
        };
        self.install(
            request,
            environment,
            &services.journal,
            Opening::Anonymous(copy),
        )
        .await
    }

    async fn install(
        &self,
        request: CommandRequest,
        environment: InlineEnvironment,
        durable: &JournalHandle,
        opening: Opening,
    ) -> Reply<(Arc<EphemeralChat>, ServerResult)> {
        let creation = request.id;
        let anonymous = matches!(opening, Opening::Anonymous(_));
        let Command::CreateSession {
            id,
            parent_id: None,
            environment: None,
            ..
        } = request.command
        else {
            return Err(protocol(
                ErrorCode::InvalidRequest,
                "ephemeral creation requires a root chat and an inline environment",
            ));
        };
        let environment = crate::environment::decode_ephemeral_environment(environment)
            .map_err(|_| protocol(ErrorCode::InvalidRequest, "invalid ephemeral environment"))?;
        let mut chats = self.0.lock().await;
        chats.retain(|_, chat| chat.strong_count() != 0);
        if let Some(chat) = chats.get(&id).and_then(Weak::upgrade) {
            // An anonymous open is never an attach or a replay. In
            // particular a normal ephemeral open cannot claim its ID.
            if anonymous
                || chat.disconnect.is_some()
                || chat.promoted()
                || chat.environment != environment
            {
                return Err(protocol(
                    ErrorCode::Conflict,
                    "ephemeral creation parameters changed",
                ));
            }
            let outcome = chat
                .journal
                .call(move |store| store.replay_command(&request))
                .await
                .map_err(store_error)?
                .ok_or_else(|| {
                    protocol(
                        ErrorCode::Conflict,
                        "ephemeral session ID is already in use",
                    )
                })?;
            return Ok((chat, ServerResult::Command(Box::new(outcome))));
        }
        let persistent = durable
            .call(move |store| match store.get_session(id) {
                Ok(_) => Ok(true),
                Err(quip_store::StoreError::NotFound { .. }) => Ok(false),
                Err(error) => Err(error),
            })
            .await
            .map_err(store_error)?;
        if persistent {
            return Err(protocol(
                ErrorCode::Conflict,
                "a persistent chat already uses this session ID",
            ));
        }
        if chats.len() >= 128 {
            return Err(protocol(ErrorCode::Busy, "ephemeral chat limit reached"));
        }
        // The initializer only touches SQLite memory. Initialize it before exposing
        // the chat, so a failed schema or create cannot leave a registered handle.
        let (sender, mut receiver) = mpsc::channel::<Job>(64);
        // A chat's own journal numbers its events from 1, so it has its own bus.
        let commits = Arc::new(CommitBus::default());
        let worker_commits = commits.clone();
        let (ready, initialized) = tokio::sync::oneshot::channel();
        std::thread::Builder::new()
            .name("quip-ephemeral".into())
            .spawn(move || {
                let opened = match opening {
                    Opening::Anonymous(Some(copy)) => Ok(*copy),
                    _ => Store::in_memory().and_then(|mut store| {
                        let outcome = store.execute(&request, crate::now_ms())?;
                        Ok((store, BlobStore::in_memory(), outcome))
                    }),
                };
                match opened {
                    Ok((mut store, blobs, outcome)) => {
                        let blobs = Arc::new(blobs);
                        store.set_queue_blobs(blobs.clone());
                        worker_commits.publish(&store);
                        let _ = ready.send(Ok((blobs, outcome)));
                        run_jobs(&mut store, &mut receiver, &worker_commits);
                    }
                    Err(error) => {
                        let _ = ready.send(Err(error));
                    }
                }
            })
            .map_err(|_| protocol(ErrorCode::Busy, "unable to allocate an ephemeral journal"))?;
        let (blobs, outcome) = initialized
            .await
            .map_err(|_| protocol(ErrorCode::Internal, "ephemeral journal stopped"))?
            .map_err(store_error)?;
        let chat = Arc::new(EphemeralChat {
            id,
            lifetime: SessionId::new(),
            journal: JournalHandle(
                sender,
                Some(Box::new(durable.clone())),
                commits,
                Default::default(),
            ),
            blobs,
            previews: LivePreviews::default(),
            summaries: Default::default(),
            environment,
            trust_grant: Default::default(),
            active: AtomicUsize::new(0),
            cancelled_shells: Default::default(),
            creation,
            created_through: outcome.last_event,
            preview: Default::default(),
            promotion: Default::default(),
            promoted: Default::default(),
            disconnect: anonymous.then(Cancellation::new),
        });
        chats.insert(id, Arc::downgrade(&chat));
        Ok((chat, ServerResult::Command(Box::new(outcome))))
    }

    /// Exclude an ephemeral open of this ID until the durable create or
    /// fork has entered the FIFO journal. The next ephemeral open will
    /// check the durable journal after that write. No lock spans its reply.
    pub async fn enqueue<T>(
        &self,
        destination: Option<SessionId>,
        submit: impl FnOnce() -> T,
    ) -> Reply<T> {
        let Some(id) = destination else {
            return Ok(submit());
        };
        let chats = self.0.lock().await;
        if chats.get(&id).and_then(Weak::upgrade).is_some() {
            return Err(protocol(
                ErrorCode::Conflict,
                "ephemeral session ID is already in use",
            ));
        }
        Ok(submit())
    }

    pub async fn contains(&self, id: SessionId) -> bool {
        self.0
            .lock()
            .await
            .get(&id)
            .and_then(Weak::upgrade)
            .is_some()
    }

    /// A side connection proves it belongs to the opener without sending
    /// the captured environment again or replaying a create after expiry.
    pub async fn owned(&self, id: SessionId, creation: CommandId) -> Option<Arc<EphemeralChat>> {
        self.0
            .lock()
            .await
            .get(&id)
            .and_then(Weak::upgrade)
            .filter(|chat| !chat.is_anonymous() && !chat.promoted() && chat.creation == creation)
    }

    pub async fn active(&self, id: SessionId) -> Option<Arc<EphemeralChat>> {
        self.0
            .lock()
            .await
            .get(&id)
            .and_then(Weak::upgrade)
            .filter(|chat| chat.active())
    }

    pub async fn list(&self) -> Reply<ServerResult> {
        let chats: Vec<_> = self
            .0
            .lock()
            .await
            .values()
            .filter_map(Weak::upgrade)
            .filter(|chat| chat.active())
            .collect();
        let mut rows = Vec::new();
        for chat in chats {
            let id = chat.id;
            let row = chat
                .journal
                .call(move |store| store.get_session(id))
                .await
                .map_err(store_error)?;
            if chat.active() && !row.archived {
                rows.push(row);
            }
        }
        Ok(ServerResult::Sessions(rows))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn preview_permission_expires_and_work_cannot_restore_it() {
        let chat = EphemeralChat::detached(SessionId::new(), vec![]);
        let now = Instant::now();
        assert!(chat.blocks_update(now));
        *chat.preview.lock().unwrap() = Preview::Ready(now + PREVIEW_LEASE);
        assert!(!chat.blocks_update(now));
        assert!(chat.blocks_update(now + PREVIEW_LEASE));
        chat.set_active(true);
        assert!(chat.blocks_update(now));
        chat.set_active(false);
        assert!(chat.blocks_update(now));
    }
}
