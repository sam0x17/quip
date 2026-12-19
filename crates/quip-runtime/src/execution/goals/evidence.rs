//! Durable evidence derived from an attempt's native tools and final message.

use super::permissions::{PermissionView, capability};
use super::*;
use quip_agent::goals::{
    ArtifactId, ArtifactVersion, AttemptDirective, CompletionContext, CompletionProposal,
    ConsumedDependencyChange, ConsumedResult, CriterionCompletion, CriterionEvidence,
    DependencyState, EvidenceBasis, EvidenceId, ToolObservation,
};
use serde::Deserialize;
use std::{
    collections::{BTreeMap, BTreeSet},
    fs::OpenOptions,
    io::{Read, Seek, SeekFrom},
    os::unix::fs::{MetadataExt, OpenOptionsExt},
    path::Path,
};

const REPORT_START: &str = "```quip-goal\n";
const REPORT_END: &str = "\n```";
const MAX_REPORT_BYTES: usize = 65_536;
const MAX_VERIFICATION_BYTES: usize = 16_384;
const MAX_RECENT_CHECKS: usize = 32;
const MISSING_CHECK: &str = "reported verification has no settled shell receipt";
const FAILED_CHECK: &str = "reported verification failed or preceded the latest file change";
const REQUIRED_CHECK: &str = "workspace changes require a successful verification command";

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Report {
    revision: Revision,
    /// Every criterion's assessment. Only a report that names what the
    /// work needs may leave it out.
    #[serde(default)]
    criteria: Option<BTreeMap<CriterionId, CriterionReport>>,
    #[serde(default)]
    limitations: Vec<String>,
    /// What the work needs that the agent permissions keep from it, by
    /// capability key, such as `shell`.
    #[serde(default)]
    needs: Vec<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CriterionReport {
    assessment: String,
    #[serde(default)]
    checks: Checks,
}

#[derive(Deserialize)]
#[serde(untagged, deny_unknown_fields)]
enum Checks {
    Exact(Vec<String>),
    Recent { last: usize },
}

impl Default for Checks {
    fn default() -> Self {
        Self::Exact(Vec::new())
    }
}

#[derive(Serialize)]
pub(super) struct Audit {
    node: NodeId,
    observations: CompletionContext,
    files: BTreeMap<ArtifactId, PathBuf>,
    assessments: BTreeMap<CriterionId, String>,
    verification: Vec<CheckedOutcome>,
    #[serde(skip_serializing_if = "Option::is_none")]
    rejected: Option<String>,
    /// The rejection is for verification the shell gives.
    #[serde(skip)]
    unverified: bool,
}

#[derive(Clone, Serialize)]
struct CheckedOutcome {
    command: String,
    invocation: ToolInvocationId,
    sequence: EventSequence,
    passed: bool,
}

#[derive(Clone, Deserialize)]
struct FileVersion {
    path: PathBuf,
    sha256: [u8; 32],
    revision: [u64; 2],
    changed_at: [i64; 2],
    content_changed: Option<bool>,
}

#[derive(Default)]
struct Observations {
    files: BTreeMap<PathBuf, (FileVersion, EventSequence)>,
    checks: ShellChecks,
    unknown: BTreeSet<ToolInvocationId>,
    /// What the agent permissions in settings refused calls, in order.
    refused: Vec<AgentCapability>,
}

#[derive(Default)]
struct ShellChecks {
    // An exact command names its latest outcome. A suffix counts every
    // invocation, even repeats, denials and unusable command arguments.
    exact: BTreeMap<String, CheckedOutcome>,
    recent: BTreeMap<EventSequence, Option<CheckedOutcome>>,
}

impl ShellChecks {
    fn observe(&mut self, tool: &ToolInvocation, sequence: EventSequence) {
        let receipt = tool
            .arguments
            .get("command")
            .and_then(|v| v.as_str())
            .filter(|s| s.len() <= MAX_VERIFICATION_BYTES && !s.trim().is_empty())
            .map(|command| CheckedOutcome {
                command: command.to_owned(),
                invocation: tool.id,
                sequence,
                passed: tool.outcome.as_ref().is_some_and(|outcome| {
                    !outcome.is_error
                        && outcome.structured_content["exit_code"] == 0
                        && outcome.structured_content["output_complete"] == true
                        && outcome.structured_content["outcome_unknown"] == false
                }),
            });
        if let Some(outcome) = &receipt
            && self
                .exact
                .get(&outcome.command)
                .is_none_or(|prior| prior.sequence < sequence)
        {
            self.exact.insert(outcome.command.clone(), outcome.clone());
        }
        // Tools are paged by ID, which need not match settlement order.
        self.recent.insert(sequence, receipt);
        if self.recent.len() > MAX_RECENT_CHECKS {
            let _ = self.recent.pop_first();
        }
    }

    fn verify(
        &self,
        citation: &Checks,
        newest_file: EventSequence,
        required: bool,
        cited: &mut BTreeSet<ToolInvocationId>,
        audit: &mut Vec<CheckedOutcome>,
    ) -> std::result::Result<(), &'static str> {
        let mut verify = |receipt: Option<&CheckedOutcome>| {
            let outcome = receipt.ok_or(MISSING_CHECK)?;
            // Several criteria can name the same suffix. Copy each full
            // command to the audit once, even for a very short citation.
            if cited.insert(outcome.invocation) {
                audit.push(outcome.clone());
            }
            if !outcome.passed || outcome.sequence <= newest_file {
                return Err(FAILED_CHECK);
            }
            Ok(())
        };
        match citation {
            Checks::Exact(commands) => {
                if required && commands.is_empty() {
                    return Err(REQUIRED_CHECK);
                }
                for command in commands {
                    verify(self.exact.get(command))?;
                }
            }
            Checks::Recent { last } => {
                if *last == 0 || *last > self.recent.len() {
                    return Err(MISSING_CHECK);
                }
                for receipt in self.recent.values().skip(self.recent.len() - last) {
                    verify(receipt.as_ref())?;
                }
            }
        }
        Ok(())
    }
}

