use super::*;
use crate::{
    Settings,
    ephemeral::EphemeralChats,
    journal::Job,
    trust::{
        ApprovedEntry, ApprovedManifest, DecidedBy, Eviction, MAX_GRANTS, MAX_STORE_BYTES, Record,
        ResourceKind, StoreFile,
    },
};
use quip_types::{
    BranchId, Command, CommandRequest, DecisionSource, EffectKind, InlineEnvironment, Message,
    NodeId, ProjectResourceInfo, ProjectTrustChoice, ProjectTrustView, ResourceTrustState, Role,
    Run, RunId, ToolInvocationId,
};
use std::{fs, os::unix::fs::PermissionsExt, sync::mpsc as std_mpsc, time::Instant};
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
        fs::set_permissions(&config, fs::Permissions::from_mode(0o700)).unwrap();
        let trust = ProjectTrust::new(&RuntimePaths::new(&state, &config).unwrap());
        trust
            .store
            .update(
                &|_| ChatPresence::Unknown,
                Eviction::UntrustedGrants,
                |change| {
                    change.set_record(top.to_str().unwrap(), true, DecidedBy::Cli, None);
                    Ok(())
                },
            )
            .unwrap();
        Self {
            _directory: directory,
            top,
            root,
            trust: Arc::new(trust),
        }
    }

    /// A command that creates a root chat in the project folder.
    fn create(&self) -> CommandRequest {
        CommandRequest::new(Command::CreateSession {
            id: SessionId::new(),
            branch_id: BranchId::new(),
            parent_id: None,
            cwd: self.root.to_str().unwrap().into(),
            name: "baseline fixture".into(),
            environment: None,
            tools: None,
        })
    }

    /// A journal that holds a new root chat in the project folder, after
    /// `then` has run on it.
    fn chat(&self, then: impl FnOnce(&mut Store, &Session)) -> (JournalHandle, Session) {
        let mut store = Store::in_memory().unwrap();
        let outcome = store.execute(&self.create(), 1000).unwrap();
        let CommandResult::Session(session) = outcome.result else {
            panic!("expected the chat");
        };
        then(&mut store, &session);
        (worker(store), session)
    }

    /// Starts the chat's baseline as the daemon does after creating it, and
    /// returns the chat's view once the baseline has run.
    async fn baseline(&self, journal: &JournalHandle, session: &Session) -> ProjectTrustView {
        self.trust.begin_baseline(
            session.clone(),
            journal.clone(),
            journal.clone(),
            None,
            Default::default(),
        );
        view(
            self.trust
                .view(journal, None, session.id, Default::default())
                .await,
        )
    }

    /// The folder's own record, if the store has one.
    fn record(&self) -> Option<DecidedBy> {
        let snapshot = self.trust.store.snapshot();
        let record = snapshot.file.records.get(self.root.to_str().unwrap())?;
        Some(record.decided_by.clone())
    }
}

/// Serves `store` on a worker thread, as a daemon's journal does.
fn worker(store: Store) -> JournalHandle {
    let (open, gate) = std_mpsc::channel();
    open.send(()).unwrap();
    gated(store, gate)
}

/// Serves `store` on a worker thread once `gate` receives or closes, so
/// every job before then waits.
fn gated(mut store: Store, gate: std_mpsc::Receiver<()>) -> JournalHandle {
    let (sender, mut receiver) = mpsc::channel::<Job>(16);
    std::thread::spawn(move || {
        let _ = gate.recv();
        while let Some(job) = receiver.blocking_recv() {
            job(&mut store);
        }
    });
    JournalHandle::new(sender)
}

