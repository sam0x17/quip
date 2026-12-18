//! Writes generated history through the journal's real command path.

use super::session::MODEL;
use super::{
    clock::{EPOCH_MS, IdClock},
    rng::SplitMix64,
    sink::{ArchiveSpec, BlobSpec, CwdRef, ForkSpec, MailSpec, NodeSpec, SessionSpec, Sink},
};
use crate::Error;
use quip_runtime::EnvironmentStore;
use quip_store::{AgentActor, AgentPolicy, BlobStore, Store};
use quip_types::{
    AgentCommand, AgentCommandResult, AgentPermissions, AgentRequest, AgentWorkspace, BranchId,
    Command, CommandId, CommandRequest, CommandResult, MAX_SECTION_BLOB_BYTES, NodeId, NodePayload,
    Revision, RunLease, RunState, SECTION_MEDIA_TYPE, SectionText, SessionId, SpawnAgent,
    SystemPatch, TimestampMs, ToolFlags,
};
use std::{collections::HashMap, ffi::OsString, path::PathBuf};

/// Changes whenever [`StoreSink`] writes the same history differently: the
/// commands it issues, their IDs (`COMMAND_SEED`) or what it adds beside
/// the history. Fixture keys include it.
pub const SINK_VERSION: u32 = 8;
/// Seeds the command IDs, so a rebuilt journal has the same receipts.
const COMMAND_SEED: u64 = 0xc0aa_a11d;
/// Seeds the IDs of the chat [`StoreSink::activate_schema`] archives.
const SCHEMA_CHAT_SEED: u64 = 0x5c4e_3a11;
/// The search path of the curated environment snapshot.
pub const SNAPSHOT_PATH: &str = "/usr/bin:/bin:/usr/sbin:/sbin";

/// Where a fixture's sessions say they run.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Locations {
    /// The canonical project directory of every [`CwdRef::Fixture`] session.
    pub project: PathBuf,
    /// The parent of the directories [`CwdRef::Elsewhere`] names, which need
    /// not exist.
    pub elsewhere: PathBuf,
    /// `HOME` in environment snapshots.
    pub home: PathBuf,
}

impl Locations {
    pub fn cwd(&self, cwd: CwdRef) -> PathBuf {
        match cwd {
            CwdRef::Fixture => self.project.clone(),
            CwdRef::Elsewhere(index) => self.elsewhere.join(format!("project {index}")),
        }
    }

    /// The only variables a fixture's snapshots hold: never the caller's.
    pub fn snapshot(&self) -> Vec<(OsString, OsString)> {
        vec![
            ("PATH".into(), SNAPSHOT_PATH.into()),
            ("HOME".into(), self.home.clone().into_os_string()),
        ]
    }
}

struct BranchState {
    session: SessionId,
    revision: Revision,
    head: Option<NodeId>,
}

/// A [`Sink`] over `Store::execute` that uses only `CreateSession`,
/// `AppendNode` (with `expected_revision`), `ForkBranch`, `SendMail` and
/// `ArchiveSession`, plus `BeginRun` and `SetRunState` around interrupted
/// output, which the journal accepts only under its run's lease, and the
/// schema setup in [`StoreSink::activate_schema`]. Blobs go to
/// the [`BlobStore`] and must hash to the references the generator computed;
/// each appended node must get the parent the generator chose.
pub struct StoreSink<'a> {
    store: &'a mut Store,
    blobs: &'a BlobStore,
    environments: &'a EnvironmentStore,
    locations: Locations,
    branches: HashMap<BranchId, BranchState>,
    metadata: HashMap<SessionId, Revision>,
    ids: SplitMix64,
    commands: u64,
}

impl<'a> StoreSink<'a> {
    pub fn new(
        store: &'a mut Store,
        blobs: &'a BlobStore,
        environments: &'a EnvironmentStore,
        locations: Locations,
    ) -> Self {
        Self {
            store,
            blobs,
            environments,
            locations,
            branches: HashMap::new(),
            metadata: HashMap::new(),
            ids: SplitMix64::new(COMMAND_SEED),
            commands: 0,
        }
    }

    /// Commands executed so far.
    pub fn commands(&self) -> u64 {
        self.commands
    }