/// The settlement of `run`, the goal's attempt. Work that the settings
/// held back (see [`super::permissions`]) blocks on the permission instead
/// of being charged; `permissions` is what the session may use, as of the
/// attempt's last check and now. A final transient model failure is the
/// exception: it is charged as an attempt without progress even when the
/// settings refused one of the attempt's calls, and it never blocks on the
/// permission, so its third in a row blocks the goal with `NoProgress`, which
/// granting the permission does not lift.
pub(super) fn settle(
    tx: &GoalTransaction<'_>,
    blobs: &BlobStore,
    goal: &Goal,
    run: &Run,
    engine_available: bool,
    permissions: &PermissionView,
    now: TimestampMs,
) -> StoreResult<(ProgressSnapshot, AttemptDirective, Option<Audit>)> {
    let attempt = goal
        .attempt()
        .ok_or_else(|| StoreError::Corrupt("goal controller is missing its attempt".into()))?;
    let work = &goal.work()[&attempt.item];
    let mut progress = work.progress.clone();
    let mut observed = observe_tools(tx, goal.id(), run, attempt.lease, &mut progress)?;
    if let Some(&invocation) = observed.unknown.first() {
        return Ok((
            progress,
            AttemptDirective::ObserveBlocked(BlockReason::UncertainEffect { invocation }),
            None,
        ));
    }
    // A steering reply or a setup report can be plain prose. Recheck
    // the dependency established by a proposal without a wait tool.
    let interrupted_wait = || -> StoreResult<Option<WaitReason>> {
        if let Some(session) = work.interrupted_child
            && tx.unresolved_goal_children(goal.id())?.contains(&session)
        {
            return Ok(Some(WaitReason::Child { session }));
        }
        Ok(None)
    };
    // Starting the engine must not release an unrelated child, answer or
    // job wait. Settlement consumes interrupted_child, so preserve the
    // dependency here even when interrupted before provider admission.
    if (run.state == RunState::Blocked && run.reason.as_deref() == Some(ENGINE_DISABLED_RUN_REASON))
        || (run.state == RunState::Interrupted && !engine_available)
    {
        // Steering can already have left the queue before the engine
        // stopped. Its first reply takes precedence over the old wait.
        let dependency = pending(tx, run.session_id)?.or(interrupted_wait()?);
        let reason = match dependency {
            Some(reason) if !tx.goal_run_awaits_reply(goal.id(), run)? => reason,
            _ => WaitReason::EngineDisabled,
        };
        return Ok((progress, AttemptDirective::Wait(reason), None));
    }
    // A stop racing the final failure can leave a paused run with
    // a provider deadline. The controller keeps the pause uncharged.
    if matches!(run.state, RunState::Blocked | RunState::Paused) {
        // A model request that kept failing transiently, after the retries
        // the policy allowed, is an attempt without progress rather than a
        // dependency the user must resolve, so the goal backs off and tries
        // again, and blocks only after three such attempts. Work the attempt
        // left pending still decides what it did first, as for any other
        // ending.
        if let Some(error) = transient_failure(run) {
            let directive = AttemptDirective::TransientFailure {
                error,
                retry_not_before: run
                    .model_retry
                    .as_ref()
                    .and_then(quip_types::ModelRetry::retry_not_before),
                pending: pending(tx, run.session_id)?.or(interrupted_wait()?),
            };
            return Ok((progress, directive, None));
        }
    }
    if run.state == RunState::Blocked {
        return Ok((
            progress,
            AttemptDirective::ObserveBlocked(dependency(
                run.reason
                    .clone()
                    .unwrap_or_else(|| "the goal turn was blocked".into()),
            )),
            None,
        ));
    }
    if let Some(reason) = pending(tx, run.session_id)? {
        return Ok((progress, AttemptDirective::Wait(reason), None));
    }
    let refused = std::mem::take(&mut observed.refused);
    let mut directive = AttemptDirective::Continue;
    let mut proof = None;
    if run.state == RunState::Completed
        && let Some(node) = tx.completed_goal_message(goal.id(), attempt.lease)?
        && let Some(report) = report(blobs, &node)?
    {
        // The model cannot go on without what the settings turned off, with
        // or without progress.
        if let Some(reason) = permissions.needs(&report.needs) {
            return Ok((progress, AttemptDirective::ObserveBlocked(reason), None));
        }
        if report.criteria.is_some() {
            let requires_checks = !observed.files.is_empty()
                || progress
                    .tool_observations
                    .iter()
                    .any(|item| matches!(item, ToolObservation::Effect(_)));
            let (proposal, audit) = evaluate(
                goal,
                observed,
                node.id,
                report,
                requires_checks,
                tx.unresolved_goal_children(goal.id())?,
            );
            if let Some(&child) = audit.observations.unresolved_required_children.first() {
                return Ok((
                    progress,
                    AttemptDirective::Wait(WaitReason::Child { session: child }),
                    Some(audit),
                ));
            }
            // Changes that only the shell can verify wait for it.
            if audit.unverified
                && let Some(reason) = permissions.unverified()
            {
                return Ok((
                    progress,
                    AttemptDirective::ObserveBlocked(reason),
                    Some(audit),
                ));
            }
            directive = proposal;
            proof = Some(audit);
        }
    }
    if matches!(directive, AttemptDirective::Continue)
        && let Some(reason) = interrupted_wait()?
    {
        directive = AttemptDirective::Wait(reason);
    }
    let directive =
        permissions.instead_of_charge(goal, attempt.lease, &progress, directive, &refused, now)?;
    Ok((progress, directive, proof))
}

