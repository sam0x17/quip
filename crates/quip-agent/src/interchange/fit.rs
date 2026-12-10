//! Fitting an imported conversation into a Quip chat.
//!
//! The Quip renderer measures kept turns as native projection costs, because
//! kept nodes reach the model unchanged. For the anchor's lower tiers it
//! keeps a suffix of the turn whose cost fits (moving `first_kept` later, at
//! a message group boundary) and copies the request verbatim into the
//! checkpoint. Turns at the conversation tier and the summary block go into
//! the checkpoint's text.
//!
//! The result is one `Compaction` checkpoint appended under the end notice.
//! Its summary starts with the start notice (the keep rule), then the
//! shown/summarized line, the wrapped summary block, the conversation tier
//! under `## Recent conversation (tool activity omitted)`, and the request
//! under `## Latest request (verbatim)` when the anchor's request is not
//! kept as a node.

use super::{
    extractive::{IndexEntry, SummaryInput, format_date, summary_block},
    import::{PreparedForeign, prior_label},
    ir::{Conversation, Item, Turn},
    plan::{Plan, PlanInput, TieredPlan, TurnCosts, plan, plan_cost},
};
use crate::{
    compaction::{CompactionPolicy, FixedContextCosts},
    context::{
        counters::{count_message, count_text},
        notices::with_import_notices,
        project_native,
    },
    secrets::KnownSecrets,
};
use quip_types::*;
use std::{collections::BTreeMap, fmt::Write, ops::Range};

/// The anchor suffix the tight tier keeps.
pub const TIGHT_SUFFIX_TOKENS: u64 = 16_000;
/// The anchor suffix the minimal tier keeps.
pub const MINIMAL_SUFFIX_TOKENS: u64 = 2_500;
/// Conversation-tier requests and replies keep this many characters.
pub const CONVERSATION_CHARS: usize = 2_000;

const LATEST_REQUEST_HEADING: &str = "## Latest request (verbatim)";
const RECENT_HEADING: &str = "## Recent conversation (tool activity omitted)";

/// The default capacity of a local chat: its compaction trigger under the
/// chat's ceiling, its fixed system prompt and tool costs, and room for the
/// first turn. `exact` says the engine counts tokens itself.
pub fn quip_capacity(
    policy: CompactionPolicy,
    fixed: FixedContextCosts,
    exact: bool,
) -> TargetCapacity {
    TargetCapacity {
        limit_tokens: policy.trigger_tokens(),
        overhead_tokens: fixed.total(),
        first_turn_tokens: QUIP_FIRST_TURN_TOKENS,
        item_cap: None,
        counter: if exact {
            TokenCounter::QuipExact
        } else {
            TokenCounter::QuipConservative
        },
        source: CapacitySource::ChatCeiling,
    }
}

/// A checkpoint for the fit, before the transaction places it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FitCheckpoint {
    pub summary: String,
    pub first_kept: Option<NodeId>,
}

