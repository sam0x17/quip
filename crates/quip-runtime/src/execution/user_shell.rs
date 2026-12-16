//! Commands entered by the user run independently of model inference. Only the
//! owner of a fresh journal intent can release the native process gate.
use super::*;
use std::{path::Path, sync::Mutex};
use tail::OutputTail;

mod tail;

pub(super) type Completion = std::result::Result<(Id, ShellOutcome), JoinError>;
type Reply = std::result::Result<ServerResult, ProtocolError>;

#[derive(Default)]
pub(super) struct UserShells {
    active: HashMap<SessionId, ActiveShell>,
    pub(super) tasks: JoinSet<ShellOutcome>,
}

struct ActiveShell {
    request: UserShellRequest,
    ephemeral: Option<Arc<EphemeralChat>>,
    directory: PathBuf,
    observer: Arc<ShellObserver>,
    cancel: Cancellation,
    task: Id,
}

impl UserShells {
    pub(super) fn cancel_all(&self) {
        for shell in self.active.values() {
            shell.cancel.cancel();
        }
    }

    pub(super) fn owns_session(&self, id: SessionId) -> bool {
        self.active.contains_key(&id)
    }

    pub(super) fn overlaps_directory(&self, directory: &Path) -> bool {
        self.active.values().any(|shell| {
            shell.directory.starts_with(directory) || directory.starts_with(&shell.directory)
        })
    }
}

struct ShellObserver {
    journal: JournalHandle,
    scope: UserShellScope,
    id: CommandId,
    preview: Mutex<OutputTail>,
}

impl ProcessObserver for ShellObserver {
    fn spawned(&self, process: ProcessIdentity) -> ObserverFuture<'_> {
        let (scope, id) = (self.scope, self.id);
        Box::pin(async move {
            self.journal
                .call(move |store| store.bind_user_shell_process(scope, id, process))
                .await
                .map_err(|error| ToolError::Uncertain(error.to_string()))
        })
    }

    fn output(&self, bytes: &[u8]) {
        self.preview
            .lock()
            .expect("shell output preview")
            .push(bytes);
    }
}

impl ActiveShell {
    fn snapshot(&self) -> UserShellRecord {
        let preview = self.observer.preview.lock().expect("shell output preview");
        let (output, output_offset) = preview.snapshot();
        UserShellRecord {
            request: self.request.clone(),
            status: UserShellStatus::Running,
            output,
            truncated: output_offset > 0,
            artifact: None,
            output_offset,
            printed_bytes: None,
            output_raw_end: Some(preview.raw_end()),
        }
    }
}

pub(crate) struct ShellOutcome {
    status: UserShellStatus,
    output: String,
    /// The bytes at the start of `output` that the command printed.
    printed_bytes: u64,
    truncated: bool,
    artifact: Option<BlobRef>,
    uncertain: bool,
}

impl ShellOutcome {
    fn empty(status: UserShellStatus, uncertain: bool) -> Self {
        Self {
            status,
            output: String::new(),
            printed_bytes: 0,
            truncated: false,
            artifact: None,
            uncertain,
        }
    }

    /// Without the chat's credential values (EP §10.3). The printed output
    /// and the notes after it are redacted apart, so `printed_bytes` still
    /// ends the printed part.
    fn redacted(mut self, secrets: &quip_agent::redact::SecretRedactor) -> Self {
        let printed = usize::try_from(self.printed_bytes)
            .ok()
            .filter(|&printed| self.output.is_char_boundary(printed))
            .unwrap_or(self.output.len());
        let mut notes = self.output.split_off(printed);
        secrets.redact_string(&mut self.output);
        self.printed_bytes = self.output.len() as u64;
        secrets.redact_string(&mut notes);
        self.output.push_str(&notes);
        if let UserShellStatus::Failed(message) = &mut self.status {
            secrets.redact_string(message);
        }
        self
    }

