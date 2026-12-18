//! Daemon side of Claude Code and Codex exports: reading a settled branch,
//! fitting it to the target's capacity, rendering it with the session
//! writers and staging the bytes for the client.
//!
//! The daemon never opens a Claude Code or Codex path. The client resolved
//! the target from the user's configuration and writes the file itself.
//! Nothing is written to the journal. External ids derive from the command
//! id and timestamps from the request's creation time, so a repeated
//! request renders the same bytes, and a dry run plans exactly what the
//! export writes.

use crate::{
    execution::{protocol, store_error},
    interchange::{secrets, valid_cwd},
    transfer::{StagedFile, TransferServices, blocking},
};
use quip_agent::interchange::{
    export::{
        ExportDocument, ExportError, ExportRequest, RenderedExport, blank_name, chat_label,
        claude_title, drop_in_flight_step, item_allowance, render_export, strip_model_prefix,
    },
    plan::Plan,
};
use quip_external_session::{claude::write as claude, codex::write as codex};
use quip_store::Store;
use quip_types::*;
use sha2::{Digest, Sha256};

type Reply<T> = std::result::Result<T, ProtocolError>;

/// Nodes read per page while loading a branch.
const PAGE: u32 = 1_000;

/// The originator recorded in a Codex rollout's `session_meta`.
const CODEX_ORIGINATOR: &str = "quip";

fn invalid(message: impl Into<String>) -> ProtocolError {
    protocol(ErrorCode::InvalidRequest, message)
}

fn internal(error: impl std::fmt::Display) -> ProtocolError {
    protocol(ErrorCode::Internal, error.to_string())
}

/// A field the client resolved, held to a bounded single line.
fn label_ok(value: &str, max: usize) -> bool {
    !value.trim().is_empty() && value.len() <= max && !value.chars().any(char::is_control)
}

fn validate(request: &ExternalExportRequest) -> Reply<()> {
    if !valid_cwd(request.target.cwd()) {
        return Err(invalid(
            "an export requires an absolute bounded working directory",
        ));
    }
    let optional = |value: &Option<String>, max| value.as_deref().is_none_or(|v| label_ok(v, max));
    let target_ok = match &request.target {
        ExternalTarget::Antigravity { .. } => {
            request.capacity.counter == TokenCounter::QuipConservative
                && request.capacity.source == CapacitySource::User
                && (MIN_USABLE_TOKENS..=MAX_BUDGET_TOKENS).contains(&request.capacity.limit_tokens)
                && request.capacity.overhead_tokens == 0
                && request.capacity.first_turn_tokens == 0
                && request.capacity.item_cap.is_none()
                && request.capacity.image_tier.is_none()
                && request.policy.budget_tokens == Some(request.capacity.limit_tokens)
        }
        ExternalTarget::ClaudeCode {
            model,
            version,
            git_branch,
            ..
        } => optional(model, 256) && optional(version, 64) && optional(git_branch, 1_024),
        ExternalTarget::Codex {
            model_provider,
            cli_version,
            utc_offset_seconds,
            ..
        } => {
            label_ok(model_provider, 256)
                && label_ok(cli_version, 64)
                && utc_offset_seconds.unsigned_abs() <= 18 * 3_600
        }
    };
    if !target_ok {
        return Err(invalid("the export target is malformed"));
    }
    if i64::try_from(request.created_at).is_err() {
        return Err(invalid("the export's creation time is out of range"));
    }
    if !request.policy.is_valid() {
        return Err(invalid("the fill share must be from 0.2 to 0.95"));
    }
    Ok(())
}

/// The branch ending at `head`, oldest node first.
fn load_branch(store: &Store, session: SessionId, head: NodeId) -> Reply<Vec<ConversationNode>> {
    let mut nodes = Vec::new();
    let mut cursor = Some(head);
    while let Some(node) = cursor {
        let page = store
            .read_ancestry(session, node, PAGE)
            .map_err(store_error)?;
        let Some(last) = page.last() else {
            break;
        };
        cursor = last.parent;
        nodes.extend(page);
    }
    nodes.reverse();
    Ok(nodes)
}

fn hex(digest: &[u8]) -> String {
    digest.iter().map(|byte| format!("{byte:02x}")).collect()
}

