use super::coordinated::{ModelTool, preserve_wait_marker, refusal, wait_registered};
use super::refusal::{Dispatch, answer_run_refusal};
use super::*;

#[derive(Default)]
pub(super) struct InspectedTools {
    pub recovery: recovery::Receipts,
    pub review: history::review::Progress,
    pub pending: BTreeMap<String, ToolInvocation>,
    pub blocker: Option<String>,
    pub waiting: bool,
    pub report: Option<ToolInvocationId>,
}

/// Recognize only a model's plain delay. Leave scripts, real commands,
/// subsecond timing and explicit timeout tests to the shell. User shell
/// commands have their own path and never pass through this check.
fn delay_seconds(arguments: &serde_json::Value) -> Option<u32> {
    use serde::Deserialize;

    let args = quip_tools::BashArgs::deserialize(arguments).ok()?;
    let command = args.command.trim();
    if command.contains(['\n', '\r']) {
        return None;
    }
    let mut words = command
        .strip_suffix(';')
        .unwrap_or(command)
        .split_ascii_whitespace();
    if !matches!(words.next()?, "sleep" | "/bin/sleep" | "/usr/bin/sleep") {
        return None;
    }
    let duration = words.next()?;
    let (amount, scale) = match duration.as_bytes().last()? {
        b's' => (&duration[..duration.len() - 1], 1),
        b'm' => (&duration[..duration.len() - 1], 60),
        b'h' => (&duration[..duration.len() - 1], 3600),
        b'd' => (&duration[..duration.len() - 1], 86400),
        _ => (duration, 1),
    };
    let seconds = amount.parse::<u32>().ok()?.checked_mul(scale)?;
    (words.next().is_none()
        && (1..=quip_types::AgentWait::MAX_TIMEOUT_SECONDS).contains(&seconds)
        && args.timeout.is_none_or(|limit| limit >= f64::from(seconds)))
    .then_some(seconds)
}

struct ToolStep<'a> {
    elapsed_ms: u64,
    protection: Option<&'a bridge::active::Protection>,
}

const HIDDEN: &str = "Private entry ended during this tool call. Its output was withheld.";

fn withheld(is_error: bool) -> ToolResult {
    let mut safe = ToolResult::text(HIDDEN);
    safe.is_error = is_error;
    safe.structured_content = serde_json::json!({"private_output_withheld": true});
    safe
}

// A pause check can await the journal. The filter may also change during
// redaction itself. Only publish the filtered result if the operation still
// has the same revocation counter after the last byte has been checked.
fn filtered(
    secrets: Option<&crate::redact::SecretRedactor>,
    protection: Option<&bridge::active::Protection>,
    content: &mut [ContentBlock],
    details: &mut serde_json::Value,
) -> bool {
    if let Some(secrets) = secrets {
        secrets.redact_tool(content, details);
    }
    !protection.is_some_and(|p| p.lost())
}

// Do not send a revoked operation's bytes to the journal. Keep the
// effect classification, especially when a retry might duplicate work.
fn withhold_result(result: Result<ToolResult, ToolError>) -> Result<ToolResult, ToolError> {
    match result {
        Ok(result) if result.structured_content["outcome_unknown"] == true => {
            Err(ToolError::Uncertain(HIDDEN.into()))
        }
        Ok(result) => Ok(withheld(result.is_error)),
        Err(ToolError::Refused(_)) => Err(ToolError::Refused(HIDDEN.into())),
        Err(ToolError::Uncertain(_)) => Err(ToolError::Uncertain(HIDDEN.into())),
        Err(ToolError::Cancelled) => Err(ToolError::Cancelled),
        Err(_) => Err(ToolError::Artifact(HIDDEN.into())),
    }
}