    fn from_native(result: std::result::Result<quip_tools::ToolResult, ToolError>) -> Self {
        let result = match result {
            Ok(result) => result,
            Err(ToolError::Cancelled) => return Self::empty(UserShellStatus::Cancelled, false),
            Err(error) => {
                let uncertain = matches!(error, ToolError::Uncertain(_));
                return Self::empty(UserShellStatus::Failed(error.to_string()), uncertain);
            }
        };
        let metadata = &result.structured_content;
        let flag = |name: &str| metadata[name].as_bool() == Some(true);
        let uncertain = flag("outcome_unknown");
        let status = if flag("cancelled") {
            UserShellStatus::Cancelled
        } else if uncertain || flag("setup_timed_out") || flag("timed_out") || flag("output_limit")
        {
            // A verified timeout or output-limit stop is known but not a
            // normal exit, whatever the stopped shell's status was.
            UserShellStatus::Failed("Shell execution did not finish normally.".into())
        } else if let Some(exit_code) = metadata["exit_code"]
            .as_i64()
            .and_then(|code| i32::try_from(code).ok())
        {
            UserShellStatus::Completed { exit_code }
        } else {
            UserShellStatus::Interrupted
        };
        // The captured output comes first, then a block for each note
        // about how the command ended.
        let texts = result
            .content
            .into_iter()
            .filter_map(|block| match block {
                ContentBlock::Text { text, .. } => Some(text),
                _ => None,
            })
            .collect::<Vec<_>>();
        let printed_bytes = texts.first().map_or(0, |text| text.len() as u64);
        Self {
            status,
            output: texts.join("\n"),
            printed_bytes,
            truncated: flag("display_truncated"),
            artifact: result.full_output,
            uncertain,
        }
    }
}

fn response(record: Option<UserShellRecord>) -> ServerResult {
    ServerResult::UserShell(record.map(Box::new))
}

impl Supervisor {
    pub(super) async fn user_shell(
        &mut self,
        action: UserShellAction,
        ephemeral: Option<Arc<EphemeralChat>>,
        launch: Arc<LaunchResources>,
    ) -> Reply {
        let scope = action.scope();
        if ephemeral
            .as_ref()
            .is_some_and(|chat| chat.id != scope.session_id)
        {
            return Err(protocol(
                ErrorCode::InvalidRequest,
                "session binding does not match the shell request",
            ));
        }
        let shell = self
            .user_shells
            .active
            .get(&scope.session_id)
            .filter(|shell| {
                shell.request.branch_id == scope.branch_id
                    && shell.ephemeral.is_some() == ephemeral.is_some()
            });
        if let UserShellAction::Active(_) = action {
            return Ok(response(shell.map(ActiveShell::snapshot)));
        }
        let id = match &action {
            UserShellAction::Start(req) => req.id,
            UserShellAction::Inspect { id, .. } | UserShellAction::Cancel { id, .. } => *id,
            UserShellAction::Active(_) => unreachable!(),
        };
        if let Some(shell) = shell.filter(|shell| shell.request.id == id) {
            match &action {
                UserShellAction::Start(req) if *req != shell.request => {
                    return Err(protocol(
                        ErrorCode::Conflict,
                        "shell command ID was reused for a different request",
                    ));
                }
                UserShellAction::Cancel { .. } => shell.cancel.cancel(),
                _ => {}
            }
            return Ok(response(Some(shell.snapshot())));
        }
        let journal = ephemeral
            .as_ref()
            .map_or(&self.journal, |chat| &chat.journal)
            .clone();
        let recorded = journal
            .call(move |store| store.inspect_user_shell(scope, id))
            .await
            .map_err(store_error)?;
        let UserShellAction::Start(request) = action else {
            return Ok(response(recorded));
        };
        if let Some(record) = recorded {
            if request != record.request {
                return Err(protocol(
                    ErrorCode::Conflict,
                    "shell command ID was reused for a different request",
                ));
            }
            return Ok(response(Some(record)));
        }
        if self.at_active_work_limit() || self.branch_summaries.owns_session(scope.session_id) {
            return Err(protocol(
                ErrorCode::Busy,
                "daemon is busy; retry the shell command",
            ));
        }
        // The user's own commands run whatever the agent permissions allow,
        // because the user is the one acting.
        let session = journal
            .get_session(scope.session_id)
            .await
            .map_err(store_error)?;
        let prepared = self.prepare_scoped_execution(session, ephemeral.clone(), launch)?;
        if self.workspace_busy(&prepared) {
            return Err(protocol(
                ErrorCode::Busy,
                "a shared child is still working in this directory",
            ));
        }
        let intent = request.clone();
        let fresh = journal
            .call(move |store| store.start_user_shell(&intent, crate::now_ms()))
            .await
            .map_err(store_error)?;
        if !fresh {
            return Ok(response(
                journal
                    .call(move |store| store.inspect_user_shell(scope, id))
                    .await
                    .map_err(store_error)?,
            ));
        }

        if ephemeral.is_some() {
            // Only the holder of this fresh opaque receipt may launch or settle
            // the effect. A re-created ephemeral chat may reuse the same UUID.
            let admitted = self
                .journal
                .call(move |store| {
                    store.start_ephemeral_effect(RunId(id.0), ToolInvocationId(id.0))
                })
                .await;
            let status = match admitted {
                Ok(true) => None,
                Ok(false) => Some(UserShellStatus::Interrupted),
                Err(error) => Some(UserShellStatus::Failed(error.to_string())),
            };
            if let Some(status) = status {
                let record = UserShellRecord {
                    request,
                    status,
                    output: String::new(),
                    truncated: false,
                    artifact: None,
                    output_offset: 0,
                    printed_bytes: Some(0),
                    output_raw_end: None,
                };
                let terminal = record.clone();
                journal
                    .call(move |store| store.finish_user_shell(&terminal, crate::now_ms()))
                    .await
                    .map_err(store_error)?;
                return Ok(response(Some(record)));
            }
        }
        Ok(self.dispatch_shell(prepared, request, ephemeral))
    }

