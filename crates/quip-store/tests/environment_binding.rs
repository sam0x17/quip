use quip_store::{
    AgentActor, AgentPolicy, AgentWorktree, BlobStore, CommandDisposition, DirectoryRewrite,
    DirectoryUse, EnvironmentReferences, GOAL_STATE_MEDIA_TYPE, LegacyImportRequest,
    PreparedImport, Store, StoreError, sessions_under, worktrees_under,
};
use quip_types::*;
use std::{
    collections::BTreeMap,
    fs,
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
};

/// The store's `ENVIRONMENT_BINDING_SCHEMA_VERSION`, which follows the agent
/// steps that reached `main` first. It changes here and there together.
const BINDING_SCHEMA: u32 = 17;
const PROJECT: &str = "/work/project";
const WORKTREE: &str = "/state/worktrees/child";

struct Fixture {
    directory: tempfile::TempDir,
    path: PathBuf,
    store: Store,
    blobs: BlobStore,
    root: Session,
    environment: EnvironmentId,
    policy: AgentPolicy,
}

impl Fixture {
    fn new() -> Self {
        let directory = tempfile::Builder::new()
            .permissions(fs::Permissions::from_mode(0o700))
            .tempdir()
            .unwrap();
        let path = directory.path().join("journal.sqlite3");
        let blobs = BlobStore::open(directory.path().join("blobs")).unwrap();
        let mut store = Store::open(&path).unwrap();
        let environment = EnvironmentId::new();
        let CommandResult::Session(root) = store
            .execute(
                &CommandRequest::new(Command::CreateSession {
                    id: SessionId::new(),
                    branch_id: BranchId::new(),
                    parent_id: None,
                    cwd: PROJECT.into(),
                    name: "Root chat".into(),
                    environment: Some(environment),
                    tools: None,
                }),
                1,
            )
            .unwrap()
            .result
        else {
            panic!("expected a session");
        };
        Self {
            directory,
            path,
            store,
            blobs,
            root,
            environment,
            policy: AgentPolicy::new("fixture-qwen".into()),
        }
    }

    fn get(&self, id: SessionId) -> Session {
        self.store.get_session(id).unwrap()
    }

    fn spawn(&mut self, parent: SessionId, workspace: AgentWorkspace) -> Session {
        let id = SessionId::new();
        self.store
            .execute_agent(
                &AgentRequest {
                    id: CommandId::new(),
                    command: AgentCommand::Spawn(Box::new(SpawnAgent {
                        effort: None,
                        reason: None,
                        context: None,
                        id,
                        parent_id: parent,
                        branch_id: BranchId::new(),
                        parent_goal: None,
                        name: "Child".into(),
                        objective: "Read the fixture and report what it contains.".into(),
                        model: None,
                        permissions: AgentPermissions {
                            files: AgentFileAccess::Read,
                            shell: false,
                            browser: false,
                            spawn: true,
                        },
                        workspace,
                    })),
                },
                AgentActor::User,
                &self.policy,
                &self.blobs,
                2,
            )
            .unwrap();
        self.get(id)
    }

    fn worktree(&mut self, parent: SessionId) -> Session {
        self.spawn(
            parent,
            AgentWorkspace::Worktree {
                directory: WORKTREE.into(),
                branch: "quip/child".into(),
                base_commit: "a".repeat(40),
            },
        )
    }

    fn refresh(
        &mut self,
        session: SessionId,
        environment: EnvironmentId,
        cwd: Option<&str>,
        descendants: bool,
        now: TimestampMs,
    ) -> quip_store::Result<CommandOutcome> {
        let expected_revision = self.get(session).metadata_revision;
        self.store.execute(
            &CommandRequest::new(Command::RefreshSessionEnvironment {
                session_id: session,
                expected_revision,
                environment,
                cwd: cwd.map(str::to_owned),
                descendants,
            }),
            now,
        )
    }

    fn set_override(
        &mut self,
        session: SessionId,
        cwd: Option<&str>,
        descendants: bool,
        now: TimestampMs,
    ) -> quip_store::Result<CommandOutcome> {
        let expected_revision = self.get(session).metadata_revision;
        self.store.execute(
            &CommandRequest::new(Command::SetSessionCwdOverride {
                session_id: session,
                expected_revision,
                cwd: cwd.map(str::to_owned),
                descendants,
            }),
            now,
        )
    }

    fn events_since(&self, after: EventSequence) -> Vec<JournalEvent> {
        self.store.read_events(after, 100).unwrap()
    }

    fn version(&self) -> u32 {
        rusqlite::Connection::open(&self.path)
            .unwrap()
            .pragma_query_value(None, "user_version", |row| row.get(0))
            .unwrap()
    }
}

fn bound(outcome: &CommandOutcome) -> (&Session, &[SessionId], bool) {
    match &outcome.result {
        CommandResult::EnvironmentBound {
            session,
            descendants,
            live_run,
        } => (session, descendants, *live_run),
        other => panic!("expected an environment receipt, got {other:?}"),
    }
}

fn sorted(mut ids: Vec<SessionId>) -> Vec<SessionId> {
    ids.sort();
    ids
}

fn backups(directory: &Path) -> Vec<String> {
    fs::read_dir(directory)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
        .filter(|name| name.contains(".pre-v"))
        .collect()
}

#[test]
fn chats_without_a_binding_are_at_revision_one_with_a_derived_source() {
    let mut fixture = Fixture::new();
    let root = fixture.root.clone();
    assert_eq!(root.binding, None);
    assert_eq!(root.environment_revision(), 1);
    assert_eq!(root.environment_source(), EnvironmentSource::Created);
    assert_eq!(root.effective_cwd(), PROJECT);
    let child = fixture.spawn(root.id, AgentWorkspace::Research);
    assert_eq!(child.binding, None);
    assert_eq!(child.environment, Some(fixture.environment));
    assert_eq!(
        child.environment_source(),
        EnvironmentSource::Inherited { from: root.id }
    );
    // Creating chats and agents takes no schema step for bindings.
    assert!(fixture.version() < BINDING_SCHEMA);
}

#[test]
fn refresh_counts_revisions_and_records_the_source_time_and_event() {
    let mut fixture = Fixture::new();
    let root = fixture.root.id;
    let before = fixture.store.last_event_sequence().unwrap();
    let second = EnvironmentId::new();
    let outcome = fixture.refresh(root, second, None, true, 10).unwrap();
    let (session, descendants, live_run) = bound(&outcome);
    assert!(descendants.is_empty() && !live_run);
    let binding = SessionBinding {
        environment_revision: 2,
        environment_bound_at: 10,
        environment_source: EnvironmentSource::Refreshed,
        cwd_override: None,
    };
    assert_eq!(session.binding, Some(binding.clone()));
    assert_eq!(session.environment, Some(second));
    assert_eq!(session.metadata_revision, 1);
    assert_eq!(session.updated_at, 10);
    assert_eq!(&fixture.get(root), session);
    let events = fixture.events_since(before);
    assert_eq!(events.len(), 1);
    assert_eq!(events[0].session_id, root);
    assert_eq!(
        events[0].event,
        Event::SessionEnvironmentBound {
            environment: second,
            cwd: PROJECT.into(),
            metadata_revision: 1,
            binding: Some(binding),
        }
    );

    let third = EnvironmentId::new();
    let session = bound(&fixture.refresh(root, third, None, false, 20).unwrap())
        .0
        .clone();
    assert_eq!(session.environment_revision(), 3);
    assert_eq!(session.environment, Some(third));
    assert_eq!(session.metadata_revision, 2);
}

#[test]
fn live_run_reports_only_a_running_or_waiting_turn() {
    let mut fixture = Fixture::new();
    let root = fixture.root.clone();
    let CommandResult::Run(run) = fixture
        .store
        .execute(
            &CommandRequest::new(Command::BeginRun {
                id: RunId::new(),
                session_id: root.id,
                branch_id: root.active_branch,
            }),
            2,
        )
        .unwrap()
        .result
    else {
        panic!("expected a run");
    };
    let outcome = fixture
        .refresh(root.id, EnvironmentId::new(), None, true, 3)
        .unwrap();
    assert!(bound(&outcome).2);
    fixture
        .store
        .execute(
            &CommandRequest::new(Command::SetRunState {
                lease: run.lease(),
                state: RunState::Paused,
                reason: None,
            }),
            4,
        )
        .unwrap();
    // A paused run resumes with the new binding, so it does not keep the old one.
    let outcome = fixture
        .refresh(root.id, EnvironmentId::new(), None, true, 5)
        .unwrap();
    assert!(!bound(&outcome).2);
    let outcome = fixture
        .set_override(root.id, Some("/alt"), true, 6)
        .unwrap();
    assert!(!bound(&outcome).2);
}