impl Executor {
    #[allow(clippy::too_many_arguments)]
    pub(super) async fn execute_tool(
        &self,
        lease: RunLease,
        branch: &mut Branch,
        call: (String, String, serde_json::Value),
        existing: Option<&ToolInvocation>,
        review: history::review::Progress,
        mut fresh: Option<Box<super::secret::Pending>>,
        (cancellation, stop, goal_stop): (Cancellation, &Cancellation, Option<&Cancellation>),
        answer: Option<AnswerTools>,
        boundary_policy: Option<CompactionPolicy>,
        neutralised: Option<&'static [&'static str]>,
        progress: &mut Progress,
    ) -> Result<Option<TurnOutcome>, ExecutorError> {
        let (call_id, name, arguments) = call;
        // A recovered call may predate private entry. Never rewrite an
        // executable action, and do not copy it into another receipt.
        if let Some(secrets) = self.secrets.as_deref().filter(|s| s.has_active())
            && (secrets.matches_active(&call_id)
                || secrets.matches_active(&name)
                || secrets.matches_active_json(&arguments))
        {
            return self
                .block(
                    lease,
                    "Quip withheld a tool call containing a private value.",
                )
                .await
                .map(Some);
        }
        let mut dispatch_span = perf::span(perf::Kind::ToolDispatch);
        let active_skills = if name == "load_skill" {
            self.active_skills(branch.id).await?
        } else {
            Vec::new()
        };
        let protected = super::secret::reserved(&name);
        let tool = match existing {
            Some(tool) => {
                fresh = None;
                tool.clone()
            }
            None => {
                let id = ToolInvocationId::new();
                let Some(execution) = self
                    .dispatch_command(
                        lease,
                        Command::PrepareTool {
                            lease,
                            id,
                            call_id: call_id.clone(),
                            name: name.clone(),
                            arguments: arguments.clone(),
                            effect: tool_effect(&name),
                        },
                    )
                    .await?
                else {
                    return Ok(Some(TurnOutcome::Paused {
                        reason: "user requested pause".into(),
                    }));
                };
                match execution.outcome.result {
                    CommandResult::Tool(tool) => {
                        if execution.disposition != CommandDisposition::Applied
                            || tool.id != id
                            || tool.call_id != call_id
                        {
                            fresh = None;
                        }
                        tool
                    }
                    _ => {
                        return Err(ExecutorError::Invariant(
                            "PrepareTool returned no invocation".into(),
                        ));
                    }
                }
            }
        };
        if tool.name != name || tool.arguments != arguments {
            return self
                .block(
                    lease,
                    "stored tool invocation disagrees with the assistant call",
                )
                .await
                .map(Some);
        }
        if tool.state == ToolState::Settled {
            let outcome = tool
                .outcome
                .ok_or_else(|| ExecutorError::Invariant("settled tool has no outcome".into()))?;
            // A recovered receipt may predate the current credentials. It
            // must match the stored outcome exactly, so a newly recognized
            // credential requires withholding the result before append.
            if let Some(secrets) = &self.secrets {
                let reason = match secrets.can_republish(
                    &outcome,
                    &self.blobs,
                    self.request_options.max_text_bytes,
                ) {
                    Ok(true) => None,
                    Ok(false) => Some(
                        "A saved tool result contains a credential. Start a new chat to continue without that result.",
                    ),
                    Err(_) => Some(
                        "Quip could not verify the full text of a saved tool result. Check the stored output before resuming.",
                    ),
                };
                if let Some(reason) = reason {
                    return self.block(lease, reason).await.map(Some);
                }
            }
            self.append_outcome(lease, branch, tool.id, outcome, None)
                .await?;
            return Ok(None);
        }
        if tool.state != ToolState::Prepared {
            return self
                .block(lease, "tool already started and requires reconciliation")
                .await
                .map(Some);
        }
        // Decided before the start, so a refused call never reaches the
        // dispatch boundary: it settles from prepared, and a crash first
        // leaves it prepared, to be decided again. An answer run's own
        // limits come first and keep their text. A call that only the
        // settings can decide while they cannot be read neither starts nor
        // is refused until they read again.
        if let Some(tools) = answer
            && !answer_permits(tools, &name, &arguments)
        {
            let refused = answer_run_refusal(answer_refusal(tools));
            self.settle(lease, branch, &tool, bridge::tool_outcome(refused), None)
                .await?;
            return Ok(None);
        }
        if protected
            && (self.secret_service().is_none()
                || !fresh
                    .as_ref()
                    .is_some_and(|proof| proof.matches(lease, branch, &tool)))
        {
            let refused = super::refusal::not_started(
                "This operation needs a fresh, individual request and an attached local terminal. Do not retry automatically.".into(),
                serde_json::Value::Null,
            );
            self.settle(lease, branch, &tool, bridge::tool_outcome(refused), None)
                .await?;
            return Ok(None);
        }
        // The chat's saved tool flags are read before each check here, so a
        // selection narrowed while the call was held applies to it, and
        // never after the start: a failed read leaves the call prepared, to
        // be decided again, and the worker's check below reuses the last
        // read, so nothing after the start can fail on a journal read. The
        // settings are sampled again at each check.
        let chain = loop {
            let chain = match self.tool_flag_chain(branch.session_id).await {
                Ok(chain) => chain,
                Err(ExecutorError::Invariant(reason)) => {
                    return self.block(lease, reason).await.map(Some);
                }
                Err(error) => return Err(error),
            };
            let filter = self.tool_filter(&chain);
            let Some(mut decided) = self
                .check_before_start(&name, &arguments, &filter, &cancellation)
                .await?
            else {
                return self
                    .pause(lease, "turn cancelled before tool dispatch")
                    .await
                    .map(Some);
            };
            // Keep the original call and its outcome paired in the journal.
            // A wait must be requested and registered as its own invocation.
            if matches!(decided, Dispatch::Run)
                && name == "bash"
                && self.coordinated.is_some()
                && filter.enables("agent_wait")
                && let Some(seconds) = delay_seconds(&arguments)
            {
                decided = Dispatch::Refuse(super::refusal::not_started(
                    format!(
                        "Shell delay skipped. For a delay call agent_wait with kind=timer and timeout_seconds={seconds}. \
                         For a child call agent_wait once with kind=child and agent_id. Background jobs report automatically. \
                         If waiting is unavailable, end the turn."
                    ),
                    serde_json::Value::Null,
                ));
            }
            match decided {
                Dispatch::Run => break chain,
                Dispatch::Refuse(result) => {
                    self.settle(lease, branch, &tool, bridge::tool_outcome(result), None)
                        .await?;
                    return Ok(None);
                }
                // Nothing has started, so a boundary pause ends the wait.
                // The wait is not dispatch work: it lies outside the span,
                // as a model request's wait for the settings does, and the
                // dispatch goes on in a new span.
                Dispatch::Hold { keys, .. } => {
                    dispatch_span.finish();
                    if let Some(outcome) = self
                        .hold(lease, keys, (&cancellation, Some(stop), None), progress)
                        .await?
                    {
                        return Ok(Some(outcome));
                    }
                    dispatch_span = perf::span(perf::Kind::ToolDispatch);
                }
            }
        };
        if protected && self.secret_service().is_none() {
            let refused = super::refusal::not_started(
                "Secret review is no longer available.".into(),
                serde_json::Value::Null,
            );
            self.settle(lease, branch, &tool, bridge::tool_outcome(refused), None)
                .await?;
            return Ok(None);
        }
        let Some(started) = self
            .dispatch_command(lease, Command::StartTool { lease, id: tool.id })
            .await?
        else {
            return Ok(Some(TurnOutcome::Paused {
                reason: "user requested pause".into(),
            }));
        };
        if started.disposition != CommandDisposition::Applied {
            return self
                .block(
                    lease,
                    "StartTool returned a replayed receipt; no tool was dispatched",
                )
                .await
                .map(Some);
        }
        if protected
            && !matches!(&started.outcome.result, CommandResult::Tool(current)
            if current.id == tool.id && current.state == ToolState::Started &&
                fresh.as_ref().is_some_and(|proof| proof.matches(lease, branch, current)))
        {
            return self
                .block(
                    lease,
                    "Secret request start did not match the reviewed call",
                )
                .await
                .map(Some);
        }
        quip_types::fault_point!("tool.dispatch.after_start");
        dispatch_span.finish();
        progress.tool(&tool.call_id, &name, &arguments);
        // The model saw the spellings its request neutralised and may copy
        // them into its arguments; the tool gets the raw text. A route that
        // neutralised nothing restores nothing, so a Claude or Codex argument
        // keeps a zero-width space it really holds. The journal keeps the
        // arguments as generated.
        let mut arguments = arguments;
        if !protected && let Some(tokens) = neutralised {
            quip_models::control_tokens::restore_json(&mut arguments, tokens);
        }
        let mut context = self.tool_context.clone();
        let protection = self.secrets.as_ref().map(bridge::active::Protection::new);
        context.artifacts = StoredArtifacts(self.blobs.clone()).for_operation(protection.clone());
        if protection.as_ref().is_some_and(|p| p.private()) {
            context.jobs = None;
        }
        // A detachable shell gets first choice of a real background
        // handoff. Only a refused handoff needs the foreground listener.
        let foreground = (context.jobs.is_some() && name == "bash")
            .then(|| Arc::new(tokio::sync::Notify::new()));
        context.process_observer = Arc::new(JournalObserver {
            foreground: foreground.clone(),
            journal: self.journal.clone(),
            lease,
            tool: tool.id,
        });
        let owner = self.clone();
        let mut worker_branch = branch.clone();
        let run_cancellation = cancellation.clone();
        let worker_cancellation = cancellation.child_token();
        let guard = ToolDropGuard(worker_cancellation.clone());
        let handle = tokio::runtime::Handle::current();
        let handoff = perf::Handoff::current();
        // The worker owns the journal through effect cleanup AND settlement.
        // Dropping its caller cancels the token; the worker still records its
        // observed result (or finds that the runtime already fenced its lease).
        // The existing shell handoff normally answers first. If the job
        // table is full, the same dialogue path still works in foreground.
        let id = tool.id;
        let interactive = !self.delegated && answer.is_none() && !protected;
        // Observe the effect itself, not the time spent committing its
        // result. The worker still owns settlement on every exit path.
        let (dispatch, dispatched) = tokio::sync::oneshot::channel();
        let (finished, effect_done) = tokio::sync::oneshot::channel();
        let worker = tokio::task::spawn_blocking(move || {
            handle.block_on(handoff.scope(move || async move {
                let execute_span = perf::span(perf::Kind::ToolExecute);
                // Again, for a change in the moment since the check above.
                // An answer run's own limits come first, as they did there.
                let refused = if let Some(tools) = answer
                    && !answer_permits(tools, &name, &arguments)
                {
                    Some(answer_run_refusal(answer_refusal(tools)))
                } else {
                    match owner.dispatch_check(&name, &arguments, &owner.tool_filter(&chain)) {
                        Dispatch::Run => None,
                        Dispatch::Refuse(result) => Some(result),
                        Dispatch::Hold { capability, keys } => Some(permission_refusal(
                            &name,
                            capability,
                            &Cause::SettingsUnreadable(keys),
                        )),
                    }
                };
                let started = std::time::Instant::now();
                // Tool preparation, queueing a blocking worker, and
                // restoring control tokens can all invalidate the initial check.
                let private = protection.as_ref().is_some_and(|p| p.private());
                if private {
                    context.jobs = None;
                }
                let privacy_denied = private && (protection.as_ref().is_some_and(|p| p.lost())
                    || owner.secrets.as_deref().is_some_and(|s| {
                        s.matches_active(&name) || s.matches_active_json(&arguments)
                    }));
                let _ = dispatch.send(());
                let result = if privacy_denied {
                    Err(ToolError::Refused("Private entry changed before dispatch. No tool ran.".into()))
                } else if let Some(refused) = refused {
                    Ok(refused)
                } else if name == super::memory::FINISH_REVIEW {
                    owner.finish_review(review, &worker_cancellation)
                } else if protected {
                    match fresh {
                        Some(proof) => proof.execute(&owner, &tool, context, worker_cancellation).await,
                        None => Err(ToolError::Refused("No active secret request.".into())),
                    }
                } else if name == "read_history" && (owner.coordinated.is_some() || owner.private) {
                    super::history::read(&owner, &worker_branch, arguments, review, &worker_cancellation)
                        .await
                } else if let Some(model_tool) = ModelTool::named(&name) {
                    owner
                        .coordinated_call(
                            model_tool,
                            lease,
                            tool.id,
                            arguments,
                            &worker_cancellation,
                        )
                        .await
                } else if name == "load_skill" {
                    match &owner.skill_catalog {
                        Some(catalog) => catalog.load_tool(
                            arguments,
                            quip_tools::skills::Invocation::Model,
                            &active_skills,
                            &*context.artifacts,
                            &worker_cancellation,
                        ),
                        None => Err(ToolError::Invalid("skill loading is disabled".into())),
                    }
                } else if super::browser::is_external_tool(&name) {
                    owner
                        .external_tool_call(&name, &arguments, &context, &worker_cancellation)
                        .await
                } else if owner.memory_migration() && !owner.safe_review_file() {
                    Err(ToolError::Refused("The approved memory file is unavailable or unsafe. Stop and report the problem.".into()))
                } else {
                    let edits_notes = matches!(name.as_str(), "write" | "edit")
                        && owner.review_path().is_some_and(|path| {
                            super::memory::native_path(&arguments) == Some(path)
                        });
                    let result = owner
                        .tools
                        .execute(&name, arguments, &context, worker_cancellation)
                        .await;
                    owner.sync_after_native_tool(&name, edits_notes, result)
                };
                let _ = finished.send(());
                // Protected operations deliberately change the filter and
                // return only fixed status or a public reference.
                let protection = if protected { None } else { protection.as_deref() };
                let result = if protection.is_some_and(|p| p.lost()) {
                    withhold_result(result)
                } else {
                    result
                };
                execute_span.end(result.is_ok());
                let settle_span = perf::span(perf::Kind::ToolSettle);
                let outcome = owner
                    .finish_tool(
                        lease,
                        &mut worker_branch,
                        tool,
                        result,
                        ToolStep { elapsed_ms: started.elapsed().as_millis() as u64, protection },
                        run_cancellation.is_cancelled(),
                    )
                    .await;
                settle_span.end(outcome.is_ok());
                (worker_branch, outcome)
            }))
        });
        if interactive {
            let dialogue = Box::pin(async {
                if dispatched.await.is_ok() {
                    self.talk_during_tool(lease, branch, id, foreground, boundary_policy, stop)
                        .await;
                }
            });
            tokio::select! {
                biased;
                _ = effect_done => {},
                () = goal_stop.unwrap_or(stop).cancelled() => {},
                () = dialogue => {},
            }
        }
        let result = worker.await;
        let (updated, outcome) =
            result.map_err(|error| ExecutorError::Worker(error.to_string()))?;
        drop(guard);
        *branch = updated;
        outcome
    }

    async fn dispatch_command(
        &self,
        lease: RunLease,
        command: Command,
    ) -> Result<Option<CommandExecution>, ExecutorError> {
        match self.command(command).await {
            Ok(receipt) => Ok(Some(receipt)),
            Err(error) => {
                let run = self.journal.get_run(lease.run_id).await?;
                if run.lease() == lease && run.state == RunState::Running && run.pause_requested {
                    self.pause(lease, "user requested pause").await?;
                    Ok(None)
                } else {
                    Err(error)
                }
            }
        }
    }

    async fn finish_tool(
        &self,
        lease: RunLease,
        branch: &mut Branch,
        tool: ToolInvocation,
        mut result: Result<ToolResult, ToolError>,
        step: ToolStep<'_>,
        run_cancelled: bool,
    ) -> Result<Option<TurnOutcome>, ExecutorError> {
        let protection = step.protection;
        // An explicit pause with a verified group stop is a completed,
        // unsuccessful call. Losing an executor or its transport never
        // authorizes this transition, even if its cleanup code ran.
        if run_cancelled
            && tool.name == "bash"
            && let Ok(shell) = &mut result
            && shell.is_error
            && shell.structured_content["cancelled_group_stopped"] == true
            && shell.structured_content["cancelled"] == true
            && let run = self.journal.get_run(lease.run_id).await?
            && run.lease() == lease
            && run.state == RunState::Running
            && run.pause_requested
        {
            shell.structured_content["outcome_unknown"] = false.into();
            shell.structured_content["user_stopped"] = true.into();
        }
        let outcome = match result {
            Ok(result)
                if result
                    .structured_content
                    .get("outcome_unknown")
                    .and_then(serde_json::Value::as_bool)
                    == Some(true) =>
            {
                debug_assert!(
                    !ModelTool::named(&tool.name).is_some_and(ModelTool::coordination),
                    "coordination tool {} reported an unknown outcome",
                    tool.name
                );
                self.persist_uncertain(lease, branch, &tool, &result, protection)
                    .await?;
                return self
                    .uncertain(
                        lease,
                        tool.id,
                        "tool reported an uncertain external effect",
                        protection,
                    )
                    .await
                    .map(Some);
            }
            Ok(result) => bridge::tool_outcome(result),
            Err(ToolError::Refused(reason)) => bridge::tool_outcome(refusal(reason)),
            // Coordination calls journal their effect atomically and report
            // anything uncertain explicitly, so every other error is a result.
            Err(error)
                if ModelTool::named(&tool.name).is_some()
                    && !matches!(error, ToolError::Uncertain(_)) =>
            {
                bridge::tool_outcome(refusal(error.to_string()))
            }
            Err(error)
                if matches!(error, ToolError::Uncertain(_))
                    || tool.effect != EffectKind::ReadOnly =>
            {
                return self
                    .uncertain(lease, tool.id, error.to_string(), protection)
                    .await
                    .map(Some);
            }
            Err(error) => ToolOutcome {
                content: vec![ContentBlock::text(error.to_string())],
                is_error: true,
                structured_content: serde_json::Value::Null,
            },
        };
        self.settle(lease, branch, &tool, outcome, Some(step))
            .await?;
        Ok(None)
    }

    async fn settle(
        &self,
        lease: RunLease,
        branch: &mut Branch,
        tool: &ToolInvocation,
        mut outcome: ToolOutcome,
        step: Option<ToolStep<'_>>,
    ) -> Result<(), ExecutorError> {
        if !filtered(
            self.secrets.as_deref(),
            step.as_ref().and_then(|step| step.protection),
            &mut outcome.content,
            &mut outcome.structured_content,
        ) {
            outcome = bridge::tool_outcome(withheld(outcome.is_error));
        }
        let id = tool.id;
        if tool.name == "bash"
            && outcome.structured_content["exit_code"].is_number()
            && outcome.structured_content["outcome_unknown"] == false
            && outcome.structured_content["cleanup_failed"] == false
        {
            self.bound_shell_preview(&mut outcome)?;
        } else {
            outcome.content = self.bound_content(outcome.content)?;
        }
        if serialized_size(&outcome.structured_content, 32 * 1024).is_none() {
            let bytes = serde_json::to_vec(&outcome.structured_content)
                .map_err(|error| ExecutorError::Invariant(error.to_string()))?;
            let source =
                self.blobs
                    .put(bytes.as_slice(), "application/json", bytes.len() as u64)?;
            outcome.structured_content = moved_details(&outcome.structured_content, source);
        }
        self.append_outcome(lease, branch, id, outcome, step.map(|s| s.elapsed_ms))
            .await
    }

    async fn append_outcome(
        &self,
        lease: RunLease,
        branch: &mut Branch,
        id: ToolInvocationId,
        outcome: ToolOutcome,
        step_ms: Option<u64>,
    ) -> Result<(), ExecutorError> {
        let result = self
            .command_timed(
                Command::SettleToolAndAppend {
                    lease,
                    id,
                    outcome: outcome.clone(),
                    expected_revision: branch.context_revision,
                    node_id: NodeId::new(),
                },
                step_ms,
            )
            .await;
        match result {
            Ok(execution) => match execution.outcome.result {
                CommandResult::Node {
                    branch: updated, ..
                } => {
                    *branch = updated;
                    Ok(())
                }
                _ => Err(ExecutorError::Invariant(
                    "tool settlement returned no result node".into(),
                )),
            },
            Err(error) => {
                // Keep the observed outcome even if an unrelated context write
                // raced the append. Resume can append it without redispatch.
                self.command(Command::SettleTool { lease, id, outcome })
                    .await?;
                Err(error)
            }
        }
    }

    pub(super) async fn persist_uncertain(
        &self,
        lease: RunLease,
        branch: &mut Branch,
        tool: &ToolInvocation,
        result: &ToolResult,
        protection: Option<&bridge::active::Protection>,
    ) -> Result<(), ExecutorError> {
        let mut result = result.clone();
        if !filtered(
            self.secrets.as_deref(),
            protection,
            &mut result.content,
            &mut result.structured_content,
        ) {
            // The caller will still record the uncertain effect.
            return Ok(());
        }
        let bytes = serde_json::to_vec(&result)
            .map_err(|error| ExecutorError::Invariant(error.to_string()))?;
        let source = self
            .blobs
            .put(bytes.as_slice(), "application/json", bytes.len() as u64)?;
        *branch = self.append(lease, branch, NodePayload::InterruptedAssistant {
            run_id: lease.run_id,
            model: None,
            usage: None,
            reason: "tool result unavailable".into(),
            partial_response: serde_json::json!({"kind":"tool_uncertainty","tool_id":tool.id}),
            content: vec![ContentBlock::text(format!("Tool {} ({}) may have taken effect. Its observed output and process diagnostics are saved below.", tool.name, tool.id)),
                ContentBlock::Resource { source, description: "Observed tool output; effect remains uncertain".into() }],
            failure: None,
        }).await?;
        Ok(())
    }

    pub(super) async fn uncertain(
        &self,
        lease: RunLease,
        id: ToolInvocationId,
        reason: impl Into<String>,
        protection: Option<&bridge::active::Protection>,
    ) -> Result<TurnOutcome, ExecutorError> {
        let mut reason = reason.into();
        if let Some(secrets) = self.secrets.as_deref() {
            secrets.scrub_active(&mut reason);
        }
        if protection.is_some_and(|p| p.lost()) {
            reason = HIDDEN.into();
        }
        // This runs on the tool's blocking worker. Do not queue another
        // blocking job behind workers waiting to finish their own tools.
        if let Some(tools) = &self.coordinated {
            tools.settle_memory();
        }
        self.command(Command::MarkToolUncertain {
            lease,
            id,
            reason: reason.clone(),
        })
        .await?;
        Ok(TurnOutcome::Blocked { reason })
    }

    pub(super) async fn inspect_tools(
        &self,
        run: RunId,
        pending: &[(String, String, serde_json::Value)],
        loaded: &LoadedContext,
    ) -> Result<InspectedTools, ExecutorError> {
        let latest_group = latest_tool_group(&loaded.projection);
        let wanted = pending
            .iter()
            .map(|(id, _, _)| id.as_str())
            .collect::<BTreeSet<_>>();
        let mut result = InspectedTools::default();
        let source = self
            .coordinated
            .as_ref()
            .and_then(|tools| tools.migration_branch());
        let mut pages = ReviewPages::new(self.review_index().is_some());
        let mut after = None;
        loop {
            let page = self
                .journal
                .list_run_tools(run, after, MAX_QUERY_ITEMS)
                .await?;
            if page.is_empty() {
                break;
            }
            after = page.last().map(|tool| tool.id);
            for tool in page {
                if let Some(source) = source {
                    pages.observe(source, &tool);
                }
                if loaded.recovery_start.is_some() {
                    result.recovery.observe(&tool);
                }
                // An answer run gave an unknown outcome a placeholder result;
                // it stays unknown until the user reconciles it.
                if tool.state == ToolState::OutcomeUnknown && tool.result_node_id.is_some() {
                    continue;
                }
                if matches!(tool.state, ToolState::Started | ToolState::OutcomeUnknown) {
                    result.blocker = Some(
                        "an earlier tool requires reconciliation before execution can continue"
                            .into(),
                    );
                    return Ok(result);
                }
                if tool.state == ToolState::Prepared && !wanted.contains(tool.call_id.as_str()) {
                    result.blocker =
                        Some("a prepared tool is absent from the current context".into());
                    return Ok(result);
                }
                result.waiting |= tool.state == ToolState::Settled
                    && latest_group.contains(&tool.call_id)
                    && wait_registered(&tool);
                // Only an isolated, successful send in this run can end it.
                // A mixed batch may need its other results or error recovery.
                if tool.state == ToolState::Settled
                    && tool.name == "agent_send"
                    && matches!(latest_group, [only] if only == &tool.call_id)
                    && matches!(tool.arguments["kind"].as_str(), Some("result" | "answer"))
                    && tool
                        .outcome
                        .as_ref()
                        .is_some_and(|outcome| !outcome.is_error)
                {
                    result.report = Some(tool.id);
                }
                if wanted.contains(tool.call_id.as_str()) {
                    result.pending.insert(tool.call_id.clone(), tool);
                }
            }
        }
        result.review = pages.progress();
        Ok(result)
    }
}