    /// The caller must own the freshly committed shell intent.
    pub(super) fn dispatch_shell(
        &mut self,
        prepared: PreparedExecution,
        request: UserShellRequest,
        ephemeral: Option<Arc<EphemeralChat>>,
    ) -> ServerResult {
        let scope = request.scope();
        let id = request.id;
        let journal = ephemeral
            .as_ref()
            .map_or(&self.journal, |chat| &chat.journal)
            .clone();
        let secrets = Arc::clone(&prepared.secrets);
        let mut context = prepared.tool_context;
        let observer = Arc::new(ShellObserver {
            journal: journal.clone(),
            scope,
            id,
            preview: Default::default(),
        });
        context.process_observer = observer.clone();
        let directory = context.cwd.clone();
        let cancel = EphemeralChat::cancellation(ephemeral.as_ref());
        let worker_cancel = cancel.clone();
        let command = request.command.clone();
        let tools = self.tools.clone();
        let task = self
            .user_shells
            .tasks
            .spawn(async move {
                // The record is journaled and can reach the model's context.
                ShellOutcome::from_native(tools.user_shell(command, &context, worker_cancel).await)
                    .redacted(&secrets)
            })
            .id();
        if let Some(chat) = &ephemeral {
            chat.set_active(true);
        }
        let active = ActiveShell {
            request,
            ephemeral,
            directory,
            observer,
            cancel,
            task,
        };
        let snapshot = active.snapshot();
        self.user_shells.active.insert(scope.session_id, active);
        response(Some(snapshot))
    }