    /// Creates a chat, starts a child agent under it, clears the chat's
    /// directory override and archives both, before any history, so the
    /// journal activates its lazily added schema steps while it is nearly
    /// empty and a daemon never migrates a copy of it. The first agent takes
    /// the journal through the foreign import ledger and the agent
    /// communication steps; only an environment refresh or a directory
    /// override takes the environment binding step, and clearing an override
    /// the chat never had binds it to the directory it already records. The
    /// chat is created with a tool selection, `--no-mcp`, since only the
    /// first non-default tool flags take the chat tools step, and given a
    /// system section stored as a blob, since only such a record takes the
    /// system-blobs step. Queue a message between attempts of a synthetic
    /// goal using a stored draft to activate input ownership and queued
    /// body support. Then clear it, cancel the goal and register a timer.
    /// Prepare the wider import ledger without creating a foreign chat.
    /// Archiving cancels the timer and the child before it runs, so nothing is
    /// left to run. The fixture builder checks that the journal reached
    /// `SCHEMA_VERSION`. The chat is a minute older than every generated one,
    /// lists nowhere and records a directory outside the project.
    pub fn activate_schema(&mut self) -> Result<(), Error> {
        let mut clock = IdClock::new(EPOCH_MS - 60_000, SplitMix64::new(SCHEMA_CHAT_SEED));
        let id = SessionId(clock.uuid());
        let branch_id = BranchId(clock.uuid());
        let cwd = self.locations.elsewhere.join("schema chat");
        let cwd = cwd
            .to_str()
            .ok_or_else(|| Error::Generation("fixture paths must be UTF-8".into()))?
            .to_owned();
        let command = Command::CreateSession {
            id,
            branch_id,
            parent_id: None,
            cwd,
            name: "Synthetic schema chat".into(),
            environment: None,
            tools: Some(ToolFlags {
                no_mcp: true,
                ..ToolFlags::default()
            }),
        };
        if !matches!(
            self.execute(command, clock.now())?,
            CommandResult::Session(_)
        ) {
            return Err(mismatch("CreateSession returned another result".into()));
        }
        let spawn = AgentCommand::Spawn(Box::new(SpawnAgent {
            context: None,
            effort: None,
            reason: None,
            id: SessionId(clock.uuid()),
            parent_id: id,
            branch_id: BranchId(clock.uuid()),
            parent_goal: None,
            name: "Synthetic schema agent".into(),
            objective: "Nothing: the chat is archived before it starts.".into(),
            model: None,
            permissions: AgentPermissions::RESEARCH,
            workspace: AgentWorkspace::Research,
        }));
        let at = clock.tick();
        let request = AgentRequest {
            id: self.command_id(at),
            command: spawn,
        };
        let policy = AgentPolicy::new(MODEL.into());
        let outcome = self
            .store
            .execute_agent(&request, AgentActor::User, &policy, self.blobs, at)?
            .outcome;
        self.commands += 1;
        if !matches!(outcome.result, AgentCommandResult::Agent(_)) {
            return Err(mismatch("the agent spawn returned another result".into()));
        }
        // The spawn changed the chat's metadata revision.
        let expected_revision = self.store.get_session(id)?.metadata_revision;
        let command = Command::SetSessionCwdOverride {
            session_id: id,
            expected_revision,
            cwd: None,
            descendants: false,
        };
        if !matches!(
            self.execute(command, clock.tick())?,
            CommandResult::EnvironmentBound { .. }
        ) {
            return Err(mismatch(
                "SetSessionCwdOverride returned another result".into(),
            ));
        }
        let section = self.blobs.put(
            b"Synthetic schema section".as_slice(),
            SECTION_MEDIA_TYPE,
            MAX_SECTION_BLOB_BYTES as u64,
        )?;
        let command = Command::AppendNode {
            session_id: id,
            branch_id,
            expected_revision: self.store.get_branch(branch_id)?.context_revision,
            id: NodeId(clock.uuid()),
            payload: NodePayload::SystemPatch(SystemPatch {
                sections: vec![("schema".into(), Some(SectionText::Blob { blob: section }))],
                ..SystemPatch::default()
            }),
            lease: None,
            consume_mail: None,
        };
        if !matches!(
            self.execute(command, clock.tick())?,
            CommandResult::Node { .. }
        ) {
            return Err(mismatch("AppendNode returned another result".into()));
        }
        self.activate_goal_inputs(&mut clock, id, branch_id)?;
        self.activate_timer(&mut clock, id, branch_id)?;
        self.store.prepare_benchmark_import_ledger()?;
        let expected_revision = self.store.get_session(id)?.metadata_revision;
        let command = Command::ArchiveSession {
            session_id: id,
            expected_revision,
        };
        self.execute(command, clock.tick())?;
        if self.store.agent_wait(id)?.is_some() {
            return Err(mismatch(
                "the archived schema chat still has a timer".into(),
            ));
        }
        Ok(())
    }

