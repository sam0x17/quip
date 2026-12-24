//! Publish eligible saved chats through the native Gent binding. Discovery can
//! call back into this daemon to resolve a name, so neither the supervisor
//! nor the journal worker may wait on it.
use super::{
    Chats, McpServers, SettingsStore,
    gent::{Discovery, Registration},
};
use crate::{RuntimePaths, journal::JournalHandle, trust::global_mcp_unshadowed};
use quip_types::{SessionCursor, SessionId, ToolFilter};
use std::{collections::HashSet, path::Path, sync::Arc, time::Duration};
use tokio::sync::{Semaphore, mpsc};

const PAGE: u32 = 32;
const RESCAN: Duration = Duration::from_secs(60);

impl McpServers {
    pub(crate) fn start_registration(&mut self, journal: JournalHandle, paths: RuntimePaths) {
        if self.gent == Discovery::default() || self.registration.is_some() {
            return;
        }
        self.native = Some((journal.clone(), paths.clone()));
        let (tx, rx) = mpsc::channel(64);
        self.registration = Some(tx);
        let directory = Directory {
            journal,
            paths,
            settings: self.settings.clone(),
            discovery: self.gent.clone(),
            admission: self.server_admission.clone(),
            chats: self.chats.clone(),
            bindings: Bindings::default(),
        };
        // This task is stopped along with other MCP connections at shutdown.
        self.tasks.spawn(directory.run(rx));
    }

    pub(crate) fn discover_chat(&self, id: SessionId) {
        if let Some(tx) = &self.registration {
            // The next scan covers a burst that exceeds the queue.
            let _ = tx.try_send(id);
        }
    }
}

struct Directory {
    journal: JournalHandle,
    paths: RuntimePaths,
    settings: SettingsStore,
    discovery: Discovery,
    admission: Arc<Semaphore>,
    chats: Chats,
    bindings: Bindings,
}

/// The previous target identifies confirmed sessions. It never grants
/// permission to make a new registration during a failed status check.
#[derive(Default)]
pub(super) struct Bindings {
    previous: Option<Registration>,
    pub(super) confirmed: HashSet<SessionId>,
}

impl Bindings {
    pub(super) async fn refresh(
        &mut self,
        discovery: &Discovery,
        settings: &SettingsStore,
    ) -> Option<Registration> {
        // Suspend new work on a failed probe. Forget registrations only
        // on opt-out, loss of the native installation, or a changed target.
        let Some(node) = discovery.registration(settings).await.ok()? else {
            *self = Self::default();
            return None;
        };
        if self
            .previous
            .as_ref()
            .is_none_or(|old| !node.same_target(old))
        {
            self.confirmed.clear();
            self.previous = Some(node.clone());
        }
        Some(node)
    }
}

impl Directory {
    async fn run(mut self, mut recent: mpsc::Receiver<SessionId>) {
        // The daemon may start before Gent, or discovery may be enabled
        // after an existing chat was saved. Revisit unsuccessful bindings.
        loop {
            let current = self.bindings.refresh(&self.discovery, &self.settings).await;
            if let Some(node) = &current {
                self.scan(node, &mut recent).await;
            }
            let next = tokio::time::sleep(RESCAN);
            tokio::pin!(next);
            loop {
                tokio::select! {
                    _ = &mut next => break,
                    id = recent.recv() => match id {
                        Some(id) => if let Some(node) = &current {
                            self.consider(node, id).await;
                        },
                        None => return,
                    }
                }
            }
        }
    }

    async fn scan(&mut self, node: &Registration, recent: &mut mpsc::Receiver<SessionId>) {
        let mut before = None;
        loop {
            let Ok(page) = self
                .journal
                .call(move |store| store.list_sessions_page(before, PAGE))
                .await
            else {
                return;
            };
            let Some(last) = page.last() else {
                return;
            };
            before = Some(SessionCursor {
                updated_at: last.updated_at,
                id: last.id,
            });
            for chat in page {
                // Give new turns a chance even during a large first scan.
                if let Ok(id) = recent.try_recv() {
                    self.consider(node, id).await;
                }
                if chat.parent_id.is_none() {
                    self.consider(node, chat.id).await;
                }
            }
        }
    }

    async fn consider(&mut self, node: &Registration, id: SessionId) {
        if self.bindings.confirmed.contains(&id) {
            return;
        }
        let slot = self
            .chats
            .lock()
            .expect("MCP chats lock")
            .get(&id)
            .and_then(|chat| chat.existing_slot("gent"));
        if node
            .register(
                id,
                &self.paths.state,
                &self.paths.config,
                slot.as_deref(),
                &self.admission,
                || eligible(&self.journal, &self.settings, id, &self.paths.config),
            )
            .await
        {
            self.bindings.confirmed.insert(id);
        }
    }
}

async fn eligible(
    journal: &JournalHandle,
    settings: &SettingsStore,
    id: SessionId,
    config: &Path,
) -> bool {
    eligible_for(journal, settings, id, config, None).await
}

