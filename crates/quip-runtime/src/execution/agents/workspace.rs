//! Workspace operations authorized by a coordinated agent or a local user.

use crate::{
    journal::JournalHandle,
    now_ms,
    settings::filesystem::{Directory, Lock},
};
use quip_store::{CommandDisposition, StoreError};
use quip_tools::{
    ToolError, ToolResult,
    native::{
        Cancellation, GitIntegrateArgs, GitWorktree, GitWorktreeArgs, GitWorktreeResult,
        NativeTools, ObserverFuture, ProcessObserver, ToolContext,
    },
    process::{Liveness, ProcessInspector},
};
use quip_types::{
    AgentId, AgentSpawnArgs, AgentWorkspace, AgentWorkspaceChange, AgentWorkspaceChangeKind,
    AgentWorkspaceChoice, Command, CommandId, CommandRequest, EffectKind, ProcessIdentity,
    RunLease, RunState, SessionId, ToolInvocationId, ToolState,
};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    path::{Path, PathBuf},
    sync::Arc,
};

const RECORD_LIMIT: usize = 1024 * 1024;

/// Under the daemon's state, the directory of workspace receipts and, in
/// its `worktrees`, the sub-agents' Git checkouts.
const DIRECTORY: &str = "agent-workspaces";
const WORKTREES: &str = "worktrees";

/// The directory that holds the sub-agents' Git checkouts, one per agent,
/// under the daemon's `state`.
pub(in crate::execution) fn worktrees(state: &Path) -> PathBuf {
    state.join(DIRECTORY).join(WORKTREES)
}

#[derive(Clone)]
pub(super) struct Workspaces {
    state: PathBuf,
    journal: JournalHandle,
    tools: Arc<NativeTools>,
    inspector: Arc<dyn ProcessInspector>,
}

#[derive(Clone, Copy)]
pub(super) struct WorkspaceOperation<'a> {
    pub session_id: SessionId,
    pub id: CommandId,
    pub tool: Option<(RunLease, ToolInvocationId)>,
    pub context: &'a ToolContext,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Record {
    fingerprint: String,
    plan: Plan,
    phase: Phase,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(tag = "kind", content = "data", rename_all = "snake_case")]
enum Plan {
    Create(GitWorktree),
    Change(GitIntegrateArgs),
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(tag = "kind", content = "data", rename_all = "snake_case")]
enum Phase {
    Planned,
    // This record is persisted while the native process still waits at its gate.
    Bound(ProcessIdentity),
    Complete(Box<ToolResult>),
}

struct Receipt {
    directory: Arc<Directory>,
    filename: String,
    fingerprint: String,
    // Unlocked when the receipt drops, even while a child forked before
    // this operation finished still holds the descriptor.
    _lock: Lock,
}

impl Workspaces {
    pub(super) fn new(
        state: &Path,
        journal: JournalHandle,
        tools: Arc<NativeTools>,
        inspector: Arc<dyn ProcessInspector>,
    ) -> Self {
        Self {
            state: state.join(DIRECTORY),
            journal,
            tools,
            inspector,
        }
    }

    /// A diagnostic only. Require the receipt and journal binding to agree.
    /// On missing, incomplete or contradictory evidence keep the original
    /// refusal unchanged. Never reopen the operation for execution.
    pub(super) fn interrupted(
        &self,
        id: ToolInvocationId,
        process: &ProcessIdentity,
        cwd: &Path,
    ) -> Option<String> {
        let directory = Directory::open(&self.state.join("receipts")).ok()??;
        let filename = format!("{id}.json");
        let bytes = directory.read(&filename, RECORD_LIMIT).ok()??;
        let record = serde_json::from_slice::<Record>(&bytes).ok()?;
        match record.phase {
            Phase::Bound(bound) if &bound == process => {
                let mut message = interruption(&filename, process, self.inspector.as_ref());
                if let Plan::Change(change) = record.plan
                    && let Some(lock) = branch_lock(cwd, &change.target_branch)
                {
                    message.push_str(&format!(
                        " Git lock {lock} is present. Check whether another Git operation is running before changing the lock."
                    ));
                }
                Some(message)
            }
            _ => None,
        }
    }

    pub(super) async fn inspect(
        &self,
        assignment: &AgentWorkspace,
        context: &ToolContext,
        cancellation: Cancellation,
    ) -> Result<Option<GitWorktreeResult>, ToolError> {
        let AgentWorkspace::Worktree {
            directory,
            branch,
            base_commit,
        } = assignment
        else {
            return Ok(None);
        };
        self.tools
            .inspect_git_worktree(
                &GitWorktree {
                    directory: directory.into(),
                    branch: branch.clone(),
                    base_commit: base_commit.clone(),
                },
                context,
                cancellation,
            )
            .await
            .map(Some)
    }