/// What the attempt's chat still waits for, which decides what the attempt
/// did before anything is charged: an agent wait it registered, then a
/// command it left running in the background, whose exit arrives as mail.
fn pending(tx: &GoalTransaction<'_>, session: SessionId) -> StoreResult<Option<WaitReason>> {
    if let Some(wait) = tx.agent_wait(session)? {
        return Ok(Some(match wait {
            AgentWait::Timer { .. } => WaitReason::Timer,
            AgentWait::Child { agent_id, .. } => WaitReason::Child { session: agent_id },
            AgentWait::Answer { correlation_id, .. } => WaitReason::AgentAnswer { correlation_id },
        }));
    }
    Ok(tx.running_job(session)?.map(|job| WaitReason::Job { job }))
}

/// The model failure that blocked `run` after its retries, when the last
/// failure was transient: the diagnostic, then ` (after 1 retry)` or
/// ` (after N retries)` when any were made, within
/// [`MAX_RETRY_ERROR_BYTES`]. `None` for any other block.
fn transient_failure(run: &Run) -> Option<String> {
    let retry = run.model_retry.as_ref().filter(|retry| {
        matches!(
            retry.status,
            ModelRetryStatus::Failed {
                final_transient: true,
                ..
            }
        )
    })?;
    let retries = match retry.attempt {
        0 => String::new(),
        1 => " (after 1 retry)".to_owned(),
        attempts => format!(" (after {attempts} retries)"),
    };
    // The diagnostic gives way to the count, which says what was tried.
    let mut end = retry
        .error
        .len()
        .min(MAX_RETRY_ERROR_BYTES.saturating_sub(retries.len()));
    while !retry.error.is_char_boundary(end) {
        end -= 1;
    }
    Some(format!("{}{retries}", &retry.error[..end]))
}