#[test]
fn refresh_with_a_directory_moves_the_stored_cwd_and_clears_the_override() {
    let mut fixture = Fixture::new();
    let root = fixture.root.id;
    fixture.set_override(root, Some("/alt"), true, 2).unwrap();
    let session = fixture.get(root);
    assert_eq!(session.effective_cwd(), "/alt");

    // Without a directory the override survives the refresh.
    let session = bound(
        &fixture
            .refresh(root, EnvironmentId::new(), None, true, 3)
            .unwrap(),
    )
    .0
    .clone();
    assert_eq!(session.cwd, PROJECT);
    assert_eq!(session.effective_cwd(), "/alt");
    assert_eq!(session.environment_revision(), 2);

    let session = bound(
        &fixture
            .refresh(root, EnvironmentId::new(), Some("/moved"), true, 4)
            .unwrap(),
    )
    .0
    .clone();
    assert_eq!(session.cwd, "/moved");
    assert_eq!(session.effective_cwd(), "/moved");
    assert_eq!(session.binding.as_ref().unwrap().cwd_override, None);
    assert_eq!(session.environment_revision(), 3);

    for invalid in ["relative/path", "/nul\0byte"] {
        assert!(matches!(
            fixture.refresh(root, EnvironmentId::new(), Some(invalid), true, 5),
            Err(StoreError::Invalid(_))
        ));
        assert!(matches!(
            fixture.set_override(root, Some(invalid), true, 5),
            Err(StoreError::Invalid(_))
        ));
    }
}

#[test]
fn stale_revisions_and_deleted_chats_are_refused() {
    let mut fixture = Fixture::new();
    let root = fixture.root.clone();
    let refresh = CommandRequest::new(Command::RefreshSessionEnvironment {
        session_id: root.id,
        expected_revision: 7,
        environment: EnvironmentId::new(),
        cwd: None,
        descendants: true,
    });
    let set_override = CommandRequest::new(Command::SetSessionCwdOverride {
        session_id: root.id,
        expected_revision: 7,
        cwd: Some("/alt".into()),
        descendants: true,
    });
    for request in [&refresh, &set_override] {
        assert!(matches!(
            fixture.store.execute(request, 2),
            Err(StoreError::Conflict(message)) if message.contains("revision")
        ));
    }
    let bad_directory = CommandRequest::new(Command::SetSessionCwdOverride {
        session_id: root.id,
        expected_revision: 0,
        cwd: Some("relative".into()),
        descendants: true,
    });
    assert!(fixture.store.execute(&bad_directory, 2).is_err());
    // A refused change leaves the journal at its schema, and its directory
    // without a backup.
    assert!(fixture.version() < BINDING_SCHEMA);
    assert!(backups(fixture.directory.path()).is_empty());

    fixture
        .store
        .execute(
            &CommandRequest::new(Command::ArchiveSession {
                session_id: root.id,
                expected_revision: 0,
            }),
            3,
        )
        .unwrap();
    assert!(matches!(
        fixture.refresh(root.id, EnvironmentId::new(), None, true, 4),
        Err(StoreError::Conflict(message)) if message == "restore this chat before refreshing its environment"
    ));
    assert!(matches!(
        fixture.set_override(root.id, Some("/alt"), true, 4),
        Err(StoreError::Conflict(message)) if message == "restore this chat before changing its working directory"
    ));
    let missing = CommandRequest::new(Command::RefreshSessionEnvironment {
        session_id: SessionId::new(),
        expected_revision: 0,
        environment: EnvironmentId::new(),
        cwd: None,
        descendants: true,
    });
    assert!(matches!(
        fixture.store.execute(&missing, 4),
        Err(StoreError::NotFound { .. })
    ));
    // Deletion took its own step; none of these took the binding step.
    assert!(fixture.version() < BINDING_SCHEMA);
    let saved = backups(fixture.directory.path());
    assert_eq!(saved.len(), 1, "{saved:?}");
}

#[test]
fn an_imported_chat_that_was_never_bound_takes_its_first_binding_as_imported() {
    let mut store = Store::in_memory().unwrap();
    let imported = store
        .import_legacy(
            &LegacyImportRequest {
                command_id: CommandId::new(),
                expected_revision: None,
                cwd_override: None,
            },
            PreparedImport {
                source_identity: "legacy:binding".into(),
                format_version: 3,
                converter_version: 1,
                source: BlobRef {
                    sha256: "ab".repeat(32),
                    byte_length: 64,
                    media_type: "application/x-ndjson".into(),
                },
                original_session_id: "legacy-binding".into(),
                name: Some("Imported chat".into()),
                source_cwd: Some("/legacy/project".into()),
                parent_session: None,
                created_at: Some(2),
                entries: Vec::new(),
                reopened_head: None,
                heads: Vec::new(),
                issue_counts: BTreeMap::new(),
                read_only: false,
            },
            3,
        )
        .unwrap()
        .revision;
    let chat = store.get_session(imported.session_id).unwrap();
    assert_eq!(chat.environment, None);
    let environment = EnvironmentId::new();
    let refresh = |environment, expected_revision| {
        CommandRequest::new(Command::RefreshSessionEnvironment {
            session_id: chat.id,
            expected_revision,
            environment,
            cwd: Some("/here".into()),
            descendants: true,
        })
    };
    let outcome = store.execute(&refresh(environment, 0), 4).unwrap();
    let session = bound(&outcome).0;
    assert_eq!(session.environment, Some(environment));
    assert_eq!(session.cwd, "/here");
    assert_eq!(session.environment_source(), EnvironmentSource::Imported);
    assert_eq!(session.environment_revision(), 2);
    // A later refresh of the bound chat is an ordinary one.
    let outcome = store.execute(&refresh(EnvironmentId::new(), 1), 5).unwrap();
    assert_eq!(
        bound(&outcome).0.environment_source(),
        EnvironmentSource::Refreshed
    );

    // Binding it again offline is a refresh into the new directory: the next
    // revision, and the override goes.
    let request = CommandRequest::new(Command::SetSessionCwdOverride {
        session_id: chat.id,
        expected_revision: 2,
        cwd: Some("/alt".into()),
        descendants: false,
    });
    store.execute(&request, 6).unwrap();
    let offline = store
        .bind_imported_environment(chat.id, 3, "/offline", EnvironmentId::new(), 7)
        .unwrap();
    assert_eq!(
        offline.binding,
        Some(SessionBinding {
            environment_revision: 4,
            environment_bound_at: 7,
            environment_source: EnvironmentSource::Refreshed,
            cwd_override: None,
        })
    );
    assert_eq!(offline.effective_cwd(), "/offline");
}

/// An imported chat with no transcript, not yet bound to a snapshot.
fn import_unbound(store: &mut Store, label: &str, now: TimestampMs) -> Session {
    let imported = store
        .import_legacy(
            &LegacyImportRequest {
                command_id: CommandId::new(),
                expected_revision: None,
                cwd_override: None,
            },
            PreparedImport {
                source_identity: format!("legacy:{label}"),
                format_version: 3,
                converter_version: 1,
                source: BlobRef {
                    sha256: "ab".repeat(32),
                    byte_length: 64,
                    media_type: "application/x-ndjson".into(),
                },
                original_session_id: format!("legacy-{label}"),
                name: Some("Imported chat".into()),
                source_cwd: Some("/legacy/project".into()),
                parent_session: None,
                created_at: Some(now),
                entries: Vec::new(),
                reopened_head: None,
                heads: Vec::new(),
                issue_counts: BTreeMap::new(),
                read_only: false,
            },
            now,
        )
        .unwrap()
        .revision;
    store.get_session(imported.session_id).unwrap()
}