    pub(super) async fn prepare(
        &self,
        operation: WorkspaceOperation<'_>,
        child: AgentId,
        spec: &AgentSpawnArgs,
        cancellation: Cancellation,
    ) -> Result<AgentWorkspace, ToolError> {
        if spec
            .workspace
            .is_some_and(|choice| choice != AgentWorkspaceChoice::Worktree)
        {
            return Err(invalid(
                "worktree preparation requires an isolated workspace",
            ));
        }
        let receipt = Receipt::open(&self.state, operation, &("spawn", child, spec))?;
        let record = match receipt.read()? {
            Some(record) => record,
            None => {
                let root = Directory::create(&self.state.join(WORKTREES)).map_err(storage)?;
                let worktree = GitWorktree {
                    directory: root.path().join(child.to_string()),
                    branch: format!("quip/{child}"),
                    base_commit: self
                        .tools
                        .git_worktree_base(operation.context, cancellation.clone())
                        .await?,
                };
                // Check the path before delegating any operation to Git.
                workspace(worktree.clone())?;
                receipt.record(Plan::Create(worktree))?
            }
        };
        let Plan::Create(worktree) = &record.plan else {
            return Err(uncertain("workspace receipt has an unexpected plan"));
        };
        let worktree = worktree.clone();
        let result = match receipt.completed(&record, self.inspector.as_ref())? {
            Some(result) => {
                self.tools
                    .verify_git_worktree(&worktree, operation.context, cancellation)
                    .await
                    .map_err(|error| {
                        uncertain(format!("verify the prepared child checkout: {error}"))
                    })?;
                result
            }
            None => {
                let context = self
                    .mutation_context(operation, "agent_spawn", &receipt, None)
                    .await?;
                let result = self
                    .tools
                    .git_worktree(
                        GitWorktreeArgs::Create {
                            directory: worktree.directory.clone(),
                            branch: worktree.branch.clone(),
                            base_commit: worktree.base_commit.clone(),
                        },
                        &context,
                        cancellation,
                    )
                    .await;
                receipt.confirm(record, result)?
            }
        };
        if result.is_error
            || result.structured_content["status"] != "created"
            || result.structured_content["worktree"] != serde_json::json!(worktree)
        {
            return Err(uncertain("Git did not confirm the planned child checkout"));
        }
        workspace(worktree)
    }

    pub(super) async fn integrate(
        &self,
        operation: WorkspaceOperation<'_>,
        child: AgentId,
        change: AgentWorkspaceChange,
        cancellation: Cancellation,
    ) -> Result<ToolResult, ToolError> {
        let receipt = Receipt::open(&self.state, operation, &("change", child, &change))?;
        let record = match receipt.read()? {
            Some(record) => record,
            None => {
                let parent = operation.session_id;
                let agent = self
                    .journal
                    .call(move |store| settled_child(store, parent, child))
                    .await
                    .map_err(store_error)?;
                if agent
                    .result
                    .as_ref()
                    .and_then(|result| result.commit.as_ref())
                    .is_some_and(|commit| commit != &change.source_commit)
                {
                    return Err(invalid(
                        "source commit differs from the child's recorded result",
                    ));
                }
                let AgentWorkspace::Worktree {
                    directory,
                    branch,
                    base_commit,
                } = agent.workspace
                else {
                    return Err(invalid("the child has no separate Git worktree"));
                };
                receipt.record(Plan::Change(GitIntegrateArgs {
                    worktree: GitWorktree {
                        directory: directory.into(),
                        branch,
                        base_commit,
                    },
                    source_commit: change.source_commit,
                    target_branch: change.target_branch,
                    target_commit: change.target_commit,
                }))?
            }
        };
        if let Some(result) = receipt.completed(&record, self.inspector.as_ref())? {
            return Ok(result);
        }
        let Plan::Change(args) = &record.plan else {
            return Err(uncertain("workspace receipt has an unexpected plan"));
        };
        let name = match change.kind {
            AgentWorkspaceChangeKind::Integrate => "git_integrate",
            AgentWorkspaceChangeKind::Cleanup => "git_worktree",
        };
        let context = self
            .mutation_context(operation, name, &receipt, Some(child))
            .await?;
        let result = match change.kind {
            AgentWorkspaceChangeKind::Integrate => {
                self.tools
                    .git_integrate(args.clone(), &context, cancellation)
                    .await
            }
            AgentWorkspaceChangeKind::Cleanup => {
                self.tools
                    .git_worktree(
                        GitWorktreeArgs::Remove {
                            worktree: args.worktree.clone(),
                            source_commit: args.source_commit.clone(),
                            target_branch: args.target_branch.clone(),
                            target_commit: args.target_commit.clone(),
                        },
                        &context,
                        cancellation,
                    )
                    .await
            }
        };
        if change.kind == AgentWorkspaceChangeKind::Integrate {
            quip_types::fault_point!("workspace.integrate.before_confirm");
        }
        receipt.confirm(record, result)
    }

