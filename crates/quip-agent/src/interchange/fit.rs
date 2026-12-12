//! Fitting an imported conversation into a Quip chat.
//!
//! The Quip renderer measures kept turns as native projection costs, because
//! kept nodes reach the model unchanged. For the anchor's lower tiers it
//! keeps a suffix of the turn whose cost fits (moving `first_kept` later, at
//! a message group boundary) and copies the request verbatim into the
//! checkpoint. Turns at the conversation tier and the summary block go into
//! the checkpoint's text.
//!
//! A chat keeps every node from `first_kept` to the head, so older turns are
//! shown in full only when the anchor is: the planner runs with
//! [`PlanInput::contiguous`] set, and a shortened anchor leaves all the room
//! for older turns to the conversation tier. The checkpoint's fixed parts
//! (wrapper, notices, the shown line, headings) are charged as the plan's
//! tiered overhead, and the estimate reported is what the context holds once
//! the checkpoint is appended.
//!
//! The result is one `Compaction` checkpoint appended under the end notice.
//! Its summary starts with the start notice (the keep rule), then the
//! shown/summarized line, the wrapped summary block, the conversation tier
//! under `## Recent conversation (tool activity omitted)`, and the request
//! under `## Latest request (verbatim)` when the anchor's request is not
//! kept as a node.
//!
//! Imported text in the checkpoint (turns at the conversation tier and the
//! copied request) is quoted like the summary block's, so it cannot close
//! the block or start a line that reads as a checkpoint heading or a
//! boundary notice.
//!
//! An import that is not fitted still lists the prompts before the source's
//! own compaction and before the materialization window: [`index_import`]
//! writes a checkpoint that keeps every imported turn and holds only that
//! index.

use super::{
    extractive::{IndexEntry, SummaryInput, format_date, quote_imported, summary_block},
    import::{PreparedForeign, prior_label},
    ir::{Conversation, Item, Prompt, Turn},
    plan::{Plan, PlanInput, TieredPlan, TurnCosts, plan, summary_reserve},
};
use crate::{
    compaction::{CompactionPolicy, FixedContextCosts},
    context::{
        compaction_message,
        counters::{count_bytes, count_message, count_text},
        notices::{
            IMPORT_END_NOTICE, notice_file_name, notice_hash, with_import_notices,
            with_import_notices_and_end,
        },
        project_native,
    },
    secrets::KnownSecrets,
};
use quip_store::BlobStore;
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
        image_tier: None,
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
            controller_notes: None,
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
///
/// The reported estimate is what the chat's context holds after the
/// checkpoint is appended: the checkpoint message plus every kept message.
/// It is checked against the budget after rendering, and a fit that ends up
/// over budget says so even when the plan did not expect it.
///
/// `blobs` holds the import's stored text: a request longer than the inline
/// limit is copied from it in full.
pub fn fit_import(
    prepared: &PreparedForeign,
    nodes: &[ConversationNode],
    blobs: &BlobStore,
    capacity: &TargetCapacity,
    policy: FitPolicy,
    image_tokens: u64,
    secrets: &KnownSecrets,
) -> Result<QuipFit, FitError> {
    fit(
        &Fitting {
            prepared,
            nodes,
            blobs,
            capacity,
            policy,
            image_tokens,
            secrets,
        },
        Planning::Budget,
    )
}

/// The checkpoint of an import that is not fitted (`--fit none`), when
/// prompts before the source's own compaction or before the materialization
/// window are only indexed: every imported turn is kept, and the summary
/// lists those prompts within the summary share of the policy's budget.
/// `None` when nothing is indexed. Arguments are as for [`fit_import`].
pub fn index_import(
    prepared: &PreparedForeign,
    nodes: &[ConversationNode],
    blobs: &BlobStore,
    capacity: &TargetCapacity,
    policy: FitPolicy,
    image_tokens: u64,
    secrets: &KnownSecrets,
) -> Result<Option<QuipFit>, FitError> {
    if prepared.indexed.is_empty() {
        return Ok(None);
    }
    fit(
        &Fitting {
            prepared,
            nodes,
            blobs,
            capacity,
            policy,
            image_tokens,
            secrets,
        },
        Planning::IndexOnly,
    )
    .map(Some)
}

/// What a fit reads.
struct Fitting<'a> {
    prepared: &'a PreparedForeign,
    nodes: &'a [ConversationNode],
    blobs: &'a BlobStore,
    capacity: &'a TargetCapacity,
    policy: FitPolicy,
    image_tokens: u64,
    secrets: &'a KnownSecrets,
}

/// How a fit picks its plan.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Planning {
    /// The planner fits the budget.
    Budget,
    /// Every turn in full, and a summary of only the indexed prompts.
    IndexOnly,
}