/// A journal for the chats whose grants the store keeps, which holds no
/// chat and answers only once `open` sends, and a grant in the store for a
/// chat elsewhere, so that a baseline asks that journal about it and waits.
fn held_grants(fixture: &Fixture) -> (JournalHandle, std_mpsc::Sender<()>) {
    fixture
        .trust
        .store
        .update(
            &|_| ChatPresence::Unknown,
            Eviction::UntrustedGrants,
            |change| {
                let elsewhere = fixture.top.join("elsewhere");
                change.set_grant(SessionId::new(), elsewhere.to_str().unwrap(), false, None);
                Ok(())
            },
        )
        .unwrap();
    let (open, gate) = std_mpsc::channel();
    (gated(Store::in_memory().unwrap(), gate), open)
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
                from_queue: None,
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

/// Fails a test whose `future` waits far past the baseline wait.
async fn bounded<T>(future: impl Future<Output = T>) -> T {
    tokio::time::timeout(Duration::from_secs(5), future)
        .await
        .expect("the wait for a baseline must end")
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

#[tokio::test]
async fn stalled_mcp_reviews_leave_turn_scans_available() {
    let fixture = Fixture::new();
    let (journal, session) = fixture.chat(|_, _| {});
    let context = ChatSource::new(session.clone(), None)
        .context(&fixture.trust.paths)
        .unwrap();
    // Block every manager slot, as a filesystem operation can do even
    // after its caller has timed out. A turn must still start.
    let reviews = &fixture.trust.mcp_reviews;
    let permits = reviews
        .try_acquire_many(reviews.available_permits() as u32)
        .unwrap();
    let cancellation = Cancellation::new();
    assert!(matches!(
        bounded(fixture.trust.scan_for_turn(&context, &cancellation)).await,
        TurnScan::Scanned(_)
    ));
    let review = || {
        fixture
            .trust
            .review_mcp(&journal, None, session.id, Default::default())
    };
    assert!(
        bounded(review()).await.is_none(),
        "saturated reviews must time out"
    );
    drop(permits);
    assert!(bounded(review()).await.is_some());
}

#[tokio::test]
async fn an_evaluation_waits_for_the_chats_baseline() {
    let fixture = Fixture::new();
    let (durable, open) = held_grants(&fixture);
    let (journal, session) = fixture.chat(|_, _| {});
    fixture.trust.begin_baseline(
        session.clone(),
        journal.clone(),
        durable,
        None,
        Default::default(),
    );
    let mut read = tokio::spawn({
        let (trust, journal) = (fixture.trust.clone(), journal.clone());
        async move {
            trust
                .view(&journal, None, session.id, Default::default())
                .await
        }
    });
    assert!(
        tokio::time::timeout(Duration::from_millis(300), &mut read)
            .await
            .is_err(),
        "the view must wait for the baseline"
    );
    open.send(()).unwrap();
    let view = view(read.await.unwrap());
    assert_eq!(notes(&view).state, ResourceTrustState::Approved);
    assert!(notes(&view).admitted);
    assert_eq!(
        fixture.record(),
        Some(DecidedBy::Baseline(fixture.top.to_str().unwrap().into()))
    );
}

#[tokio::test]
async fn an_evaluation_waits_for_a_baseline_only_so_long() {
    let mut fixture = Fixture::new();
    let wait = Duration::from_millis(200);
    Arc::get_mut(&mut fixture.trust).unwrap().baseline_wait = wait;
    let (durable, open) = held_grants(&fixture);
    let (journal, session) = fixture.chat(|_, _| {});
    fixture.trust.begin_baseline(
        session.clone(),
        journal.clone(),
        durable,
        None,
        Default::default(),
    );

    // A turn's scan and a view go on without the baseline once the wait
    // ends, with the resources still pending.
    let started = Instant::now();
    let cancellation = Cancellation::new();
    let context = ChatSource::new(session.clone(), None)
        .context(&fixture.trust.paths)
        .unwrap();
    let TurnScan::Scanned(scan) =
        bounded(fixture.trust.scan_for_turn(&context, &cancellation)).await
    else {
        panic!("expected the folder's scan");
    };
    assert!(started.elapsed() >= wait);
    let evaluation = fixture.trust.evaluate_scan(&context, &scan);
    assert_eq!(evaluation.entries.len(), 1);
    assert!(!evaluation.entries[0].info.admitted);
    let started = Instant::now();
    let pending = view(
        bounded(
            fixture
                .trust
                .view(&journal, None, session.id, Default::default()),
        )
        .await,
    );
    assert!(started.elapsed() >= wait);
    assert_eq!(notes(&pending).state, ResourceTrustState::New);
    assert!(!notes(&pending).admitted);

    // The baseline still records the folder once it can.
    open.send(()).unwrap();
    bounded(async {
        while lock(&fixture.trust.baselines).contains_key(&session.id) {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await;
    let recorded = view(
        fixture
            .trust
            .view(&journal, None, session.id, Default::default())
            .await,
    );
    assert!(notes(&recorded).admitted);
}

#[tokio::test]
async fn a_failed_baseline_gives_its_reason_in_the_chats_view() {
    let fixture = Fixture::new();
    // The file turns invalid after the service read it.
    let path = fixture.trust.store.path();
    fs::write(&path, "{").unwrap();
    let (journal, session) = fixture.chat(|_, _| {});
    let failed = fixture.baseline(&journal, &session).await;
    let reason = format!(
        "could not record the parent folder baseline: trust store is invalid; move it aside: {}",
        path.display()
    );
    assert_eq!(failed.diagnostics.first(), Some(&reason));
    assert_eq!(notes(&failed).state, ResourceTrustState::New);
    assert!(!notes(&failed).admitted);
    assert_eq!(fixture.record(), None);
    // Later views keep the reason; other chats do not get it.
    let again = view(
        fixture
            .trust
            .view(&journal, None, session.id, Default::default())
            .await,
    );
    assert_eq!(again.diagnostics.first(), Some(&reason));
    let (other, session) = fixture.chat(|_, _| {});
    let unrelated = view(
        fixture
            .trust
            .view(&other, None, session.id, Default::default())
            .await,
    );
    assert!(!unrelated.diagnostics.contains(&reason));
}

#[tokio::test]
async fn nothing_but_an_ephemeral_chat_keeps_its_grant() {
    let fixture = Fixture::new();
    fixture
        .trust
        .store
        .update(
            &|_| ChatPresence::Unknown,
            Eviction::UntrustedGrants,
            |change| {
                change.remove_record(fixture.top.to_str().unwrap());
                Ok(())
            },
        )
        .unwrap();
    let durable = worker(Store::in_memory().unwrap());
    let chats = EphemeralChats::default();
    let (chat, receipt) = chats
        .open(fixture.create(), InlineEnvironment(String::new()), &durable)
        .await
        .unwrap();
    let session = created_session(&receipt).unwrap().clone();
    fixture
        .trust
        .begin_opened(&chat, &receipt, &durable, Default::default());
    let pending = view(
        fixture
            .trust
            .view(&chat.journal, Some(&chat), session.id, Default::default())
            .await,
    );
    assert!(!notes(&pending).admitted);
    let granted = view(
        fixture
            .trust
            .choose(
                &durable,
                &chat.journal,
                Some(&chat),
                Default::default(),
                ProjectTrustUpdate {
                    session_id: session.id,
                    choice: ProjectTrustChoice::TrustSession,
                    root: pending.root.clone(),
                    expected_manifest_digest: pending.manifest_digest.clone(),
                },
            )
            .await,
    );
    assert_eq!(granted.session_grant, Some(true));
    assert!(notes(&granted).admitted);
    assert!(fixture.trust.store.snapshot().file.sessions.is_empty());

    // The service keeps no copy: the grant goes with the chat.
    let grant = Arc::downgrade(&chat.trust_grant);
    drop(chat);
    assert!(
        grant.upgrade().is_none(),
        "only the chat may keep its grant"
    );
    assert!(!chats.contains(session.id).await);
}

#[tokio::test]
async fn under_always_a_full_store_refuses_a_chat_decision_rather_than_evict_another() {
    let fixture = Fixture::new();
    // The daemon reads settings only from a private configuration directory.
    let paths = fixture.trust.paths.clone();
    fs::set_permissions(&paths.config, fs::Permissions::from_mode(0o700)).unwrap();
    let trust = Arc::new(ProjectTrust::new(&paths));
    let settings = SettingsStore::open(&paths.config).unwrap();
    let mut saved = settings
        .initialize(Settings {
            default_project_trust: DefaultProjectTrust::Always,
            ..Settings::default()
        })
        .unwrap();
    assert_eq!(trust.policy(), DefaultProjectTrust::Always);
    // Other chats' untrusted decisions fill the store.
    let elsewhere = fixture.top.join("elsewhere");
    trust
        .store
        .update(
            &|_| ChatPresence::Unknown,
            Eviction::UntrustedGrants,
            |change| {
                for _ in 0..MAX_GRANTS {
                    change.set_grant(SessionId::new(), elsewhere.to_str().unwrap(), false, None);
                }
                Ok(())
            },
        )
        .unwrap();
    let filled = trust.store.snapshot().file.sessions.clone();
    // A journal that cannot be read, so every grant counts as a live chat's.
    let (sender, receiver) = mpsc::channel::<Job>(1);
    drop(receiver);
    let durable = JournalHandle::new(sender);
    let (journal, session) = fixture.chat(|_, _| {});
    let pending = view(
        trust
            .view(&journal, None, session.id, Default::default())
            .await,
    );
    let refuse = || {
        trust.choose(
            &durable,
            &journal,
            None,
            Default::default(),
            ProjectTrustUpdate {
                session_id: session.id,
                choice: ProjectTrustChoice::UntrustSession,
                root: pending.root.clone(),
                expected_manifest_digest: pending.manifest_digest.clone(),
            },
        )
    };

    // Evicting one of them would start the folder's resources in its chat.
    let error = refuse().await.unwrap_err();
    assert_eq!(error.message, TrustError::StoreFull.to_string());
    assert_eq!(trust.store.snapshot().file.sessions, filled);

    // Under "ask" the oldest one makes room, as before.
    let mut ask = saved.settings.clone();
    ask.default_project_trust = DefaultProjectTrust::Ask;
    saved = settings.update(&saved.stamp, ask).unwrap();
    assert_eq!(
        saved.settings.default_project_trust,
        DefaultProjectTrust::Ask
    );
    let refused = view(refuse().await);
    assert_eq!(refused.session_grant, Some(false));
    let sessions = &trust.store.snapshot().file.sessions;
    assert_eq!(sessions.len(), MAX_GRANTS);
    assert!(sessions.contains_key(&session.id));
}

/// Plants a store that holds what `store` holds, untrusted grants for
/// `grants` in a folder with no decision, the first the oldest, and
/// explicit records for folders under `/filler`, so that it is `slack`
/// bytes short of its budget.
fn fill(store: &TrustStore, grants: &[SessionId], slack: usize) {
    let budget = MAX_STORE_BYTES - slack;
    let mut file = (*store.snapshot().file).clone();
    for (index, id) in grants.iter().enumerate() {
        let grant = Grant {
            root: "/elsewhere".into(),
            trusted: false,
            revision: file.revision,
            decided_at_ms: 1,
            last_used_ms: 1 + index as u64,
            approved: None,
        };
        file.sessions.insert(*id, grant);
    }
    let digest = |seed: usize| format!("sha256:{seed:064x}");
    let large = Record {
        trusted: true,
        revision: file.revision,
        decided_at_ms: 1,
        decided_by: DecidedBy::Cli,
        approved: Some(ApprovedManifest {
            manifest_digest: digest(0),
            entries: (0..64)
                .map(|index| {
                    let entry = ApprovedEntry {
                        entry_digest: digest(index),
                        definition: digest(index),
                        executable: Some(digest(index)),
                        referenced: digest(index),
                        kind: ResourceKind::McpStdio,
                        summary: "s".repeat(128),
                    };
                    (format!("mcp/server-{index:02}"), entry)
                })
                .collect(),
        }),
    };
    let small = Record {
        trusted: false,
        approved: None,
        ..large.clone()
    };
    let size = |file: &StoreFile| serde_json::to_vec(file).unwrap().len();
    // Large records, then small ones, each counted a byte above what the
    // file spends on it, then one whose path takes the rest.
    for (name, record, room) in [("large", &large, 64 * 1024), ("small", &small, 2048)] {
        let each = serde_json::to_vec(&(format!("/filler/{name}-0000"), record))
            .unwrap()
            .len();
        let count = budget.saturating_sub(size(&file) + room) / each;
        for index in 0..count {
            file.records
                .insert(format!("/filler/{name}-{index:04}"), record.clone());
        }
    }
    let pad = |length: usize| format!("/filler/pad-{}", "x".repeat(length));
    file.records.insert(pad(1), small.clone());
    let short = budget - size(&file);
    file.records.remove(&pad(1));
    file.records.insert(pad(1 + short), small);
    let bytes = serde_json::to_vec(&file).unwrap();
    assert_eq!(bytes.len(), budget);
    let path = store.path();
    let temporary = path.with_extension("planted");
    fs::write(&temporary, &bytes).unwrap();
    fs::set_permissions(&temporary, fs::Permissions::from_mode(0o600)).unwrap();
    fs::rename(&temporary, &path).unwrap();
}

#[tokio::test]
async fn under_always_a_baseline_that_needs_room_keeps_every_chat_decision() {
    let fixture = Fixture::new();
    // The daemon reads settings only from a private configuration directory.
    let paths = fixture.trust.paths.clone();
    fs::set_permissions(&paths.config, fs::Permissions::from_mode(0o700)).unwrap();
    let trust = Arc::new(ProjectTrust::new(&paths));
    let settings = SettingsStore::open(&paths.config).unwrap();
    let saved = settings
        .initialize(Settings {
            default_project_trust: DefaultProjectTrust::Always,
            ..Settings::default()
        })
        .unwrap();
    let grants: Vec<SessionId> = (0..8).map(|_| SessionId::new()).collect();
    fill(&trust.store, &grants, 64);
    let filled = fs::read(trust.store.path()).unwrap();
    // A journal that cannot be read, so every grant counts as a live chat's.
    let (sender, receiver) = mpsc::channel::<Job>(1);
    drop(receiver);
    let durable = JournalHandle::new(sender);
    let baseline = |trust: &Arc<ProjectTrust>| {
        let trust = trust.clone();
        let (journal, session) = fixture.chat(|_, _| {});
        let durable = durable.clone();
        async move {
            trust.begin_baseline(
                session.clone(),
                journal.clone(),
                durable,
                None,
                Default::default(),
            );
            view(
                trust
                    .view(&journal, None, session.id, Default::default())
                    .await,
            )
        }
    };

    // The baseline needs more room than the file has, and only the chat
    // decisions could give it.
    let failed = baseline(&trust).await;
    assert_eq!(
        failed.diagnostics.first(),
        Some(&baseline_diagnostic(&TrustError::StoreFull))
    );
    assert_eq!(fs::read(trust.store.path()).unwrap(), filled);

    // Under "ask" the oldest of them make room.
    let mut ask = saved.settings.clone();
    ask.default_project_trust = DefaultProjectTrust::Ask;
    settings.update(&saved.stamp, ask).unwrap();
    let written = baseline(&trust).await;
    assert!(written.diagnostics.is_empty(), "{:?}", written.diagnostics);
    assert_eq!(
        fixture.record(),
        Some(DecidedBy::Baseline(fixture.top.to_str().unwrap().into()))
    );
    let sessions = &trust.store.snapshot().file.sessions;
    assert!(!sessions.contains_key(&grants[0]));
    assert!(sessions.contains_key(&grants[7]));
}

#[test]
fn a_write_keeps_every_chat_decision_while_the_settings_file_cannot_be_read() {
    let fixture = Fixture::new();
    let paths = fixture.trust.paths.clone();
    // A configuration directory that others can read is not read at all.
    // A private umask can otherwise make this directory safe at creation.
    fs::set_permissions(&paths.config, fs::Permissions::from_mode(0o755)).unwrap();
    let trust = ProjectTrust::new(&paths);
    assert_eq!(trust.policy(), DefaultProjectTrust::Ask);
    assert_eq!(trust.eviction(), Eviction::KeepGrants);
    fs::set_permissions(&paths.config, fs::Permissions::from_mode(0o700)).unwrap();
    let trust = ProjectTrust::new(&paths);
    // No settings file means the defaults.
    assert_eq!(trust.eviction(), Eviction::UntrustedGrants);
    let settings = SettingsStore::open(&paths.config).unwrap();
    settings
        .initialize(Settings {
            default_project_trust: DefaultProjectTrust::Always,
            ..Settings::default()
        })
        .unwrap();
    assert_eq!(trust.policy(), DefaultProjectTrust::Always);
    assert_eq!(trust.eviction(), Eviction::KeepGrants);

    // Once the file cannot be read, evaluations keep the value last read,
    // and so would a daemon that never read one, under its default, but
    // writes keep every grant, since the file may set "always" again.
    let file = paths.config.join("settings.toml");
    fs::write(&file, "[unclosed").unwrap();
    assert_eq!(trust.policy(), DefaultProjectTrust::Always);
    assert_eq!(trust.eviction(), Eviction::KeepGrants);
    let fresh = ProjectTrust::new(&paths);
    assert_eq!(fresh.policy(), DefaultProjectTrust::Ask);
    assert_eq!(fresh.eviction(), Eviction::KeepGrants);
    fs::remove_file(&file).unwrap();
    assert_eq!(fresh.eviction(), Eviction::UntrustedGrants);
    assert_eq!(trust.eviction(), Eviction::UntrustedGrants);
    assert_eq!(trust.policy(), DefaultProjectTrust::Ask);
}

/// Creates a chat in `cwd`, a child agent's chat when it has a `parent`.
fn create_chat(store: &mut Store, cwd: &Path, parent: Option<SessionId>) -> Session {
    let outcome = store
        .execute(
            &CommandRequest::new(Command::CreateSession {
                id: SessionId::new(),
                branch_id: BranchId::new(),
                parent_id: parent,
                cwd: cwd.to_str().unwrap().into(),
                name: "folder decision fixture".into(),
                environment: None,
                tools: None,
            }),
            1000,
        )
        .unwrap();
    let CommandResult::Session(session) = outcome.result else {
        panic!("expected the chat");
    };
    session
}

#[test]
fn a_chats_folder_decision_follows_its_grant_and_a_child_its_root_chat() {
    let fixture = Fixture::new();
    let other = tempfile::tempdir().unwrap();
    let outside = fs::canonicalize(other.path()).unwrap();
    let gone = outside.join("gone");
    fs::create_dir(&gone).unwrap();
    let mut store = Store::in_memory().unwrap();
    let root = create_chat(&mut store, &fixture.root, None);
    let undecided = create_chat(&mut store, &outside, None);
    let removed = create_chat(&mut store, &gone, None);
    // Each child runs in the other folder than its root chat.
    let child = create_chat(&mut store, &outside, Some(root.id));
    let undecided_child = create_chat(&mut store, &fixture.root, Some(undecided.id));
    let journal = worker(store);
    let decision =
        |session: &Session, grant| fixture.trust.folder_decision(&journal, session, grant);

    // The folder follows the trusted folder above it; one that nothing
    // decides is not trusted while the policy asks.
    let trusted = FolderDecision {
        trusted: true,
        source: DecisionSource::Inherited {
            path: fixture.top.to_str().unwrap().into(),
        },
    };
    let not_trusted = FolderDecision {
        trusted: false,
        source: DecisionSource::Undecided,
    };
    assert_eq!(decision(&root, None), Some(trusted.clone()));
    assert_eq!(decision(&undecided, None), Some(not_trusted.clone()));
    // A child agent's chat follows its root chat's folder, wherever it runs.
    assert_eq!(decision(&child, None), Some(trusted));
    assert_eq!(decision(&undecided_child, None), Some(not_trusted));
    // A folder that cannot be opened trusts nothing.
    fs::remove_dir(&gone).unwrap();
    assert_eq!(decision(&removed, None), None);

    // The chat's own decision governs it, and its children.
    let root_folder = fixture.root.to_str().unwrap().to_owned();
    fixture
        .trust
        .store
        .update(
            &|_| ChatPresence::Unknown,
            Eviction::UntrustedGrants,
            |change| {
                change.set_grant(root.id, &root_folder, false, None);
                Ok(())
            },
        )
        .unwrap();
    let granted = FolderDecision {
        trusted: false,
        source: DecisionSource::Grant,
    };
    assert_eq!(decision(&root, None), Some(granted.clone()));
    assert_eq!(decision(&child, None), Some(granted));
    // An ephemeral chat's grant is the one it keeps in memory.
    let revision = fixture.trust.store.snapshot().file.revision;
    let ephemeral: GrantCell = Arc::new(Mutex::new(Some(Grant {
        root: outside.to_str().unwrap().into(),
        trusted: true,
        revision,
        decided_at_ms: 0,
        last_used_ms: 0,
        approved: None,
    })));
    assert_eq!(
        decision(&undecided, Some(&ephemeral)),
        Some(FolderDecision {
            trusted: true,
            source: DecisionSource::Grant,
        })
    );
}

#[tokio::test]
async fn private_extension_commands_wait_for_the_public_chats_baseline() {
    let fixture = Fixture::new();
    let config = fixture.top.join("config");
    fs::set_permissions(&config, fs::Permissions::from_mode(0o700)).unwrap();
    let settings = crate::SettingsStore::open(&config).unwrap();
    settings.initialize(Settings::default()).unwrap();
    let mut extensions =
        crate::extensions::Extensions::new(settings, true, Arc::default(), fixture.trust.clone());
    let chat = crate::ephemeral::EphemeralChat::detached(SessionId::new(), vec![]);
    let (done, wait) = watch::channel(false);
    lock(&fixture.trust.baselines).insert(chat.id, wait);
    let scope = extensions.scope(chat.id, &fixture.root, &[], Some(&chat));
    let cancel = Cancellation::new();
    let listing = scope.list_commands(false, &cancel);
    tokio::pin!(listing);
    // Poll exactly once. A real wait subscribes to the pending baseline
    // before submitting any work to a background scanner.
    tokio::select! {
        biased;
        _ = &mut listing => panic!("listed before the grant was ready"),
        _ = std::future::ready(()) => {}
    }
    assert_eq!(done.receiver_count(), 2);
    done.send(true).unwrap();
    let listed = listing.await;
    assert!(listed.diagnostics.is_empty(), "{:?}", listed.diagnostics);
    assert_eq!(done.receiver_count(), 1);
    extensions.shutdown().await.unwrap();
}

/// Open a draft under the trusted parent and optionally override its
/// baseline with a session-only choice, as the launch flags do.
async fn first_draft(
    fixture: &Fixture,
    choice: Option<ProjectTrustChoice>,
) -> (Arc<EphemeralChat>, ProjectTrustView) {
    let durable = worker(Store::in_memory().unwrap());
    let (chat, receipt) = EphemeralChats::default()
        .open(fixture.create(), InlineEnvironment(String::new()), &durable)
        .await
        .unwrap();
    let trust = &fixture.trust;
    trust.begin_opened(&chat, &receipt, &durable, Default::default());
    let mut reviewed = view(
        trust
            .view(&chat.journal, Some(&chat), chat.id, Default::default())
            .await,
    );
    assert!(notes(&reviewed).admitted);
    if let Some(choice) = choice {
        reviewed = view(
            trust
                .choose(
                    &durable,
                    &chat.journal,
                    Some(&chat),
                    Default::default(),
                    ProjectTrustUpdate {
                        session_id: chat.id,
                        choice,
                        root: reviewed.root,
                        expected_manifest_digest: reviewed.manifest_digest,
                    },
                )
                .await,
        );
    }
    (chat, reviewed)
}

fn first_target(fixture: &Fixture) -> (CommandRequest, Session) {
    let create = fixture.create();
    let mut store = Store::in_memory().unwrap();
    let CommandResult::Session(session) = store.execute(&create, 1).unwrap().result else {
        panic!("expected a chat");
    };
    (create, session)
}

#[tokio::test]
async fn first_turn_keeps_the_draft_decision_across_a_lost_reply_and_restart() {
    for choice in [
        None,
        Some(ProjectTrustChoice::TrustSession),
        Some(ProjectTrustChoice::UntrustSession),
    ] {
        let fixture = Fixture::new();
        let (draft, reviewed) = first_draft(&fixture, choice).await;
        let (create, session) = first_target(&fixture);
        let id = session.id;
        let guard = fixture
            .trust
            .prepare_first_turn(draft, session, Default::default(), (&reviewed).into())
            .await
            .unwrap();
        let mut store = Store::in_memory().unwrap();
        assert!(fixture.trust.store.snapshot().grant(id).is_none());
        let error = guard
            .commit(&mut store, |store| {
                assert_eq!(
                    fixture.trust.store.snapshot().grant(id).map(|g| g.trusted),
                    reviewed.session_grant
                );
                // Stand in for the release inside the real first-turn
                // transaction. This test exercises the trust file only.
                store.release_first_id(id)?;
                store.execute(&create, 1)?;
                Err::<(), _>(StoreError::Io(std::io::Error::other("reply lost")))
            })
            .unwrap_err();
        assert!(matches!(error, StoreError::Io(_)));
        let restarted = Arc::new(ProjectTrust::new(&fixture.trust.paths));
        let journal = worker(store);
        restarted.collect_garbage(&journal).await;
        let saved = view(restarted.view(&journal, None, id, Default::default()).await);
        assert_eq!(saved.session_grant, reviewed.session_grant);
        assert_eq!(saved.folder, reviewed.folder);
        assert_eq!(notes(&saved), notes(&reviewed));
    }
}

#[tokio::test]
async fn first_turn_never_lends_a_grant_to_a_competing_creation() {
    let fixture = Fixture::new();
    let (draft, reviewed) = first_draft(&fixture, Some(ProjectTrustChoice::TrustSession)).await;
    let (create, target) = first_target(&fixture);
    let mut store = Store::in_memory().unwrap();
    for collision in [false, true] {
        let guard = fixture
            .trust
            .prepare_first_turn(
                draft.clone(),
                target.clone(),
                Default::default(),
                (&reviewed).into(),
            )
            .await
            .unwrap();
        if collision {
            store.execute(&create, 1).unwrap();
        }
        let error = guard
            .commit(&mut store, |_| {
                assert!(!collision);
                assert!(fixture.trust.store.snapshot().grant(target.id).is_some());
                Err::<(), _>(StoreError::Invalid("invalid prompt".into()))
            })
            .unwrap_err();
        assert_eq!(matches!(error, StoreError::Conflict(_)), collision);
        assert!(fixture.trust.store.snapshot().grant(target.id).is_none());
    }
}

#[tokio::test]
async fn first_turn_rechecks_the_manifest_root_and_actual_grant() {
    let fixture = Fixture::new();
    let (draft, reviewed) = first_draft(&fixture, Some(ProjectTrustChoice::UntrustSession)).await;
    let (_, target) = first_target(&fixture);
    let prepare = |target, review| {
        fixture
            .trust
            .prepare_first_turn(draft.clone(), target, Default::default(), review)
    };
    let mut forged = quip_types::FirstTurnTrust::from(&reviewed);
    forged.session_grant = Some(true);
    assert!(prepare(target.clone(), forged).await.is_err());
    let mut moved = target.clone();
    moved.cwd = fixture.top.to_str().unwrap().into();
    assert!(prepare(moved, (&reviewed).into()).await.is_err());
    let guard = prepare(target.clone(), (&reviewed).into()).await.unwrap();
    let grant = lock(&draft.trust_grant).take();
    let mut store = Store::in_memory().unwrap();
    assert!(matches!(
        guard.commit::<()>(&mut store, |_| panic!("a choice changed")),
        Err(StoreError::Conflict(_))
    ));
    *lock(&draft.trust_grant) = grant;
    fs::write(fixture.root.join("server.sh"), "exit 4\n").unwrap();
    assert!(prepare(target, (&reviewed).into()).await.is_err());
}

#[tokio::test]
async fn a_full_trust_store_returns_an_actionable_first_submission_refusal() {
    for choice in [
        ProjectTrustChoice::TrustSession,
        ProjectTrustChoice::UntrustSession,
    ] {
        let fixture = Fixture::new();
        let (draft, reviewed) = first_draft(&fixture, Some(choice)).await;
        let trust = &fixture.trust;
        let elsewhere = fixture.top.join("elsewhere");
        trust
            .store
            .update(&|_| ChatPresence::Unknown, Eviction::KeepGrants, |change| {
                for _ in 0..MAX_GRANTS {
                    change.set_grant(SessionId::new(), elsewhere.to_str().unwrap(), false, None);
                }
                Ok(())
            })
            .unwrap();
        let before = trust.store.snapshot();
        let (_, target) = first_target(&fixture);
        let Err(error) = trust
            .prepare_first_turn(draft, target, Default::default(), (&reviewed).into())
            .await
        else {
            panic!("a new grant would displace another chat's decision")
        };
        assert_eq!(error.code, ErrorCode::InvalidRequest, "{error:?}");
        assert_eq!(error.message, TrustError::StoreFull.to_string());
        assert_eq!(trust.store.snapshot().file, before.file);
    }
}

#[tokio::test]
async fn first_turn_cannot_reinstate_a_superseded_grant() {
    for (choice, trusted) in [
        (ProjectTrustChoice::TrustSession, true),
        (ProjectTrustChoice::UntrustSession, false),
    ] {
        let fixture = Fixture::new();
        let (draft, reviewed) = first_draft(&fixture, Some(choice)).await;
        let (_, target) = first_target(&fixture);
        let guard = fixture
            .trust
            .prepare_first_turn(
                draft.clone(),
                target.clone(),
                Default::default(),
                (&reviewed).into(),
            )
            .await
            .unwrap();
        fixture
            .trust
            .store
            .update(&|_| ChatPresence::Unknown, Eviction::KeepGrants, |change| {
                change.set_record(
                    fixture.root.to_str().unwrap(),
                    !trusted,
                    DecidedBy::Cli,
                    None,
                );
                Ok(())
            })
            .unwrap();
        let mut store = Store::in_memory().unwrap();
        assert!(matches!(
            guard.commit::<()>(&mut store, |_| panic!(
                "a later folder decision already won"
            )),
            Err(StoreError::Conflict(_))
        ));
        assert!(fixture.trust.store.snapshot().grant(target.id).is_none());
        let latest = view(
            fixture
                .trust
                .view(&draft.journal, Some(&draft), draft.id, Default::default())
                .await,
        );
        assert_eq!(latest.session_grant, Some(trusted));
        assert_eq!(latest.folder.trusted, !trusted);
        if trusted {
            assert!(!latest.effective_trusted);
        }
        assert!(
            fixture
                .trust
                .prepare_first_turn(draft, target, Default::default(), (&latest).into())
                .await
                .is_err()
        );
    }
}

#[tokio::test]
async fn first_turn_keeps_a_refusal_after_the_last_resource_is_removed() {
    let fixture = Fixture::new();
    let (draft, _) = first_draft(&fixture, Some(ProjectTrustChoice::UntrustSession)).await;
    let trust = &fixture.trust;
    let manifest = fixture.root.join(".quip/mcp.json");
    let bytes = fs::read(&manifest).unwrap();
    fs::remove_file(&manifest).unwrap();
    let reviewed = view(
        trust
            .view(&draft.journal, Some(&draft), draft.id, Default::default())
            .await,
    );
    assert!(reviewed.resources.is_empty());
    let mut store = Store::in_memory().unwrap();
    let (create, session) = first_target(&fixture);
    let id = session.id;
    let guard = trust
        .prepare_first_turn(draft, session, Default::default(), (&reviewed).into())
        .await
        .unwrap();
    guard
        .commit(&mut store, |store| {
            store.release_first_id(id)?;
            store.execute(&create, 1)
        })
        .unwrap();
    SettingsStore::open(&trust.paths.config)
        .unwrap()
        .initialize(Settings {
            default_project_trust: DefaultProjectTrust::Always,
            ..Settings::default()
        })
        .unwrap();
    fs::write(&manifest, bytes).unwrap();
    let restart = Arc::new(ProjectTrust::new(&fixture.trust.paths));
    let journal = worker(store);
    let saved = view(restart.view(&journal, None, id, Default::default()).await);
    assert_eq!(saved.policy, DefaultProjectTrust::Always);
    assert_eq!(saved.session_grant, Some(false));
    assert!(!saved.effective_trusted && !notes(&saved).admitted);
}

// Dismissing a question only lets the user proceed with the resources
// already admitted. It must not change any saved approvals.
async fn check_dismissed_first_turn(
    fixture: &Fixture,
    draft: Arc<EphemeralChat>,
    reviewed: &ProjectTrustView,
) {
    let trust = &fixture.trust;
    let before = trust.store.snapshot();
    let grant = lock(&draft.trust_grant).clone();
    let (create, target) = first_target(fixture);
    let id = target.id;
    assert_eq!(reviewed.policy, DefaultProjectTrust::Ask);
    assert!(!notes(reviewed).admitted);

    // Sending the same review without its pending question is stale.
    let mut wrong = reviewed.clone();
    wrong.prompt = None;
    assert!(matches!(
        trust
            .prepare_first_turn(
                draft.clone(),
                target.clone(),
                Default::default(),
                (&wrong).into()
            )
            .await,
        Err(ProtocolError {
            code: ErrorCode::Conflict,
            ..
        })
    ));
    let guard = trust
        .prepare_first_turn(draft, target.clone(), Default::default(), reviewed.into())
        .await
        .unwrap();
    let mut store = Store::in_memory().unwrap();
    guard
        .commit(&mut store, |store| {
            store.release_first_id(id)?;
            store.execute(&create, 1)?;
            begin_turn(store, &target);
            Ok(())
        })
        .unwrap();

    let restarted = Arc::new(ProjectTrust::new(&trust.paths));
    let journal = worker(store);
    restarted.collect_garbage(&journal).await;
    let after = restarted.store.snapshot();
    assert_eq!(after.file.records, before.file.records);
    assert_eq!(after.grant(id), grant.as_ref());
    let saved = view(restarted.view(&journal, None, id, Default::default()).await);
    assert_eq!(saved.prompt, reviewed.prompt);
    assert_eq!(saved.folder, reviewed.folder);
    assert_eq!(saved.resources, reviewed.resources);
}

#[tokio::test]
async fn first_turn_after_dismissing_first_seen_keeps_the_folder_undecided() {
    let fixture = Fixture::new();
    let trust = &fixture.trust;
    trust
        .store
        .update(&|_| ChatPresence::Unknown, Eviction::KeepGrants, |change| {
            change.remove_record(fixture.top.to_str().unwrap());
            Ok(())
        })
        .unwrap();
    let durable = worker(Store::in_memory().unwrap());
    let (draft, receipt) = EphemeralChats::default()
        .open(fixture.create(), InlineEnvironment(String::new()), &durable)
        .await
        .unwrap();
    trust.begin_opened(&draft, &receipt, &durable, Default::default());
    let reviewed = view(
        trust
            .view(&draft.journal, Some(&draft), draft.id, Default::default())
            .await,
    );
    assert_eq!(
        reviewed.prompt,
        Some(quip_types::TrustPromptReason::FirstSeen)
    );
    assert_eq!(reviewed.folder.source, DecisionSource::Undecided);
    assert_eq!(reviewed.session_grant, None);
    check_dismissed_first_turn(&fixture, draft, &reviewed).await;
}

#[tokio::test]
async fn first_turn_after_dismissing_changed_keeps_only_unchanged_resources_approved() {
    for choice in [None, Some(ProjectTrustChoice::TrustSession)] {
        let fixture = Fixture::new();
        fs::write(
            fixture.root.join(".quip/mcp.json"),
            r#"{"mcpServers":{
                "notes":{"command":"/bin/sh","args":["server.sh"]},
                "other":{"command":"/bin/sh","args":["other.sh"]}
            }}"#,
        )
        .unwrap();
        fs::write(fixture.root.join("other.sh"), "exit 0\n").unwrap();
        let (draft, approved) = first_draft(&fixture, choice).await;
        assert_eq!(approved.resources.len(), 2);
        assert!(approved.resources.iter().all(|resource| resource.admitted));
        if choice.is_some() {
            assert_eq!(approved.session_grant, Some(true));
            assert_eq!(approved.folder.source, DecisionSource::Grant);
        }
        fs::write(fixture.root.join("server.sh"), "exit 12\n").unwrap();
        let reviewed = view(
            fixture
                .trust
                .view(&draft.journal, Some(&draft), draft.id, Default::default())
                .await,
        );
        assert_eq!(
            reviewed.prompt,
            Some(quip_types::TrustPromptReason::Changed)
        );
        assert!(matches!(
            notes(&reviewed).state,
            ResourceTrustState::Changed { .. }
        ));
        assert!(
            reviewed
                .resources
                .iter()
                .any(|resource| resource.name == "other" && resource.admitted)
        );
        check_dismissed_first_turn(&fixture, draft, &reviewed).await;
    }
}

#[tokio::test]
async fn first_turn_rejects_a_second_resource_change_after_dismissal() {
    let fixture = Fixture::new();
    let (draft, _) = first_draft(&fixture, Some(ProjectTrustChoice::TrustSession)).await;
    let trust = &fixture.trust;
    let path = fixture.root.join("server.sh");
    fs::write(&path, "exit 12\n").unwrap();
    let reviewed = view(
        trust
            .view(&draft.journal, Some(&draft), draft.id, Default::default())
            .await,
    );
    assert_eq!(
        reviewed.prompt,
        Some(quip_types::TrustPromptReason::Changed)
    );
    let before = trust.store.snapshot();
    fs::write(&path, "exit 123\n").unwrap();
    let latest = view(
        trust
            .view(&draft.journal, Some(&draft), draft.id, Default::default())
            .await,
    );
    assert_eq!(latest.prompt, reviewed.prompt);
    assert_ne!(latest.manifest_digest, reviewed.manifest_digest);
    let (_, target) = first_target(&fixture);
    assert!(matches!(
        trust
            .prepare_first_turn(draft, target, Default::default(), (&reviewed).into())
            .await,
        Err(ProtocolError {
            code: ErrorCode::Conflict,
            ..
        })
    ));
    assert_eq!(trust.store.snapshot().file, before.file);
}

#[tokio::test]
async fn first_turn_refuses_a_policy_change_or_an_expanded_approval() {
    let fixture = Fixture::new();
    let trust = &fixture.trust;
    let (draft, reviewed) = first_draft(&fixture, Some(ProjectTrustChoice::TrustSession)).await;
    let (_, target) = first_target(&fixture);
    let guard = trust
        .prepare_first_turn(
            draft.clone(),
            target.clone(),
            Default::default(),
            (&reviewed).into(),
        )
        .await
        .unwrap();
    SettingsStore::open(&trust.paths.config)
        .unwrap()
        .initialize(Settings {
            default_project_trust: DefaultProjectTrust::Always,
            ..Settings::default()
        })
        .unwrap();
    let mut store = Store::in_memory().unwrap();
    assert!(matches!(
        guard.commit::<()>(&mut store, |_| panic!("the policy changed")),
        Err(StoreError::Conflict(_))
    ));
    assert!(trust.store.snapshot().grant(target.id).is_none());

    fs::write(fixture.root.join("server.sh"), "exit 5\n").unwrap();
    let latest = view(
        trust
            .view(&draft.journal, Some(&draft), draft.id, Default::default())
            .await,
    );
    assert!(latest.prompt.is_none() && notes(&latest).admitted);
    assert_ne!(latest.manifest_digest, reviewed.manifest_digest);
    assert!(
        trust
            .prepare_first_turn(draft, target, Default::default(), (&latest).into())
            .await
            .is_err()
    );
}

#[tokio::test]
async fn first_turn_removes_a_grant_left_by_a_crash_before_commit() {
    let fixture = Fixture::new();
    let (draft, _) = first_draft(&fixture, Some(ProjectTrustChoice::TrustSession)).await;
    let grant = lock(&draft.trust_grant).clone().unwrap();
    let trust = &fixture.trust.store;
    let id = SessionId::new();
    trust
        .first_grant(id, &grant, &trust.snapshot())
        .unwrap()
        .publish()
        .unwrap();
    let restarted = Arc::new(ProjectTrust::new(&fixture.trust.paths));
    assert!(restarted.store.snapshot().grant(id).is_some());
    restarted
        .collect_garbage(&worker(Store::in_memory().unwrap()))
        .await;
    assert!(restarted.store.snapshot().grant(id).is_none());
}