/// What the client needs besides the bytes.
struct Written {
    bytes: Vec<u8>,
    external_session_id: String,
    file_name: String,
    date_dirs: Option<[String; 3]>,
}

fn write(
    request: &ExternalExportRequest,
    title: Option<String>,
    rendered: &RenderedExport,
) -> Reply<Written> {
    let created_at = i64::try_from(request.created_at)
        .map_err(|_| invalid("the export's creation time is out of range"))?;
    let key = request.command_id.0.as_bytes();
    match (&request.target, &rendered.document) {
        (ExternalTarget::Antigravity { .. }, ExportDocument::Markdown(text)) => {
            // The artifact has a local transfer ID. No native session
            // exists until the user starts one in the destination.
            Ok(Written {
                bytes: text.as_bytes().to_vec(),
                external_session_id: request.command_id.to_string(),
                file_name: format!("quip-{}.md", request.command_id),
                date_dirs: None,
            })
        }
        (
            ExternalTarget::ClaudeCode {
                cwd,
                version,
                git_branch,
                ..
            },
            ExportDocument::Claude(entries),
        ) => {
            let (session_id, ids) = claude::derived_identity(key);
            let header = claude::SessionHeader {
                session_id,
                cwd: cwd.clone(),
                version: version.clone(),
                git_branch: git_branch.clone(),
                entrypoint: claude::Entrypoint::Cli,
                single_text: claude::SingleText::String,
                title,
                started_at_ms: created_at,
                ids,
            };
            let session = claude::render(&header, entries).map_err(internal)?;
            Ok(Written {
                bytes: session.bytes,
                external_session_id: session.session_id.to_string(),
                file_name: session.file_name,
                date_dirs: None,
            })
        }
        (
            ExternalTarget::Codex {
                cwd,
                model_provider,
                cli_version,
                utc_offset_seconds,
            },
            ExportDocument::Codex(turns),
        ) => {
            let header = codex::RolloutHeader {
                thread_id: codex::derived_thread_id(created_at, key),
                cwd: cwd.clone(),
                cli_version: cli_version.clone(),
                model_provider: model_provider.clone(),
                originator: CODEX_ORIGINATOR.to_owned(),
                created_at_ms: created_at,
                utc_offset_seconds: *utc_offset_seconds,
            };
            let rollout = codex::render(&header, turns).map_err(internal)?;
            let mut dirs = rollout
                .date_dir
                .components()
                .map(|part| part.as_os_str().to_string_lossy().into_owned());
            let date_dirs = match (dirs.next(), dirs.next(), dirs.next(), dirs.next()) {
                (Some(year), Some(month), Some(day), None) => [year, month, day],
                _ => return Err(internal("the rollout's date folders are malformed")),
            };
            Ok(Written {
                bytes: rollout.bytes,
                external_session_id: rollout.thread_id.to_string(),
                file_name: rollout.file_name,
                date_dirs: Some(date_dirs),
            })
        }
        _ => Err(internal("the export rendered for another target")),
    }
}

fn budget_error(error: BudgetError, request: &ExternalExportRequest) -> ProtocolError {
    match error {
        BudgetError::TooSmall { usable, minimum } => invalid(format!(
            "The {} target is too small: its {}-token working limit leaves {usable} tokens after {} for its own context and {} for the next turn, fewer than {minimum}.",
            request.target.agent().display_name(),
            request.capacity.limit_tokens,
            request.capacity.overhead_tokens,
            request.capacity.first_turn_tokens,
        )),
        BudgetError::InvalidFill => invalid(error.to_string()),
    }
}

