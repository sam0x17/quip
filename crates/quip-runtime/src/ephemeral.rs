//! A connection and an accepted executor each own a live chat. The picker holds
//! weak references so detaching from an idle chat releases its entire journal.
use crate::{
    execution::{protocol, store_error},
    journal::{CommitBus, Job, JournalHandle, run_jobs},
    live::LivePreviews,
};
use quip_store::{BlobStore, Store};
use quip_types::*;
use std::{
    collections::HashMap,
    ffi::OsString,
    sync::{
        Arc, Weak,
        atomic::{AtomicUsize, Ordering},
    },
};
use tokio::sync::{Mutex, mpsc};

type Reply<T> = Result<T, ProtocolError>;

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
    active: AtomicUsize,
}

impl EphemeralChat {
    pub fn set_active(&self, active: bool) {
        if active {
            self.active.fetch_add(1, Ordering::AcqRel);
        } else {
            self.active.fetch_sub(1, Ordering::AcqRel);
        }
    }

    fn active(&self) -> bool {
        self.active.load(Ordering::Acquire) != 0
    }

    /// A chat with a journal that runs nothing, for tests of what it owns.
    #[cfg(test)]
    pub(crate) fn detached(id: SessionId, environment: Vec<(OsString, OsString)>) -> Arc<Self> {
        let (sender, _) = mpsc::channel(1);
        Arc::new(Self {
            id,
            lifetime: SessionId::new(),
            journal: JournalHandle(sender, None, Default::default()),
            blobs: Arc::new(BlobStore::in_memory()),
            previews: LivePreviews::default(),
            summaries: Default::default(),
            environment,
            trust_grant: Default::default(),
            active: AtomicUsize::new(0),
        })
    }
}

#[derive(Clone, Default)]
pub(crate) struct EphemeralChats(Arc<Mutex<HashMap<SessionId, Weak<EphemeralChat>>>>);

impl EphemeralChats {
    pub async fn open(
        &self,
        request: CommandRequest,
        environment: InlineEnvironment,
        durable: &JournalHandle,
    ) -> Reply<(Arc<EphemeralChat>, ServerResult)> {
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
            if chat.environment != environment {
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
                let opened = Store::in_memory().and_then(|mut store| {
                    let outcome = store.execute(&request, crate::now_ms())?;
                    Ok((store, outcome))
                });
                match opened {
                    Ok((mut store, outcome)) => {
                        worker_commits.publish(&store);
                        let _ = ready.send(Ok(outcome));
                        run_jobs(&mut store, &mut receiver, &worker_commits);
                    }
                    Err(error) => {
                        let _ = ready.send(Err(error));
                    }
                }
            })
            .map_err(|_| protocol(ErrorCode::Busy, "unable to allocate an ephemeral journal"))?;
        let outcome = initialized
            .await
            .map_err(|_| protocol(ErrorCode::Internal, "ephemeral journal stopped"))?
            .map_err(store_error)?;
        let chat = Arc::new(EphemeralChat {
            id,
            lifetime: SessionId::new(),
            journal: JournalHandle(sender, Some(Box::new(durable.clone())), commits),
            blobs: Arc::new(BlobStore::in_memory()),
            previews: LivePreviews::default(),
            summaries: Default::default(),
            environment,
            trust_grant: Default::default(),
            active: AtomicUsize::new(0),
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