fn observe_tools(
    tx: &GoalTransaction<'_>,
    goal: GoalId,
    run: &Run,
    lease: RunLease,
    progress: &mut ProgressSnapshot,
) -> StoreResult<Observations> {
    let mut observed = Observations::default();
    let start = tx.goal_attempt_start_sequence(goal, lease)?;
    let mut after = None;
    loop {
        let tools = tx.list_run_tools(run.id, after, 128)?;
        if tools.is_empty() {
            break;
        }
        for tool in tools {
            after = Some(tool.id);
            match tool.state {
                ToolState::OutcomeUnknown => {
                    observed.unknown.insert(tool.id);
                    continue;
                }
                ToolState::Prepared | ToolState::Started => continue,
                ToolState::Settled => {}
            }
            // Count refused and malformed shell outcomes too. Omitting one
            // would silently shift a relative reference onto an older call.
            if tool.name == "bash" {
                let sequence = tx.tool_settlement_sequence(&tool)?;
                if sequence > start {
                    observed.checks.observe(&tool, sequence);
                }
            }
            let Some(outcome) = &tool.outcome else {
                continue;
            };
            if outcome.is_error
                && let Some(capability) = settings_refusal(&outcome.structured_content)
            {
                if !observed.refused.contains(&capability) {
                    observed.refused.push(capability);
                }
                continue;
            }
            match tool.name.as_str() {
                "agent_result" if !outcome.is_error => {
                    observe_child_result(
                        tx,
                        goal,
                        run.session_id,
                        &outcome.structured_content,
                        progress,
                    )?;
                }
                "write" | "edit" if !outcome.is_error => {
                    let Some(version) = outcome
                        .structured_content
                        .get("artifact_version")
                        .and_then(|v| serde_json::from_value::<FileVersion>(v.clone()).ok())
                    else {
                        continue;
                    };
                    let stamp = tx.tool_settlement_sequence(&tool)?;
                    if version.content_changed == Some(true) {
                        progress
                            .tool_observations
                            .insert(ToolObservation::Effect(digest(&(
                                "native_file_version",
                                &version.path,
                                &version.sha256,
                            ))?));
                    }
                    if observed
                        .files
                        .get(&version.path)
                        .is_none_or(|(_, prior)| *prior < stamp)
                    {
                        observed
                            .files
                            .insert(version.path.clone(), (version, stamp));
                    }
                }
                "read" | "grep" | "ls" | "find"
                    if !outcome.is_error && tool.effect == EffectKind::ReadOnly =>
                {
                    progress
                        .tool_observations
                        .insert(ToolObservation::Fact(digest(&(
                            "native_observation",
                            &tool.name,
                            &tool.arguments,
                            &outcome.content,
                        ))?));
                }
                _ => {}
            }
        }
    }
    Ok(observed)
}

/// The capability that the agent permissions in settings refused a call,
/// from its result's `permission_denied`. A refusal by settings that cannot
/// be read is not one: that work waits for the file instead.
fn settings_refusal(content: &serde_json::Value) -> Option<AgentCapability> {
    let denied = content.get("permission_denied")?;
    if denied.get("source")?.as_str()? != "settings" {
        return None;
    }
    capability(denied.get("capability")?.as_str()?)
}

fn observe_child_result(
    tx: &GoalTransaction<'_>,
    goal: GoalId,
    parent: SessionId,
    outcome: &serde_json::Value,
    progress: &mut ProgressSnapshot,
) -> StoreResult<()> {
    let Ok((id, state, _, result)) =
        serde_json::from_value::<(AgentId, AgentState, Option<String>, Option<AgentResult>)>(
            outcome.clone(),
        )
    else {
        return Ok(());
    };
    let Some(child) = tx.coordinated_child(id)? else {
        return Ok(());
    };
    if child.parent_id != parent
        || child.parent_goal != Some(goal)
        || child.state != state
        || child.result != result
    {
        return Ok(());
    }
    let to = match state {
        AgentState::Complete => DependencyState::Complete,
        AgentState::Failed => DependencyState::Failed,
        AgentState::Cancelled => DependencyState::Cancelled,
        _ => return Ok(()),
    };
    let dependency = DependencyId(id.0.as_u128() as u64);
    progress
        .dependency_changes
        .insert(ConsumedDependencyChange {
            dependency,
            from: DependencyState::Waiting,
            to,
        });
    if let Some(result) = result.filter(|result| {
        result.commit.is_some()
            || result.diff.is_some()
            || !result.checks.is_empty()
            || !result.changed_paths.is_empty()
    }) {
        progress.results.insert(ConsumedResult {
            dependency,
            result: digest(&(
                result.commit,
                result.diff,
                result.checks,
                result.changed_paths,
                result.unresolved,
            ))?,
        });
    }
    Ok(())
}

