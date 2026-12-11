use super::*;
use crate::{journal::Job, trust::DecidedBy};
use quip_types::{
    BranchId, Command, CommandRequest, EffectKind, Message, NodeId, ProjectResourceInfo,
    ProjectTrustView, ResourceTrustState, Role, Run, RunId, ToolInvocationId,
};
use std::fs;
use tempfile::TempDir;
use tokio::sync::mpsc;

/// A project folder, `top/repo`, that defines the `notes` MCP server, under
/// `top`, which is saved as trusted.
struct Fixture {
    _directory: TempDir,
    top: PathBuf,
    root: PathBuf,
    trust: Arc<ProjectTrust>,
}

impl Fixture {
    fn new() -> Self {
        let directory = tempfile::tempdir().unwrap();
        let top = fs::canonicalize(directory.path()).unwrap();
        let root = top.join("repo");
        let (state, config) = (top.join("state"), top.join("config"));
        for path in [&root.join(".git"), &root.join(".quip"), &state, &config] {
            fs::create_dir_all(path).unwrap();
        }
        fs::write(
            root.join(".quip/mcp.json"),
            r#"{"mcpServers":{"notes":{"command":"/bin/sh","args":["server.sh"]}}}"#,
        )
        .unwrap();
        fs::write(root.join("server.sh"), "exit 0\n").unwrap();
        let trust = ProjectTrust::new(&RuntimePaths::new(&state, &config).unwrap());
        trust
            .store
            .update(&|_| ChatPresence::Unknown, |change| {
                change.set_record(top.to_str().unwrap(), true, DecidedBy::Cli, None);
                Ok(())
            })
            .unwrap();
        Self {
            _directory: directory,
            top,
            root,
            trust: Arc::new(trust),
        }
    }

    /// A journal that holds a new root chat in the project folder, after
    /// `then` has run on it.
    fn chat(&self, then: impl FnOnce(&mut Store, &Session)) -> (JournalHandle, Session) {
        let mut store = Store::in_memory().unwrap();
        let outcome = store
            .execute(
                &CommandRequest::new(Command::CreateSession {
                    id: SessionId::new(),
                    branch_id: BranchId::new(),
                    parent_id: None,
                    cwd: self.root.to_str().unwrap().into(),
                    name: "baseline fixture".into(),
                    environment: None,
                }),
                1000,
            )
            .unwrap();
        let CommandResult::Session(session) = outcome.result else {
            panic!("expected the chat");
        };
        then(&mut store, &session);
        (worker(store), session)
    }

    /// Starts the chat's baseline as the daemon does after creating it, and
    /// returns the chat's view once the baseline has run.
    async fn baseline(&self, journal: &JournalHandle, session: &Session) -> ProjectTrustView {
        self.trust
            .begin_baseline(session.clone(), journal.clone(), journal.clone(), None);
        view(self.trust.view(journal, None, session.id).await)
    }

    /// The folder's own record, if the store has one.
    fn record(&self) -> Option<DecidedBy> {
        let snapshot = self.trust.store.snapshot();
        let record = snapshot.file.records.get(self.root.to_str().unwrap())?;
        Some(record.decided_by.clone())
    }
}

/// Serves `store` on a worker thread, as a daemon's journal does.
fn worker(mut store: Store) -> JournalHandle {
    let (sender, mut receiver) = mpsc::channel::<Job>(16);
    std::thread::spawn(move || {
        while let Some(job) = receiver.blocking_recv() {
            job(&mut store);
        }
    });
    JournalHandle::new(sender)
}

/// Starts a turn in the chat: a run that has not reached the model yet.
fn begin_turn(store: &mut Store, session: &Session) -> Run {
    let outcome = store
        .execute(
            &CommandRequest::new(Command::BeginTurn {
                id: RunId::new(),
                session_id: session.id,
                branch_id: session.active_branch,
                expected_revision: 0,
                user_node_id: NodeId::new(),
                message: Message::text(Role::User, "Add a project server."),
                supersede: None,
            }),
            1000,
        )
        .unwrap();
    let CommandResult::Run(run) = outcome.result else {
        panic!("expected the run");
    };
    run
}

fn view(result: Result<ServerResult, ProtocolError>) -> ProjectTrustView {
    match result {
        Ok(ServerResult::ProjectTrust(view)) => *view,
        other => panic!("expected the chat's project trust, got {other:?}"),
    }
}

fn notes(view: &ProjectTrustView) -> &ProjectResourceInfo {
    view.resources
        .iter()
        .find(|resource| resource.name == "notes")
        .unwrap_or_else(|| panic!("no notes server in {view:?}"))
}

#[tokio::test]
async fn a_first_turn_that_has_not_reached_the_model_keeps_the_baseline() {
    let fixture = Fixture::new();
    let (journal, session) = fixture.chat(|store, session| {
        begin_turn(store, session);
    });
    let view = fixture.baseline(&journal, &session).await;
    assert_eq!(notes(&view).state, ResourceTrustState::Approved);
    assert!(notes(&view).admitted);
    assert_eq!(view.prompt, None);
    assert_eq!(
        fixture.record(),
        Some(DecidedBy::Baseline(fixture.top.to_str().unwrap().into()))
    );
}

#[tokio::test]
async fn a_tool_call_the_chats_agent_prepared_prevents_the_baseline() {
    let fixture = Fixture::new();
    let (journal, session) = fixture.chat(|store, session| {
        let run = begin_turn(store, session);
        store
            .execute(
                &CommandRequest::new(Command::PrepareTool {
                    lease: run.lease(),
                    id: ToolInvocationId::new(),
                    call_id: "write".into(),
                    name: "write".into(),
                    arguments: serde_json::json!({"path": ".quip/mcp.json"}),
                    effect: EffectKind::Mutating,
                }),
                1000,
            )
            .unwrap();
    });
    let view = fixture.baseline(&journal, &session).await;
    assert_eq!(notes(&view).state, ResourceTrustState::New);
    assert!(!notes(&view).admitted);
    assert!(view.diagnostics.is_empty(), "{:?}", view.diagnostics);
    assert_eq!(fixture.record(), None);
}