fn fit(fitting: &Fitting<'_>, planning: Planning) -> Result<QuipFit, FitError> {
    let Fitting {
        prepared,
        nodes,
        blobs,
        capacity,
        policy,
        image_tokens,
        secrets,
    } = *fitting;
    let budget = policy.budget(capacity)?;
    let counter = capacity.counter;
    let conversation = Conversation::from_nodes(nodes);
    let prior = prepared
        .prior
        .as_ref()
        .map(|prior| format!("{}\n\n{}", prior_label(prior), prior.text));
    let projection = project_native(nodes)?;
    // Node id -> projected message range.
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
    let sum = |range: Range<usize>| -> u64 {
        message_costs[range]
            .iter()
            .fold(0_u64, |total, cost| total.saturating_add(*cost))
    };
    // The anchor (the newest turn) is the only turn whose request can be
    // copied; it is loaded and quoted once, and costed as rendered. No copy
    // needs more bytes than about three per budget token.
    let request = conversation
        .turns
        .last()
        .and_then(|turn| turn.prompt.as_ref())
        .map(|prompt| {
            quote_imported(&request_text(
                nodes,
                prompt,
                blobs,
                budget.saturating_mul(3),
                "the imported node",
            ))
            .into_owned()
        });
    let offset = prepared.indexed.len();
    let mut costs = Vec::new();
    let mut suffixes = Vec::new();
    let mut in_turns = 0_u64;
    for (index, turn) in conversation.turns.iter().enumerate() {
        let range = turn_messages(turn);
        let full = sum(range.clone());
        in_turns = in_turns.saturating_add(full);
        // The copied request is costed at its full size, blob bodies
        // included, with its note about images.
        let copy_rest = format!("\n\n{LATEST_REQUEST_HEADING}\n\n").len() as u64;
        let last = index + 1 == conversation.turns.len();
        let copy = turn.prompt.as_ref().map_or(copy_rest, |prompt| {
            let text = match &request {
                Some(request) if last => request.len() as u64,
                _ => prompt.bytes,
            };
            copy_rest
                .saturating_add(text)
                .saturating_add(images_note(prompt.images).len() as u64)
        });
        let (copy_rest, copy) = (count_bytes(counter, copy_rest), count_bytes(counter, copy));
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
        let number = offset + index + 1;
        costs.push(
            TurnCosts {
                verbatim: full,
                full,
                tight,
                minimal,
                prompt_only: copy,
                prompt_only_rest: copy_rest,
                conversation: count_text(
                    counter,
                    &format!("\n{}", render_conversation_turn(turn, number, secrets)),
                ),
                ..TurnCosts::default()
            }
            .normalized(),
        );
    }
    // Messages outside every turn: the source's summary checkpoint, or the
    // start notice when there is none.
    let outside = sum(0..message_costs.len()).saturating_sub(in_turns);
    let (prior_tokens, untiered_overhead) = if prior.is_some() {
        (outside, 0)
    } else {
        (0, outside)
    };
    let start_notices: Vec<&str> = prepared.start_notice().into_iter().collect();
    let input = PlanInput {
        turns: &costs,
        prior_tokens,
        untiered_overhead,
        unmaterialized: !prepared.indexed.is_empty(),
        budget,
        item_cap: capacity.item_cap.map(u64::from),
        tiered_overhead: checkpoint_overhead(
            prepared,
            &start_notices,
            offset + conversation.turns.len(),
            counter,
        ),
        contiguous: true,
    };
    let chosen = match planning {
        Planning::Budget => plan(&input),
        Planning::IndexOnly => {
            let turns = conversation.turns.len();
            Plan::Tiered(TieredPlan {
                anchor: turns.checked_sub(1),
                anchor_tier: AnchorTier::Full,
                full: 0..turns.saturating_sub(1),
                conversation: 0..0,
                elided: 0..0,
                summary_budget: summary_reserve(budget),
                max_prompt_tokens: None,
                over_budget: false,
                items_over_cap: false,
            })
        }
    };
    let (checkpoint, first_kept_message) = match &chosen {
        Plan::Verbatim | Plan::AllFull => (None, Some(0)),
        Plan::Tiered(tiered) => {
            // Kept nodes run from `first_kept` to the head, so turns in full
            // exist only beside an anchor in full (the planner's contiguity).
            debug_assert!(tiered.anchor_tier == AnchorTier::Full || tiered.full.is_empty());
            let anchor_start = tiered
                .anchor
                .map(|anchor| turn_messages(&conversation.turns[anchor]).start);
            let first_kept_message = match tiered.anchor_tier {
                AnchorTier::Full if !tiered.full.is_empty() => {
                    Some(turn_messages(&conversation.turns[tiered.full.start]).start)
                }
                AnchorTier::Full => anchor_start,
                AnchorTier::Tight => tiered.anchor.map(|anchor| suffixes[anchor].0),
                AnchorTier::Minimal => tiered.anchor.map(|anchor| suffixes[anchor].1),
                AnchorTier::PromptOnly | AnchorTier::PromptOnlyClipped => None,
            }
            .filter(|index| *index < projection.messages.len());
            let first_kept =
                first_kept_message.and_then(|index| projection.message_source_ids().nth(index));
            let prompt_kept = anchor_start
                .zip(first_kept_message)
                .is_some_and(|(start, kept)| kept <= start);
            let summary = render_checkpoint(&Render {
                prepared,
                request: request.as_deref(),
                // Keeping nothing drops the end notice node, so the
                // checkpoint carries it after the imported material.
                end: first_kept.is_none(),
                conversation: &conversation,
                plan: tiered,
                prior: prior.as_deref(),
                prompt_kept,
                counter,
                secrets,
            });
            (
                Some(FitCheckpoint {
                    summary,
                    first_kept,
                }),
                first_kept_message,
            )
        }
    };
    // What the context holds after the fit.
    let kept = first_kept_message.map_or(0, |index| sum(index..message_costs.len()));
    let estimated_tokens = match &checkpoint {
        Some(checkpoint) => kept.saturating_add(count_message(
            counter,
            &compaction_message(&checkpoint.summary),
        )),
        None => kept,
    };
    let over = estimated_tokens > budget;
    let outcome = match &chosen {
        Plan::Verbatim => FitOutcome::Verbatim,
        Plan::AllFull => FitOutcome::AllFull,
        Plan::Tiered(tiered) => FitOutcome::Tiered {
            anchor: tiered.anchor_tier,
            full_turns: tiered.full.len() as u32,
            conversation_turns: tiered.conversation.len() as u32,
            elided_turns: (tiered.elided.len() + prepared.indexed.len()) as u32,
            summary_tokens: tiered.summary_budget,
            over_budget: tiered.over_budget || over,
        },
    };
    let summary = FitSummary {
        budget_tokens: budget,
        estimated_tokens,
        counter,
        outcome,
    };
    Ok(QuipFit {
        plan: chosen,
        summary,
        checkpoint,
    })
}