/// Read only the most recent settlement, looking through a single user
/// resume of the same exhausted item. Only fixed instructions reach the
/// prompt, never paths, shell commands or model-supplied report text.
pub(super) fn completion_feedback(
    store: &Store,
    blobs: &BlobStore,
    previous: &GoalRecord,
) -> Option<&'static str> {
    #[derive(Deserialize)]
    struct Prior {
        proof: Option<Rejection>,
        kind: Option<String>,
        retry_item: Option<WorkItemId>,
    }
    #[derive(Deserialize)]
    struct Rejection {
        rejected: String,
    }

    if previous.revision <= 1 {
        return None;
    }
    let read = |revision: &GoalRevision| -> Option<Prior> {
        let reader = blobs.open_reader(revision.detail.as_ref()?).ok()?;
        serde_json::from_reader(std::io::BufReader::new(reader)).ok()
    };
    let mut prior = read(&store.goal_revision(previous.id, previous.revision).ok()?)?;
    if prior.kind.as_deref() == Some("resumed") {
        let retry = prior.retry_item?;
        let before = store
            .goal_revision(previous.id, previous.revision - 1)
            .ok()?;
        if before.goal.checkpoint.status != GoalStatusKind::Blocked
            || !matches!(read_goal(blobs, &before.goal).ok()?.status(crate::now_ms()),
                GoalStatus::Blocked { block: quip_agent::goals::GoalBlock::NoProgress { item } }
                    if item == retry)
        {
            return None;
        }
        prior = read(&before)?;
    }
    Some(match prior.proof?.rejected.as_str() {
        MISSING_CHECK | FAILED_CHECK | REQUIRED_CHECK => {
            "Quip rejected your completion report. Run the relevant check again now in a separate bash call after your final change. Use the direct check without a filter that could hide failure. Wait for success and cite it with \"checks\":{\"last\":1}. Earlier attempts do not count. If using a command list, copy the entire command exactly, including any directory change or prefix. Do not repeat completed edits."
        }
        "each criterion needs a concise assessment" => {
            "Quip rejected your completion report. Give each criterion a concise assessment, verify any changes again and submit the corrected report."
        }
        reason if reason.ends_with(" changed after it was written") => {
            "Quip rejected your completion report because a file changed after it was written. Inspect its current contents. Finish any necessary edits or formatting before verification. Run the direct check in this attempt and cite its successful bash call with \"checks\":{\"last\":1}."
        }
        _ => {
            "Quip rejected your completion report. Inspect the current files, verify the result again and submit a corrected report."
        }
    })
}

fn evaluate(
    goal: &Goal,
    observed: Observations,
    node: NodeId,
    report: Report,
    requires_checks: bool,
    unresolved_children: Vec<AgentId>,
) -> (AttemptDirective, Audit) {
    let mut audit = Audit {
        node,
        observations: CompletionContext {
            unsettled_effects: observed.unknown,
            unresolved_required_children: unresolved_children.into_iter().collect(),
            ..CompletionContext::default()
        },
        files: BTreeMap::new(),
        assessments: BTreeMap::new(),
        verification: Vec::new(),
        rejected: None,
        unverified: false,
    };
    let mut proposal = CompletionProposal {
        criteria_revision: report.revision,
        criteria: BTreeMap::new(),
        limitations: report.limitations,
    };
    let newest_file = observed
        .files
        .values()
        .map(|(_, sequence)| *sequence)
        .max()
        .unwrap_or(0);
    for (path, (file, sequence)) in &observed.files {
        match verify_file(path, file, *sequence) {
            Some(artifact) => {
                if audit
                    .observations
                    .artifacts
                    .insert(artifact.0, artifact.1)
                    .is_some()
                {
                    audit.rejected = Some("artifact identities collided".into());
                    break;
                }
                audit.files.insert(artifact.0, path.clone());
            }
            None => {
                audit.rejected = Some(format!("{} changed after it was written", path.display()));
                break;
            }
        }
    }
    let mut cited = BTreeSet::new();
    for (criterion, summary) in report.criteria.unwrap_or_default() {
        if audit.rejected.is_some() {
            break;
        }
        if summary.assessment.trim().is_empty() || summary.assessment.len() > 4_096 {
            audit.rejected = Some("each criterion needs a concise assessment".into());
            break;
        }
        if let Err(reason) = observed.checks.verify(
            &summary.checks,
            newest_file,
            requires_checks,
            &mut cited,
            &mut audit.verification,
        ) {
            audit.rejected = Some(reason.into());
            audit.unverified = true;
            break;
        }
        let id = EvidenceId(criterion.0);
        audit
            .assessments
            .insert(criterion, summary.assessment.clone());
        let basis = if audit.observations.artifacts.is_empty() {
            EvidenceBasis::AgentAssessment {
                statement: summary.assessment,
            }
        } else {
            EvidenceBasis::ArtifactInspection {
                artifacts: audit.observations.artifacts.clone(),
            }
        };
        audit.observations.evidence.insert(
            id,
            CriterionEvidence {
                criteria_revision: goal.criteria().revision,
                criterion,
                met: true,
                basis,
            },
        );
        proposal.criteria.insert(
            criterion,
            CriterionCompletion {
                evidence: BTreeSet::from([id]),
                checks: BTreeMap::new(),
            },
        );
    }
    if audit.rejected.is_some() {
        proposal.criteria.clear();
    }
    (
        AttemptDirective::ProposeCompletion {
            proposal,
            context: audit.observations.clone(),
        },
        audit,
    )
}