    async fn mutation_context(
        &self,
        operation: WorkspaceOperation<'_>,
        name: &'static str,
        receipt: &Receipt,
        child: Option<AgentId>,
    ) -> Result<ToolContext, ToolError> {
        let parent = operation.session_id;
        let tool = operation.tool;
        let cwd = operation.context.cwd.clone();
        self.journal
            .call(move |store| {
                let chat = store.get_session(parent)?;
                if chat.archived || Path::new(chat.effective_cwd()) != cwd {
                    return Err(StoreError::Conflict("parent checkout changed".into()));
                }
                if store.session_has_unknown_tool_effects(parent)? {
                    return Err(StoreError::Conflict(
                        "reconcile the parent's earlier effects before changing its checkout"
                            .into(),
                    ));
                }
                if let Some(child) = child {
                    settled_child(store, parent, child)?;
                }
                if let Some((lease, invocation)) = tool {
                    let run = store.get_run(lease.run_id)?;
                    let tool = store.get_tool(invocation)?;
                    if run.lease() != lease
                        || run.session_id != parent
                        || run.branch_id != chat.active_branch
                        || run.pause_requested
                        || !matches!(run.state, RunState::Running | RunState::Waiting)
                        || tool.run_id != run.id
                        || tool.session_id != parent
                        || tool.name != name
                        || tool.effect != EffectKind::Mutating
                        || tool.state != ToolState::Started
                        || tool.process.is_some()
                    {
                        return Err(StoreError::Conflict(
                            "workspace operation requires the current started mutating invocation"
                                .into(),
                        ));
                    }
                } else if child.is_some()
                    && store.active_run(parent)?.is_some_and(|run| {
                        matches!(run.state, RunState::Running | RunState::Waiting)
                    })
                {
                    // A user control must not race a parent executor changing the checkout.
                    return Err(StoreError::Busy("parent chat is still working".into()));
                }
                Ok(())
            })
            .await
            .map_err(store_error)?;
        let mut context = operation.context.clone();
        context.process_observer = Arc::new(WorkspaceProcess {
            integrating: name == "git_integrate",
            journal: self.journal.clone(),
            tool: operation.tool,
            parent,
            child,
            directory: receipt.directory.clone(),
            filename: receipt.filename.clone(),
            fingerprint: receipt.fingerprint.clone(),
        });
        Ok(context)
    }
}

impl Receipt {
    fn open(
        state: &Path,
        operation: WorkspaceOperation<'_>,
        intent: &impl Serialize,
    ) -> Result<Self, ToolError> {
        let data = serde_json::to_vec(&(operation.session_id, operation.tool, intent))
            .map_err(|error| invalid(error.to_string()))?;
        let fingerprint = Sha256::digest(data)
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect();
        let directory = Directory::create(&state.join("receipts")).map_err(storage)?;
        let lock = directory
            .try_lock(&format!("{}.lock", operation.id))
            .map_err(|error| {
                invalid(format!(
                    "could not acquire the workspace operation: {error}"
                ))
            })?;
        Ok(Self {
            directory: Arc::new(directory),
            filename: format!("{}.json", operation.id),
            fingerprint,
            _lock: lock,
        })
    }

    fn read(&self) -> Result<Option<Record>, ToolError> {
        read_record(&self.directory, &self.filename, &self.fingerprint)
    }

    fn record(&self, plan: Plan) -> Result<Record, ToolError> {
        let record = Record {
            fingerprint: self.fingerprint.clone(),
            plan,
            phase: Phase::Planned,
        };
        write_record(&self.directory, &self.filename, &record)?;
        Ok(record)
    }

    fn completed(
        &self,
        record: &Record,
        inspector: &dyn ProcessInspector,
    ) -> Result<Option<ToolResult>, ToolError> {
        match &record.phase {
            Phase::Planned => Ok(None),
            Phase::Complete(result) => Ok(Some((**result).clone())),
            Phase::Bound(process) => {
                Err(uncertain(interruption(&self.filename, process, inspector)))
            }
        }
    }