fn notices(
    rendered: &RenderedExport,
    agent: ExternalAgent,
    capacity: &TargetCapacity,
    in_flight: bool,
    from_chat: bool,
) -> Vec<String> {
    let mut notices = Vec::new();
    if in_flight && from_chat {
        notices.push(
            "The step making this export is not included; the export ends by saying the chat \
             was exported at that point."
                .to_owned(),
        );
    } else if in_flight {
        notices
            .push("The step that was running when the chat was read is not included.".to_owned());
    }
    // The planner's own verdict: the latest request does not fit beside the
    // smallest summary.
    let request_over = matches!(&rendered.plan, Plan::Tiered(tiered) if tiered.over_budget);
    if request_over {
        notices.push("The latest request alone exceeds the budget; it was shortened.".to_owned());
    } else if rendered.fit.estimated_tokens > rendered.fit.budget_tokens {
        notices.push(format!(
            "The export is estimated at {} tokens, over its budget of {}.",
            rendered.fit.estimated_tokens, rendered.fit.budget_tokens
        ));
    }
    if rendered.stats.items_over_cap
        && let Some(cap) = capacity.item_cap
    {
        notices.push(format!(
            "The latest turn alone holds more than {} items, the most this export allows \
             under a {cap}-item limit.",
            item_allowance(agent, cap).saturating_sub(u64::from(in_flight && from_chat))
        ));
    }
    match rendered.stats.images_omitted {
        0 => {}
        1 => notices.push("1 image was not exported; a placeholder marks it where shown.".into()),
        count => notices.push(format!(
            "{count} images were not exported; placeholders mark them where shown."
        )),
    }
    match rendered.stats.stored_omitted {
        0 => {}
        1 => notices.push(
            "1 stored file or skill was not exported; a placeholder marks it where shown.".into(),
        ),
        count => notices.push(format!(
            "{count} stored files and skills were not exported; placeholders mark them where \
             shown."
        )),
    }
    if rendered.stats.thinking_omitted > 0 {
        notices.push(format!(
            "{} thinking blocks were left out.",
            rendered.stats.thinking_omitted
        ));
    }
    notices
}

/// Renders the export a request describes and, unless it is a dry run,
/// stages its bytes.
pub(crate) async fn export(
    services: &TransferServices,
    request: ExternalExportRequest,
) -> Reply<(Option<StagedFile>, ExternalExportPrepared)> {
    validate(&request)?;
    if services.ephemeral.contains(request.session_id).await {
        return Err(invalid(
            "Ephemeral chats keep no transcript and cannot be exported.",
        ));
    }
    let database = services.database.clone();
    let staging = services.staging.clone();
    let blobs = services.blobs.clone();
    let foreign = services.foreign.clone();
    blocking(&services.permits, move || {
        let store = Store::open_snapshot(&database).map_err(store_error)?;
        let session = store.get_session(request.session_id).map_err(store_error)?;
        let head = match request.node {
            Some(node) => {
                store
                    .get_session_node(session.id, node)
                    .map_err(store_error)?;
                node
            }
            None => store
                .get_branch(session.active_branch)
                .map_err(store_error)?
                .head
                .ok_or_else(|| invalid("The chat has no conversation to export."))?,
        };
        let mut nodes = load_branch(&store, session.id, head)?;
        // A running turn's newest step may still be waiting for its tools.
        let running_here = match store.active_run(session.id).map_err(store_error)? {
            Some(run) => store.get_branch(run.branch_id).map_err(store_error)?.head == Some(head),
            None => false,
        };
        // A preview made by the chat's own tool pins the head before
        // that tool returns. Confirmation must keep the same boundary
        // even after the live branch has moved past it.
        let in_flight = (running_here || request.node.is_some()) && drop_in_flight_step(&mut nodes);
        let known = secrets(&foreign, session.environment)?;
        // An unnamed chat goes by its first request, as its picker row does.
        let first_prompt = if blank_name(&session.name) {
            store
                .session_card(session.id)
                .map_err(store_error)?
                .first_prompt
        } else {
            None
        };
        let name = chat_label(&session.name, first_prompt.as_deref());
        let agent = request.target.agent();
        let model = match &request.target {
            ExternalTarget::ClaudeCode { model, .. } => model.as_deref().map(strip_model_prefix),
            ExternalTarget::Codex { .. } | ExternalTarget::Antigravity { .. } => None,
        };
        let rendered = render_export(&ExportRequest {
            agent,
            nodes: &nodes,
            blobs: Some(&blobs),
            capacity: &request.capacity,
            policy: request.policy,
            chat_id: session.id,
            chat_name: name,
            exported_at: request.created_at,
            model,
            in_flight_excluded: in_flight,
            requested_in_chat: request.from_chat,
            secrets: &known,
        })
        .map_err(|error| match error {
            ExportError::Budget(error) => budget_error(error, &request),
            ExportError::Empty => invalid("The chat has no conversation to export."),
            ExportError::MarkdownTooLarge => invalid(error.to_string()),
        })?;
        // The same redacted single line the note names the chat by.
        let title = Some(claude_title(name, &known));
        let written = write(&request, title, &rendered)?;
        let length = written.bytes.len() as u64;
        if length > MAX_SESSION_EXPORT_BYTES {
            return Err(invalid(format!(
                "the export is larger than {} MiB",
                MAX_SESSION_EXPORT_BYTES / (1024 * 1024)
            )));
        }
        let sha256 = hex(&Sha256::digest(&written.bytes));
        let staged = if request.dry_run {
            None
        } else {
            let file = StagedFile::create(&staging).map_err(internal)?;
            file.write_all(&written.bytes).map_err(internal)?;
            Some(file)
        };
        let prepared = ExternalExportPrepared {
            agent,
            external_session_id: written.external_session_id,
            file_name: written.file_name,
            date_dirs: written.date_dirs,
            length,
            sha256,
            head,
            turns: rendered.stats.turns,
            fit: rendered.fit,
            condensed: rendered.stats.condensed,
            items: rendered.stats.items,
            redactions: rendered.stats.redactions,
            images_omitted: rendered.stats.images_omitted,
            stored_omitted: rendered.stats.stored_omitted,
            thinking_omitted: rendered.stats.thinking_omitted,
            in_flight_excluded: in_flight,
            notices: notices(
                &rendered,
                agent,
                &request.capacity,
                in_flight,
                request.from_chat,
            ),
            staged: staged.is_some(),
        };
        Ok((staged, prepared))
    })
    .await
}