fn verify_file(
    path: &Path,
    expected: &FileVersion,
    sequence: EventSequence,
) -> Option<(ArtifactId, ArtifactVersion)> {
    let mut file = OpenOptions::new()
        .read(true)
        .custom_flags((rustix::fs::OFlags::NOFOLLOW | rustix::fs::OFlags::NONBLOCK).bits() as i32)
        .open(path)
        .ok()?;
    let current = file.metadata().ok()?;
    if !current.is_file()
        || [current.dev(), current.ino()] != expected.revision
        || [current.ctime(), current.ctime_nsec()] != expected.changed_at
    {
        return None;
    }
    let mut hasher = Sha256::new();
    let mut reader = (&mut file).take(current.len().saturating_add(1));
    let mut buffer = [0; 16 * 1024];
    loop {
        let bytes = reader.read(&mut buffer).ok()?;
        if bytes == 0 {
            break;
        }
        hasher.update(&buffer[..bytes]);
    }
    let digest: [u8; 32] = hasher.finalize().into();
    let latest = file.metadata().ok()?;
    if digest != expected.sha256
        || [latest.ctime(), latest.ctime_nsec()] != expected.changed_at
        || [latest.dev(), latest.ino()] != expected.revision
    {
        return None;
    }
    use std::os::unix::ffi::OsStrExt;
    let path_hash = Sha256::digest(path.as_os_str().as_bytes());
    let id = ArtifactId(u64::from_be_bytes(path_hash[..8].try_into().ok()?));
    Some((
        id,
        ArtifactVersion {
            revision: sequence,
            digest: Digest(digest),
        },
    ))
}

fn digest(value: &impl Serialize) -> StoreResult<Digest> {
    Ok(Digest(Sha256::digest(serde_json::to_vec(value)?).into()))
}

fn report(blobs: &BlobStore, node: &ConversationNode) -> StoreResult<Option<Report>> {
    let NodePayload::Message(message) = &node.payload else {
        return Ok(None);
    };
    if message
        .content
        .iter()
        .any(|block| matches!(block, ContentBlock::ToolCall { .. }))
    {
        return Ok(None);
    }
    let text = message
        .content
        .iter()
        .rev()
        .find_map(|block| match block {
            ContentBlock::Text { text, .. } => Some(Ok(text.clone())),
            ContentBlock::TextBlob {
                source,
                kind: TextBlobKind::Text,
                ..
            } => Some(
                blobs
                    .open_reader(source)
                    .and_then(|reader| tail(reader, source.byte_length)),
            ),
            _ => None,
        })
        .transpose()?;
    let Some(text) = text else {
        return Ok(None);
    };
    Ok(parse_report(&text))
}

fn parse_report(text: &str) -> Option<Report> {
    let text = text.trim_end().strip_suffix(REPORT_END)?;
    let (start, fence) = [REPORT_START, "```json\n"]
        .into_iter()
        .filter_map(|fence| text.rfind(fence).map(|start| (start, fence)))
        .max_by_key(|&(start, _)| start)?;
    let generic = fence != REPORT_START;
    let body = &text[start + fence.len()..];
    // Some models use the standard JSON fence even when the body
    // follows the protocol. Never infer permission requests or accept
    // a bare assessment from an ordinary code example.
    if generic && start != 0 && !text[..start].ends_with('\n') {
        return None;
    }
    if body.len() > MAX_REPORT_BYTES {
        return None;
    }
    let report: Report = serde_json::from_str(body).ok()?;
    if generic
        && (!report.needs.is_empty()
            || !report.criteria.as_ref()?.values().any(|c| match &c.checks {
                Checks::Recent { .. } => true,
                Checks::Exact(commands) => !commands.is_empty(),
            }))
    {
        return None;
    }
    (report.criteria.is_some() || !report.needs.is_empty()).then_some(report)
}

fn tail(mut file: impl Read + Seek, size: u64) -> StoreResult<String> {
    let tail_bytes = (MAX_REPORT_BYTES + REPORT_START.len() + REPORT_END.len() + 256) as u64;
    file.seek(SeekFrom::Start(size.saturating_sub(tail_bytes)))?;
    let mut bytes = Vec::new();
    file.take(tail_bytes).read_to_end(&mut bytes)?;
    Ok(String::from_utf8_lossy(&bytes).into_owned())
}