    pub(super) async fn finish_user_shell(&mut self, completion: Completion) -> Result<()> {
        let (task, outcome) = match completion {
            Ok(result) => result,
            Err(error) => (
                error.id(),
                ShellOutcome::empty(UserShellStatus::Interrupted, true),
            ),
        };
        let session = self
            .user_shells
            .active
            .iter()
            .find_map(|(session, shell)| (shell.task == task).then_some(*session))
            .ok_or_else(|| RuntimeError::State("shell worker has no owner".into()))?;
        let shell = self
            .user_shells
            .active
            .remove(&session)
            .expect("shell owner");
        let id = shell.request.id;
        let is_error = outcome.status != (UserShellStatus::Completed { exit_code: 0 });
        if let Some(chat) = &shell.ephemeral {
            chat.set_active(false);
            let unknown = outcome.uncertain;
            self.journal
                .call(move |store| {
                    if unknown {
                        store.mark_ephemeral_effect_unknown(RunId(id.0), ToolInvocationId(id.0))
                    } else {
                        store.settle_ephemeral_effect(RunId(id.0), ToolInvocationId(id.0), is_error)
                    }
                })
                .await
                .map_err(|error| RuntimeError::State(error.to_string()))?;
        }
        let record = UserShellRecord {
            request: shell.request,
            status: outcome.status,
            output: outcome.output,
            truncated: outcome.truncated,
            artifact: outcome.artifact,
            output_offset: 0,
            printed_bytes: Some(outcome.printed_bytes),
            output_raw_end: None,
        };
        let journal = shell
            .ephemeral
            .as_ref()
            .map_or(&self.journal, |chat| &chat.journal);
        journal
            .call(move |store| store.finish_user_shell(&record, crate::now_ms()))
            .await
            .map_err(|error| RuntimeError::State(error.to_string()))?;
        self.refresh_goal_wake()
            .await
            .map_err(|error| RuntimeError::State(error.to_string()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_notes_after_a_command_s_output_are_not_counted_as_printed() {
        let result = quip_tools::ToolResult {
            content: vec![
                ContentBlock::text("café\n"),
                ContentBlock::Resource {
                    source: BlobRef {
                        sha256: "0".repeat(64),
                        byte_length: 6,
                        media_type: "application/octet-stream".into(),
                    },
                    description: "Full captured raw output".into(),
                },
                ContentBlock::text("Command cancelled."),
            ],
            is_error: true,
            full_output: None,
            structured_content: serde_json::json!({"cancelled": true}),
        };
        let outcome = ShellOutcome::from_native(Ok(result));
        assert_eq!(outcome.status, UserShellStatus::Cancelled);
        assert_eq!(outcome.output, "café\n\nCommand cancelled.");
        assert_eq!(outcome.printed_bytes, 6);
        let failed = ShellOutcome::from_native(Err(ToolError::Cancelled));
        assert_eq!((failed.output.as_str(), failed.printed_bytes), ("", 0));
    }

    #[test]
    fn a_commands_output_and_failure_are_redacted_before_they_are_recorded() {
        let mut credentials = quip_agent::secrets::Credentials::new();
        credentials.add("ANTHROPIC_AUTH_TOKEN", "quip-sentinel-settings-token-0002");
        let secrets = quip_agent::redact::SecretRedactor::new(
            [(
                "QUIP_TEST_SECRET_TOKEN",
                "quip-sentinel-snapshot-token-0001",
            )],
            &credentials,
        );
        let result = quip_tools::ToolResult {
            content: vec![ContentBlock::text(
                "{\"env\":{\"ANTHROPIC_AUTH_TOKEN\":\"quip-sentinel-settings-token-0002\"}}\n\
                 quip-sentinel-snapshot-token-0001",
            )],
            is_error: false,
            full_output: None,
            structured_content: serde_json::json!({"exit_code": 0}),
        };
        let outcome = ShellOutcome::from_native(Ok(result)).redacted(&secrets);
        assert_eq!(
            outcome.output,
            "{\"env\":{\"ANTHROPIC_AUTH_TOKEN\":\"<redacted:ANTHROPIC_AUTH_TOKEN>\"}}\n\
             <redacted:QUIP_TEST_SECRET_TOKEN>"
        );
        assert_eq!(outcome.status, UserShellStatus::Completed { exit_code: 0 });
        assert_eq!(outcome.printed_bytes, outcome.output.len() as u64);
        // The printed part keeps its own length once redacted, so a session
        // RPC still finds where the notes start.
        let cancelled = quip_tools::ToolResult {
            content: vec![
                ContentBlock::text("token quip-sentinel-snapshot-token-0001\n"),
                ContentBlock::text("Command cancelled near quip-sentinel-snapshot-token-0001."),
            ],
            is_error: true,
            full_output: None,
            structured_content: serde_json::json!({"cancelled": true}),
        };
        let outcome = ShellOutcome::from_native(Ok(cancelled)).redacted(&secrets);
        let printed = "token <redacted:QUIP_TEST_SECRET_TOKEN>\n";
        assert_eq!(
            outcome.output,
            format!("{printed}\nCommand cancelled near <redacted:QUIP_TEST_SECRET_TOKEN>.")
        );
        assert_eq!(outcome.printed_bytes, printed.len() as u64);
        let failed = ShellOutcome::from_native(Err(ToolError::Refused(
            "cannot open quip-sentinel-settings-token-0002".into(),
        )))
        .redacted(&secrets);
        assert_eq!(
            failed.status,
            UserShellStatus::Failed("cannot open <redacted:ANTHROPIC_AUTH_TOKEN>".into())
        );
    }
}