#[cfg(test)]
mod tests {
    use super::*;

    fn request(target: ExternalTarget) -> ExternalExportRequest {
        ExternalExportRequest {
            command_id: CommandId::new(),
            session_id: SessionId::new(),
            node: None,
            target,
            capacity: TargetCapacity {
                limit_tokens: 200_000,
                overhead_tokens: 30_000,
                first_turn_tokens: 16_000,
                item_cap: None,
                counter: TokenCounter::ClaudeEstimate,
                image_tier: None,
                source: CapacitySource::Table,
            },
            policy: FitPolicy::default(),
            created_at: 1_796_824_800_000,
            dry_run: true,
            from_chat: false,
        }
    }

    fn claude(cwd: &str) -> ExternalTarget {
        ExternalTarget::ClaudeCode {
            cwd: cwd.into(),
            model: None,
            version: Some("2.1.340".into()),
            git_branch: Some("main".into()),
        }
    }

    fn rendered(plan: Plan, estimated_tokens: u64, over_budget: bool) -> RenderedExport {
        RenderedExport {
            plan,
            fit: FitSummary {
                budget_tokens: 10_000,
                estimated_tokens,
                counter: TokenCounter::ClaudeEstimate,
                outcome: FitOutcome::Tiered {
                    anchor: AnchorTier::PromptOnlyClipped,
                    full_turns: 0,
                    conversation_turns: 0,
                    elided_turns: 3,
                    summary_tokens: 2_000,
                    over_budget,
                },
            },
            document: ExportDocument::Claude(Vec::new()),
            stats: Default::default(),
        }
    }

