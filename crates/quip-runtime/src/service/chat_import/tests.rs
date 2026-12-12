use super::*;
use crate::{
    migration::{AGENT_DIR, ChatImportSelection, InventoryLimits, LegacySource},
    service::update::tests::Fixture,
};
use quip_store::Store;
use serde_json::json;
use std::fs;

struct LegacyChats {
    source: LegacySource,
    live: SessionId,
}

impl LegacyChats {
    fn new(fixture: &Fixture) -> Self {
        let home = &fixture.manager.spec.home;
        let source = LegacySource {
            runtime: home.join("legacy runtime"),
            config: home.join("legacy config"),
        };
        fs::create_dir_all(source.runtime.join(AGENT_DIR).join("sessions")).unwrap();
        fs::create_dir_all(&source.config).unwrap();
        let live = SessionId::new();
        let mut store = Store::open(fixture.manager.spec.paths.database()).unwrap();
        store
            .execute(
                &CommandRequest::new(Command::CreateSession {
                    id: live,
                    branch_id: BranchId::new(),
                    parent_id: None,
                    name: "Existing Quip journal".into(),
                    cwd: home.to_str().unwrap().into(),
                    environment: None,
                    tools: None,
                }),
                1,
            )
            .unwrap();
        Self { source, live }
    }

    fn file(&self, name: &str) -> PathBuf {
        self.source
            .runtime
            .join(AGENT_DIR)
            .join("sessions")
            .join(name)
    }

    fn write(&self, name: &str, identity: &str, message: Option<&str>) -> Vec<u8> {
        let mut out = serde_json::to_vec(&json!({
            "type": "session", "version": 3, "id": identity, "timestamp": "2026-03-06T12:00:00Z"
        }))
        .unwrap();
        out.push(b'\n');
        if let Some(message) = message {
            out.extend(
                serde_json::to_vec(&json!({
                    "type": "message", "id": "source-1", "parentId": null,
                    "timestamp": "2026-03-06T12:00:01Z",
                    "message": {"role":"user","content":[{"type":"text","text":message}]}
                }))
                .unwrap(),
            );
            out.push(b'\n');
        }
        fs::write(self.file(name), &out).unwrap();
        out
    }

    fn review(&self, selected: &[(&str, Option<Revision>)]) -> ReviewedChatBatch {
        let inventory = self.source.inventory(InventoryLimits::default()).unwrap();
        let selections = selected
            .iter()
            .map(|(path, revision)| {
                let entry = inventory
                    .sessions
                    .iter()
                    .find(|entry| entry.path == Path::new(path))
                    .unwrap();
                ChatImportSelection {
                    path: (*path).into(),
                    sha256: entry.sha256.clone(),
                    expected_revision: *revision,
                }
            })
            .collect();
        self.source
            .review_chat_imports(&inventory, selections)
            .unwrap()
    }
}

fn offline_pending(fixture: &Fixture, batch: ReviewedChatBatch) -> PendingChatImport {
    let manifest = fixture.manifest();
    PendingChatImport {
        version: 1,
        service_id: manifest.identity.service_id,
        generation: manifest.generation,
        digest: manifest.current.digest,
        phase: Phase::Importing,
        batch,
        receipts: Vec::new(),
        failure: None,
    }
}

#[tokio::test]
async fn lost_cursor_after_chat_commit_replays_the_receipt_and_imports_the_empty_chat() {
    let fixture = Fixture::new(false).await;
    let legacy = LegacyChats::new(&fixture);
    legacy.write("first.jsonl", "first-legacy", Some("Original response"));
    let empty = legacy.write("empty.jsonl", "empty-legacy", None);
    let batch = legacy.review(&[("first.jsonl", None), ("empty.jsonl", None)]);
    let mut writer = batch.open(&fixture.manager.spec.paths).unwrap();
    let after = writer.apply(&batch, 0).unwrap();
    drop(writer);
    let pending = offline_pending(&fixture, batch);
    ownership::begin_chat_import(&fixture.daemon.layout, &pending, 2).unwrap();
    let changed = legacy.write(
        "first.jsonl",
        "first-legacy",
        Some("User changed the source after the commit"),
    );
    let status = fixture.manager.status().await.unwrap();
    assert_eq!(status.pending.as_deref(), Some("importing_chats"));
    assert!(matches!(
        fixture.manager.start().await,
        Err(ServiceError::Degraded(_))
    ));

    let report = fixture
        .manager
        .recover_chat_import()
        .await
        .unwrap()
        .unwrap();
    assert_eq!(report.imported.len(), 2);
    assert_eq!(
        report.imported[0].receipt.session_id,
        after.revision.session_id
    );
    assert!(!report.imported[0].receipt.applied);
    assert_eq!(report.remaining, 0);
    assert!(report.failure.is_none());
    assert_eq!(
        fixture.manager.status().await.unwrap().manager_state,
        ManagerState::Running
    );
    assert!(
        fixture
            .manager
            .recover_chat_import()
            .await
            .unwrap()
            .is_none()
    );

    let store = Store::open(fixture.manager.spec.paths.database()).unwrap();
    assert_eq!(store.list_sessions(10).unwrap().len(), 3);
    assert_eq!(
        store.get_session(legacy.live).unwrap().name,
        "Existing Quip journal"
    );
    assert!(
        store
            .get_session(report.imported[1].receipt.session_id)
            .unwrap()
            .environment
            .is_none()
    );
    assert_eq!(fs::read(legacy.file("first.jsonl")).unwrap(), changed);
    assert_eq!(fs::read(legacy.file("empty.jsonl")).unwrap(), empty);
}