/// `quip migration bind-session` binds an imported chat offline. Once the
/// journal holds bindings it records the change as an online refresh into the
/// new directory would, agent chats included. Before that it keeps the plain
/// binding of earlier builds, as no chat can have a binding record or an
/// override yet.
#[test]
fn binding_an_imported_chat_offline_counts_as_a_refresh_once_bindings_exist() {
    let mut fixture = Fixture::new();
    let chat = import_unbound(&mut fixture.store, "offline", 2);
    let first = EnvironmentId::new();
    let bound_once = fixture
        .store
        .bind_imported_environment(chat.id, chat.metadata_revision, "/first", first, 3)
        .unwrap();
    assert_eq!(bound_once.binding, None);
    assert_eq!(bound_once.environment, Some(first));
    assert_eq!(bound_once.cwd, "/first");
    assert!(fixture.version() < BINDING_SCHEMA);

    let research = fixture.spawn(chat.id, AgentWorkspace::Research);
    let worktree = fixture.worktree(chat.id);
    fixture
        .set_override(chat.id, Some("/alt"), true, 4)
        .unwrap();
    assert_eq!(fixture.version(), BINDING_SCHEMA);
    assert_eq!(fixture.get(research.id).effective_cwd(), "/alt");

    let after = fixture.store.last_event_sequence().unwrap();
    let second = EnvironmentId::new();
    let revision = fixture.get(chat.id).metadata_revision;
    let rebound = fixture
        .store
        .bind_imported_environment(chat.id, revision, "/second", second, 5)
        .unwrap();
    assert_eq!(rebound, fixture.get(chat.id));
    assert_eq!(rebound.environment, Some(second));
    assert_eq!(rebound.effective_cwd(), "/second");
    assert_eq!(rebound.environment_revision(), 2);
    assert_eq!(rebound.environment_source(), EnvironmentSource::Refreshed);
    // The research child shared the directory and the snapshot; the worktree
    // child only the snapshot.
    let moved = fixture.get(research.id);
    assert_eq!(moved.environment, Some(second));
    assert_eq!(moved.cwd, "/second");
    assert_eq!(moved.effective_cwd(), "/second");
    assert_eq!(moved.environment_revision(), 2);
    assert_eq!(
        moved.environment_source(),
        EnvironmentSource::Inherited { from: chat.id }
    );
    let kept = fixture.get(worktree.id);
    assert_eq!(kept.environment, Some(second));
    assert_eq!(kept.cwd, WORKTREE);
    let bound_events: Vec<SessionId> = fixture
        .events_since(after)
        .into_iter()
        .filter(|event| matches!(event.event, Event::SessionEnvironmentBound { .. }))
        .map(|event| event.session_id)
        .collect();
    assert_eq!(
        sorted(bound_events),
        sorted(vec![chat.id, research.id, worktree.id])
    );

    // A first binding there is recorded as imported.
    let fresh = import_unbound(&mut fixture.store, "fresh", 6);
    let bound_first = fixture
        .store
        .bind_imported_environment(fresh.id, fresh.metadata_revision, "/fresh", first, 7)
        .unwrap();
    assert_eq!(bound_first.environment_revision(), 2);
    assert_eq!(
        bound_first.environment_source(),
        EnvironmentSource::Imported
    );
}

#[test]
fn a_repeated_command_returns_its_receipt_after_later_changes() {
    let mut fixture = Fixture::new();
    let root = fixture.root.id;
    let request = CommandRequest::new(Command::RefreshSessionEnvironment {
        session_id: root,
        expected_revision: 0,
        environment: EnvironmentId::new(),
        cwd: None,
        descendants: true,
    });
    let first = fixture.store.execute(&request, 2).unwrap();
    fixture.set_override(root, Some("/alt"), true, 3).unwrap();
    let again = fixture.store.execute_with_disposition(&request, 4).unwrap();
    assert_eq!(again.disposition, CommandDisposition::Replayed);
    assert_eq!(again.outcome, first);
    assert_eq!(fixture.store.replay_command(&request).unwrap(), Some(first));
}

#[test]
fn refresh_rebinds_the_descendants_that_share_the_previous_snapshot() {
    let mut fixture = Fixture::new();
    let root = fixture.root.id;
    let child = fixture.spawn(root, AgentWorkspace::Research);
    let grandchild = fixture.spawn(child.id, AgentWorkspace::Research);
    let diverged = fixture.spawn(root, AgentWorkspace::Shared);
    let own = EnvironmentId::new();
    fixture.refresh(diverged.id, own, None, true, 3).unwrap();
    let worktree = fixture.worktree(root);
    // Another root is never touched.
    let other = fixture
        .store
        .execute(
            &CommandRequest::new(Command::CreateSession {
                id: SessionId::new(),
                branch_id: BranchId::new(),
                parent_id: None,
                cwd: PROJECT.into(),
                name: "Unrelated".into(),
                environment: Some(fixture.environment),
                tools: None,
            }),
            4,
        )
        .unwrap();
    let CommandResult::Session(other) = other.result else {
        panic!("expected a session");
    };

    // Without descendants only the chat itself changes.
    let first = EnvironmentId::new();
    let outcome = fixture.refresh(root, first, None, false, 5).unwrap();
    assert!(bound(&outcome).1.is_empty());
    for id in [child.id, grandchild.id, worktree.id] {
        assert_eq!(fixture.get(id).environment, Some(fixture.environment));
        assert_eq!(fixture.get(id).binding, None);
    }

    // The children kept the old snapshot, so they no longer share the root's.
    let second = EnvironmentId::new();
    let outcome = fixture.refresh(root, second, None, true, 6).unwrap();
    assert!(bound(&outcome).1.is_empty());

    // Rebinding a child carries its own descendants along.
    let before = fixture.store.last_event_sequence().unwrap();
    let outcome = fixture.refresh(child.id, second, None, true, 7).unwrap();
    assert_eq!(bound(&outcome).1, [grandchild.id]);
    let grand = fixture.get(grandchild.id);
    assert_eq!(grand.environment, Some(second));
    assert_eq!(
        grand.binding,
        Some(SessionBinding {
            environment_revision: 2,
            environment_bound_at: 7,
            environment_source: EnvironmentSource::Inherited { from: child.id },
            cwd_override: None,
        })
    );
    assert_eq!(grand.metadata_revision, 1);
    let events = fixture.events_since(before);
    assert_eq!(events.len(), 2);
    assert_eq!(events[1].session_id, grandchild.id);
    assert!(matches!(
        &events[1].event,
        Event::SessionEnvironmentBound { environment, binding: Some(_), .. } if *environment == second
    ));

    // Now the whole family shares `second` except the diverged chat.
    let third = EnvironmentId::new();
    let outcome = fixture.refresh(root, third, None, true, 8).unwrap();
    let mut expected = vec![child.id, grandchild.id];
    assert_eq!(bound(&outcome).1, sorted(expected.clone()));
    for id in expected.drain(..) {
        let session = fixture.get(id);
        assert_eq!(session.environment, Some(third));
        assert_eq!(
            session.environment_source(),
            EnvironmentSource::Inherited { from: root }
        );
    }
    assert_eq!(fixture.get(diverged.id).environment, Some(own));
    assert_eq!(
        fixture.get(worktree.id).environment,
        Some(fixture.environment)
    );
    assert_eq!(fixture.get(other.id), other);
}

#[test]
fn a_moved_root_takes_shared_and_research_children_but_not_worktrees() {
    let mut fixture = Fixture::new();
    let root = fixture.root.id;
    let research = fixture.spawn(root, AgentWorkspace::Research);
    let shared = fixture.spawn(root, AgentWorkspace::Shared);
    let worktree = fixture.worktree(root);
    // A child that chose its own snapshot still works in the root's directory.
    let own = EnvironmentId::new();
    fixture.refresh(shared.id, own, None, true, 3).unwrap();
    // A child running elsewhere loses that override when the directory moves.
    fixture
        .set_override(research.id, Some("/research-alt"), false, 4)
        .unwrap();

    let before = fixture.store.last_event_sequence().unwrap();
    let new = EnvironmentId::new();
    let outcome = fixture.refresh(root, new, Some("/moved"), true, 5).unwrap();
    assert_eq!(
        bound(&outcome).1,
        sorted(vec![research.id, shared.id, worktree.id]).as_slice()
    );
    let research = fixture.get(research.id);
    assert_eq!(research.cwd, "/moved");
    assert_eq!(research.effective_cwd(), "/moved");
    assert_eq!(research.environment, Some(new));
    let shared = fixture.get(shared.id);
    assert_eq!(shared.cwd, "/moved");
    assert_eq!(shared.environment, Some(own));
    let worktree = fixture.get(worktree.id);
    assert_eq!(worktree.cwd, WORKTREE);
    assert_eq!(worktree.environment, Some(new));

    let events = fixture.events_since(before);
    let of = |id| {
        events
            .iter()
            .filter(|event| event.session_id == id)
            .map(|event| event.event.clone())
            .collect::<Vec<_>>()
    };
    assert_eq!(
        of(shared.id),
        [Event::SessionDirectoryChanged {
            cwd: "/moved".into(),
            cwd_override: None,
            metadata_revision: shared.metadata_revision,
        }]
    );
    assert!(matches!(
        of(research.id).as_slice(),
        [Event::SessionEnvironmentBound { cwd, .. }] if cwd == "/moved"
    ));
    assert!(matches!(
        of(worktree.id).as_slice(),
        [Event::SessionEnvironmentBound { cwd, .. }] if cwd == WORKTREE
    ));
}