/// Structured content too large for the journal record moves to a blob.
/// The record keeps the wait marker and the small facts clients draw the
/// call from, which the journal's tool summaries read: display facts, the
/// exit code, wall time, uncertainty, whether Quip stopped the command at
/// its timeout or output limit, and the status and job of a command that
/// moved into a background job.
fn moved_details(structured: &serde_json::Value, source: BlobRef) -> serde_json::Value {
    /// The longest string fact kept; a job ID is 36 bytes.
    const MAX_FACT_BYTES: usize = 64;
    let mut details = serde_json::json!({"details_blob": source});
    preserve_wait_marker(structured, &mut details);
    for key in [
        "exit_code",
        "wall_time_seconds",
        "outcome_unknown",
        "timed_out",
        "setup_timed_out",
        "output_limit",
        "memory_sync_failed",
    ] {
        if let Some(value) = structured
            .get(key)
            .filter(|value| value.is_number() || value.is_boolean())
        {
            details[key] = value.clone();
        }
    }
    for key in ["status", "job"] {
        if let Some(value) = structured.get(key).filter(|value| {
            value
                .as_str()
                .is_some_and(|text| text.len() <= MAX_FACT_BYTES)
        }) {
            details[key] = value.clone();
        }
    }
    if let Some(display) = structured
        .get("display")
        .filter(|display| display.is_object())
        .filter(|display| serialized_size(display, MAX_TOOL_DISPLAY_BYTES).is_some())
    {
        details["display"] = display.clone();
    }
    // A long file diff must not move goal progress evidence out of reach.
    if let Some(version) = structured
        .get("artifact_version")
        .filter(|version| version.is_object() && serialized_size(version, 8 * 1024).is_some())
    {
        details["artifact_version"] = version.clone();
    }
    details
}