#[tokio::test]
async fn stale_revision_reports_partial_success_and_restarts_only_the_verified_generation() {
    let fixture = Fixture::new(true).await;
    let legacy = LegacyChats::new(&fixture);
    let source_first = legacy.write("first.jsonl", "shared-legacy", Some("First revision"));
    let source_next = legacy.write("next.jsonl", "shared-legacy", Some("Second revision"));
    let source_unused = legacy.write("unused.jsonl", "unused-legacy", None);
    fixture.add_candidate();
    let activated = fixture.manager.update().await.unwrap();
    let previous = fixture.manifest().previous;
    let batch = legacy.review(&[
        ("first.jsonl", None),
        ("next.jsonl", None),
        ("unused.jsonl", None),
    ]);
    let report = fixture
        .manager
        .import_reviewed_chats(&activated, batch)
        .await
        .unwrap();
    assert_eq!(report.imported.len(), 1);
    assert_eq!(report.failure.unwrap().path, Path::new("next.jsonl"));
    assert_eq!(report.remaining, 1);
    let current = fixture.manager.status().await.unwrap();
    assert_eq!(current.executable, activated.executable);
    assert_eq!(current.manager_state, ManagerState::Running);
    assert_eq!(fixture.manifest().previous, previous);

    let reviewed = legacy.review(&[
        ("next.jsonl", Some(report.imported[0].receipt.revision)),
        ("unused.jsonl", None),
    ]);
    let report = fixture
        .manager
        .import_reviewed_chats(&current, reviewed)
        .await
        .unwrap();
    assert!(report.failure.is_none());
    assert_eq!(report.imported.len(), 2);
    assert_eq!(fixture.manifest().previous, previous);
    let live = Store::open(fixture.manager.spec.paths.database()).unwrap();
    assert_eq!(live.list_sessions(10).unwrap().len(), 3);
    assert!(
        fs::read_dir(&fixture.manager.spec.paths.state)
            .unwrap()
            .any(|entry| {
                entry
                    .unwrap()
                    .file_name()
                    .to_string_lossy()
                    .starts_with("journal.sqlite3.pre-v1-")
            })
    );
    assert_eq!(fs::read(legacy.file("first.jsonl")).unwrap(), source_first);
    assert_eq!(fs::read(legacy.file("next.jsonl")).unwrap(), source_next);
    assert_eq!(
        fs::read(legacy.file("unused.jsonl")).unwrap(),
        source_unused
    );
}

#[tokio::test]
async fn interrupted_restart_keeps_the_imported_journal_and_previous_registration() {
    let fixture = Fixture::new(true).await;
    let legacy = LegacyChats::new(&fixture);
    legacy.write("source.jsonl", "source", Some("Committed import"));
    fixture.add_candidate();
    let activated = fixture.manager.update().await.unwrap();
    let before = fixture.manifest();
    fixture.daemon.state.lock().unwrap().fail_candidate = true;
    let batch = legacy.review(&[("source.jsonl", None)]);
    assert!(
        fixture
            .manager
            .import_reviewed_chats(&activated, batch)
            .await
            .is_err()
    );
    let pending = ownership::read_chat_import(&fixture.daemon.layout)
        .unwrap()
        .unwrap();
    assert!(pending.phase == Phase::Restarting);
    assert_eq!(pending.receipts.len(), 1);
    assert_eq!(fixture.manifest().previous, before.previous);
    assert!(matches!(
        fixture.manager.rollback().await,
        Err(ServiceError::Degraded(_))
    ));

    fixture.daemon.state.lock().unwrap().fail_candidate = false;
    let report = fixture
        .manager
        .recover_chat_import()
        .await
        .unwrap()
        .unwrap();
    assert_eq!(report.imported.len(), 1);
    assert!(report.failure.is_none());
    assert_eq!(
        fixture.manifest().current.executable,
        before.current.executable
    );
    assert_eq!(fixture.manifest().previous, before.previous);
    assert!(
        fixture
            .manager
            .recover_chat_import()
            .await
            .unwrap()
            .is_none()
    );
}

#[tokio::test]
async fn active_work_refuses_chat_import_without_committing_any_row() {
    let fixture = Fixture::new(true).await;
    let legacy = LegacyChats::new(&fixture);
    legacy.write("source.jsonl", "source", None);
    fixture.daemon.state.lock().unwrap().busy = true;
    let activated = fixture.manager.status().await.unwrap();
    let batch = legacy.review(&[("source.jsonl", None)]);
    assert!(matches!(
        fixture
            .manager
            .import_reviewed_chats(&activated, batch)
            .await,
        Err(ServiceError::Busy(_))
    ));
    assert!(
        fixture
            .manager
            .recover_chat_import()
            .await
            .unwrap()
            .is_none()
    );
    let live = Store::open(fixture.manager.spec.paths.database()).unwrap();
    assert_eq!(live.list_sessions(10).unwrap().len(), 1);
}