#[test]
fn overrides_set_clear_and_normalize_without_a_new_snapshot() {
    let mut fixture = Fixture::new();
    let root = fixture.root.id;
    let before = fixture.store.last_event_sequence().unwrap();
    let session = bound(&fixture.set_override(root, Some("/alt"), true, 5).unwrap())
        .0
        .clone();
    assert_eq!(session.cwd, PROJECT);
    assert_eq!(session.effective_cwd(), "/alt");
    assert_eq!(session.environment, Some(fixture.environment));
    assert_eq!(
        session.binding,
        Some(SessionBinding {
            environment_revision: 1,
            environment_bound_at: 1,
            environment_source: EnvironmentSource::Created,
            cwd_override: Some("/alt".into()),
        })
    );
    assert_eq!(session.metadata_revision, 1);
    assert_eq!(
        fixture.events_since(before)[0].event,
        Event::SessionDirectoryChanged {
            cwd: PROJECT.into(),
            cwd_override: Some("/alt".into()),
            metadata_revision: 1,
        }
    );

    // Choosing the stored directory is no override.
    let session = bound(&fixture.set_override(root, Some(PROJECT), true, 6).unwrap())
        .0
        .clone();
    assert_eq!(session.binding.as_ref().unwrap().cwd_override, None);
    assert_eq!(session.effective_cwd(), PROJECT);
    fixture.set_override(root, Some("/alt"), true, 7).unwrap();
    let session = bound(&fixture.set_override(root, None, true, 8).unwrap())
        .0
        .clone();
    assert_eq!(session.effective_cwd(), PROJECT);
    assert_eq!(session.environment_revision(), 1);
    assert_eq!(session.metadata_revision, 4);
}

#[test]
fn overrides_follow_children_in_the_same_directory_but_not_worktrees() {
    let mut fixture = Fixture::new();
    let root = fixture.root.id;
    let research = fixture.spawn(root, AgentWorkspace::Research);
    let shared = fixture.spawn(research.id, AgentWorkspace::Shared);
    let worktree = fixture.worktree(root);

    let outcome = fixture.set_override(root, Some("/alt"), false, 2).unwrap();
    assert!(bound(&outcome).1.is_empty());
    assert_eq!(fixture.get(research.id).effective_cwd(), PROJECT);

    let outcome = fixture.set_override(root, Some("/alt"), true, 3).unwrap();
    assert_eq!(
        bound(&outcome).1,
        sorted(vec![research.id, shared.id]).as_slice()
    );
    for id in [research.id, shared.id] {
        let child = fixture.get(id);
        assert_eq!(child.cwd, PROJECT);
        assert_eq!(child.effective_cwd(), "/alt");
        assert_eq!(child.environment_revision(), 1);
        assert!(matches!(
            child.environment_source(),
            EnvironmentSource::Inherited { .. }
        ));
    }
    let worktree = fixture.get(worktree.id);
    assert_eq!(worktree.binding, None);
    assert_eq!(worktree.effective_cwd(), WORKTREE);

    let outcome = fixture.set_override(root, None, true, 4).unwrap();
    assert_eq!(bound(&outcome).1.len(), 2);
    for id in [research.id, shared.id] {
        assert_eq!(fixture.get(id).effective_cwd(), PROJECT);
    }
}

#[test]
fn the_first_change_takes_the_schema_step_once_with_a_backup() {
    let mut fixture = Fixture::new();
    let root = fixture.root.id;
    let before = fixture.version();
    assert!(before < BINDING_SCHEMA);
    assert!(backups(fixture.directory.path()).is_empty());
    fixture.set_override(root, Some("/alt"), true, 2).unwrap();
    assert_eq!(fixture.version(), BINDING_SCHEMA);
    let saved = backups(fixture.directory.path());
    assert_eq!(saved.len(), 1, "{saved:?}");
    assert!(
        saved[0].starts_with(&format!("journal.sqlite3.pre-v{before}-")),
        "{saved:?}"
    );
    fixture
        .refresh(root, EnvironmentId::new(), None, true, 3)
        .unwrap();
    assert_eq!(fixture.version(), BINDING_SCHEMA);
    assert_eq!(backups(fixture.directory.path()), saved);

    // The binding survives reopening the journal.
    let expected = fixture.get(root);
    fixture.store = Store::open(&fixture.path).unwrap();
    assert_eq!(fixture.get(root), expected);
}

/// A goal operation can apply journal commands too. A change applied there
/// takes the step in the same transaction, so no journal holds a binding below
/// the schema that older builds refuse.
#[test]
fn a_change_inside_a_goal_operation_takes_the_schema_step() {
    let mut fixture = Fixture::new();
    let root = fixture.root.id;
    let goal = |fixture: &Fixture, slot: GoalSlot| {
        let state = fixture
            .blobs
            .put(&b"{}"[..], GOAL_STATE_MEDIA_TYPE, 2)
            .unwrap();
        (
            GoalId::new(),
            GoalCheckpoint {
                controller_revision: 1,
                status: GoalStatusKind::Running,
                wake_at: (slot == GoalSlot::Active).then_some(2),
                attempt: None,
                state,
            },
        )
    };
    // The goal step comes first, in an operation of its own.
    let (id, checkpoint) = goal(&fixture, GoalSlot::Active);
    fixture
        .store
        .execute_goal_operation(&fixture.blobs, CommandId::new(), &"goal", 2, |tx| {
            tx.create_goal(id, root, GoalSlot::Active, checkpoint)?;
            Ok(())
        })
        .unwrap();
    let before = fixture.version();
    assert!(before < BINDING_SCHEMA);
    let (id, checkpoint) = goal(&fixture, GoalSlot::Queued);
    let request = CommandRequest::new(Command::SetSessionCwdOverride {
        session_id: root,
        expected_revision: fixture.get(root).metadata_revision,
        cwd: Some("/alt".into()),
        descendants: true,
    });
    fixture
        .store
        .execute_goal_operation(&fixture.blobs, CommandId::new(), &"override", 3, |tx| {
            tx.create_goal(id, root, GoalSlot::Queued, checkpoint)?;
            tx.execute_command(&request)?;
            Ok(())
        })
        .unwrap();
    assert_eq!(fixture.get(root).effective_cwd(), "/alt");
    assert_eq!(fixture.version(), BINDING_SCHEMA);
    let saved = backups(fixture.directory.path());
    assert!(
        saved
            .iter()
            .any(|name| name.starts_with(&format!("journal.sqlite3.pre-v{before}-"))),
        "{saved:?}"
    );
}

fn append(store: &mut Store, chat: &Session, text: &str) {
    let branch = store.get_branch(chat.active_branch).unwrap();
    store
        .execute(
            &CommandRequest::new(Command::AppendNode {
                session_id: chat.id,
                branch_id: chat.active_branch,
                expected_revision: branch.context_revision,
                id: NodeId::new(),
                payload: NodePayload::Message(Message::text(Role::User, text)),
                lease: None,
                consume_mail: None,
            }),
            2,
        )
        .unwrap();
}

fn fork(
    store: &mut Store,
    source: SessionId,
    cwd: Option<&str>,
    environment: Option<EnvironmentId>,
) -> quip_store::Result<Session> {
    let chat = store.get_session(source).unwrap();
    let branch = store.get_branch(chat.active_branch).unwrap();
    let outcome = store.execute(
        &CommandRequest::new(Command::ForkSession {
            source_session_id: source,
            expected_revision: chat.metadata_revision,
            expected_context_revision: branch.context_revision,
            target: SessionForkTarget::ActiveLeaf,
            id: SessionId::new(),
            branch_id: BranchId::new(),
            cwd: cwd.map(str::to_owned),
            environment,
        }),
        9,
    )?;
    match outcome.result {
        CommandResult::Session(session) => Ok(session),
        other => panic!("expected a session, got {other:?}"),
    }
}