    fn confirm(
        &self,
        mut record: Record,
        result: Result<ToolResult, ToolError>,
    ) -> Result<ToolResult, ToolError> {
        let observed = self
            .read()?
            .ok_or_else(|| uncertain("workspace receipt disappeared"))?;
        let result = match result {
            Ok(result) if result.structured_content["outcome_unknown"] != true => result,
            Ok(result) => return Ok(result),
            Err(error) if matches!(observed.phase, Phase::Planned) => return Err(error),
            Err(error) => return Err(uncertain(error.to_string())),
        };
        record.phase = Phase::Complete(Box::new(result.clone()));
        write_record(&self.directory, &self.filename, &record).map_err(|error| {
            uncertain(format!("could not save the observed Git result: {error}"))
        })?;
        Ok(result)
    }
}

fn interruption(
    filename: &str,
    process: &ProcessIdentity,
    inspector: &dyn ProcessInspector,
) -> String {
    let state = match inspector.liveness(process) {
        Liveness::Running => "running",
        Liveness::Exited => "exited",
        Liveness::Reused => "PID reused by another process",
        Liveness::Rebooted => "boot changed",
        Liveness::Unknown(_) => "unknown",
    };
    format!(
        "Workspace operation {filename} was interrupted. Recorded process {} ({state}). Inspect the checkout and journal.",
        process.pid
    )
}

// Check for a loose ref lock in a normal checkout without running Git,
// opening the lock, or following a gitfile to another directory.
fn branch_lock(cwd: &Path, branch: &str) -> Option<String> {
    if branch.chars().any(char::is_control)
        || branch
            .split('/')
            .any(|part| matches!(part, "" | "." | ".."))
    {
        return None;
    }
    let path = format!("refs/heads/{branch}.lock");
    for parent in cwd.ancestors() {
        let git = parent.join(".git");
        match git.symlink_metadata() {
            Ok(meta) if meta.is_dir() => {
                return git
                    .join(&path)
                    .symlink_metadata()
                    .ok()?
                    .is_file()
                    .then_some(path);
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            _ => return None,
        }
    }
    None
}

struct WorkspaceProcess {
    integrating: bool,
    journal: JournalHandle,
    tool: Option<(RunLease, ToolInvocationId)>,
    parent: SessionId,
    child: Option<AgentId>,
    directory: Arc<Directory>,
    filename: String,
    fingerprint: String,
}

impl ProcessObserver for WorkspaceProcess {
    fn spawned(&self, process: ProcessIdentity) -> ObserverFuture<'_> {
        Box::pin(async move {
            let mut record = read_record(&self.directory, &self.filename, &self.fingerprint)?
                .filter(|receipt| matches!(receipt.phase, Phase::Planned))
                .ok_or_else(|| uncertain("workspace operation no longer has an unbound plan"))?;
            record.phase = Phase::Bound(process.clone());
            write_record(&self.directory, &self.filename, &record)?;
            let (parent, child, tool) = (self.parent, self.child, self.tool);
            self.journal
                .call(move |store| {
                    if let Some(child) = child {
                        settled_child(store, parent, child)?;
                    }
                    if let Some((lease, id)) = tool {
                        let run = store.get_run(lease.run_id)?;
                        if !store.agent_turn_permitted(parent, run.branch_id)? {
                            return Err(StoreError::Busy(
                                "agent assignment was paused before the Git operation started"
                                    .into(),
                            ));
                        }
                        let binding = store.execute_with_disposition(
                            &CommandRequest::new(Command::BindToolProcess { lease, id, process }),
                            now_ms(),
                        )?;
                        if binding.disposition != CommandDisposition::Applied {
                            return Err(StoreError::Conflict(
                                "workspace process binding was not applied".into(),
                            ));
                        }
                    }
                    Ok(())
                })
                .await
                .map_err(|error| uncertain(error.to_string()))?;
            // Both records must name the same process before the gate
            // opens. A crash here leaves no ambiguity about its identity.
            if self.integrating {
                quip_types::fault_point!("workspace.integrate.after_bind");
            }
            Ok(())
        })
    }
}

fn settled_child(
    store: &quip_store::Store,
    parent: SessionId,
    child: AgentId,
) -> quip_store::Result<quip_types::AgentRecord> {
    let agent = store.get_agent(child)?;
    if agent.parent_id != parent || !agent.state.is_terminal() {
        return Err(StoreError::Invalid(
            "integration requires a settled direct child".into(),
        ));
    }
    if store
        .active_run(child)?
        .is_some_and(|run| !run.state.is_terminal())
        || store.session_has_unknown_tool_effects(child)?
    {
        return Err(StoreError::Busy(
            "settle or reconcile the child's run before changing its checkout".into(),
        ));
    }
    Ok(agent)
}