pub(super) fn instructions() -> &'static str {
    concat!(
        "\nWork on the objective and verify the result using the available tools. ",
        "Take one concrete step at a time. Use tools early and split large changes into small, independently verifiable edits. ",
        "After the work is complete, end a final assistant message exactly like this:\n",
        "```quip-goal\n{\"revision\":1,\"criteria\":{\"1\":{\"assessment\":\"What passed and how you checked it\",",
        "\"checks\":{\"last\":1}}},\"limitations\":[]}\n```\n",
        "Use the current revision shown above and include every criterion. ",
        "After all edits and formatting, run the relevant checks in this attempt, one direct bash call per check. Avoid output filters that can hide failure. ",
        "Run final checks in the foreground. A detached job is not a completed check. After it ends, obtain fresh verification in this attempt without repeating side effects. ",
        "Use last for the final 1 to 32 bash calls in this attempt. All must have succeeded. For two checks, use \"checks\":{\"last\":2}. ",
        "Alternatively, list each entire command exactly, including any prefix. Use \"checks\":[] only if no files changed and no executable check applies. ",
        "Keep working when the evidence does not satisfy a criterion."
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn shell(command: &str, code: u32) -> ToolInvocation {
        ToolInvocation {
            id: ToolInvocationId::new(),
            run_id: RunId::new(),
            session_id: SessionId::new(),
            call_id: "check".into(),
            name: "bash".into(),
            arguments: serde_json::json!({"command": command}),
            effect: EffectKind::Mutating,
            state: ToolState::Settled,
            process: None,
            result_node_id: None,
            outcome: Some(ToolOutcome {
                content: Vec::new(),
                is_error: code != 0,
                structured_content: serde_json::json!({
                    "exit_code":code, "output_complete":true, "outcome_unknown":false
                }),
            }),
        }
    }

    #[test]
    fn standard_json_fence_requires_a_terminal_report_with_verification() {
        let report = concat!(
            "```json\n",
            r#"{"revision":1,"criteria":{"1":{"assessment":"Five tests passed","checks":{"last":1}}},"limitations":[]}"#,
            "\n```"
        );
        assert!(parse_report(&format!("Finished.\n{report}\n")).is_some());
        assert!(parse_report(&report.replace(r#"{"last":1}"#, r#"["cargo test"]"#)).is_some());
        for other in [
            format!("Example: {report}"),
            format!("{report}\nEnd of example."),
            format!("````markdown\n{report}\n````"),
            report.replace("json", "rust"),
            report.replace("revision", "version"),
            report.replace(r#"{"last":1}"#, "[]"),
            report.replace(r#""limitations":[]"#, r#""needs":["shell"]"#),
        ] {
            assert!(parse_report(&other).is_none(), "{other}");
        }
    }

    #[test]
    fn recent_checks_include_failures_and_duplicates_in_settlement_order() {
        let mut checks = ShellChecks::default();
        let command = "cd project && cargo test";
        let first = shell(command, 0);
        let failed = shell(command, 1);
        let retry = shell(command, 0);
        checks.observe(&retry, 30);
        checks.observe(&first, 10);
        checks.observe(&failed, 20);
        let mut audit = Vec::new();
        let mut cited = BTreeSet::new();
        let mut verify = |citation: Checks, newest| {
            checks.verify(&citation, newest, true, &mut cited, &mut audit)
        };
        assert_eq!(verify(Checks::Recent { last: 3 }, 0), Err(FAILED_CHECK));
        assert_eq!(verify(Checks::Recent { last: 1 }, 30), Err(FAILED_CHECK));
        assert_eq!(verify(Checks::Recent { last: 1 }, 29), Ok(()));
        assert_eq!(verify(Checks::Exact(vec![command.into()]), 29), Ok(()));
        assert_eq!(
            verify(Checks::Exact(vec!["cargo test".into()]), 0),
            Err(MISSING_CHECK)
        );
        assert_eq!(audit.len(), 3);
        assert_eq!(audit[0].invocation, first.id);
        assert_eq!(audit[1].invocation, failed.id);
        assert!(!audit[1].passed);
        assert_eq!(audit[2].invocation, retry.id);
        assert_eq!(audit[2].sequence, 30);
        assert_eq!(audit[2].command, command);
    }

    #[test]
    fn recent_checks_never_fall_back_to_older_successes() {
        let verify = |checks: &ShellChecks, last| {
            checks.verify(
                &Checks::Recent { last },
                0,
                false,
                &mut BTreeSet::new(),
                &mut Vec::new(),
            )
        };
        let mut checks = ShellChecks::default();
        assert_eq!(verify(&checks, 0), Err(MISSING_CHECK));
        assert_eq!(verify(&checks, 1), Err(MISSING_CHECK));
        for i in 1..=MAX_RECENT_CHECKS + 1 {
            checks.observe(&shell("verify", 0), i as u64);
        }
        assert_eq!(verify(&checks, MAX_RECENT_CHECKS), Ok(()));
        assert_eq!(verify(&checks, MAX_RECENT_CHECKS + 1), Err(MISSING_CHECK));
        let mut sequence = MAX_RECENT_CHECKS as u64 + 1;
        for (key, value) in [
            ("exit_code", serde_json::json!(7)),
            ("output_complete", serde_json::json!(false)),
            ("outcome_unknown", serde_json::json!(true)),
        ] {
            let mut tool = shell("verify", 0);
            tool.outcome.as_mut().unwrap().structured_content[key] = value;
            sequence += 1;
            checks.observe(&tool, sequence);
            assert_eq!(verify(&checks, 1), Err(FAILED_CHECK));
        }
        assert_eq!(
            checks.verify(
                &Checks::Exact(vec!["verify".into()]),
                0,
                true,
                &mut BTreeSet::new(),
                &mut Vec::new()
            ),
            Err(FAILED_CHECK)
        );
        let mut denied = shell("verify", 0);
        denied.outcome.as_mut().unwrap().is_error = true;
        checks.observe(&denied, sequence + 1);
        assert_eq!(verify(&checks, 1), Err(FAILED_CHECK));
        checks.observe(
            &shell(&"x".repeat(MAX_VERIFICATION_BYTES + 1), 0),
            sequence + 2,
        );
        assert_eq!(verify(&checks, 1), Err(MISSING_CHECK));
        for invalid in [
            r#"{"last":1,"skip":1}"#,
            r#"{"last":-1}"#,
            r#"{"last":"1"}"#,
            r#"[1]"#,
        ] {
            assert!(serde_json::from_str::<Checks>(invalid).is_err());
        }
    }

    fn blocked(model_retry: Option<ModelRetry>) -> Run {
        Run {
            id: RunId::new(),
            session_id: SessionId::new(),
            branch_id: BranchId::new(),
            epoch: 2,
            state: RunState::Blocked,
            reason: Some("Backend: Service Unavailable".into()),
            pause_requested: false,
            pause_reason: None,
            final_response: None,
            attempt_started_at: None,
            model_retry,
        }
    }

    fn retry(attempt: u32, error: &str, final_transient: bool) -> Option<ModelRetry> {
        Some(ModelRetry {
            attempt,
            max_attempts: 2,
            cause: final_transient.then_some(TransientCause::ServerError),
            error: error.into(),
            status: ModelRetryStatus::Failed {
                final_transient,
                retry_not_before: None,
            },
        })
    }

    /// The failure a goal keeps says how many retries came before it, and
    /// the count survives a diagnostic at the record's limit.
    #[test]
    fn a_transient_failure_names_the_retries_before_it() {
        let failure = |attempt| transient_failure(&blocked(retry(attempt, "Bad Gateway", true)));
        assert_eq!(failure(0).as_deref(), Some("Bad Gateway"));
        assert_eq!(failure(1).as_deref(), Some("Bad Gateway (after 1 retry)"));
        assert_eq!(failure(2).as_deref(), Some("Bad Gateway (after 2 retries)"));
        assert_eq!(
            failure(10).as_deref(),
            Some("Bad Gateway (after 10 retries)")
        );

        let long = "é".repeat(MAX_RETRY_ERROR_BYTES / 2);
        let kept = transient_failure(&blocked(retry(2, &long, true))).unwrap();
        assert!(kept.len() <= MAX_RETRY_ERROR_BYTES, "{}", kept.len());
        assert!(kept.ends_with("é (after 2 retries)"), "{kept}");
    }

    /// Only a final transient failure is one: a lasting failure, a
    /// cancelled or interrupted retry, and a block without a record are
    /// not.
    #[test]
    fn other_blocks_are_not_transient_failures() {
        assert_eq!(transient_failure(&blocked(None)), None);
        assert_eq!(
            transient_failure(&blocked(retry(1, "Unauthorized", false))),
            None
        );
        for status in [
            ModelRetryStatus::Cancelled,
            ModelRetryStatus::Interrupted,
            ModelRetryStatus::Unknown,
        ] {
            let mut record = retry(1, "Bad Gateway", true);
            record.as_mut().unwrap().status = status;
            assert_eq!(transient_failure(&blocked(record)), None);
        }
    }
}