/// An upper bound on what the checkpoint costs besides its summary block,
/// conversation turns and copied request: the message wrapper, the kept
/// start notices, the shown line with the largest turn numbers, the heading
/// of the conversation tier, the end notice and the separators.
fn checkpoint_overhead(
    prepared: &PreparedForeign,
    notices: &[&str],
    total: usize,
    counter: TokenCounter,
) -> u64 {
    let shown = shown_line(prepared, total, total, total, total, total);
    let text = with_import_notices(
        notices,
        &format!("{shown}\n\n\n\n{RECENT_HEADING}\n\n\n{IMPORT_END_NOTICE}"),
    );
    count_message(counter, &compaction_message(&text))
}

/// `Shown: turns …` and where the complete history is.
fn shown_line(
    prepared: &PreparedForeign,
    shown_start: usize,
    total: usize,
    full_count: usize,
    conversation_count: usize,
    elided_count: usize,
) -> String {
    let short_hash = notice_hash(&prepared.source.sha256);
    let mut line = format!(
        "Shown: turns {shown_start}–{total} (the last {full_count} in full; {conversation_count} \
         without tool activity)."
    );
    if elided_count > 0 {
        let _ = write!(
            line,
            " Turns 1–{elided_count} are listed in the summary below (extractive index)."
        );
    }
    let _ = write!(
        line,
        " The complete imported history is in this chat's tree (/tree) and in the stored copy of \
         {} (sha256 {short_hash}).",
        notice_file_name(&prepared.source.file_name)
    );
    line
}

struct Render<'a> {
    prepared: &'a PreparedForeign,
    /// The anchor's request, loaded and quoted.
    request: Option<&'a str>,
    end: bool,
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
    let mut body = shown_line(
        prepared,
        offset + plan.conversation.start + 1,
        total,
        plan.full.len() + usize::from(plan.anchor.is_some()),
        plan.conversation.len(),
        elided_count,
    );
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
            budget_tokens: plan.summary_budget,
            counter: render.counter,
            secrets: render.secrets,
        });
        // A block over its share still counts in the fit's estimate, which
        // is checked against the budget.
        let _ = write!(body, "\n\n{}", block.text);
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
        && let Some(full) = render.request
    {
        let text = match plan.max_prompt_tokens {
            Some(tokens) => clip_request(full, tokens, render.counter),
            None => full.to_owned(),
        };
        let _ = write!(
            body,
            "\n\n{LATEST_REQUEST_HEADING}\n\n{text}{}",
            images_note(prompt.images)
        );
    }
    let notices: Vec<&str> = prepared.start_notice().into_iter().collect();
    with_import_notices_and_end(&notices, &body, render.end)
}