    fn activate_timer(
        &mut self,
        clock: &mut IdClock,
        session_id: SessionId,
        branch_id: BranchId,
    ) -> Result<(), Error> {
        use quip_types::{
            AgentWait, ContentBlock, EffectKind, RunId, ToolInvocationId, ToolOutcome,
        };
        let start = self.execute(
            Command::BeginRun {
                id: RunId(clock.uuid()),
                session_id,
                branch_id,
            },
            clock.tick(),
        )?;
        let CommandResult::Run(run) = start else {
            return Err(mismatch("BeginRun returned another result".into()));
        };
        let lease = run.lease();
        let id = ToolInvocationId(clock.uuid());
        let wait = AgentWait::Timer { timeout_seconds: 1 };
        self.execute(
            Command::PrepareTool {
                lease,
                id,
                call_id: id.to_string(),
                name: "agent_wait".into(),
                arguments: serde_json::json!(wait),
                effect: EffectKind::ReadOnly,
            },
            clock.tick(),
        )?;
        self.execute(Command::StartTool { lease, id }, clock.tick())?;
        self.store
            .register_agent_wait(lease, id, &wait, clock.tick())?;
        self.execute(
            Command::SettleTool {
                lease,
                id,
                outcome: ToolOutcome {
                    content: vec![ContentBlock::text("Waiting for the timer.")],
                    is_error: false,
                    structured_content: serde_json::Value::Null,
                },
            },
            clock.tick(),
        )?;
        self.execute(
            Command::SetRunState {
                lease,
                state: RunState::Completed,
                reason: None,
            },
            clock.tick(),
        )?;
        Ok(())
    }

    fn activate_goal_inputs(
        &mut self,
        clock: &mut IdClock,
        session_id: SessionId,
        branch_id: BranchId,
    ) -> Result<(), Error> {
        use quip_types::{
            GoalId, GoalRequest, GoalSpec, GoalTarget, GoalUserCommand, QueuedBody, QueuedInput,
            QueuedInputKind,
        };
        let now = clock.tick();
        let create = GoalRequest {
            id: self.command_id(now),
            session_id,
            command: GoalUserCommand::Create {
                spec: GoalSpec {
                    objective: "Test the synthetic input queue.".into(),
                    criteria: Vec::new(),
                },
            },
        };
        let goal_id = GoalId(create.id.0);
        quip_runtime::bench::goal_command(self.store, self.blobs, &create, now)?;
        self.commands += 1;
        let guidance = "Synthetic guidance.";
        let source = self.blobs.put(guidance.as_bytes(), "text/plain", 1024)?;
        self.execute(
            Command::QueueGoalInput {
                session_id,
                branch_id,
                goal_id,
                input: QueuedInput {
                    id: NodeId(clock.uuid()),
                    kind: QueuedInputKind::Steering,
                    text: QueuedBody::Stored {
                        source: Box::new(source),
                        preview: QueuedBody::preview(guidance),
                    },
                    expanded: None,
                    attachments: Vec::new(),
                },
            },
            clock.tick(),
        )?;
        self.execute(
            Command::TakeQueuedInputs {
                session_id,
                branch_id,
                max_bytes: 1024,
            },
            clock.tick(),
        )?;
        let now = clock.tick();
        let cancel = GoalRequest {
            id: self.command_id(now),
            session_id,
            command: GoalUserCommand::Cancel {
                target: GoalTarget {
                    id: goal_id,
                    revision: self.store.get_goal(goal_id)?.revision,
                },
            },
        };
        quip_runtime::bench::goal_command(self.store, self.blobs, &cancel, now)?;
        self.commands += 1;
        Ok(())
    }

    fn command_id(&mut self, at: TimestampMs) -> CommandId {
        let mut random = [0; 10];
        self.ids.fill(&mut random);
        CommandId(uuid::Builder::from_unix_timestamp_millis(at, &random).into_uuid())
    }