struct ToolDropGuard(Cancellation);
impl Drop for ToolDropGuard {
    fn drop(&mut self) {
        self.0.cancel();
    }
}

struct JournalObserver {
    foreground: Option<Arc<tokio::sync::Notify>>,
    journal: Arc<dyn Journal>,
    lease: RunLease,
    tool: ToolInvocationId,
}
impl ProcessObserver for JournalObserver {
    fn retained_in_foreground(&self) {
        if let Some(ready) = &self.foreground {
            ready.notify_one();
        }
    }

    fn spawned(&self, process: ProcessIdentity) -> ObserverFuture<'_> {
        Box::pin(async move {
            let execution = self
                .journal
                .execute_with_disposition(CommandRequest::new(Command::BindToolProcess {
                    lease: self.lease,
                    id: self.tool,
                    process,
                }))
                .await
                .map_err(|error| ToolError::Uncertain(error.to_string()))?;
            if execution.disposition != CommandDisposition::Applied {
                return Err(ToolError::Uncertain(
                    "process binding returned a replayed receipt".into(),
                ));
            }
            Ok(())
        })
    }
}

/// The calls of the complete tool group that ends the context. A registered
/// wait ends the run only from there: once mail or input follows the group,
/// the run has moved past it.
pub(super) fn latest_tool_group(projection: &NativeProjection) -> &[String] {
    projection
        .tool_groups
        .last()
        .filter(|group| group.complete && group.end_exclusive == projection.messages.len())
        .map_or(&[], |group| group.tool_call_ids.as_slice())
}