#[test]
fn relocating_an_empty_chat_keeps_model_context_and_tools_in_the_fork_receipt() {
    let mut fixture = Fixture::new();
    let root = fixture.root;
    let store = &mut fixture.store;
    let model = ChatModelPreferences {
        model: Some("fixture-qwen".into()),
        thinking: Some(ReasoningLevel::High),
        context_tokens: Some(1_048_576),
        ..ChatModelPreferences::default()
    };
    store
        .set_chat_model_preferences(root.id, model.clone(), 2)
        .unwrap();
    let flags = ToolFlags {
        no_tools: Some(NoTools::All),
        ..ToolFlags::default()
    };
    store
        .execute(
            &CommandRequest::new(Command::SetChatTools {
                session_id: root.id,
                expected_revision: 0,
                flags: flags.clone(),
            }),
            3,
        )
        .unwrap();
    let snapshot = EnvironmentId::new();
    for (cwd, environment) in [(None, None), (Some("/here"), None), (None, Some(snapshot))] {
        assert!(matches!(fork(store, root.id, cwd, environment),
            Err(StoreError::Invalid(reason)) if reason == "nothing to clone yet"));
    }
    let request = CommandRequest::new(Command::ForkSession {
        source_session_id: root.id,
        expected_revision: store.get_session(root.id).unwrap().metadata_revision,
        expected_context_revision: 0,
        target: SessionForkTarget::ActiveLeaf,
        id: SessionId::new(),
        branch_id: BranchId::new(),
        cwd: Some("/here".into()),
        environment: Some(snapshot),
    });
    let receipt = store.execute(&request, 4).unwrap();
    // Replaying after a lost acknowledgement cannot make a second chat.
    assert_eq!(store.execute(&request, 5).unwrap(), receipt);
    let CommandResult::Session(copy) = receipt.result else {
        panic!("expected a session")
    };
    assert_eq!(copy.name, root.name);
    assert_eq!(copy.cwd, "/here");
    assert_eq!(copy.environment, Some(snapshot));
    assert_eq!(store.get_branch(copy.active_branch).unwrap().head, None);
    assert_eq!(store.chat_model_preferences(copy.id).unwrap(), model);
    assert_eq!(store.chat_tool_flags(copy.id).unwrap().flags, flags);
    assert_eq!(
        store.get_session(root.id).unwrap().environment,
        root.environment
    );
    store.check_consistency().unwrap();

    // Corrupt just the source of the saved receipt. A null head is valid
    // for this fork, but it must not hide a missing source chat.
    drop(fixture.store);
    let db = rusqlite::Connection::open(&fixture.path).unwrap();
    assert_eq!(
        db.execute(
            "UPDATE commands SET outcome=json_set(
                outcome, '$.result.data.copied_from.session_id', ?1
             ) WHERE id=?2",
            [SessionId::new().to_string(), receipt.command_id.to_string()],
        )
        .unwrap(),
        1
    );
    drop(db);
    assert!(matches!(Store::check_journal(&fixture.path),
        Err(StoreError::Corrupt(reason)) if reason.contains("missing record")));
}

#[test]
fn forks_take_the_source_effective_directory_and_snapshot_unless_given_others() {
    let mut fixture = Fixture::new();
    let root = fixture.root.clone();
    append(&mut fixture.store, &root, "copy me");
    let before = fixture.version();

    let copy = fork(&mut fixture.store, root.id, None, None).unwrap();
    assert_eq!(copy.cwd, PROJECT);
    assert_eq!(copy.environment, Some(fixture.environment));

    let chosen = EnvironmentId::new();
    let copy = fork(&mut fixture.store, root.id, Some("/chosen"), None).unwrap();
    assert_eq!(
        (copy.cwd.as_str(), copy.environment),
        ("/chosen", Some(fixture.environment))
    );
    let copy = fork(&mut fixture.store, root.id, None, Some(chosen)).unwrap();
    assert_eq!(
        (copy.cwd.as_str(), copy.environment),
        (PROJECT, Some(chosen))
    );
    // A fork writes no binding, so it takes no schema step.
    assert_eq!(copy.binding, None);
    assert_eq!(copy.environment_revision(), 1);
    assert_eq!(copy.environment_source(), EnvironmentSource::Created);
    assert_eq!(fixture.version(), before);

    // Under an override the copy lands where the chat has been running.
    fixture
        .set_override(root.id, Some("/alt"), true, 3)
        .unwrap();
    let copy = fork(&mut fixture.store, root.id, None, None).unwrap();
    assert_eq!(copy.cwd, "/alt");
    assert_eq!(copy.effective_cwd(), "/alt");
    assert_eq!(copy.binding, None);
    let copy = fork(&mut fixture.store, root.id, Some("/chosen"), None).unwrap();
    assert_eq!(copy.effective_cwd(), "/chosen");

    assert!(matches!(
        fork(&mut fixture.store, root.id, Some("relative"), None),
        Err(StoreError::Invalid(_))
    ));
}

#[test]
fn an_imported_chat_that_was_never_bound_forks_only_with_a_snapshot() {
    let mut store = Store::in_memory().unwrap();
    let node = NodeId::new();
    let imported = store
        .import_legacy(
            &LegacyImportRequest {
                command_id: CommandId::new(),
                expected_revision: None,
                cwd_override: None,
            },
            PreparedImport {
                source_identity: "legacy:fork".into(),
                format_version: 3,
                converter_version: 1,
                source: BlobRef {
                    sha256: "cd".repeat(32),
                    byte_length: 64,
                    media_type: "application/x-ndjson".into(),
                },
                original_session_id: "legacy-fork".into(),
                name: Some("Imported chat".into()),
                source_cwd: Some("/legacy/project".into()),
                parent_session: None,
                created_at: Some(2),
                entries: vec![quip_store::PreparedImportEntry {
                    source_id: "first".into(),
                    source_parent_id: None,
                    source_line: 2,
                    source_sha256: "ef".repeat(32),
                    id: node,
                    parent: None,
                    created_at: 2,
                    payload: NodePayload::Message(Message::text(Role::User, "first")),
                }],
                reopened_head: Some(node),
                heads: vec![node],
                issue_counts: BTreeMap::new(),
                read_only: false,
            },
            3,
        )
        .unwrap()
        .revision;
    let source = imported.session_id;
    assert!(matches!(
        fork(&mut store, source, Some("/here"), None),
        Err(StoreError::Conflict(message)) if message.contains("bind this imported session")
    ));
    let environment = EnvironmentId::new();
    let copy = fork(&mut store, source, Some("/here"), Some(environment)).unwrap();
    assert_eq!(copy.environment, Some(environment));
    assert_eq!(copy.cwd, "/here");
    assert_eq!(store.get_session(source).unwrap().environment, None);
}

#[test]
fn children_spawned_under_an_override_run_there_until_the_parent_clears_it() {
    let mut fixture = Fixture::new();
    let root = fixture.root.id;
    fixture.set_override(root, Some("/alt"), true, 2).unwrap();
    let before = fixture.store.last_event_sequence().unwrap();
    let research = fixture.spawn(root, AgentWorkspace::Research);
    assert_eq!(research.cwd, PROJECT);
    assert_eq!(research.effective_cwd(), "/alt");
    assert_eq!(
        research.binding,
        Some(SessionBinding {
            environment_revision: 1,
            environment_bound_at: 2,
            environment_source: EnvironmentSource::Inherited { from: root },
            cwd_override: Some("/alt".into()),
        })
    );
    assert!(fixture.events_since(before).iter().any(|event| {
        event.session_id == research.id
            && event.event
                == Event::SessionDirectoryChanged {
                    cwd: PROJECT.into(),
                    cwd_override: Some("/alt".into()),
                    metadata_revision: research.metadata_revision,
                }
    }));
    let shared = fixture.spawn(research.id, AgentWorkspace::Shared);
    assert_eq!(shared.effective_cwd(), "/alt");
    let worktree = fixture.worktree(root);
    assert_eq!(worktree.binding, None);
    assert_eq!(worktree.effective_cwd(), WORKTREE);

    let outcome = fixture.set_override(root, None, true, 3).unwrap();
    assert_eq!(
        bound(&outcome).1,
        sorted(vec![research.id, shared.id]).as_slice()
    );
    for id in [research.id, shared.id] {
        assert_eq!(fixture.get(id).effective_cwd(), PROJECT);
    }
}

#[test]
fn every_chat_that_names_a_snapshot_counts_as_a_reference() {
    let mut fixture = Fixture::new();
    let root = fixture.root.id;
    fixture.spawn(root, AgentWorkspace::Research);
    let deleted_snapshot = EnvironmentId::new();
    let CommandResult::Session(deleted) = fixture
        .store
        .execute(
            &CommandRequest::new(Command::CreateSession {
                id: SessionId::new(),
                branch_id: BranchId::new(),
                parent_id: None,
                cwd: PROJECT.into(),
                name: "Deleted".into(),
                environment: Some(deleted_snapshot),
                tools: None,
            }),
            3,
        )
        .unwrap()
        .result
    else {
        panic!("expected a session");
    };
    fixture.spawn(deleted.id, AgentWorkspace::Shared);
    fixture
        .store
        .execute(
            &CommandRequest::new(Command::ArchiveSession {
                session_id: deleted.id,
                expected_revision: 0,
            }),
            4,
        )
        .unwrap();
    // An imported chat that was never bound names no snapshot.
    fixture
        .store
        .import_legacy(
            &LegacyImportRequest {
                command_id: CommandId::new(),
                expected_revision: None,
                cwd_override: None,
            },
            PreparedImport {
                source_identity: "legacy:references".into(),
                format_version: 3,
                converter_version: 1,
                source: BlobRef {
                    sha256: "12".repeat(32),
                    byte_length: 64,
                    media_type: "application/x-ndjson".into(),
                },
                original_session_id: "legacy-references".into(),
                name: None,
                source_cwd: None,
                parent_session: None,
                created_at: None,
                entries: Vec::new(),
                reopened_head: None,
                heads: Vec::new(),
                issue_counts: BTreeMap::new(),
                read_only: false,
            },
            5,
        )
        .unwrap();
    let version = fixture.version();
    let expected = BTreeMap::from([
        (
            fixture.environment,
            // The root chat and its research agent.
            EnvironmentReferences {
                sessions: 2,
                roots: 1,
                archived_sessions: 0,
            },
        ),
        (
            deleted_snapshot,
            EnvironmentReferences {
                sessions: 0,
                roots: 0,
                archived_sessions: 2,
            },
        ),
    ]);
    assert_eq!(fixture.store.environment_references().unwrap(), expected);
    assert_eq!(fixture.version(), version);
    // An offline purge reads the same from the journal file, read-only.
    let saved = backups(fixture.directory.path());
    assert_eq!(
        quip_store::read_environment_references(&fixture.path).unwrap(),
        Some(expected.clone())
    );
    assert_eq!(fixture.version(), version);
    assert_eq!(backups(fixture.directory.path()), saved);

    // The binding step's index gives the same answer.
    fixture.set_override(root, Some("/alt"), false, 6).unwrap();
    assert_eq!(fixture.version(), BINDING_SCHEMA);
    assert_eq!(fixture.store.environment_references().unwrap(), expected);
    assert_eq!(
        quip_store::read_environment_references(&fixture.path).unwrap(),
        Some(expected.clone())
    );
    let refreshed = EnvironmentId::new();
    fixture.refresh(root, refreshed, None, false, 7).unwrap();
    let references = fixture.store.environment_references().unwrap();
    assert_eq!(references[&fixture.environment].sessions, 1);
    assert_eq!(references[&refreshed].sessions, 1);
}