    #[test]
    fn only_the_planner_says_the_latest_request_was_shortened() {
        let capacity = request(claude("/work/demo")).capacity;
        let tiered = |over_budget| {
            Plan::Tiered(quip_agent::interchange::plan::TieredPlan {
                anchor: Some(3),
                anchor_tier: AnchorTier::PromptOnlyClipped,
                full: 3..3,
                conversation: 3..3,
                elided: 0..3,
                summary_budget: 2_000,
                max_prompt_tokens: Some(5_000),
                over_budget,
                items_over_cap: false,
            })
        };
        let shortened = "The latest request alone exceeds the budget; it was shortened.";
        let planned = notices(
            &rendered(tiered(true), 12_000, true),
            ExternalAgent::ClaudeCode,
            &capacity,
            false,
            false,
        );
        assert_eq!(planned, [shortened]);
        // An estimate over the budget that the planner did not expect is
        // reported as such, for any plan.
        let estimate = "The export is estimated at 10500 tokens, over its budget of 10000.";
        let unplanned = notices(
            &rendered(tiered(false), 10_500, true),
            ExternalAgent::ClaudeCode,
            &capacity,
            false,
            false,
        );
        assert_eq!(unplanned, [estimate]);
        let verbatim = notices(
            &rendered(Plan::Verbatim, 10_500, false),
            ExternalAgent::ClaudeCode,
            &capacity,
            false,
            false,
        );
        assert_eq!(verbatim, [estimate]);
        assert!(
            notices(
                &rendered(tiered(false), 9_000, false),
                ExternalAgent::ClaudeCode,
                &capacity,
                false,
                false
            )
            .is_empty()
        );
        let mut omitted = rendered(tiered(false), 9_000, false);
        omitted.stats.images_omitted = 2;
        omitted.stats.stored_omitted = 1;
        assert_eq!(
            notices(&omitted, ExternalAgent::ClaudeCode, &capacity, false, false),
            [
                "2 images were not exported; placeholders mark them where shown.",
                "1 stored file or skill was not exported; a placeholder marks it where shown."
            ]
        );
        // The item limit names what the turns may hold: a Codex note turn and
        // the planner's reserve come off the cap.
        let mut crowded = rendered(tiered(false), 9_000, false);
        crowded.stats.items_over_cap = true;
        let codex = TargetCapacity {
            item_cap: Some(4_000),
            ..capacity
        };
        assert_eq!(
            notices(&crowded, ExternalAgent::Codex, &codex, false, false),
            [
                "The latest turn alone holds more than 3935 items, the most this export allows \
              under a 4000-item limit."
            ]
        );
        // An export the chat made of itself also closes with a reply, which
        // takes one more item; its notice names the step it left out.
        assert_eq!(
            notices(&crowded, ExternalAgent::Codex, &codex, true, true),
            [
                "The step making this export is not included; the export ends by saying the \
                 chat was exported at that point.",
                "The latest turn alone holds more than 3934 items, the most this export allows \
              under a 4000-item limit."
            ]
        );
        assert_eq!(
            notices(&crowded, ExternalAgent::Codex, &codex, true, false)[0],
            "The step that was running when the chat was read is not included."
        );
    }

    #[test]
    fn antigravity_requires_a_matching_explicit_document_budget() {
        let mut export = request(ExternalTarget::Antigravity {
            cwd: "/work/demo".into(),
        });
        export.capacity = TargetCapacity {
            limit_tokens: 32_000,
            overhead_tokens: 0,
            first_turn_tokens: 0,
            item_cap: None,
            counter: TokenCounter::QuipConservative,
            image_tier: None,
            source: CapacitySource::User,
        };
        assert!(validate(&export).is_err());
        export.policy.budget_tokens = Some(export.capacity.limit_tokens);
        assert!(validate(&export).is_ok());
        export.capacity.overhead_tokens = 1;
        assert!(validate(&export).is_err());
        export.capacity.overhead_tokens = 0;
        export.capacity.limit_tokens += 1;
        assert!(validate(&export).is_err());
        export.capacity.limit_tokens = MAX_BUDGET_TOKENS + 1;
        export.policy.budget_tokens = Some(export.capacity.limit_tokens);
        assert!(validate(&export).is_err());
    }

    #[test]
    fn malformed_targets_are_refused_before_any_read() {
        assert!(validate(&request(claude("/work/demo"))).is_ok());
        assert!(validate(&request(claude("relative"))).is_err());
        let mut branch = request(claude("/work/demo"));
        branch.target = ExternalTarget::ClaudeCode {
            cwd: "/work/demo".into(),
            model: None,
            version: None,
            git_branch: Some("main\n\u{1b}[2J".into()),
        };
        assert!(validate(&branch).is_err());
        let codex = |provider: &str, offset: i32| {
            request(ExternalTarget::Codex {
                cwd: "/work/demo".into(),
                model_provider: provider.into(),
                cli_version: "0.175.0".into(),
                utc_offset_seconds: offset,
            })
        };
        assert!(validate(&codex("openai", -18_000)).is_ok());
        assert!(validate(&codex("", 0)).is_err());
        assert!(validate(&codex("openai", 20 * 3_600)).is_err());
        let mut late = request(claude("/work/demo"));
        late.created_at = u64::MAX;
        assert!(validate(&late).is_err());
        let mut fill = request(claude("/work/demo"));
        fill.policy.fill_permille = 990;
        assert!(validate(&fill).is_err());
    }
}