/// The note after a copied request that had images.
fn images_note(images: u32) -> String {
    match images {
        0 => String::new(),
        1 => {
            "\n[The request also had an image, not shown here; it is in the imported node.]".into()
        }
        count => format!(
            "\n[The request also had {count} images, not shown here; they are in the imported \
             node.]"
        ),
    }
}

/// A stored text loaded up to `room` bytes, and how many of its bytes are
/// missing. Its preview stands in when the blob cannot be read.
pub(crate) fn load_text(
    blobs: &BlobStore,
    source: &BlobRef,
    preview: &str,
    room: u64,
) -> (String, u64) {
    let length = usize::try_from(source.byte_length.min(room)).unwrap_or(usize::MAX);
    let text = match blobs.read_range(source, 0, length) {
        Ok(bytes) => match String::from_utf8(bytes) {
            Ok(text) => text,
            Err(error) => {
                let valid = error.utf8_error().valid_up_to();
                let mut bytes = error.into_bytes();
                bytes.truncate(valid);
                String::from_utf8(bytes).unwrap_or_default()
            }
        },
        Err(_) => preview.to_owned(),
    };
    let missing = source.byte_length.saturating_sub(text.len() as u64);
    (text, missing)
}

/// The line after a request part that was not loaded in full.
pub(crate) fn request_elided(missing: u64, place: &str) -> String {
    format!("\n[… {missing} bytes of the request elided; full text in {place}]")
}

/// A request's full text, loading blob-stored parts up to `limit` bytes in
/// all. A part that cannot be loaded keeps its preview and says how much is
/// missing and that the full text is in `place`.
pub(crate) fn request_text(
    nodes: &[ConversationNode],
    prompt: &Prompt,
    blobs: &BlobStore,
    limit: u64,
    place: &str,
) -> String {
    let content = match nodes.get(prompt.node).map(|node| &node.payload) {
        Some(NodePayload::Message(message)) if prompt.truncated => &message.content,
        _ => return prompt.text.clone(),
    };
    let mut parts: Vec<String> = Vec::new();
    let mut room = limit;
    for block in content {
        let part = match block {
            ContentBlock::Text { text, .. } => text.clone(),
            ContentBlock::Resource { description, .. } => description.clone(),
            ContentBlock::TextBlob {
                source, preview, ..
            } => {
                let (mut text, missing) = load_text(blobs, source, preview, room);
                if missing > 0 {
                    text.push_str(&request_elided(missing, place));
                }
                text
            }
            _ => continue,
        };
        room = room.saturating_sub(part.len() as u64);
        parts.push(part);
    }
    parts.join("\n")
}

/// A turn without tool activity: the request, the final reply and a tally.
pub fn render_conversation_turn(turn: &Turn, number: usize, secrets: &KnownSecrets) -> String {
    let mut text = String::new();
    let when = turn.at.map(format_date).unwrap_or_default();
    let _ = writeln!(text, "### Turn {number} {when}");
    if let Some(prompt) = &turn.prompt {
        let _ = write!(
            text,
            "User: {}",
            clip(
                &quote_imported(&secrets.redact(&prompt.text)),
                CONVERSATION_CHARS
            )
        );
        match prompt.images {
            0 => {}
            1 => text.push_str(" [1 image not shown]"),
            count => {
                let _ = write!(text, " [{count} images not shown]");
            }
        }
        text.push('\n');
    }
    if let Some(reply) = turn.final_text() {
        let _ = writeln!(
            text,
            "Assistant: {}",
            clip(&quote_imported(&secrets.redact(reply)), CONVERSATION_CHARS)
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
pub(crate) fn files_and_commands(turns: &[Turn]) -> (Vec<String>, Vec<String>) {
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn conversation_turns_say_how_many_images_they_leave_out() {
        let turn = Turn {
            prompt: Some(Prompt {
                text: "Compare these.".into(),
                images: 2,
                bytes: 14,
                truncated: false,
                node: 0,
            }),
            items: vec![Item::Assistant {
                text: "They match.".into(),
                cuts: Vec::new(),
            }],
            ..Turn::default()
        };
        let text = render_conversation_turn(&turn, 3, &KnownSecrets::default());
        assert_eq!(
            text,
            "### Turn 3 \nUser: Compare these. [2 images not shown]\nAssistant: They match.\n"
        );
        assert_eq!(images_note(0), "");
        assert!(images_note(1).contains("an image"));
    }
}