impl FitCheckpoint {
    /// The payload, with the revision and system checkpoint computed as
    /// native compaction computes them.
    pub fn into_payload(self, source_revision: Revision, system: SystemPatch) -> NodePayload {
        NodePayload::Compaction {
            summary: self.summary,
            first_kept: self.first_kept,
            source_revision,
            system_checkpoint: system,
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct QuipFit {
    pub plan: Plan,
    pub summary: FitSummary,
    /// `None` when everything fits as imported.
    pub checkpoint: Option<FitCheckpoint>,
}

#[derive(Debug, thiserror::Error)]
pub enum FitError {
    #[error(transparent)]
    Budget(#[from] BudgetError),
    #[error(transparent)]
    Projection(#[from] crate::context::ProjectionError),
}

/// Plans and renders the fit of a prepared import placed as `nodes` (its
/// entries in order).
pub fn fit_import(
    prepared: &PreparedForeign,
    nodes: &[ConversationNode],
    capacity: &TargetCapacity,
    policy: FitPolicy,
    image_tokens: u64,
    secrets: &KnownSecrets,
) -> Result<QuipFit, FitError> {
    let budget = policy.budget(capacity)?;
    let counter = capacity.counter;
    let conversation = Conversation::from_nodes(nodes);
    let prior = prepared
        .prior
        .as_ref()
        .map(|prior| format!("{}\n\n{}", prior_label(prior), prior.text));
    let projection = project_native(nodes)?;
    // Node index -> projected message range.
    let mut messages: BTreeMap<NodeId, Range<usize>> = BTreeMap::new();
    let mut at = 0;
    for source in &projection.sources {
        messages.insert(source.node_id, at..at + source.message_count);
        at += source.message_count;
    }
    let message_costs: Vec<u64> = projection
        .messages
        .iter()
        .map(|message| {
            let images = message
                .content
                .iter()
                .filter(|block| matches!(block, ContentBlock::Image { .. }))
                .count() as u64;
            count_message(counter, message).saturating_add(images.saturating_mul(image_tokens))
        })
        .collect();
    let group_starts: Vec<usize> = projection
        .tool_groups
        .iter()
        .map(|group| group.start)
        .collect();
    let turn_messages = |turn: &Turn| -> Range<usize> {
        let ranges: Vec<&Range<usize>> = nodes[turn.nodes.clone()]
            .iter()
            .filter_map(|node| messages.get(&node.id))
            .collect();
        match (ranges.first(), ranges.last()) {
            (Some(first), Some(last)) => first.start..last.end,
            _ => 0..0,
        }
    };
    let sum = |range: Range<usize>| -> u64 { message_costs[range].iter().sum() };
    let mut costs = Vec::new();
    let mut suffixes = Vec::new();
    for turn in &conversation.turns {
        let range = turn_messages(turn);
        let full = sum(range.clone());
        let prompt_text = turn
            .prompt
            .as_ref()
            .map_or("", |prompt| prompt.text.as_str());
        let copy_rest = count_text(counter, &format!("\n\n{LATEST_REQUEST_HEADING}\n\n"));
        let copy = count_text(counter, prompt_text).saturating_add(copy_rest);
        // The latest group-aligned suffix within `limit`, and its cost.
        let suffix = |limit: u64| -> (usize, u64) {
            let mut best = (range.end, 0);
            for &start in group_starts.iter().rev() {
                if start < range.start || start >= range.end {
                    continue;
                }
                let cost = sum(start..range.end);
                if cost > limit {
                    break;
                }
                best = (start, cost);
            }
            best
        };
        let tier = |limit: u64| -> (usize, u64) {
            let (start, cost) = suffix(limit);
            if start == range.start {
                (start, cost)
            } else {
                (start, cost.saturating_add(copy))
            }
        };
        let (tight_start, tight) = tier(TIGHT_SUFFIX_TOKENS);
        let (minimal_start, minimal) = tier(MINIMAL_SUFFIX_TOKENS);
        suffixes.push((tight_start, minimal_start));
        costs.push(
            TurnCosts {
                verbatim: full,
                full,
                tight,
                minimal,
                prompt_only: copy,
                prompt_only_rest: copy_rest,
                conversation: count_text(counter, &render_conversation_turn(turn, 0, secrets)),
                ..TurnCosts::default()
            }
            .normalized(),
        );
    }
    let input = PlanInput {
        turns: &costs,
        prior_tokens: prior.as_deref().map_or(0, |text| count_text(counter, text)),
        unmaterialized: !prepared.indexed.is_empty(),
        budget,
        item_cap: capacity.item_cap.map(u64::from),
    };
    let chosen = plan(&input);
    let outcome = match &chosen {
        Plan::Verbatim => FitOutcome::Verbatim,
        Plan::AllFull => FitOutcome::AllFull,
        Plan::Tiered(tiered) => FitOutcome::Tiered {
            anchor: tiered.anchor_tier,
            full_turns: tiered.full.len() as u32,
            conversation_turns: tiered.conversation.len() as u32,
            elided_turns: (tiered.elided.len() + prepared.indexed.len()) as u32,
            summary_tokens: tiered.summary_budget,
            over_budget: tiered.over_budget,
        },
    };
    let summary = FitSummary {
        budget_tokens: budget,
        estimated_tokens: plan_cost(&chosen, &input),
        counter,
        outcome,
    };
    let checkpoint = match &chosen {
        Plan::Verbatim | Plan::AllFull => None,
        Plan::Tiered(tiered) => {
            let first_kept_message = match tiered.anchor_tier {
                _ if !tiered.full.is_empty() => {
                    Some(turn_messages(&conversation.turns[tiered.full.start]).start)
                }
                AnchorTier::Full => tiered
                    .anchor
                    .map(|anchor| turn_messages(&conversation.turns[anchor]).start),
                AnchorTier::Tight => tiered.anchor.map(|anchor| suffixes[anchor].0),
                AnchorTier::Minimal => tiered.anchor.map(|anchor| suffixes[anchor].1),
                AnchorTier::PromptOnly | AnchorTier::PromptOnlyClipped => None,
            };
            let first_kept = first_kept_message.and_then(|index| {
                projection
                    .message_source_ids()
                    .nth(index)
                    .filter(|_| index < projection.messages.len())
            });
            let prompt_kept = tiered.anchor.is_some_and(|anchor| {
                first_kept_message
                    .is_some_and(|index| index <= turn_messages(&conversation.turns[anchor]).start)
            });
            Some(FitCheckpoint {
                summary: render_checkpoint(&Render {
                    prepared,
                    conversation: &conversation,
                    plan: tiered,
                    prior: prior.as_deref(),
                    prompt_kept,
                    counter,
                    secrets,
                }),
                first_kept,
            })
        }
    };
    Ok(QuipFit {
        plan: chosen,
        summary,
        checkpoint,
    })
}

struct Render<'a> {
    prepared: &'a PreparedForeign,
    conversation: &'a Conversation,
    plan: &'a TieredPlan,
    prior: Option<&'a str>,
    prompt_kept: bool,
    counter: TokenCounter,
    secrets: &'a KnownSecrets,
}

fn render_checkpoint(render: &Render<'_>) -> String {
    let prepared = render.prepared;
    let plan = render.plan;
    let turns = &render.conversation.turns;
    let offset = prepared.indexed.len();
    let total = offset + turns.len();
    let elided_count = offset + plan.elided.len();
    let short_hash: String = prepared.source.sha256.chars().take(12).collect();
    let pointers = format!(
        "The complete imported history is in this chat's tree (/tree) and in the stored copy of \
         {} (sha256 {short_hash}).",
        prepared.source.file_name
    );
    let mut body = String::new();
    let shown_start = offset + plan.conversation.start + 1;
    let full_count = plan.full.len() + usize::from(plan.anchor.is_some());
    let _ = write!(
        body,
        "Shown: turns {shown_start}–{total} (the last {full_count} in full; {} without tool \
         activity).",
        plan.conversation.len()
    );
    if elided_count > 0 {
        let _ = write!(
            body,
            " Turns 1–{elided_count} are listed in the summary below (extractive index)."
        );
    }
    let _ = write!(body, " {pointers}");
    if plan.summary_budget > 0 {
        let mut index: Vec<IndexEntry> = prepared
            .indexed
            .iter()
            .map(|prompt| IndexEntry {
                at: prompt.timestamp_ms.and_then(|at| u64::try_from(at).ok()),
                text: prompt.text.clone(),
            })
            .collect();
        let elided = &turns[plan.elided.clone()];
        index.extend(elided.iter().filter_map(|turn| {
            turn.prompt.as_ref().map(|prompt| IndexEntry {
                at: turn.at,
                text: prompt.text.clone(),
            })
        }));
        let (files, commands) = files_and_commands(elided);
        let first_prompt = prepared
            .indexed
            .first()
            .map(|prompt| prompt.text.clone())
            .or_else(|| {
                turns
                    .iter()
                    .find_map(|turn| turn.prompt.as_ref().map(|prompt| prompt.text.clone()))
            });
        let tool_errors = elided
            .iter()
            .flat_map(|turn| &turn.items)
            .filter(
                |item| matches!(item, Item::Tool { result: Some(result), .. } if result.is_error),
            )
            .count() as u32;
        let unknown = elided
            .iter()
            .flat_map(|turn| &turn.items)
            .filter(|item| {
                matches!(item, Item::Tool { result: Some(result), .. }
                    if result.text.starts_with("No result was recorded in"))
            })
            .count() as u32;
        let overhead = count_text(render.counter, &body).saturating_add(
            prepared
                .start_notice()
                .map_or(0, |notice| count_text(render.counter, notice)),
        );
        let block = summary_block(&SummaryInput {
            source: prepared.source.agent.display_name(),
            covers: (elided_count > 0).then_some((1, elided_count)),
            prior: render.prior,
            goals: &prepared.goals,
            first_prompt: first_prompt.as_deref(),
            index: &index,
            files: &files,
            commands: &commands,
            last_state: elided.last().and_then(Turn::final_text),
            tool_errors,
            unknown_outcomes: unknown,
            pointers: None,
            budget_tokens: plan.summary_budget.saturating_sub(overhead),
            counter: render.counter,
            secrets: render.secrets,
        });
        let _ = write!(body, "\n\n{block}");
    }
    if !plan.conversation.is_empty() {
        let _ = write!(body, "\n\n{RECENT_HEADING}\n");
        for (index, turn) in turns[plan.conversation.clone()].iter().enumerate() {
            let number = offset + plan.conversation.start + index + 1;
            let _ = write!(
                body,
                "\n{}",
                render_conversation_turn(turn, number, render.secrets)
            );
        }
    }
    if let Some(anchor) = plan.anchor
        && !render.prompt_kept
        && let Some(prompt) = &turns[anchor].prompt
    {
        let text = match plan.max_prompt_tokens {
            Some(tokens) => clip_request(&prompt.text, tokens, render.counter),
            None => prompt.text.clone(),
        };
        let _ = write!(body, "\n\n{LATEST_REQUEST_HEADING}\n\n{text}");
    }
    let notices: Vec<&str> = prepared.start_notice().into_iter().collect();
    with_import_notices(&notices, &body)
}

/// A turn without tool activity: the request, the final reply and a tally.
pub fn render_conversation_turn(turn: &Turn, number: usize, secrets: &KnownSecrets) -> String {
    let mut text = String::new();
    let when = turn.at.map(format_date).unwrap_or_default();
    let _ = writeln!(text, "### Turn {number} {when}");
    if let Some(prompt) = &turn.prompt {
        let _ = writeln!(
            text,
            "User: {}",
            clip(&secrets.redact(&prompt.text), CONVERSATION_CHARS)
        );
    }
    if let Some(reply) = turn.final_text() {
        let _ = writeln!(
            text,
            "Assistant: {}",
            clip(&secrets.redact(reply), CONVERSATION_CHARS)
        );
    }
    let mut tally: BTreeMap<&str, usize> = BTreeMap::new();
    for call in turn.tool_calls() {
        *tally.entry(call.name.as_str()).or_default() += 1;
    }
    if !tally.is_empty() {
        let total: usize = tally.values().sum();
        let names: Vec<String> = tally
            .iter()
            .map(|(name, count)| format!("{name} ×{count}"))
            .collect();
        let calls = if total == 1 { "call" } else { "calls" };
        let _ = writeln!(
            text,
            "({total} tool {calls} not shown: {})",
            names.join(", ")
        );
    }
    text
}

fn clip(text: &str, limit: usize) -> String {
    if text.chars().count() <= limit {
        return text.to_owned();
    }
    let mut kept: String = text.chars().take(limit).collect();
    kept.push('…');
    kept
}

fn clip_request(text: &str, tokens: u64, counter: TokenCounter) -> String {
    if count_text(counter, text) <= tokens {
        return text.to_owned();
    }
    let total = text.chars().count();
    let mut keep = total;
    while keep > 0 && count_text(counter, &text.chars().take(keep).collect::<String>()) > tokens {
        keep = keep * 9 / 10;
    }
    let kept: String = text.chars().take(keep).collect();
    format!(
        "{kept}\n[… {} chars of the request elided; full text in the imported node]",
        total - keep
    )
}

/// Files touched (most recent first) and shell commands (oldest first) in
/// the elided turns' tool calls.
fn files_and_commands(turns: &[Turn]) -> (Vec<String>, Vec<String>) {
    let mut files: Vec<String> = Vec::new();
    let mut commands: Vec<String> = Vec::new();
    for call in turns.iter().flat_map(Turn::tool_calls) {
        let arguments = &call.arguments;
        for key in ["path", "file_path", "notebook_path"] {
            if let Some(path) = arguments.get(key).and_then(|value| value.as_str()) {
                files.push(path.to_owned());
            }
        }
        if let Some(paths) = arguments.get("paths").and_then(|value| value.as_array()) {
            files.extend(
                paths
                    .iter()
                    .filter_map(|path| path.as_str().map(str::to_owned)),
            );
        }
        for key in ["input", "patch"] {
            if let Some(patch) = arguments.get(key).and_then(|value| value.as_str()) {
                for line in patch.lines() {
                    for prefix in ["*** Add File: ", "*** Update File: ", "*** Delete File: "] {
                        if let Some(path) = line.strip_prefix(prefix) {
                            files.push(path.trim().to_owned());
                        }
                    }
                }
            }
        }
        for key in ["command", "cmd"] {
            match arguments.get(key) {
                Some(serde_json::Value::String(command)) => commands.push(command.clone()),
                Some(serde_json::Value::Array(parts)) => commands.push(
                    parts
                        .iter()
                        .filter_map(|part| part.as_str())
                        .collect::<Vec<_>>()
                        .join(" "),
                ),
                _ => {}
            }
        }
    }
    let mut recent: Vec<String> = Vec::new();
    for file in files.into_iter().rev() {
        if !recent.contains(&file) {
            recent.push(file);
        }
    }
    (recent, commands)
}