pub(super) fn pending_calls(
    projection: &NativeProjection,
) -> Result<Vec<(String, String, serde_json::Value)>, &'static str> {
    if projection
        .issues
        .iter()
        .any(|issue| issue.kind != crate::context::IssueKind::IncompleteToolGroup)
    {
        return Err("context contains unresolved projection issues");
    }
    let mut incomplete = projection
        .tool_groups
        .iter()
        .filter(|group| !group.complete);
    let Some(group) = incomplete.next() else {
        return Ok(Vec::new());
    };
    if incomplete.next().is_some() || group.end_exclusive != projection.messages.len() {
        return Err("an incomplete tool group is followed by later conversation");
    }
    let messages = &projection.messages[group.start..group.end_exclusive];
    let Some(assistant) = messages
        .first()
        .filter(|message| message.role == Role::Assistant)
    else {
        return Err("pending tools do not belong to an assistant response");
    };
    let results = messages
        .iter()
        .filter(|message| message.role == Role::Tool)
        .filter_map(|message| message.tool_call_id.as_deref())
        .collect::<BTreeSet<_>>();
    Ok(assistant
        .content
        .iter()
        .filter_map(|block| match block {
            ContentBlock::ToolCall {
                call_id,
                name,
                arguments,
                ..
            } if !results.contains(call_id.as_str()) => {
                Some((call_id.clone(), name.clone(), arguments.clone()))
            }
            _ => None,
        })
        .collect())
}