#[test]
fn the_chats_to_refresh_for_a_snapshot_leave_out_agents_below_a_chat_that_names_it() {
    let mut fixture = Fixture::new();
    let root = fixture.root.id;
    let snapshot = fixture.environment;
    let research = fixture.spawn(root, AgentWorkspace::Research);
    let below = fixture.spawn(research.id, AgentWorkspace::Shared);
    let CommandResult::Session(other) = fixture
        .store
        .execute(
            &CommandRequest::new(Command::CreateSession {
                id: SessionId::new(),
                branch_id: BranchId::new(),
                parent_id: None,
                cwd: PROJECT.into(),
                name: "Same snapshot".into(),
                environment: Some(snapshot),
                tools: None,
            }),
            3,
        )
        .unwrap()
        .result
    else {
        panic!("expected a session");
    };
    let unrelated = EnvironmentId::new();
    let holders = |fixture: &Fixture, environments: &[EnvironmentId]| {
        let holders = fixture.store.environment_holders(environments).unwrap();
        // An offline listing reads the same from the journal file.
        assert_eq!(
            quip_store::read_environment_holders(&fixture.path, environments).unwrap(),
            holders
        );
        holders
    };
    // Refreshing the root rebinds its agents, so only the two root chats
    // are named.
    assert_eq!(
        holders(&fixture, &[snapshot, unrelated]),
        sorted(vec![root, other.id])
            .into_iter()
            .map(|id| (snapshot, id))
            .collect::<Vec<_>>()
    );
    assert_eq!(holders(&fixture, &[]), []);
    assert_eq!(holders(&fixture, &[unrelated]), []);

    // An agent refreshed on its own leads its snapshot. The agent below it
    // still shares the root's snapshot, and a refresh of the root reaches
    // it through its parent.
    let diverged = EnvironmentId::new();
    fixture
        .refresh(research.id, diverged, None, false, 4)
        .unwrap();
    let mut expected = vec![
        (snapshot, root),
        (snapshot, other.id),
        (diverged, research.id),
    ];
    expected.sort();
    assert_eq!(holders(&fixture, &[diverged, snapshot]), expected);
    assert_eq!(fixture.get(below.id).environment, Some(snapshot));
    // The root chats naming each snapshot leave out agents, whatever they
    // name.
    assert_eq!(
        quip_store::read_environment_roots(&fixture.path).unwrap(),
        BTreeMap::from([(snapshot, sorted(vec![root, other.id]))])
    );

    // A deleted chat is never one to refresh and covers nobody: with the
    // root marked deleted, the agent below the research agent leads.
    rusqlite::Connection::open(&fixture.path)
        .unwrap()
        .execute(
            "UPDATE sessions SET archived = 1 WHERE id = ?1",
            [root.to_string()],
        )
        .unwrap();
    let mut expected = vec![(snapshot, other.id), (snapshot, below.id)];
    expected.sort();
    assert_eq!(holders(&fixture, &[snapshot]), expected);
    // Nor is it a root chat to name.
    assert_eq!(
        quip_store::read_environment_roots(&fixture.path).unwrap(),
        BTreeMap::from([(snapshot, vec![other.id])])
    );
    let references = fixture.store.environment_references().unwrap();
    assert_eq!(
        references[&snapshot],
        EnvironmentReferences {
            sessions: 2,
            roots: 1,
            archived_sessions: 1,
        }
    );
}

#[test]
fn a_missing_or_empty_journal_is_absent_and_a_newer_one_is_refused() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("journal.sqlite3");
    assert_eq!(
        quip_store::read_environment_references(&path).unwrap(),
        None
    );
    assert_eq!(
        quip_store::read_environment_holders(&path, &[EnvironmentId::new()]).unwrap(),
        []
    );
    assert_eq!(
        quip_store::read_environment_roots(&path).unwrap(),
        BTreeMap::new()
    );
    assert!(!path.exists());
    std::fs::write(&path, b"").unwrap();
    assert_eq!(
        quip_store::read_environment_references(&path).unwrap(),
        None
    );
    std::fs::remove_file(&path).unwrap();
    drop(Store::open(&path).unwrap());
    assert_eq!(
        quip_store::read_environment_references(&path).unwrap(),
        Some(BTreeMap::new())
    );
    rusqlite::Connection::open(&path)
        .unwrap()
        .pragma_update(None, "user_version", quip_store::SCHEMA_VERSION + 1)
        .unwrap();
    assert!(matches!(
        quip_store::read_environment_references(&path),
        Err(StoreError::UnsupportedSchema { .. })
    ));
    assert!(matches!(
        quip_store::read_environment_roots(&path),
        Err(StoreError::UnsupportedSchema { .. })
    ));
}

/// A turn that starts in place of a paused one writes no binding, so it
/// leaves the journal below the binding schema.
#[test]
fn a_turn_that_replaces_a_paused_one_takes_no_binding_step() {
    let mut fixture = Fixture::new();
    let root = fixture.root.clone();
    let CommandResult::Run(run) = fixture
        .store
        .execute(
            &CommandRequest::new(Command::BeginRun {
                id: RunId::new(),
                session_id: root.id,
                branch_id: root.active_branch,
            }),
            2,
        )
        .unwrap()
        .result
    else {
        panic!("expected a run");
    };
    let CommandResult::Run(paused) = fixture
        .store
        .execute(
            &CommandRequest::new(Command::SetRunState {
                lease: run.lease(),
                state: RunState::Paused,
                reason: None,
            }),
            3,
        )
        .unwrap()
        .result
    else {
        panic!("expected a run");
    };
    let CommandResult::Run(replacing) = fixture
        .store
        .execute(
            &CommandRequest::new(Command::BeginTurn {
                id: RunId::new(),
                session_id: root.id,
                branch_id: root.active_branch,
                expected_revision: 0,
                user_node_id: NodeId::new(),
                message: Message::text(Role::User, "start over"),
                from_queue: None,
                supersede: Some(paused.lease()),
            }),
            4,
        )
        .unwrap()
        .result
    else {
        panic!("expected the new run");
    };
    assert_eq!(replacing.state, RunState::Running);
    assert_eq!(
        fixture.store.get_run(run.id).unwrap().state,
        RunState::Cancelled
    );
    assert_eq!(fixture.get(root.id).binding, None);
    assert!(fixture.version() < BINDING_SCHEMA);
}

#[test]
fn deleted_descendants_keep_their_binding() {
    let mut fixture = Fixture::new();
    let root = fixture.root.id;
    let child = fixture.spawn(root, AgentWorkspace::Research);
    // Deletion archives whole families, so mark one child as a journal
    // written that way would.
    rusqlite::Connection::open(&fixture.path)
        .unwrap()
        .execute(
            "UPDATE sessions SET archived = 1, record = json_set(record, '$.archived', json('true'))
             WHERE id = ?1",
            [child.id.to_string()],
        )
        .unwrap();
    let archived = fixture.get(child.id);
    assert!(archived.archived);
    let outcome = fixture
        .refresh(root, EnvironmentId::new(), Some("/moved"), true, 3)
        .unwrap();
    assert!(bound(&outcome).1.is_empty());
    let outcome = fixture.set_override(root, Some("/alt"), true, 4).unwrap();
    assert!(bound(&outcome).1.is_empty());
    assert_eq!(fixture.get(child.id), archived);
}