fn read_record(
    directory: &Directory,
    name: &str,
    fingerprint: &str,
) -> Result<Option<Record>, ToolError> {
    let Some(bytes) = directory.read(name, RECORD_LIMIT).map_err(storage)? else {
        return Ok(None);
    };
    let record: Record =
        serde_json::from_slice(&bytes).map_err(|error| uncertain(error.to_string()))?;
    if record.fingerprint != fingerprint {
        return Err(invalid(
            "workspace operation ID was already used with different arguments",
        ));
    }
    Ok(Some(record))
}

fn write_record(directory: &Directory, name: &str, record: &Record) -> Result<(), ToolError> {
    let bytes = serde_json::to_vec(record).map_err(|error| uncertain(error.to_string()))?;
    if bytes.len() > RECORD_LIMIT {
        return Err(uncertain("workspace receipt exceeds its size limit"));
    }
    directory.write(name, &bytes, || Ok(())).map_err(storage)
}

fn workspace(worktree: GitWorktree) -> Result<AgentWorkspace, ToolError> {
    let directory = worktree
        .directory
        .into_os_string()
        .into_string()
        .map_err(|_| invalid("managed child checkout path must be UTF-8"))?;
    Ok(AgentWorkspace::Worktree {
        directory,
        branch: worktree.branch,
        base_commit: worktree.base_commit,
    })
}

fn store_error(error: StoreError) -> ToolError {
    match error {
        StoreError::Invalid(_)
        | StoreError::NotFound { .. }
        | StoreError::Busy(_)
        | StoreError::Conflict(_) => invalid(error.to_string()),
        _ => uncertain(error.to_string()),
    }
}

fn storage(error: crate::settings::SettingsError) -> ToolError {
    uncertain(format!("workspace operation storage: {error}"))
}

fn invalid(message: impl Into<String>) -> ToolError {
    ToolError::Invalid(message.into())
}

fn uncertain(message: impl Into<String>) -> ToolError {
    ToolError::Uncertain(message.into())
}

#[cfg(test)]
mod tests {
    use super::*;
    use quip_agent::bridge::StoredArtifacts;
    use quip_store::BlobStore;
    use quip_tools::native::ToolLimits;

    #[test]
    fn process_bound_receipt_survives_reopen_and_refuses_changed_intent() {
        let root = tempfile::tempdir().unwrap();
        let state = Directory::create(&root.path().join("state")).unwrap();
        let context = ToolContext {
            cwd: root.path().into(),
            shell: "/bin/sh".into(),
            exec_helper: "/bin/false".into(),
            environment: Vec::new(),
            limits: ToolLimits::default(),
            artifacts: Arc::new(StoredArtifacts(Arc::new(
                BlobStore::open(state.path().join("blobs")).unwrap(),
            ))),
            process_observer: Arc::new(crate::execution::UnboundProcess),
            jobs: None,
        };
        let operation = WorkspaceOperation {
            session_id: SessionId::new(),
            id: CommandId::new(),
            tool: None,
            context: &context,
        };
        let receipt = Receipt::open(root.path(), operation, &"create one checkout").unwrap();
        let mut record = receipt
            .record(Plan::Create(GitWorktree {
                directory: root.path().join("child"),
                branch: "quip/fixture".into(),
                base_commit: "a".repeat(40),
            }))
            .unwrap();
        let inspector = quip_tools::process::SystemInspector::default();
        assert!(receipt.completed(&record, &inspector).unwrap().is_none());
        record.phase = Phase::Bound(ProcessIdentity {
            pid: std::process::id(),
            start_identity: "fixture".into(),
            boot_identity: "fixture".into(),
            process_group: None,
        });
        write_record(&receipt.directory, &receipt.filename, &record).unwrap();
        drop(receipt);

        let receipt = Receipt::open(root.path(), operation, &"different arguments").unwrap();
        assert!(matches!(receipt.read(), Err(ToolError::Invalid(_))));
        // A concurrently spawned child can retain this descriptor until exec.
        let inherited = receipt._lock.file().try_clone().unwrap();
        assert!(Receipt::open(root.path(), operation, &"create one checkout").is_err());
        drop(receipt);
        let receipt = Receipt::open(root.path(), operation, &"create one checkout").unwrap();
        drop(inherited);
        assert!(Receipt::open(root.path(), operation, &"create one checkout").is_err());
        let reopened = receipt.read().unwrap().unwrap();
        assert!(matches!(
            receipt.completed(&reopened, &inspector),
            Err(ToolError::Uncertain(reason)) if reason.contains("(boot changed)")
        ));
        assert!(!root.path().join("child").exists());
    }
}