/// Whether an answer run may execute the call: read-only file tools and
/// skills while it has its worktree, the agent read tools, and mail that
/// updates, asks or answers. Everything else is refused as a result.
pub fn answer_permits(tools: AnswerTools, name: &str, arguments: &serde_json::Value) -> bool {
    match name {
        "agent_list" | "agent_result" | "agent_mail_read" | "read_history" => true,
        "agent_send" => matches!(
            arguments.get("kind").and_then(serde_json::Value::as_str),
            Some("update" | "question" | "answer")
        ),
        "read" | "grep" | "find" | "ls" | "load_skill" => tools == AnswerTools::ReadAndMail,
        _ => false,
    }
}

fn answer_refusal(tools: AnswerTools) -> String {
    let allowed = tools.description();
    format!(
        "Not available while you are answering mail. You can use {allowed}. End your turn when you have replied; your task continues when you are resumed."
    )
}

/// How a native or coordination tool affects the world, by name. Tools this
/// executor does not know are `Unknown`.
pub fn tool_effect(name: &str) -> EffectKind {
    match name {
        _ if super::secret::reserved(name) => EffectKind::Mutating,
        "read"
        | "grep"
        | "find"
        | "ls"
        | "load_skill"
        | "agent_list"
        | "background_jobs"
        | "agent_result"
        | "agent_mail_read"
        | "read_history"
        | super::memory::FINISH_REVIEW => EffectKind::ReadOnly,
        "write" | "edit" | "media_setup" | "agent_spawn" | "agent_send" | "agent_wait"
        | "wake_timer" | "agent_interrupt" | "agent_follow_up" | "git_integrate"
        | "git_worktree" => EffectKind::Mutating,
        _ => EffectKind::Unknown,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn secret_cleared_during_filtering_prevents_publication() {
        use crate::{redact::SecretRedactor, secrets::active::Vault};
        let vault = Arc::new(Vault::default());
        let key =
            quip_types::secret_use::Reference::new(CommandId::new(), std::num::NonZeroU64::MIN);
        vault.insert_bytes(key.clone(), b"fixture-key").unwrap();
        let filter = vault.filter();
        let secrets = Arc::new(SecretRedactor::default().with_active(filter).with_source(
            Arc::new(move || {
                vault.clear(&key);
                None
            }),
        ));
        let protection = bridge::active::Protection::new(&secrets);
        let mut result = ToolResult::text("fixture-key");
        result.structured_content = json!({"detail":"fixture-key"});
        assert!(!protection.lost());
        assert!(!filtered(
            Some(&secrets),
            Some(&protection),
            &mut result.content,
            &mut result.structured_content
        ));
        assert!(protection.lost());
    }

    #[test]
    fn secret_lost_during_execution_withholds_output_without_replaying_work() {
        let mut result = ToolResult::text("fixture-key");
        result.structured_content = json!({"private": "fixture-key"});
        let safe = withhold_result(Ok(result.clone())).unwrap();
        assert!(!safe.is_error);
        assert!(
            !serde_json::to_string(&safe)
                .unwrap()
                .contains("fixture-key")
        );
        result.structured_content["outcome_unknown"] = true.into();
        assert!(matches!(
            withhold_result(Ok(result)),
            Err(ToolError::Uncertain(_))
        ));
        assert!(
            matches!(withhold_result(Err(ToolError::Refused("fixture-key".into()))),
            Err(ToolError::Refused(message)) if !message.contains("fixture-key"))
        );
    }

    #[test]
    fn only_standalone_shell_delays_that_fit_the_wait_timer_are_redirected() {
        for (command, seconds) in [
            ("sleep 5", 5),
            (" /bin/sleep 14m; ", 840),
            ("/usr/bin/sleep 1h", 3600),
            ("sleep 1d", 86400),
            ("sleep 2s", 2),
        ] {
            assert_eq!(delay_seconds(&json!({"command":command})), Some(seconds));
        }
        for command in [
            "sleep 1 && make test",
            "sleep 1; echo done",
            "echo sleep 3",
            "sleep 10 &",
            "sleep $delay",
            "sleep 0.1",
            "sleep 86401",
            "sleep 4294967295d",
            "sleep 0",
            "sleep 15\nexit 1",
            "sleep\n30",
        ] {
            assert_eq!(delay_seconds(&json!({"command":command})), None);
        }
        assert_eq!(
            delay_seconds(&json!({"command":"sleep 30","timeout":1})),
            None
        );
        assert_eq!(
            delay_seconds(&json!({"command":"sleep 30","timeout":30})),
            Some(30)
        );
        assert_eq!(
            delay_seconds(&json!({"command":"sleep 10","background":true,"timeout":12})),
            Some(10)
        );
    }

    #[test]
    fn moved_details_keep_small_facts_beside_the_blob() {
        let source = BlobRef {
            sha256: "0".repeat(64),
            byte_length: 40_000,
            media_type: "application/json".into(),
        };
        let structured = json!({
            "patch": "x".repeat(40_000),
            "artifact_version": {"path": "file.txt", "content_changed": true},
            "exit_code": 1,
            "wall_time_seconds": 3.25,
            "outcome_unknown": false,
            "timed_out": true,
            "output_limit": false,
            "agent_wait_registered": true,
            "display": {"lines": 61, "added": 6, "removed": 4, "hunks": 2, "created": true},
        });
        assert_eq!(
            moved_details(&structured, source.clone()),
            json!({
                "details_blob": source,
                "agent_wait_registered": true,
                "artifact_version": {"path": "file.txt", "content_changed": true},
                "exit_code": 1,
                "wall_time_seconds": 3.25,
                "outcome_unknown": false,
                "timed_out": true,
                "output_limit": false,
                "display": {"lines": 61, "added": 6, "removed": 4, "hunks": 2, "created": true},
            })
        );
        // A command that moved into a background job keeps its status and
        // job, so its summary still says it is running.
        let job = "0199a1b2-c3d4-7e5f-8a9b-0c1d2e3f4a5b";
        let detached = json!({
            "status": "detached",
            "job": job,
            "pid": 4242,
            "output_so_far": "x".repeat(40_000),
            "outcome_unknown": false,
        });
        assert_eq!(
            moved_details(&detached, source.clone()),
            json!({
                "details_blob": source,
                "status": "detached",
                "job": job,
                "outcome_unknown": false,
            })
        );
        let oversized = json!({
            "exit_code": "1",
            "outcome_unknown": null,
            "timed_out": "yes",
            "output_limit": [true],
            "status": "x".repeat(65),
            "job": 7,
            "artifact_version": {"path": "x".repeat(8192)},
            "display": {"note": "x".repeat(MAX_TOOL_DISPLAY_BYTES)},
        });
        assert_eq!(
            moved_details(&oversized, source.clone()),
            json!({"details_blob": source})
        );
        assert_eq!(
            moved_details(&json!({"display": [1]}), source.clone()),
            json!({"details_blob": source})
        );
    }
}
