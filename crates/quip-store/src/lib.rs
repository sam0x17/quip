//! Durable session journal and projections for Quip.
//!
//! One synchronous connection is owned by one runtime worker. Domain changes,
//! audit events, and successful command receipts share a SQLite transaction.
//! Callers publish wake notifications only after `execute` returns successfully.

mod activity;
mod agents;
mod archive;
mod blobs;
mod branch_summary;
mod card_counts;
mod chat_models;
mod chat_tools;
mod commands;
mod compact;
mod consistency;
mod context_pages;
mod edit_recovery;
mod environment_binding;
mod ephemeral;
mod error;
mod first_turn;
mod foreign_import;
mod goals;
mod input_queue;
mod latest_session;
mod legacy_import;
mod migration;
mod model_retry;
mod schema;
mod session_stats;
mod session_tree;
mod supersede;
mod tool_patch;
mod tool_summaries;
mod transfer;
mod txn;
mod user_shell;

pub use agents::delivery::MailLimits;
pub use agents::secret_use::{SecretFacts, SecretInvocation, SecretParticipant, SecretScope};
pub use agents::turns::{AgentClaim, AgentSetupFailure, AgentTurnClaim};
pub use agents::{
    AgentActor, AgentExecution, AgentListEntry, AgentPolicy, BindingProblem, ChildFollowUp,
    ChildModelSelection, ContextGrantTable, FinalReply, InboxQuery, JobAdmission, JobEnding,
    JobLimits, MailView, NewJob, RunFence, external_mail_id, external_reply_node_id,
};
pub use blobs::{BlobReader, BlobStore, MAX_BLOB_RANGE_BYTES};
pub use branch_summary::BranchSummaryPlan;
pub use compact::{ManualCompactionFence, checkpoint_payload};
pub use consistency::ConsistencyReport;
pub use context_pages::{ContextCursor, ContextPages, ContextRead, ContextReader, ContextRequest};
pub use environment_binding::{
    AgentWorktree, DirectoryRewrite, DirectoryUse, EnvironmentReferences, read_environment_holders,
    read_environment_references, read_environment_roots, sessions_under, worktrees_under,
};
pub use error::{Result, StoreError};
pub use foreign_import::{
    ForeignCheckpoint, ForeignEntryRole, ForeignImportDetails, ForeignImportMetadata,
    ForeignImportOutcome, ForeignImportRequest, ForeignImportRevision, ForeignSourceIdentity,
    MAX_FOREIGN_NODES, MAX_FOREIGN_PAYLOAD_BYTES, MAX_FOREIGN_SOURCE_BYTES,
    MAX_FOREIGN_TITLE_BYTES, PreparedForeignImport, PreparedForeignNode, check_foreign_descriptors,
    check_foreign_entries,
};
pub use goals::{
    GOAL_EVENT_MEDIA_TYPE, GOAL_STATE_MEDIA_TYPE, GoalOperationExecution, GoalTransaction,
};
pub use input_queue::{InputAdvance, InputBoundary, TOOL_DIALOGUE_CONTINUE, ToolDialogue};
pub use legacy_import::{
    LegacyImportBranch, LegacyImportEntryMapping, LegacyImportOutcome, LegacyImportRequest,
    LegacyImportRevision, PreparedImport, PreparedImportEntry,
};
pub use quip_types::AgentTurnTrigger;
pub use schema::{SCHEMA_VERSION, preflight as preflight_journal};
pub use session_stats::SessionStatsScan;
pub use supersede::{SUPERSEDED_CALL, SUPERSEDED_REASON};
pub use tool_patch::{PatchSource, ToolPatchRecord, ToolPatchText};
pub use transfer::{
    HtmlHeader, IMPORTED_SYSTEM_PROMPT, InspectedSessionExport, MAX_EXPORT_BLOBS,
    MAX_EXPORT_BRANCHES, MAX_EXPORT_NODES, SessionExportSummary, SessionImportRequest,
    inspect_session_export, is_session_export_header, without_system_prompt,
};

use quip_types::*;
use rusqlite::{Connection, OptionalExtension, Params, TransactionBehavior, params};
use serde::{Serialize, de::DeserializeOwned};
use sha2::{Digest, Sha256};
use std::{
    fs,
    path::{Path, PathBuf},
};

/// Larger content needs references to bytes stored in [`BlobStore`].
pub const MAX_RECORD_BYTES: usize = 1024 * 1024;
// An assistant message may use half a record, so one seal always can.
const _: () = assert!(MAX_SEAL_PAYLOAD_BYTES <= MAX_RECORD_BYTES / 2);
// Clients bound the pages they keep with the same value.
pub use quip_types::MAX_PAGE_BYTES;

type ExitCheck = dyn Fn(&ProcessIdentity) -> bool + Send + Sync;

pub struct Store {
    queue_blobs: Option<std::sync::Arc<BlobStore>>,
    process_exited: Option<Box<ExitCheck>>,
    connection: Connection,
    path: Option<PathBuf>,
    limits: MailLimits,
    card_counts: card_counts::Cache,
}

/// Whether this transaction applied a command or returned its historical receipt.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CommandDisposition {
    Applied,
    Replayed,
}

#[derive(Clone, Debug, PartialEq)]
pub struct CommandExecution {
    pub outcome: CommandOutcome,
    pub disposition: CommandDisposition,
}