    fn execute(&mut self, command: Command, at: TimestampMs) -> Result<CommandResult, Error> {
        let id = self.command_id(at);
        let outcome = self.store.execute(
            &CommandRequest {
                id,
                command,
                step_ms: None,
            },
            at,
        )?;
        self.commands += 1;
        Ok(outcome.result)
    }

    fn append(&mut self, node: &NodeSpec, lease: Option<RunLease>) -> Result<(), Error> {
        let state = self
            .branches
            .get(&node.branch_id)
            .ok_or_else(|| mismatch(format!("node {} names an unknown branch", node.id)))?;
        if state.session != node.session_id || state.head != node.parent {
            return Err(mismatch(format!(
                "node {} does not continue its branch",
                node.id
            )));
        }
        let command = Command::AppendNode {
            session_id: node.session_id,
            branch_id: node.branch_id,
            expected_revision: state.revision,
            id: node.id,
            payload: node.payload.clone(),
            lease,
            consume_mail: None,
        };
        let CommandResult::Node {
            node: appended,
            branch,
        } = self.execute(command, node.at)?
        else {
            return Err(mismatch("AppendNode returned another result".into()));
        };
        if appended.id != node.id || appended.parent != node.parent {
            return Err(mismatch(format!("node {} was appended elsewhere", node.id)));
        }
        let state = self
            .branches
            .get_mut(&node.branch_id)
            .expect("checked above");
        state.revision = branch.context_revision;
        state.head = branch.head;
        Ok(())
    }
}

fn mismatch(message: String) -> Error {
    Error::Generation(format!("journal and generator disagree: {message}"))
}