fn chat_in(store: &mut Store, cwd: &str, now: TimestampMs) -> Session {
    let CommandResult::Session(chat) = store
        .execute(
            &CommandRequest::new(Command::CreateSession {
                id: SessionId::new(),
                branch_id: BranchId::new(),
                parent_id: None,
                cwd: cwd.into(),
                name: "Chat".into(),
                environment: Some(EnvironmentId::new()),
                tools: None,
            }),
            now,
        )
        .unwrap()
        .result
    else {
        panic!("expected a session");
    };
    chat
}

#[test]
fn chats_under_a_directory_are_listed_read_only_with_whether_they_are_active() {
    let mut fixture = Fixture::new();
    let root = fixture.root.id;
    // A pending worktree agent is active; a cancelled one is not.
    let pending = fixture.worktree(root);
    let cancelled = fixture.spawn(
        root,
        AgentWorkspace::Worktree {
            directory: "/state/worktrees/cancelled".into(),
            branch: "quip/cancelled".into(),
            base_commit: "b".repeat(40),
        },
    );
    let record = fixture.store.get_agent(cancelled.id).unwrap();
    fixture
        .store
        .execute_agent(
            &AgentRequest {
                id: CommandId::new(),
                command: AgentCommand::Update {
                    id: cancelled.id,
                    expected_revision: record.revision,
                    state: AgentState::Cancelled,
                    reason: None,
                    result: None,
                },
            },
            AgentActor::User,
            &fixture.policy,
            &fixture.blobs,
            3,
        )
        .unwrap();
    // A chat with a live run is active; a deleted one never is.
    let running = chat_in(&mut fixture.store, "/state/projects/running", 4);
    fixture
        .store
        .execute(
            &CommandRequest::new(Command::BeginRun {
                id: RunId::new(),
                session_id: running.id,
                branch_id: running.active_branch,
            }),
            5,
        )
        .unwrap();
    let deleted = chat_in(&mut fixture.store, "/state", 6);
    fixture
        .store
        .execute(
            &CommandRequest::new(Command::ArchiveSession {
                session_id: deleted.id,
                expected_revision: deleted.metadata_revision,
            }),
            7,
        )
        .unwrap();
    // A sibling directory with the same prefix is not inside it.
    chat_in(&mut fixture.store, "/state-old/project", 8);
    let version = fixture.version();
    let before = fs::read(&fixture.path).unwrap();
    let mut expected = vec![
        DirectoryUse {
            session_id: pending.id,
            archived: false,
            active: true,
        },
        DirectoryUse {
            session_id: cancelled.id,
            archived: false,
            active: false,
        },
        DirectoryUse {
            session_id: running.id,
            archived: false,
            active: true,
        },
        DirectoryUse {
            session_id: deleted.id,
            archived: true,
            active: false,
        },
    ];
    expected.sort_by_key(|item| item.session_id);
    assert_eq!(
        sessions_under(&fixture.path, Path::new("/state")).unwrap(),
        expected
    );
    assert_eq!(
        sessions_under(&fixture.path, Path::new("/state/worktrees")).unwrap(),
        expected
            .iter()
            .copied()
            .filter(|item| [pending.id, cancelled.id].contains(&item.session_id))
            .collect::<Vec<_>>()
    );
    assert_eq!(fixture.version(), version);
    assert_eq!(fs::read(&fixture.path).unwrap(), before);

    // An override inside the directory counts as well.
    let elsewhere = chat_in(&mut fixture.store, "/elsewhere", 9);
    fixture
        .set_override(elsewhere.id, Some("/state/override"), false, 10)
        .unwrap();
    assert!(
        sessions_under(&fixture.path, Path::new("/state"))
            .unwrap()
            .contains(&DirectoryUse {
                session_id: elsewhere.id,
                archived: false,
                active: false,
            })
    );
    assert!(
        sessions_under(
            &fixture.directory.path().join("missing.sqlite3"),
            Path::new("/state")
        )
        .unwrap()
        .is_empty()
    );
}

fn cancel_agent(fixture: &mut Fixture, id: SessionId, now: TimestampMs) {
    let record = fixture.store.get_agent(id).unwrap();
    fixture
        .store
        .execute_agent(
            &AgentRequest {
                id: CommandId::new(),
                command: AgentCommand::Update {
                    id,
                    expected_revision: record.revision,
                    state: AgentState::Cancelled,
                    reason: None,
                    result: None,
                },
            },
            AgentActor::User,
            &fixture.policy,
            &fixture.blobs,
            now,
        )
        .unwrap();
}

#[test]
fn a_directory_move_takes_finished_chats_and_their_worktrees_after_a_backup() {
    let mut fixture = Fixture::new();
    let root = fixture.root.id;
    let worktree = fixture.worktree(root);
    cancel_agent(&mut fixture, worktree.id, 3);
    let worktree = fixture.get(worktree.id);
    let inside = chat_in(&mut fixture.store, "/state", 4);
    let deleted = chat_in(&mut fixture.store, "/state/projects/old", 5);
    fixture
        .store
        .execute(
            &CommandRequest::new(Command::ArchiveSession {
                session_id: deleted.id,
                expected_revision: deleted.metadata_revision,
            }),
            6,
        )
        .unwrap();
    let deleted = fixture.get(deleted.id);
    let sibling = chat_in(&mut fixture.store, "/state-old/project", 7);
    let version = fixture.version();
    assert!(version < BINDING_SCHEMA);
    let earlier = backups(fixture.directory.path());
    let before = fixture.store.last_event_sequence().unwrap();
    let agent = fixture.store.get_agent(worktree.id).unwrap();

    let rewrite = fixture
        .store
        .rewrite_cwd_prefix(Path::new("/state"), Path::new("/moved/state"), 8)
        .unwrap();
    assert_eq!(
        rewrite,
        DirectoryRewrite {
            sessions: sorted(vec![worktree.id, inside.id, deleted.id]),
            worktrees: vec!["/moved/state/worktrees/child".into()],
        }
    );
    for (chat, cwd) in [
        (&worktree, "/moved/state/worktrees/child"),
        (&inside, "/moved/state"),
        (&deleted, "/moved/state/projects/old"),
    ] {
        let moved = fixture.get(chat.id);
        assert_eq!(moved.cwd, cwd);
        assert_eq!(moved.binding, None);
        assert_eq!(moved.environment, chat.environment);
        assert_eq!(moved.metadata_revision, chat.metadata_revision + 1);
    }
    assert!(fixture.get(deleted.id).archived);
    assert_eq!(fixture.get(sibling.id), sibling);
    assert_eq!(fixture.get(root).cwd, PROJECT);
    let moved_agent = fixture.store.get_agent(worktree.id).unwrap();
    assert_eq!(
        moved_agent.workspace,
        AgentWorkspace::Worktree {
            directory: "/moved/state/worktrees/child".into(),
            branch: "quip/child".into(),
            base_commit: "a".repeat(40),
        }
    );
    assert_eq!(moved_agent.state, AgentState::Cancelled);
    assert_eq!(moved_agent.revision, agent.revision + 1);

    // One event per chat, then the agent's change in its parent.
    let events = fixture.events_since(before);
    let mut changed: Vec<_> = events
        .iter()
        .filter_map(|event| match &event.event {
            Event::SessionDirectoryChanged {
                cwd, cwd_override, ..
            } => Some((event.session_id, cwd.clone(), cwd_override.clone())),
            _ => None,
        })
        .collect();
    changed.sort();
    let mut expected = vec![
        (worktree.id, "/moved/state/worktrees/child".into(), None),
        (inside.id, "/moved/state".into(), None),
        (deleted.id, "/moved/state/projects/old".into(), None),
    ];
    expected.sort();
    assert_eq!(changed, expected);
    assert!(events.iter().any(|event| event.session_id == root
        && event.event == Event::AgentChanged(Box::new(moved_agent.clone()))));

    // The move took the schema step, whose backup holds the journal before it.
    assert_eq!(fixture.version(), BINDING_SCHEMA);
    let saved = backups(fixture.directory.path());
    let added: Vec<_> = saved
        .iter()
        .filter(|name| !earlier.contains(name))
        .collect();
    assert_eq!(added.len(), 1, "{saved:?}");
    assert!(
        added[0].starts_with(&format!("journal.sqlite3.pre-v{version}-")),
        "{saved:?}"
    );
    assert!(
        sessions_under(&fixture.path, Path::new("/state"))
            .unwrap()
            .is_empty()
    );
    assert_eq!(
        sessions_under(&fixture.path, Path::new("/moved/state"))
            .unwrap()
            .len(),
        3
    );

    // Moving again finds nothing and writes nothing.
    let after = fixture.store.last_event_sequence().unwrap();
    assert_eq!(
        fixture
            .store
            .rewrite_cwd_prefix(Path::new("/state"), Path::new("/moved/state"), 9)
            .unwrap(),
        DirectoryRewrite::default()
    );
    assert_eq!(fixture.store.last_event_sequence().unwrap(), after);
    assert_eq!(backups(fixture.directory.path()), saved);
}