/// Setup and guards run only for a fresh command, inside its event range.
#[derive(Clone, Copy)]
enum CommandIntent<'a> {
    Ordinary(&'a CommandRequest),
    SavedInput(&'a CommandRequest),
    HeldTurn(&'a CommandRequest, GoalTarget),
    FirstTurn(&'a FirstTurnRequest),
}

impl<'a> CommandIntent<'a> {
    fn request(self) -> &'a CommandRequest {
        match self {
            Self::Ordinary(request) | Self::SavedInput(request) | Self::HeldTurn(request, _) => {
                request
            }
            Self::FirstTurn(first) => &first.turn,
        }
    }
}

impl Store {
    /// Bind this journal to its own content store. Private chats use their
    /// in-memory store and never open the persistent blob directory.
    pub fn set_queue_blobs(&mut self, blobs: std::sync::Arc<BlobStore>) {
        self.queue_blobs = Some(blobs);
    }

    /// Install the daemon's read-only process identity check. A stopped
    /// tool with a recorded process cannot be retired automatically without
    /// positive evidence that the recorded process has exited.
    pub fn set_process_exit_check(
        &mut self,
        check: impl Fn(&ProcessIdentity) -> bool + Send + Sync + 'static,
    ) {
        self.process_exited = Some(Box::new(check));
    }

    fn from_connection(connection: Connection, path: Option<PathBuf>) -> Self {
        Self {
            connection,
            path,
            limits: MailLimits::default(),
            queue_blobs: None,
            process_exited: None,
            card_counts: Default::default(),
        }
    }

    pub fn open(path: impl AsRef<Path>) -> Result<Self> {
        let path = path.as_ref();
        let existing = match fs::symlink_metadata(path) {
            Ok(metadata) => Some(metadata),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
            Err(error) => return Err(error.into()),
        };
        if let Some(metadata) = &existing {
            if !metadata.is_file() || metadata.file_type().is_symlink() {
                return Err(StoreError::Invalid(
                    "database must be a regular file".into(),
                ));
            }
            #[cfg(unix)]
            {
                use std::os::unix::fs::MetadataExt;
                if metadata.uid() != rustix::process::geteuid().as_raw() {
                    return Err(StoreError::Invalid(
                        "database belongs to another user".into(),
                    ));
                }
            }
            if metadata.len() != 0 {
                schema::preflight(path)?;
            }
        }
        if existing.is_none() {
            if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
                let mut builder = fs::DirBuilder::new();
                builder.recursive(true);
                #[cfg(unix)]
                {
                    use std::os::unix::fs::DirBuilderExt;
                    builder.mode(0o700);
                }
                builder.create(parent)?;
            }
            let mut options = fs::OpenOptions::new();
            options.write(true).create_new(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt;
                options.mode(0o600);
            }
            options.open(path)?;
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(path, fs::Permissions::from_mode(0o600))?;
        }
        let path = std::path::absolute(path)?;
        let mut connection = Connection::open(&path)?;
        schema::initialize(&mut connection, Some(&path))?;
        if let Some(extra) = quip_types::fault::param("journal.max_page_count", Some(&path)) {
            let pages: i64 = connection.pragma_query_value(None, "page_count", |row| row.get(0))?;
            let cap = pages
                .checked_add_unsigned(extra)
                .ok_or_else(|| StoreError::Invalid("test page limit overflow".into()))?;
            let actual: i64 =
                connection
                    .pragma_update_and_check(None, "max_page_count", cap, |row| row.get(0))?;
            if actual != cap {
                return Err(StoreError::Invalid("could not set test page limit".into()));
            }
        }
        Ok(Self::from_connection(connection, Some(path)))
    }

    pub fn in_memory() -> Result<Self> {
        let mut connection = Connection::open_in_memory()?;
        // Temporary b-trees (including sorts) must stay in this process too.
        connection.pragma_update(None, "temp_store", "MEMORY")?;
        schema::initialize(&mut connection, None)?;
        Ok(Self::from_connection(connection, None))
    }

    /// Read an existing success before admission checks. This is historical
    /// acknowledgement only; execution still decides disposition transactionally.
    pub fn replay_command(&self, request: &CommandRequest) -> Result<Option<CommandOutcome>> {
        command_receipt(&self.connection, request.id, &request_hash(request)?)?
            .map(|outcome| {
                input_queue::bodies::restore_outcome(outcome, self.queue_blobs.as_deref())
            })
            .transpose()
    }

    /// Replayed success receipts precede CAS/lease validation. A receipt is an
    /// acknowledgement of past work, not fresh authority to launch a process.
    pub fn execute(
        &mut self,
        request: &CommandRequest,
        now: TimestampMs,
    ) -> Result<CommandOutcome> {
        Ok(self.execute_with_disposition(request, now)?.outcome)
    }

    /// Select the disposition under the same write transaction as receipt lookup
    /// and command application. Only a freshly applied start may authorize tool
    /// dispatch; a replayed start can describe a tool that has already settled.
    pub fn execute_with_disposition(
        &mut self,
        request: &CommandRequest,
        now: TimestampMs,
    ) -> Result<CommandExecution> {
        self.execute_guarded(CommandIntent::Ordinary(request), now)
    }

    /// Queue an input sent to a saved chat through an executor using its
    /// normal settings. A parent answering mail for a busy directory may
    /// defer Enter to a separate turn. Journal-only callers cannot do so.
    pub fn queue_saved_input(
        &mut self,
        request: &CommandRequest,
        now: TimestampMs,
    ) -> Result<CommandOutcome> {
        if !matches!(request.command, Command::QueueInput { .. }) {
            return Err(StoreError::Invalid("expected an active turn input".into()));
        }
        Ok(self
            .execute_guarded(CommandIntent::SavedInput(request), now)?
            .outcome)
    }

    /// A steering refusal is only valid while the same goal is still
    /// on hold. A replay needs no new permission to read its receipt.
    pub fn start_held_turn(
        &mut self,
        request: &CommandRequest,
        now: TimestampMs,
        target: GoalTarget,
    ) -> Result<CommandExecution> {
        self.execute_guarded(CommandIntent::HeldTurn(request, target), now)
    }

    fn execute_guarded(
        &mut self,
        intent: CommandIntent<'_>,
        now: TimestampMs,
    ) -> Result<CommandExecution> {
        let request = intent.request();
        let (hash, kind) = match intent {
            CommandIntent::FirstTurn(first) => (first_turn::request_hash(first)?, "first_turn"),
            _ => (request_hash(request)?, request.command.name()),
        };
        let tx = self
            .connection
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let execution = execute_command(
            &tx,
            self.path.as_deref(),
            intent,
            &hash,
            now,
            self.process_exited.as_deref(),
            self.queue_blobs.as_deref(),
        )?;
        // Distinguish the new chat turn's queue from the active goal's.
        // A stale request or replay needs no backup.
        if execution.disposition == CommandDisposition::Applied
            && let Command::BeginTurn { session_id, .. } = request.command
            && goals::has_active_goal(&tx, session_id)?
        {
            schema::activate_goal_inputs(&tx, self.path.as_deref())?;
        }
        crate::txn::commit(tx, kind, self.path.as_deref())?;
        Ok(execution)
    }

    pub fn get_session(&self, id: SessionId) -> Result<Session> {
        session(&self.connection, id)
    }

    /// Check whether a saved chat has any messages without loading previews
    /// or walking the remainder of a long history.
    pub fn has_saved_message(&self, id: SessionId) -> Result<bool> {
        Ok(self
            .connection
            .prepare_cached(
                "SELECT EXISTS(SELECT 1 FROM nodes WHERE session_id = ?1
                 AND json_extract(record, '$.payload.type') = 'message')",
            )?
            .query_row([id.to_string()], |row| row.get(0))?)
    }

    /// Summarize a session without walking each branch or reloading any blobs.
    pub fn session_card(&self, id: SessionId) -> Result<SessionCard> {
        let snapshot = self.connection.unchecked_transaction()?;
        self.session_summary(&snapshot, id, None)
    }

    /// Read a saved chat's summary, goal record and mail in one snapshot.
    /// The runtime renders the goal from its blob after releasing the snapshot.
    /// Never hold a transaction across two cards, even in the same page.
    pub fn picker_card(
        &self,
        id: SessionId,
        view: MailView,
        now: TimestampMs,
    ) -> Result<(SessionCard, Option<GoalRecord>)> {
        let snapshot = self.connection.unchecked_transaction()?;
        let presence = activity::picker_presence(&snapshot, id)?;
        let mut card = self.session_summary(&snapshot, id, presence.as_ref())?;
        let goal = if presence.as_ref().is_some_and(|p| !p.goal) {
            None
        } else {
            match self.active_goal(id)? {
                Some(record) => Some(record),
                None => self.latest_historical_goal(id)?,
            }
        };
        if presence.is_none_or(|p| p.mail) {
            card.mail = self.mail_badges_in_snapshot(&snapshot, id, view, now, true)?;
        }
        Ok((card, goal))
    }

    fn session_summary(
        &self,
        snapshot: &rusqlite::Transaction<'_>,
        id: SessionId,
        presence: Option<&activity::PickerPresence>,
    ) -> Result<SessionCard> {
        let active_run = self.active_run(id)?;
        let (message_count, saved_shell) = self.card_counts.read(snapshot, id)?;
        let (running_shell, background) = match presence {
            Some(p) => (p.running_shell, p.background),
            None => (
                user_shell::running_in_session(snapshot, id)?,
                activity::background(snapshot, id)?,
            ),
        };
        let shell = if running_shell {
            Some(SessionShellActivity::Running)
        } else {
            saved_shell.then_some(SessionShellActivity::Finished)
        };
        let record = snapshot
            .prepare_cached(
                "SELECT record FROM nodes
                 WHERE session_id = ?1 AND json_extract(record, '$.payload.type') = 'message'
                   AND json_extract(record, '$.payload.data.role') = 'user'
                 ORDER BY ordinal LIMIT 1",
            )?
            .query_row([id.to_string()], |row| row.get::<_, String>(0))
            .optional()?;
        let mut first_prompt = None;
        if let Some(record) = record {
            let node: ConversationNode = serde_json::from_str(&record)?;
            if let NodePayload::Message(message) = node.payload {
                let preview: String = message
                    .content
                    .iter()
                    .filter_map(|block| match block {
                        ContentBlock::Text { text, .. } => Some(text.as_str()),
                        ContentBlock::TextBlob { preview, .. } => Some(preview.as_str()),
                        _ => None,
                    })
                    .flat_map(|text| text.chars().chain(std::iter::once(' ')))
                    .take(512)
                    .collect();
                let preview = preview.trim();
                if !preview.is_empty() {
                    first_prompt = Some(preview.to_owned());
                }
            }
        }
        Ok(SessionCard {
            active_run,
            first_prompt,
            message_count,
            shell,
            background,
            goal: None,
            agent: if presence.is_none_or(|p| p.agent) {
                self.agent_card(id)?
            } else {
                None
            },
            mail: None,
        })
    }
    /// An old chat has a reply before Quip first recorded its handoff
    /// rollout. Use the append order, independent of the working context,
    /// clock, or whether a newer turn has retired the visible notice.
    pub fn predates_chat_memory(&self, id: SessionId) -> Result<bool> {
        let first = self
            .connection
            .query_row(
                "SELECT json_extract(record, '$.payload.type') = 'message'
             FROM nodes WHERE session_id = ?1 AND (
                (json_extract(record, '$.payload.type') = 'message'
                 AND json_extract(record, '$.payload.data.role') = 'assistant')
                OR (json_extract(record, '$.payload.type') = 'system_patch'
                    AND EXISTS (SELECT 1 FROM json_each(record, '$.payload.data.sections')
                                WHERE json_extract(value, '$[0]') = ?2)))
             ORDER BY ordinal LIMIT 1",
                params![id.to_string(), HANDOFF_UPDATE_RECEIPT],
                |row| row.get::<_, bool>(0),
            )
            .optional()?;
        Ok(first.unwrap_or_default())
    }

    pub fn get_branch(&self, id: BranchId) -> Result<Branch> {
        branch(&self.connection, id)
    }
    pub fn get_run(&self, id: RunId) -> Result<Run> {
        run(&self.connection, id)
    }
    /// Returns the session's unique nonterminal run, including a paused,
    /// blocked, or interrupted run. UUID order carries no lifecycle meaning.
    pub fn active_run(&self, session_id: SessionId) -> Result<Option<Run>> {
        session(&self.connection, session_id)?;
        commands::live_run(&self.connection, session_id)
    }

    pub fn session_has_unknown_tool_effects(&self, session_id: SessionId) -> Result<bool> {
        session(&self.connection, session_id)?;
        commands::session_has_unknown(&self.connection, session_id)
    }

    /// Whether a run still has a prepared, started or uncertain tool.
    /// Check the entire run without loading its arguments or results.
    pub fn run_has_unsettled_tools(&self, run_id: RunId) -> Result<bool> {
        commands::has_unsettled(&self.connection, run_id)
    }

    /// A small progress preview. Seek the unsettled states in the run index
    /// without reading arguments, outcomes or the run's settled calls.
    pub fn unsettled_tool_names(
        &self,
        run_id: RunId,
        limit: u32,
    ) -> Result<Vec<(String, ToolState)>> {
        query_limit(limit)?;
        records(
            &self.connection,
            "SELECT json_array(json_extract(record, '$.name'), state)
               FROM tools INDEXED BY tools_run_state
              WHERE run_id = ?1 AND state IN ('prepared', 'started', 'outcome_unknown')
              ORDER BY state, rowid LIMIT ?2",
            params![run_id.to_string(), limit],
        )
    }

    pub fn get_tool(&self, id: ToolInvocationId) -> Result<ToolInvocation> {
        tool(&self.connection, id)
    }

    /// A workspace operation interrupted after process binding. Only read the
    /// identity needed for the diagnostic, even on a run with large tool results.
    pub fn unresolved_workspace_process(
        &self,
        run_id: RunId,
    ) -> Result<Option<(ToolInvocationId, ProcessIdentity)>> {
        Ok(records(
            &self.connection,
            "SELECT json_array(id, json_extract(record, '$.process'))
               FROM tools WHERE run_id = ?1 AND state = 'outcome_unknown'
                AND json_extract(record, '$.name') IN ('agent_spawn', 'git_worktree', 'git_integrate')
                AND json_type(record, '$.process') = 'object'
              ORDER BY id LIMIT 1",
            [run_id.to_string()],
        )?.pop())
    }

    pub fn list_sessions(&self, limit: u32) -> Result<Vec<Session>> {
        self.list_sessions_page(None, limit)
    }

    /// Lists unarchived sessions by descending `(updated_at, id)`, continuing
    /// strictly below an optional cursor. The cursor describes a position; its
    /// session need not still exist, be unarchived, or have the same timestamp.
    ///
    /// Continue from the last returned session even when a byte boundary makes
    /// the page shorter than `limit`. An empty page ends the traversal.
    /// Pages are not a snapshot: new sessions and updates can move rows across
    /// the cursor. Clients building a current inventory should deduplicate IDs
    /// and rescan from the beginning after intervening changes.
    pub fn list_sessions_page(
        &self,
        before: Option<SessionCursor>,
        limit: u32,
    ) -> Result<Vec<Session>> {
        query_limit(limit)?;
        match before {
            Some(cursor) => page_records(
                &self.connection,
                "SELECT record FROM sessions INDEXED BY sessions_recent WHERE archived = 0 AND (updated_at, id) < (?1, ?2) ORDER BY updated_at DESC, id DESC LIMIT ?3",
                params![
                    sql_integer(cursor.updated_at)?,
                    cursor.id.to_string(),
                    limit
                ],
            ),
            None => page_records(
                &self.connection,
                "SELECT record FROM sessions INDEXED BY sessions_recent WHERE archived = 0 ORDER BY updated_at DESC, id DESC LIMIT ?1",
                [limit],
            ),
        }
    }

    /// The chat `reference` names, as a command line names a chat by its
    /// ID: the chat whose ID it is, deleted or not, and otherwise the most
    /// recently updated chat that is not deleted and whose ID starts with
    /// it, a root chat before a sub-agent's, then a chat stored in `cwd`
    /// before any other. Case does not matter. A reference that cannot be
    /// the start of an ID, such as an empty one or one with a character no
    /// ID has, names none.
    ///
    /// Sub-agent chats come last because a root and the chats it spawns
    /// within about a minute share the start of their IDs, so the start of
    /// the user's own chat would otherwise name a newer sub-agent chat.
    pub fn resolve_session(&self, reference: &str, cwd: &str) -> Result<Option<Session>> {
        const ID_LENGTH: usize = 36;
        let reference = reference.to_ascii_lowercase();
        if reference.is_empty()
            || reference.len() > ID_LENGTH
            || !reference
                .bytes()
                .all(|byte| byte.is_ascii_hexdigit() || byte == b'-')
        {
            return Ok(None);
        }
        let exact = self
            .connection
            .query_row(
                "SELECT record FROM sessions WHERE id = ?1",
                [&reference],
                |row| row.get::<_, String>(0),
            )
            .optional()?;
        // The pattern holds only hex digits and hyphens, so `*` is its one
        // wildcard and the primary key's index serves the prefix.
        let record = match exact {
            Some(record) => Some(record),
            None => self
                .connection
                .query_row(
                    "SELECT record FROM sessions
                     WHERE id GLOB ?1 AND archived = 0
                     ORDER BY parent_id IS NULL DESC,
                              json_extract(record, '$.cwd') = ?2 DESC,
                              updated_at DESC, id DESC
                     LIMIT 1",
                    params![format!("{reference}*"), cwd],
                    |row| row.get::<_, String>(0),
                )
                .optional()?,
        };
        record
            .map(|record| {
                check_record(&record)?;
                Ok(serde_json::from_str(&record)?)
            })
            .transpose()
    }

    /// Lists all run states in ascending UUID order, optionally within a session.
    /// The cursor is exclusive; UUID order does not guarantee chronological order.
    /// Pages are not a snapshot: concurrent inserts below the cursor may be omitted.
    pub fn list_runs(
        &self,
        session_id: Option<SessionId>,
        after: Option<RunId>,
        limit: u32,
    ) -> Result<Vec<Run>> {
        query_limit(limit)?;
        let after = after.map(|id| id.to_string()).unwrap_or_default();
        if let Some(session_id) = session_id {
            session(&self.connection, session_id)?;
            page_records(
                &self.connection,
                "SELECT record FROM runs INDEXED BY runs_session_id WHERE session_id = ?1 AND id > ?2 ORDER BY id LIMIT ?3",
                params![session_id.to_string(), after, limit],
            )
        } else {
            page_records(
                &self.connection,
                "SELECT record FROM runs WHERE id > ?1 ORDER BY id LIMIT ?2",
                params![after, limit],
            )
        }
    }

    /// Lists only running or waiting runs in ascending UUID order. The cursor is
    /// exclusive, and a page may end at the shared byte limit before `limit`.
    /// This is not a snapshot: lifecycle callers must close admission before
    /// using several pages to account for all executing work.
    pub fn list_executing_runs(&self, after: Option<RunId>, limit: u32) -> Result<Vec<Run>> {
        query_limit(limit)?;
        page_records(
            &self.connection,
            "SELECT record FROM runs INDEXED BY runs_executing_id WHERE state IN ('running','waiting') AND id > ?1 ORDER BY id LIMIT ?2",
            params![after.map(|id| id.to_string()).unwrap_or_default(), limit],
        )
    }

    /// Lists every tool state for a run in ascending UUID order.
    /// The cursor is exclusive; UUID order does not guarantee chronological order.
    /// Pages are not a snapshot: concurrent inserts below the cursor may be omitted.
    pub fn list_run_tools(
        &self,
        run_id: RunId,
        after: Option<ToolInvocationId>,
        limit: u32,
    ) -> Result<Vec<ToolInvocation>> {
        list_run_tools(&self.connection, run_id, after, limit)
    }

    /// A cursor is exclusive and must be on this branch's current immutable path.
    /// Point lookups keep payloads out of a recursive SQL sort. At most one record
    /// beyond the page's byte boundary is inspected, without deserializing it.
    pub fn read_branch(
        &self,
        id: BranchId,
        before: Option<NodeId>,
        limit: u32,
    ) -> Result<Vec<ConversationNode>> {
        query_limit(limit)?;
        let branch = branch(&self.connection, id)?;
        let start = if let Some(before) = before {
            if !is_ancestor(&self.connection, branch.session_id, branch.head, before)? {
                return Err(StoreError::Invalid(
                    "node cursor is not on the requested branch".into(),
                ));
            }
            node(&self.connection, before)?.parent
        } else {
            branch.head
        };
        read_history_page(&self.connection, branch.session_id, start, None, limit)
    }

    /// The nodes after `after` on this branch's current path, newest first,
    /// bounded as [`Store::read_branch`] pages are. When they fit, the last
    /// one is the child of `after`; when they do not, the page is the
    /// branch's newest, as `read_branch` reads it without a cursor. `after`
    /// at the head reads nothing. A node that is not on the current path,
    /// such as one of an abandoned fork or of another chat, is a conflict.
    /// The walk stops at `after`, so a page costs what it holds; only a page
    /// that stops at its bounds first checks that `after` is on the path.
    pub fn read_branch_after(
        &self,
        id: BranchId,
        after: NodeId,
        limit: u32,
    ) -> Result<Vec<ConversationNode>> {
        query_limit(limit)?;
        let branch = branch(&self.connection, id)?;
        let page = read_history_page(
            &self.connection,
            branch.session_id,
            branch.head,
            Some(after),
            limit,
        )?;
        let on_path = match page.last() {
            Some(oldest) if oldest.parent == Some(after) => true,
            // The walk reached the root without meeting `after`.
            Some(oldest) if oldest.parent.is_none() => false,
            None if branch.head == Some(after) => true,
            // The page stopped at its bounds before `after`.
            _ => is_ancestor(&self.connection, branch.session_id, branch.head, after)?,
        };
        if !on_path {
            return Err(StoreError::Conflict(
                "node cursor is not on the requested branch's current path".into(),
            ));
        }
        Ok(page)
    }

    /// A page of `node` and its ancestors, newest first: `node` itself, then
    /// its parent, and so on. Continue from the last node's parent. The node
    /// must belong to the session.
    pub fn read_ancestry(
        &self,
        session_id: SessionId,
        node: NodeId,
        limit: u32,
    ) -> Result<Vec<ConversationNode>> {
        query_limit(limit)?;
        session(&self.connection, session_id)?;
        commands::own_node(&self.connection, session_id, node)?;
        read_history_page(&self.connection, session_id, Some(node), None, limit)
    }

    pub fn read_events(&self, after: EventSequence, limit: u32) -> Result<Vec<JournalEvent>> {
        query_limit(limit)?;
        let mut stmt = self.connection.prepare(
            "SELECT sequence, version, recorded_at, session_id, event FROM events WHERE sequence > ?1 ORDER BY sequence LIMIT ?2")?;
        let rows = stmt.query_map(params![sql_integer(after)?, limit], |r| {
            Ok((
                read_u64(r, 0)?,
                r.get::<_, u32>(1)?,
                read_u64(r, 2)?,
                r.get::<_, String>(3)?,
                r.get::<_, String>(4)?,
            ))
        })?;
        let mut result = Vec::new();
        let mut bytes = 0;
        for r in rows {
            let (sequence, version, recorded_at, session_id, payload) = r?;
            check_record(&payload)?;
            let size = payload.len() + 256;
            if !result.is_empty() && bytes + size > MAX_PAGE_BYTES {
                break;
            }
            bytes += size;
            result.push(JournalEvent {
                sequence,
                version,
                recorded_at,
                session_id: session_id
                    .parse()
                    .map_err(|_| StoreError::Corrupt("invalid journal session ID".into()))?,
                event: serde_json::from_str(&payload)?,
            });
        }
        Ok(result)
    }

    pub fn read_mail(
        &self,
        id: SessionId,
        after: MailSequence,
        limit: u32,
    ) -> Result<Vec<MailItem>> {
        read_mail(&self.connection, id, after, limit)
    }

    pub fn mailbox_cursor(&self, id: SessionId) -> Result<MailboxCursor> {
        mailbox(&self.connection, id)
    }
    pub fn last_event_sequence(&self) -> Result<EventSequence> {
        last_sequence(&self.connection)
    }

    /// One chat's events after `after`, oldest first, read through the
    /// `events_session` index. Pages are bounded as [`Store::read_events`]
    /// pages are; continue from the last returned sequence.
    pub fn read_session_events(
        &self,
        session_id: SessionId,
        after: EventSequence,
        limit: u32,
    ) -> Result<Vec<JournalEvent>> {
        query_limit(limit)?;
        session(&self.connection, session_id)?;
        let mut stmt = self.connection.prepare(
            "SELECT sequence, version, recorded_at, event FROM events WHERE session_id = ?1 AND sequence > ?2 ORDER BY sequence LIMIT ?3",
        )?;
        let rows = stmt.query_map(
            params![session_id.to_string(), sql_integer(after)?, limit],
            |r| {
                Ok((
                    read_u64(r, 0)?,
                    r.get::<_, u32>(1)?,
                    read_u64(r, 2)?,
                    r.get::<_, String>(3)?,
                ))
            },
        )?;
        let mut result = Vec::new();
        let mut bytes = 0;
        for r in rows {
            let (sequence, version, recorded_at, payload) = r?;
            check_record(&payload)?;
            let size = payload.len() + 256;
            if !result.is_empty() && bytes + size > MAX_PAGE_BYTES {
                break;
            }
            bytes += size;
            result.push(JournalEvent {
                sequence,
                version,
                recorded_at,
                session_id,
                event: serde_json::from_str(&payload)?,
            });
        }
        Ok(result)
    }

    /// The sequence of one chat's newest event, or 0 if it has none.
    pub fn session_head(&self, session_id: SessionId) -> Result<EventSequence> {
        session(&self.connection, session_id)?;
        Ok(self
            .connection
            .query_row(
                "SELECT sequence FROM events WHERE session_id = ?1 ORDER BY sequence DESC LIMIT 1",
                [session_id.to_string()],
                |r| read_u64(r, 0),
            )
            .optional()?
            .unwrap_or(0))
    }

    /// Every chat with events after `after`, each with the sequence of its
    /// newest event, in no particular order. A caller that remembers the
    /// [`Store::last_event_sequence`] it last read learns which chats later
    /// commits touched; numbers a rolled-back transaction used are never
    /// reported, though a later commit may use them again.
    pub fn session_heads_since(
        &self,
        after: EventSequence,
    ) -> Result<Vec<(SessionId, EventSequence)>> {
        // Without NOT INDEXED, SQLite groups by walking all of `events_session`
        // instead of reading only the rows after the cursor.
        let mut stmt = self.connection.prepare(
            "SELECT session_id, max(sequence) FROM events NOT INDEXED WHERE sequence > ?1 GROUP BY session_id",
        )?;
        let rows = stmt.query_map([sql_integer(after)?], |r| {
            Ok((r.get::<_, String>(0)?, read_u64(r, 1)?))
        })?;
        rows.map(|r| {
            let (session_id, head) = r?;
            let session_id = session_id
                .parse()
                .map_err(|_| StoreError::Corrupt("invalid journal session ID".into()))?;
            Ok((session_id, head))
        })
        .collect()
    }

    /// One chat's nodes after `after`, in the order they were appended, read
    /// through the `nodes_session` index. Every node comes after its parent.
    /// `after` is an exclusive cursor; one that is not this chat's node, as
    /// another chat's is not, is not found. Pages are bounded as
    /// [`Store::read_events`] pages are; continue from the last returned node.
    pub fn read_session_nodes(
        &self,
        session_id: SessionId,
        after: Option<NodeId>,
        limit: u32,
    ) -> Result<Vec<ConversationNode>> {
        query_limit(limit)?;
        let c = &self.connection;
        session(c, session_id)?;
        let ordinal = match after {
            None => 0,
            Some(node_id) => c
                .query_row(
                    "SELECT ordinal FROM nodes WHERE id = ?1 AND session_id = ?2",
                    params![node_id.to_string(), session_id.to_string()],
                    |row| row.get::<_, i64>(0),
                )
                .optional()?
                .ok_or_else(|| StoreError::NotFound {
                    kind: "node",
                    id: node_id.to_string(),
                })?,
        };
        page_records(
            c,
            "SELECT record FROM nodes INDEXED BY nodes_session WHERE session_id = ?1 AND ordinal > ?2 ORDER BY ordinal LIMIT ?3",
            params![session_id.to_string(), ordinal, limit],
        )
    }

    /// When each of `ids`, all nodes of one chat, was appended, in the order
    /// given, read without decoding the nodes. At most [`MAX_QUERY_ITEMS`]
    /// IDs are read at once.
    pub fn session_node_times(
        &self,
        session_id: SessionId,
        ids: &[NodeId],
    ) -> Result<Vec<TimestampMs>> {
        query_limit(u32::try_from(ids.len()).unwrap_or(u32::MAX))?;
        let c = &self.connection;
        session(c, session_id)?;
        let mut query = c.prepare(
            "SELECT json_extract(record, '$.created_at') FROM nodes WHERE id = ?1 AND session_id = ?2",
        )?;
        ids.iter()
            .map(|id| {
                let time: Option<i64> = query
                    .query_row(params![id.to_string(), session_id.to_string()], |row| {
                        row.get(0)
                    })
                    .optional()?
                    .ok_or_else(|| StoreError::NotFound {
                        kind: "node",
                        id: id.to_string(),
                    })?;
                time.and_then(|time| TimestampMs::try_from(time).ok())
                    .ok_or_else(|| StoreError::Corrupt(format!("node {id} has no creation time")))
            })
            .collect()
    }

    /// Only the current daemon directory-lock owner may invoke recovery.
    /// Prepared invocations never crossed the dispatch boundary and stay prepared.
    pub fn recover_interrupted(&mut self, now: TimestampMs) -> Result<Vec<Run>> {
        sql_integer(now)?;
        let tx = self
            .connection
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        ephemeral::recover(&tx)?;
        let runs: Vec<Run> = records(
            &tx,
            "SELECT record FROM runs WHERE state NOT IN ('completed','cancelled') ORDER BY id",
            [],
        )?;
        let mut changed = Vec::new();
        for mut run in runs {
            edit_recovery::recover(&tx, &run, now)?;
            if agents::recovery::retire_update_answer(&tx, &mut run, now)? {
                changed.push(run);
                continue;
            }
            let active = matches!(run.state, RunState::Running | RunState::Waiting);
            let unknown = commands::mark_started_unknown(&tx, &run, now)?;
            if active || unknown {
                run.epoch = increment(run.epoch)?;
                if active {
                    let has_unknown = commands::has_unknown(&tx, run.id)?;
                    run.state = if run.pause_requested {
                        RunState::Paused
                    } else if has_unknown {
                        RunState::Blocked
                    } else {
                        RunState::Interrupted
                    };
                    run.reason = Some(
                        if run.pause_requested
                            && run.pause_reason.as_deref() == Some("user_requested_stop")
                        {
                            "user_requested_stop"
                        } else if has_unknown {
                            "tool_outcome_unknown"
                        } else if run.pause_requested {
                            "user requested pause"
                        } else {
                            "daemon_interrupted"
                        }
                        .into(),
                    );
                    // A scheduled retry is never resumed at startup (Q1).
                    model_retry::stamp(&mut run);
                }
                put_run(&tx, &run)?;
                emit(&tx, run.session_id, Event::RunChanged(run.clone()), now)?;
                changed.push(run);
            }
        }
        user_shell::recover(&tx, now)?;
        crate::txn::commit(tx, "recover.interrupted", self.path.as_deref())?;
        Ok(changed)
    }
}