impl Sink for StoreSink<'_> {
    fn session(&mut self, session: &SessionSpec) -> Result<(), Error> {
        let cwd = self.locations.cwd(session.cwd);
        let cwd = cwd
            .to_str()
            .ok_or_else(|| Error::Generation("fixture paths must be UTF-8".into()))?
            .to_owned();
        let environment = if session.environment {
            Some(self.environments.save(self.locations.snapshot())?)
        } else {
            None
        };
        let command = Command::CreateSession {
            id: session.id,
            branch_id: session.branch_id,
            parent_id: session.parent_id,
            cwd,
            name: session.name.clone(),
            environment,
            tools: None,
        };
        let CommandResult::Session(created) = self.execute(command, session.at)? else {
            return Err(mismatch("CreateSession returned another result".into()));
        };
        self.metadata.insert(created.id, created.metadata_revision);
        self.branches.insert(
            session.branch_id,
            BranchState {
                session: session.id,
                revision: 0,
                head: None,
            },
        );
        Ok(())
    }

    fn blob(&mut self, blob: &BlobSpec) -> Result<(), Error> {
        let stored = self.blobs.put(
            blob.bytes.as_slice(),
            &blob.reference.media_type,
            blob.reference.byte_length,
        )?;
        if stored != blob.reference {
            return Err(mismatch(format!(
                "blob {} hashed differently",
                stored.sha256
            )));
        }
        Ok(())
    }

    fn node(&mut self, node: &NodeSpec) -> Result<(), Error> {
        let NodePayload::InterruptedAssistant { run_id, reason, .. } = &node.payload else {
            return self.append(node, None);
        };
        // Interrupted output belongs to the run that produced it.
        let begin = Command::BeginRun {
            id: *run_id,
            session_id: node.session_id,
            branch_id: node.branch_id,
        };
        let CommandResult::Run(run) = self.execute(begin, node.at)? else {
            return Err(mismatch("BeginRun returned another result".into()));
        };
        let lease = RunLease {
            run_id: run.id,
            epoch: run.epoch,
        };
        self.append(node, Some(lease))?;
        let end = Command::SetRunState {
            lease,
            state: RunState::Cancelled,
            reason: Some(reason.clone()),
        };
        self.execute(end, node.at)?;
        Ok(())
    }

    fn fork(&mut self, fork: &ForkSpec) -> Result<(), Error> {
        let command = Command::ForkBranch {
            session_id: fork.session_id,
            id: fork.branch_id,
            from: Some(fork.from),
        };
        let CommandResult::Branch(branch) = self.execute(command, fork.at)? else {
            return Err(mismatch("ForkBranch returned another result".into()));
        };
        self.branches.insert(
            branch.id,
            BranchState {
                session: fork.session_id,
                revision: branch.context_revision,
                head: branch.head,
            },
        );
        Ok(())
    }

    fn mail(&mut self, mail: &MailSpec) -> Result<(), Error> {
        let command = Command::SendMail {
            mail: mail.mail.clone(),
            lease: None,
        };
        self.execute(command, mail.at)?;
        Ok(())
    }

    fn archive(&mut self, archive: &ArchiveSpec) -> Result<(), Error> {
        let expected_revision = *self
            .metadata
            .get(&archive.session_id)
            .ok_or_else(|| mismatch("archive names an unknown session".into()))?;
        let command = Command::ArchiveSession {
            session_id: archive.session_id,
            expected_revision,
        };
        if let CommandResult::Session(session) = self.execute(command, archive.at)? {
            self.metadata.insert(session.id, session.metadata_revision);
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::synth::{self, MemorySink, Profile};
    use quip_types::{AgentMail, MailId, MailKind};
    use std::os::unix::fs::DirBuilderExt;

    struct Journal {
        _directory: tempfile::TempDir,
        state: PathBuf,
        store: Store,
        blobs: BlobStore,
        environments: EnvironmentStore,
        locations: Locations,
    }

    fn journal() -> Journal {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path().canonicalize().unwrap();
        let state = root.join("state");
        std::fs::DirBuilder::new()
            .mode(0o700)
            .create(&state)
            .unwrap();
        let project = root.join("project dir");
        std::fs::create_dir(&project).unwrap();
        Journal {
            store: Store::open(state.join("journal.sqlite3")).unwrap(),
            blobs: BlobStore::open(state.join("blobs")).unwrap(),
            environments: EnvironmentStore::open(&state).unwrap(),
            locations: Locations {
                project,
                elsewhere: root.join("other"),
                home: root.join("home"),
            },
            state,
            _directory: directory,
        }
    }

    fn build(profile: Profile, seed: u64, journal: &mut Journal) -> synth::Summary {
        let mut sink = StoreSink::new(
            &mut journal.store,
            &journal.blobs,
            &journal.environments,
            journal.locations.clone(),
        );
        synth::generate(profile, seed, &mut sink).unwrap()
    }

    // Recreate the executor's original selection from public history
    // pages. Unlike a complete raw path, the selection omits excluded
    // commands and any older checkpoints in the retained range.
    async fn paged_projection(
        reader: &dyn quip_agent::executor::Journal,
        branch: BranchId,
    ) -> quip_agent::context::NativeProjection {
        use quip_types::{MAX_QUERY_ITEMS, Message, Role};
        let before = reader.get_branch(branch).await.unwrap();
        let mut cursor = None;
        let mut checkpoint = None;
        let mut keep = None;
        let mut tail = Vec::new();
        let mut retained = Vec::new();
        let mut bytes = 0;
        'pages: loop {
            let page = reader
                .read_branch(branch, cursor, MAX_QUERY_ITEMS)
                .await
                .unwrap();
            let Some(last) = page.last() else { break };
            cursor = Some(last.id);
            for node in page {
                let boundary = keep == Some(node.id);
                if !node.payload.is_excluded_user_shell() {
                    bytes += serde_json::to_vec(&node).unwrap().len();
                    if checkpoint.is_none() {
                        if let NodePayload::Compaction { first_kept, .. } = node.payload {
                            checkpoint = Some(node);
                            keep = first_kept;
                            if keep.is_none() {
                                break 'pages;
                            }
                        } else {
                            tail.push(node);
                        }
                    } else if !matches!(
                        node.payload,
                        NodePayload::SystemPatch(_)
                            | NodePayload::Compaction { .. }
                            | NodePayload::Message(Message {
                                role: Role::System,
                                ..
                            })
                    ) {
                        retained.push(node);
                    }
                }
                if boundary {
                    break 'pages;
                }
            }
        }
        assert!(bytes <= quip_agent::bridge::RequestOptions::default().max_text_bytes);
        let mut builder = quip_agent::context::ProjectionBuilder::new();
        for node in checkpoint
            .iter()
            .chain(retained.iter().rev())
            .chain(tail.iter().rev())
        {
            builder.push_selected(node);
        }
        let expected = builder.finish_unchecked().unwrap();
        assert_eq!(reader.get_branch(branch).await.unwrap(), before);
        expected
    }

    async fn assert_snapshot_matches_pages(profile: Profile) {
        let mut fixture = journal();
        let target = build(profile, synth::DEFAULT_SEED, &mut fixture).target;
        drop(fixture.store);
        let (reader, worker) =
            quip_runtime::bench::journal(&fixture.state.join("journal.sqlite3")).unwrap();
        let expected = paged_projection(reader.as_ref(), target.branch_id).await;
        let loaded = quip_agent::executor::load_context(
            reader.as_ref(),
            target.branch_id,
            &quip_agent::bridge::RequestOptions::default(),
        )
        .await
        .unwrap();
        assert!(
            loaded.projection == expected,
            "projection differs for {profile}"
        );
        drop(reader);
        worker.join().unwrap();
    }

    #[tokio::test]
    async fn snapshot_matches_paged_projection_with_a_checkpoint() {
        assert_snapshot_matches_pages(Profile::Medium).await;
    }

    #[tokio::test]
    #[ignore = "builds all full-size journal fixtures, including the ten-million-token history"]
    async fn snapshot_matches_paged_projection_for_every_profile() {
        for profile in Profile::FIXED
            .into_iter()
            .chain([Profile::Active(1_000_000), Profile::Host(7)])
        {
            assert_snapshot_matches_pages(profile).await;
        }
    }

    #[test]
    fn the_journal_holds_exactly_the_generated_history() {
        let mut journal = journal();
        // This history has a checkpoint, forks and interrupted output.
        let seed = 2;
        let summary = build(Profile::Medium, seed, &mut journal);
        let mut memory = MemorySink::new();
        synth::generate(Profile::Medium, seed, &mut memory).unwrap();
        let session = journal
            .store
            .get_session(summary.target.session_id)
            .unwrap();
        assert_eq!(session.active_branch, summary.target.branch_id);
        assert_eq!(session.cwd, journal.locations.project.to_str().unwrap());
        let mut stored = Vec::new();
        let mut before = None;
        loop {
            let page = journal
                .store
                .read_branch(summary.target.branch_id, before, 100)
                .unwrap();
            // Pages run from newest to oldest.
            let Some(oldest) = page.last() else { break };
            before = Some(oldest.id);
            stored.splice(0..0, page.into_iter().rev());
        }
        let expected: Vec<_> = memory
            .path(summary.target.session_id)
            .into_iter()
            .cloned()
            .collect();
        assert_eq!(stored.len(), expected.len());
        for (stored, expected) in stored.iter().zip(&expected) {
            assert_eq!(
                (stored.id, stored.parent, stored.created_at),
                (expected.id, expected.parent, expected.created_at)
            );
            assert!(stored == expected, "node {} differs", expected.id);
        }
        assert!(
            expected
                .iter()
                .any(|node| matches!(node.payload, NodePayload::InterruptedAssistant { .. }))
        );
        assert!(
            expected
                .iter()
                .any(|node| matches!(node.payload, NodePayload::Compaction { .. }))
        );
        assert!(!memory.forks.is_empty());
        for fork in &memory.forks {
            let nodes = journal
                .store
                .read_branch(fork.branch_id, None, 100)
                .unwrap();
            let side = memory
                .nodes
                .iter()
                .filter(|node| node.branch_id == fork.branch_id)
                .count();
            assert!(nodes.len() > side, "the fork continues from {}", fork.from);
            assert!(nodes.iter().any(|node| node.id == fork.from));
        }
        for blob in memory.blobs.values() {
            let mut bytes = Vec::new();
            std::io::Read::read_to_end(
                &mut journal.blobs.open_reader(&blob.reference).unwrap(),
                &mut bytes,
            )
            .unwrap();
            assert_eq!(bytes, blob.bytes);
        }
        let environment = session.environment.expect("the target runs turns");
        let variables = journal.environments.load(environment).unwrap();
        assert_eq!(variables, journal.locations.snapshot());
        assert!(journal.state.join("environments").is_dir());
    }

    #[test]
    fn mail_and_archives_go_through_their_commands() {
        let mut journal = journal();
        let mut sink = StoreSink::new(
            &mut journal.store,
            &journal.blobs,
            &journal.environments,
            journal.locations.clone(),
        );
        let session = |name: &str, parent| SessionSpec {
            id: SessionId::new(),
            branch_id: BranchId::new(),
            parent_id: parent,
            cwd: CwdRef::Elsewhere(7),
            name: name.into(),
            environment: false,
            at: synth::EPOCH_MS,
        };
        let parent = session("parent", None);
        let child = session("child", Some(parent.id));
        sink.session(&parent).unwrap();
        sink.session(&child).unwrap();
        let mail = AgentMail {
            id: MailId::new(),
            from: parent.id,
            to: child.id,
            reply_to: None,
            kind: MailKind::Question,
            body: "Which parser fails?".into(),
            attachments: Vec::new(),
        };
        sink.mail(&MailSpec {
            mail,
            at: synth::EPOCH_MS + 1,
        })
        .unwrap();
        let lone = session("lone", None);
        sink.session(&lone).unwrap();
        sink.archive(&ArchiveSpec {
            session_id: lone.id,
            at: synth::EPOCH_MS + 2,
        })
        .unwrap();
        assert_eq!(sink.commands(), 5);
        let child_session = journal.store.get_session(child.id).unwrap();
        assert_eq!(child_session.parent_id, Some(parent.id));
        assert!(child_session.cwd.ends_with("other/project 7"));
        assert!(journal.store.get_session(lone.id).unwrap().archived);
        assert!(!journal.store.get_session(parent.id).unwrap().archived);
    }

    #[test]
    fn schema_activation_reaches_the_current_schema_and_leaves_nothing_to_run() {
        let mut journal = journal();
        let blobs = std::sync::Arc::new(journal.blobs);
        journal.store.set_queue_blobs(blobs.clone());
        let mut sink = StoreSink::new(
            &mut journal.store,
            &blobs,
            &journal.environments,
            journal.locations.clone(),
        );
        sink.activate_schema().unwrap();
        // Create the chat and agent, clear the override, write the blob,
        // create a goal, queue and retrieve input, cancel, register a timer
        // in its own run, then archive.
        assert_eq!(sink.commands(), 14);
        assert_eq!(journal.store.next_goal_wake().unwrap(), None);
        let listed = journal.store.list_sessions(10).unwrap();
        assert!(
            listed.is_empty(),
            "the schema chat lists nowhere: {listed:?}"
        );
        assert!(journal.store.agent_candidates(None, 10).unwrap().is_empty());
        assert!(
            journal
                .store
                .unfinished_agent_turns(None, 10)
                .unwrap()
                .is_empty()
        );
        // Closing the only connection checkpoints the journal, so its header
        // holds the version.
        drop(journal.store);
        let mut header = [0; 64];
        std::io::Read::read_exact(
            &mut std::fs::File::open(journal.state.join("journal.sqlite3")).unwrap(),
            &mut header,
        )
        .unwrap();
        let reached = u32::from_be_bytes(header[60..].try_into().unwrap());
        assert_eq!(reached, quip_store::SCHEMA_VERSION);
    }

    #[test]
    fn a_node_that_does_not_continue_its_branch_is_refused() {
        let mut journal = journal();
        let mut sink = StoreSink::new(
            &mut journal.store,
            &journal.blobs,
            &journal.environments,
            journal.locations.clone(),
        );
        let spec = SessionSpec {
            id: SessionId::new(),
            branch_id: BranchId::new(),
            parent_id: None,
            cwd: CwdRef::Fixture,
            name: "chat".into(),
            environment: false,
            at: synth::EPOCH_MS,
        };
        sink.session(&spec).unwrap();
        let node = NodeSpec {
            session_id: spec.id,
            branch_id: spec.branch_id,
            id: NodeId::new(),
            parent: Some(NodeId::new()),
            payload: NodePayload::Message(quip_types::Message::text(
                quip_types::Role::User,
                "hello",
            )),
            at: synth::EPOCH_MS + 1,
        };
        let error = sink.node(&node).unwrap_err();
        assert!(error.to_string().contains("does not continue"), "{error}");
        let blob = BlobSpec {
            reference: quip_types::BlobRef {
                sha256: "0".repeat(64),
                byte_length: 5,
                media_type: "text/plain".into(),
            },
            bytes: b"hello".to_vec(),
        };
        assert!(sink.blob(&blob).is_err());
    }
}