pub(super) async fn eligible_for(
    journal: &JournalHandle,
    settings: &SettingsStore,
    id: SessionId,
    config: &Path,
    call: Option<(quip_types::RunLease, &str)>,
) -> bool {
    let lease = call.map(|(lease, _)| lease);
    let Ok(Some((cwd, chain))) = journal
        .call(move |store| {
            let session = store.get_session(id)?;
            if let Some(lease) = lease
                && !store.active_run(id)?.is_some_and(|run| {
                    run.lease() == lease
                        && run.branch_id == session.active_branch
                        && !run.pause_requested
                        && run.state == quip_types::RunState::Running
                })
            {
                return Ok(None);
            }
            if session.archived || session.parent_id.is_some() || !store.has_saved_message(id)? {
                return Ok(None);
            }
            Ok(Some((
                session.effective_cwd().to_owned(),
                store.tool_flag_chain(id)?,
            )))
        })
        .await
    else {
        return false;
    };
    let Ok(tools) = settings.load_tools() else {
        return false;
    };
    let filter = ToolFilter::resolve(&tools, &chain);
    if !filter.enables("mcp__gent__gent_identity")
        || !filter.enables(call.map_or("mcp__gent__gent_register", |(_, name)| name))
    {
        return false;
    }
    let config = config.to_owned();
    tokio::task::spawn_blocking(move || global_mcp_unshadowed(Path::new(&cwd), &config, "gent"))
        .await
        .unwrap_or(false)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Settings, journal::Job};
    use quip_store::Store;
    use quip_types::{
        BranchId, Command, CommandRequest, Message, NodeId, NodePayload, Role, ToolFlags,
    };
    use std::fs;

    #[tokio::test]
    async fn only_nonempty_saved_chats_with_native_tools_are_eligible() {
        let root = tempfile::tempdir().unwrap();
        let config = root.path().join("settings");
        let cwd = root.path().canonicalize().unwrap();
        let settings = SettingsStore::open(&config).unwrap();
        settings.initialize(Settings::default()).unwrap();
        let (sender, mut jobs) = mpsc::channel::<Job>(8);
        let journal = JournalHandle::new(sender);
        let worker = tokio::spawn(async move {
            let mut store = Store::in_memory().unwrap();
            while let Some(job) = jobs.recv().await {
                job(&mut store);
            }
        });
        let command =
            |action| journal.call(move |store| store.execute(&CommandRequest::new(action), 1));
        let id = SessionId::new();
        let branch_id = BranchId::new();
        command(Command::CreateSession {
            id,
            branch_id,
            parent_id: None,
            cwd: cwd.to_str().unwrap().into(),
            name: "Existing".into(),
            environment: None,
            tools: None,
        })
        .await
        .unwrap();
        let allowed = || eligible(&journal, &settings, id, &config);
        assert!(!allowed().await);
        command(Command::AppendNode {
            session_id: id,
            branch_id,
            expected_revision: 0,
            id: NodeId::new(),
            payload: NodePayload::Message(Message::text(Role::User, "first")),
            lease: None,
            consume_mail: None,
        })
        .await
        .unwrap();
        assert!(allowed().await);
        for (revision, name) in ["mcp__gent__gent_register", "mcp__gent__gent_identity"]
            .into_iter()
            .enumerate()
        {
            command(Command::SetChatTools {
                session_id: id,
                expected_revision: revision as u64,
                flags: ToolFlags {
                    exclude: vec![name.into()],
                    ..Default::default()
                },
            })
            .await
            .unwrap();
            assert!(!allowed().await);
        }
        command(Command::SetChatTools {
            session_id: id,
            expected_revision: 2,
            flags: ToolFlags::default(),
        })
        .await
        .unwrap();
        for folder in [".quip", quip_types::compat::PROJECT_DIR] {
            let dir = cwd.join(folder);
            fs::create_dir(&dir).unwrap();
            let file = dir.join("mcp.json");
            fs::write(&file, r#"{"mcpServers":{"gent":{"command":"other"}}}"#).unwrap();
            assert!(!allowed().await);
            fs::write(&file, "{").unwrap();
            assert!(!allowed().await);
            fs::remove_file(&file).unwrap();
            let target = dir.join("safe.json");
            fs::write(&target, r#"{"mcpServers":{}}"#).unwrap();
            std::os::unix::fs::symlink(&target, &file).unwrap();
            assert!(!allowed().await);
            fs::remove_file(&file).unwrap();
            fs::remove_file(target).unwrap();
            fs::remove_dir(&dir).unwrap();
            std::os::unix::fs::symlink(&config, &dir).unwrap();
            assert!(!allowed().await);
            fs::remove_file(&dir).unwrap();
        }
        assert!(allowed().await);
        let revision = journal
            .call(move |store| store.get_session(id))
            .await
            .unwrap()
            .metadata_revision;
        command(Command::ArchiveSession {
            session_id: id,
            expected_revision: revision,
        })
        .await
        .unwrap();
        assert!(!allowed().await);
        drop(journal);
        worker.await.unwrap();
    }
}