/// Check one complete serialized record without allocating its encoded bytes.
/// Callers must include envelope overhead or reserve room before spilling data;
/// validating only a payload does not guarantee its eventual record fits.
pub fn validate_record_size<T: Serialize + ?Sized>(value: &T) -> Result<()> {
    validate_record_size_within(value, MAX_RECORD_BYTES)
}

/// [`validate_record_size`] against a smaller limit, for content that a
/// record wraps.
pub(crate) fn validate_record_size_within<T: Serialize + ?Sized>(
    value: &T,
    limit: usize,
) -> Result<()> {
    record_size_within(value, limit).map(|_| ())
}

fn record_size_within<T: Serialize + ?Sized>(value: &T, limit: usize) -> Result<usize> {
    #[derive(Default)]
    struct Counter {
        bytes: usize,
        limit: usize,
        exceeded: bool,
    }
    impl std::io::Write for Counter {
        fn write(&mut self, value: &[u8]) -> std::io::Result<usize> {
            let Some(bytes) = self
                .bytes
                .checked_add(value.len())
                .filter(|&n| n <= self.limit)
            else {
                self.exceeded = true;
                return Err(std::io::Error::other("record size limit exceeded"));
            };
            self.bytes = bytes;
            Ok(value.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    let mut counter = Counter {
        limit,
        ..Counter::default()
    };
    let result = serde_json::to_writer(&mut counter, value);
    if counter.exceeded {
        return Err(StoreError::Invalid(
            "journal record exceeds 1MiB; large content requires blob storage".into(),
        ));
    }
    result?;
    Ok(counter.bytes)
}

fn execute_command(
    connection: &rusqlite::Transaction<'_>,
    path: Option<&Path>,
    intent: CommandIntent<'_>,
    hash: &str,
    now: TimestampMs,
    process_exited: Option<&ExitCheck>,
    queue_blobs: Option<&BlobStore>,
) -> Result<CommandExecution> {
    let request = intent.request();
    if let Some(outcome) = command_receipt(connection, request.id, hash)? {
        return Ok(CommandExecution {
            outcome: input_queue::bodies::restore_outcome(outcome, queue_blobs)?,
            disposition: CommandDisposition::Replayed,
        });
    }
    sql_integer(now)?;
    let before = last_sequence(connection)?;
    let settings = match intent {
        CommandIntent::Ordinary(_) | CommandIntent::SavedInput(_) => None,
        CommandIntent::HeldTurn(_, target) => {
            input_queue::check_held_turn(connection, target, &request.command)?;
            None
        }
        CommandIntent::FirstTurn(first) => Some(first_turn::initialize(
            connection,
            path,
            first,
            now,
            queue_blobs,
        )?),
    };
    input_queue::bodies::validate_command(connection, &request.command, queue_blobs)?;
    let result = commands::apply_request(
        connection,
        path,
        &request.command,
        now,
        commands::RequestContext {
            stopped_checkpoint: None,
            saved_input: matches!(intent, CommandIntent::SavedInput(_)),
            process_exited,
            queue_blobs,
        },
        request.step_ms,
    )?;
    if let Some(settings) = settings {
        settings.save(connection, path, now)?;
    }
    let after = last_sequence(connection)?;
    if after < before
        || (after == before
            && !matches!(
                request.command,
                Command::NavigateTree { .. }
                    | Command::TakeQueuedInputs { .. }
                    | Command::TakePausedInputs { .. }
                    // Unchanged tool flags are returned as they are.
                    | Command::SetChatTools { .. }
                    // Success without a retry record changes nothing.
                    | Command::RecordModelRetry {
                        update: ModelRetryUpdate::Succeeded,
                        ..
                    }
            ))
    {
        return Err(StoreError::Corrupt(
            "successful command emitted no journal event".into(),
        ));
    }
    let outcome = record_command_receipt(connection, request.id, hash, before, after, result)?;
    Ok(CommandExecution {
        outcome: input_queue::bodies::restore_outcome(outcome, queue_blobs)?,
        disposition: CommandDisposition::Applied,
    })
}

fn record_command_receipt(
    c: &Connection,
    id: CommandId,
    hash: &str,
    before: EventSequence,
    after: EventSequence,
    result: CommandResult,
) -> Result<CommandOutcome> {
    let outcome = CommandOutcome {
        command_id: id,
        first_event: increment(before)?,
        last_event: after,
        result,
    };
    c.execute(
        "INSERT INTO commands(id, request_hash, outcome) VALUES (?1, ?2, ?3)",
        params![id.to_string(), hash, json(&outcome)?],
    )?;
    Ok(outcome)
}

fn command_receipt(
    c: &Connection,
    id: CommandId,
    request_hash: &str,
) -> Result<Option<CommandOutcome>> {
    let receipt: Option<(String, String)> = c
        .query_row(
            "SELECT request_hash, outcome FROM commands WHERE id = ?1",
            [id.to_string()],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()?;
    let Some((saved_hash, outcome)) = receipt else {
        return Ok(None);
    };
    if saved_hash != request_hash {
        return Err(StoreError::Conflict(
            "command ID was already used with another request".into(),
        ));
    }
    check_record(&outcome)?;
    Ok(Some(serde_json::from_str(&outcome)?))
}

fn json<T: Serialize>(value: &T) -> Result<String> {
    let json = serde_json::to_string(value)?;
    if json.len() > MAX_RECORD_BYTES {
        return Err(StoreError::Invalid(
            "journal record exceeds 1MiB; large content requires blob storage".into(),
        ));
    }
    Ok(json)
}
std::thread_local! {
    /// Bytes of stored records read on this thread (performance design 4.11).
    static RECORD_BYTES_READ: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}

/// Bytes of stored records this thread has read so far: every record a
/// query reads into Rust counts once, whether or not its page keeps it. The
/// daemon's performance trace reads it before and after each journal job.
/// It never resets and wraps at `u64::MAX`, so take differences with
/// `wrapping_sub`.
pub fn record_bytes_read() -> u64 {
    RECORD_BYTES_READ.with(std::cell::Cell::get)
}

fn check_record(value: &str) -> Result<()> {
    RECORD_BYTES_READ.with(|read| read.set(read.get().wrapping_add(value.len() as u64)));
    if value.len() > MAX_RECORD_BYTES {
        return Err(StoreError::Corrupt(
            "stored record exceeds its size limit".into(),
        ));
    }
    Ok(())
}

fn request_hash(request: &CommandRequest) -> Result<String> {
    intent_hash(&request.command)
}

fn intent_hash(intent: &impl Serialize) -> Result<String> {
    fn sort(value: serde_json::Value) -> serde_json::Value {
        match value {
            serde_json::Value::Object(map) => {
                let mut pairs: Vec<_> = map.into_iter().collect();
                pairs.sort_by(|(a, _), (b, _)| a.cmp(b));
                serde_json::Value::Object(pairs.into_iter().map(|(k, v)| (k, sort(v))).collect())
            }
            serde_json::Value::Array(items) => {
                serde_json::Value::Array(items.into_iter().map(sort).collect())
            }
            other => other,
        }
    }
    let canonical = serde_json::to_vec(&sort(serde_json::to_value(intent)?))?;
    if canonical.len() > MAX_FRAME_BYTES {
        return Err(StoreError::Invalid(
            "command exceeds the maximum frame size".into(),
        ));
    }
    let digest = Sha256::digest(canonical);
    Ok(digest.iter().map(|byte| format!("{byte:02x}")).collect())
}

fn sql_integer(value: u64) -> Result<i64> {
    i64::try_from(value)
        .map_err(|_| StoreError::Invalid("integer exceeds SQLite's signed range".into()))
}
fn increment(value: u64) -> Result<u64> {
    let next = value
        .checked_add(1)
        .ok_or_else(|| StoreError::Invalid("counter exhausted".into()))?;
    sql_integer(next)?;
    Ok(next)
}
fn query_limit(limit: u32) -> Result<()> {
    if limit > MAX_QUERY_ITEMS {
        return Err(StoreError::Invalid(format!(
            "query limit exceeds {MAX_QUERY_ITEMS}"
        )));
    }
    Ok(())
}
fn records<T: DeserializeOwned>(
    connection: &Connection,
    sql: &str,
    params: impl Params,
) -> Result<Vec<T>> {
    let mut stmt = connection.prepare(sql)?;
    let rows = stmt.query_map(params, |r| r.get::<_, String>(0))?;
    rows.map(|r| {
        let value = r?;
        check_record(&value)?;
        Ok(serde_json::from_str(&value)?)
    })
    .collect()
}
fn page_records<T: DeserializeOwned>(
    connection: &Connection,
    sql: &str,
    params: impl Params,
) -> Result<Vec<T>> {
    let mut stmt = connection.prepare_cached(sql)?;
    let rows = stmt.query_map(params, |r| r.get::<_, String>(0))?;
    let mut result = Vec::new();
    let mut bytes = 0;
    for row in rows {
        let value = row?;
        check_record(&value)?;
        if !result.is_empty() && bytes + value.len() > MAX_PAGE_BYTES {
            break;
        }
        bytes += value.len();
        result.push(serde_json::from_str(&value)?);
    }
    Ok(result)
}
fn record<T: DeserializeOwned>(
    connection: &Connection,
    sql: &str,
    id: String,
    kind: &'static str,
) -> Result<T> {
    let value: Option<String> = connection
        .prepare_cached(sql)?
        .query_row([&id], |r| r.get(0))
        .optional()?;
    let value = value.ok_or(StoreError::NotFound { kind, id })?;
    check_record(&value)?;
    Ok(serde_json::from_str(&value)?)
}
fn session(c: &Connection, id: SessionId) -> Result<Session> {
    record(
        c,
        "SELECT record FROM sessions WHERE id = ?1",
        id.to_string(),
        "session",
    )
}
fn branch(c: &Connection, id: BranchId) -> Result<Branch> {
    record(
        c,
        "SELECT record FROM branches WHERE id = ?1",
        id.to_string(),
        "branch",
    )
}
fn node(c: &Connection, id: NodeId) -> Result<ConversationNode> {
    record(
        c,
        "SELECT record FROM nodes WHERE id = ?1",
        id.to_string(),
        "node",
    )
}
fn run(c: &Connection, id: RunId) -> Result<Run> {
    record(
        c,
        "SELECT record FROM runs WHERE id = ?1",
        id.to_string(),
        "run",
    )
}
fn tool(c: &Connection, id: ToolInvocationId) -> Result<ToolInvocation> {
    record(
        c,
        "SELECT record FROM tools WHERE id = ?1",
        id.to_string(),
        "tool invocation",
    )
}

fn list_run_tools(
    c: &Connection,
    id: RunId,
    after: Option<ToolInvocationId>,
    limit: u32,
) -> Result<Vec<ToolInvocation>> {
    query_limit(limit)?;
    run(c, id)?;
    page_records(
        c,
        "SELECT record FROM tools INDEXED BY tools_run_id WHERE run_id = ?1 AND id > ?2 ORDER BY id LIMIT ?3",
        params![
            id.to_string(),
            after.map(|id| id.to_string()).unwrap_or_default(),
            limit
        ],
    )
}

fn read_mail(
    c: &Connection,
    id: SessionId,
    after: MailSequence,
    limit: u32,
) -> Result<Vec<MailItem>> {
    query_limit(limit)?;
    session(c, id)?;
    page_records(
        c,
        "SELECT record FROM mail WHERE recipient = ?1 AND sequence > ?2 ORDER BY sequence LIMIT ?3",
        params![id.to_string(), sql_integer(after)?, limit],
    )
}

fn mailbox(c: &Connection, id: SessionId) -> Result<MailboxCursor> {
    session(c, id)?;
    // Before waking mail, nothing tracked what a model had answered, so
    // everything consumed counts as read.
    let read = if schema::version(c)? >= schema::AGENT_COMMS_SCHEMA_VERSION {
        "read"
    } else {
        "consumed"
    };
    Ok(c.query_row(
        &format!(
            "SELECT accepted, delivered, consumed, {read} FROM mailbox_cursors WHERE session_id = ?1"
        ),
        [id.to_string()],
        |r| {
            Ok(MailboxCursor {
                accepted: read_u64(r, 0)?,
                delivered: read_u64(r, 1)?,
                consumed: read_u64(r, 2)?,
                read: read_u64(r, 3)?,
            })
        },
    )?)
}
fn last_sequence(c: &Connection) -> Result<EventSequence> {
    Ok(
        c.prepare_cached("SELECT coalesce(max(sequence), 0) FROM events")?
            .query_row([], |r| read_u64(r, 0))?,
    )
}
fn emit(c: &Connection, id: SessionId, event: Event, now: TimestampMs) -> Result<EventSequence> {
    c.execute(
        "INSERT INTO events(version, recorded_at, session_id, event) VALUES (?1, ?2, ?3, ?4)",
        params![
            JOURNAL_VERSION,
            sql_integer(now)?,
            id.to_string(),
            json(&event)?
        ],
    )?;
    u64::try_from(c.last_insert_rowid())
        .map_err(|_| StoreError::Corrupt("negative event sequence".into()))
}
fn put_session(c: &Connection, session: &Session) -> Result<()> {
    c.execute("UPDATE sessions SET active_branch = ?1, metadata_revision = ?2, updated_at = ?3, archived = ?4, record = ?5 WHERE id = ?6",
        params![session.active_branch.to_string(), sql_integer(session.metadata_revision)?, sql_integer(session.updated_at)?, session.archived, json(session)?, session.id.to_string()])?;
    Ok(())
}
fn put_branch(c: &Connection, branch: &Branch) -> Result<()> {
    c.execute(
        "UPDATE branches SET head = ?1, context_revision = ?2, record = ?3 WHERE id = ?4",
        params![
            branch.head.map(|v| v.to_string()),
            sql_integer(branch.context_revision)?,
            json(branch)?,
            branch.id.to_string()
        ],
    )?;
    Ok(())
}
fn run_state(state: RunState) -> &'static str {
    match state {
        RunState::Running => "running",
        RunState::Waiting => "waiting",
        RunState::Paused => "paused",
        RunState::Blocked => "blocked",
        RunState::Interrupted => "interrupted",
        RunState::Completed => "completed",
        RunState::Cancelled => "cancelled",
    }
}
fn tool_state(state: ToolState) -> &'static str {
    match state {
        ToolState::Prepared => "prepared",
        ToolState::Started => "started",
        ToolState::Settled => "settled",
        ToolState::OutcomeUnknown => "outcome_unknown",
    }
}
fn put_run(c: &Connection, run: &Run) -> Result<()> {
    c.execute(
        "UPDATE runs SET epoch = ?1, state = ?2, record = ?3 WHERE id = ?4",
        params![
            sql_integer(run.epoch)?,
            run_state(run.state),
            json(run)?,
            run.id.to_string()
        ],
    )?;
    Ok(())
}
fn put_tool(c: &Connection, tool: &ToolInvocation) -> Result<()> {
    c.execute(
        "UPDATE tools SET state = ?1, record = ?2 WHERE id = ?3",
        params![tool_state(tool.state), json(tool)?, tool.id.to_string()],
    )?;
    Ok(())
}
fn is_ancestor(
    c: &Connection,
    session: SessionId,
    head: Option<NodeId>,
    target: NodeId,
) -> Result<bool> {
    let Some(head) = head else {
        return Ok(false);
    };
    Ok(c.query_row("WITH RECURSIVE ancestry(id, parent_id) AS (
        SELECT id, parent_id FROM nodes WHERE id = ?1 AND session_id = ?2
        UNION ALL SELECT n.id, n.parent_id FROM nodes n JOIN ancestry a ON n.id = a.parent_id WHERE n.session_id = ?2
    ) SELECT EXISTS(SELECT 1 FROM ancestry WHERE id = ?3)", params![head.to_string(), session.to_string(), target.to_string()], |r| r.get(0))?)
}

fn read_history_page(
    c: &Connection,
    session_id: SessionId,
    mut cursor: Option<NodeId>,
    stop_before: Option<NodeId>,
    limit: u32,
) -> Result<Vec<ConversationNode>> {
    if cursor == stop_before || limit == 0 {
        return Ok(Vec::new());
    }
    let mut statement =
        c.prepare("SELECT parent_id, record FROM nodes WHERE id = ?1 AND session_id = ?2")?;
    let mut result = Vec::new();
    let mut bytes = 0;
    while let Some(id) = cursor {
        if Some(id) == stop_before || result.len() >= limit as usize {
            break;
        }
        let (parent, value): (Option<String>, String) = statement
            .query_row(params![id.to_string(), session_id.to_string()], |row| {
                Ok((row.get(0)?, row.get(1)?))
            })?;
        check_record(&value)?;
        if !result.is_empty() && bytes + value.len() > MAX_PAGE_BYTES {
            break;
        }
        bytes += value.len();
        result.push(serde_json::from_str(&value)?);
        cursor = parent
            .map(|parent| {
                parent
                    .parse()
                    .map_err(|_| StoreError::Corrupt("invalid parent node ID".into()))
            })
            .transpose()?;
    }
    Ok(result)
}

fn read_u64(row: &rusqlite::Row<'_>, index: usize) -> rusqlite::Result<u64> {
    let value: i64 = row.get(index)?;
    u64::try_from(value).map_err(|error| {
        rusqlite::Error::FromSqlConversionFailure(
            index,
            rusqlite::types::Type::Integer,
            Box::new(error),
        )
    })
}