#[test]
fn a_directory_move_rewrites_overrides_and_backs_up_a_journal_past_the_step() {
    let mut fixture = Fixture::new();
    let elsewhere = chat_in(&mut fixture.store, "/elsewhere", 2);
    fixture
        .set_override(elsewhere.id, Some("/state/override"), false, 3)
        .unwrap();
    // An override that names where the stored directory moves to is none.
    let returning = chat_in(&mut fixture.store, "/state/project", 4);
    fixture
        .set_override(returning.id, Some("/moved/state/project"), false, 5)
        .unwrap();
    assert_eq!(fixture.version(), BINDING_SCHEMA);
    let saved = backups(fixture.directory.path());

    let rewrite = fixture
        .store
        .rewrite_cwd_prefix(Path::new("/state"), Path::new("/moved/state"), 6)
        .unwrap();
    assert_eq!(rewrite.sessions, sorted(vec![elsewhere.id, returning.id]));
    assert!(rewrite.worktrees.is_empty());
    let moved = fixture.get(elsewhere.id);
    assert_eq!(moved.cwd, "/elsewhere");
    assert_eq!(moved.effective_cwd(), "/moved/state/override");
    let moved = fixture.get(returning.id);
    assert_eq!(moved.cwd, "/moved/state/project");
    assert_eq!(moved.binding.unwrap().cwd_override, None);

    // A journal already past the step gets a backup of its own.
    let now = backups(fixture.directory.path());
    let added: Vec<_> = now.iter().filter(|name| !saved.contains(name)).collect();
    assert_eq!(added.len(), 1, "{now:?}");
    assert!(
        added[0].starts_with(&format!("journal.sqlite3.pre-v{BINDING_SCHEMA}-")),
        "{now:?}"
    );
}

#[test]
fn a_directory_move_refuses_chats_that_still_run_and_changes_nothing() {
    let mut fixture = Fixture::new();
    let root = fixture.root.id;
    let pending = fixture.worktree(root);
    let version = fixture.version();
    let earlier = backups(fixture.directory.path());
    let Err(StoreError::Conflict(message)) =
        fixture
            .store
            .rewrite_cwd_prefix(Path::new("/state"), Path::new("/moved/state"), 3)
    else {
        panic!("an unfinished agent must not move");
    };
    assert_eq!(
        message,
        format!(
            "chat {} under /state is still running; finish or cancel it first",
            pending.id
        )
    );
    cancel_agent(&mut fixture, pending.id, 4);
    let running = chat_in(&mut fixture.store, "/state/projects/running", 5);
    fixture
        .store
        .execute(
            &CommandRequest::new(Command::BeginRun {
                id: RunId::new(),
                session_id: running.id,
                branch_id: running.active_branch,
            }),
            6,
        )
        .unwrap();
    assert!(matches!(
        fixture
            .store
            .rewrite_cwd_prefix(Path::new("/state"), Path::new("/moved/state"), 7),
        Err(StoreError::Conflict(_))
    ));
    assert_eq!(fixture.get(pending.id).cwd, WORKTREE);
    assert_eq!(fixture.get(running.id).cwd, "/state/projects/running");
    assert_eq!(fixture.version(), version);
    assert_eq!(backups(fixture.directory.path()), earlier);

    // Relative paths are refused, and a move onto itself does nothing.
    assert!(matches!(
        fixture
            .store
            .rewrite_cwd_prefix(Path::new("state"), Path::new("/moved/state"), 8),
        Err(StoreError::Invalid(_))
    ));
    assert_eq!(
        fixture
            .store
            .rewrite_cwd_prefix(Path::new("/state"), Path::new("/state"), 8)
            .unwrap(),
        DirectoryRewrite::default()
    );
}

#[test]
fn an_agent_whose_worktree_alone_lies_under_a_directory_is_listed_and_moved() {
    let mut fixture = Fixture::new();
    let root = fixture.root.id;
    // The chat of a worktree agent refreshed into another directory still
    // has its worktree assignment under the state directory.
    let agent = fixture.worktree(root);
    let outcome = fixture
        .refresh(agent.id, EnvironmentId::new(), Some("/elsewhere"), false, 3)
        .unwrap();
    assert_eq!(bound(&outcome).0.cwd, "/elsewhere");
    let use_of = |active| DirectoryUse {
        session_id: agent.id,
        archived: false,
        active,
    };
    assert_eq!(
        sessions_under(&fixture.path, Path::new("/state")).unwrap(),
        [use_of(true)]
    );
    let Err(StoreError::Conflict(message)) =
        fixture
            .store
            .rewrite_cwd_prefix(Path::new("/state"), Path::new("/moved/state"), 4)
    else {
        panic!("an unfinished agent must not move");
    };
    assert_eq!(
        message,
        format!(
            "chat {} under /state is still running; finish or cancel it first",
            agent.id
        )
    );

    cancel_agent(&mut fixture, agent.id, 5);
    assert_eq!(
        sessions_under(&fixture.path, Path::new("/state")).unwrap(),
        [use_of(false)]
    );
    let chat = fixture.get(agent.id);
    let before = fixture.store.last_event_sequence().unwrap();
    let rewrite = fixture
        .store
        .rewrite_cwd_prefix(Path::new("/state"), Path::new("/moved/state"), 6)
        .unwrap();
    assert_eq!(
        rewrite,
        DirectoryRewrite {
            sessions: vec![agent.id],
            worktrees: vec!["/moved/state/worktrees/child".into()],
        }
    );
    // Only the assignment moved; the chat keeps its directory and revision.
    assert_eq!(fixture.get(agent.id), chat);
    let moved = fixture.store.get_agent(agent.id).unwrap();
    assert!(matches!(
        &moved.workspace,
        AgentWorkspace::Worktree { directory, .. } if directory == "/moved/state/worktrees/child"
    ));
    let events = fixture.events_since(before);
    assert_eq!(
        events
            .iter()
            .map(|event| (event.session_id, &event.event))
            .collect::<Vec<_>>(),
        [(root, &Event::AgentChanged(Box::new(moved)))]
    );
    assert!(
        sessions_under(&fixture.path, Path::new("/state"))
            .unwrap()
            .is_empty()
    );
}

#[test]
fn worktrees_under_a_directory_name_the_checkout_they_were_created_from() {
    let mut fixture = Fixture::new();
    let root = fixture.root.id;
    let child = fixture.worktree(root);
    // A worktree agent of a worktree agent was created from the same
    // repository, which the nearest ancestor outside the directory names.
    let nested = fixture.spawn(
        child.id,
        AgentWorkspace::Worktree {
            directory: "/state/worktrees/nested".into(),
            branch: "quip/nested".into(),
            base_commit: "a".repeat(40),
        },
    );
    // No ancestor outside the directory names no checkout.
    let inside = chat_in(&mut fixture.store, "/state/scratch", 3);
    let orphan = fixture.spawn(
        inside.id,
        AgentWorkspace::Worktree {
            directory: "/state/worktrees/orphan".into(),
            branch: "quip/orphan".into(),
            base_commit: "a".repeat(40),
        },
    );
    fixture.spawn(
        root,
        AgentWorkspace::Worktree {
            directory: "/other/worktrees/elsewhere".into(),
            branch: "quip/elsewhere".into(),
            base_commit: "a".repeat(40),
        },
    );
    fixture.spawn(root, AgentWorkspace::Research);
    let before = fs::read(&fixture.path).unwrap();

    let mut expected = vec![
        AgentWorktree {
            agent_id: child.id,
            directory: WORKTREE.into(),
            checkout: Some(PROJECT.into()),
        },
        AgentWorktree {
            agent_id: nested.id,
            directory: "/state/worktrees/nested".into(),
            checkout: Some(PROJECT.into()),
        },
        AgentWorktree {
            agent_id: orphan.id,
            directory: "/state/worktrees/orphan".into(),
            checkout: None,
        },
    ];
    expected.sort_by_key(|worktree| worktree.agent_id);
    assert_eq!(
        worktrees_under(&fixture.path, Path::new("/state")).unwrap(),
        expected
    );
    assert_eq!(fs::read(&fixture.path).unwrap(), before);
    assert!(
        worktrees_under(
            &fixture.directory.path().join("missing.sqlite3"),
            Path::new("/state")
        )
        .unwrap()
        .is_empty()
    );
}
