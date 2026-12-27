//! The external estimator's usage anchor (EP §5.5).

use quip_agent::compaction::{ContextCosts, EstimateMethod, FixedContextCosts};
use quip_agent::context::{
    ContextEstimator, ExternalChatState, ExternalEstimator, NativeProjection, SystemState, counters,
};
use quip_types::{Message, Role, TokenCounter, TokenUsage};
use std::sync::Arc;

const OPUS: &str = "claude/claude-opus-5-5";

fn projection(messages: Vec<Message>) -> NativeProjection {
    NativeProjection {
        selected_node_ids: Vec::new(),
        sources: Vec::new(),
        messages,
        checkpoint_summary: None,
        checkpoint_user_turns: Vec::new(),
        checkpoint_tools: Vec::new(),
        system: SystemState::new("You are Quip.", Vec::new(), Vec::new()),
        tool_groups: Vec::new(),
        issues: Vec::new(),
        unread_mail: None,
        reply_notices: Default::default(),
        excerpted_mail: None,
        import_notices: Vec::new(),
        import_ends: Vec::new(),
        provenance: Vec::new(),
        mail_bodies: Default::default(),
    }
}

fn reply(model: &str, text: &str, input: u64, output: u64) -> Message {
    Message {
        model: Some(model.into()),
        usage: Some(TokenUsage {
            input,
            output,
            cache_read: 1_000,
            cache_write: 500,
            generation: None,
        }),
        ..Message::text(Role::Assistant, text)
    }
}

fn costs(estimator: &ExternalEstimator, projection: &NativeProjection) -> ContextCosts {
    ContextCosts {
        fixed: estimator.fixed_costs(&projection.system),
        message_images: Vec::new(),
        system_counted: false,
    }
}

fn estimate(estimator: &ExternalEstimator, projection: &NativeProjection) -> (u64, EstimateMethod) {
    let estimate = estimator.request_tokens(projection, &costs(estimator, projection));
    (estimate.tokens, estimate.method)
}

#[test]
fn a_reply_to_the_last_request_anchors_the_next_estimate_plus_the_messages_after_it() {
    let state = Arc::new(ExternalChatState::default());
    let estimator = ExternalEstimator::new(OPUS, TokenCounter::ClaudeEstimate, Arc::clone(&state));
    let mut messages = vec![Message::text(Role::User, "Read the file.")];
    // No anchor yet: the counter over the whole request.
    let first = projection(messages.clone());
    let (tokens, method) = estimate(&estimator, &first);
    assert_eq!(method, EstimateMethod::Counter);
    let fixed = FixedContextCosts::from_system_counted(&first.system, TokenCounter::ClaudeEstimate);
    assert_eq!(
        tokens,
        counters::count_messages(TokenCounter::ClaudeEstimate, &messages) + fixed.total()
    );
    assert!(fixed.total() > 0);

    messages.push(reply(OPUS, "Done.", 2_000, 300));
    let next = Message::text(Role::User, "Now summarize it, please.");
    messages.push(next.clone());
    let (tokens, method) = estimate(&estimator, &projection(messages.clone()));
    assert_eq!(method, EstimateMethod::Anchored);
    assert_eq!(
        tokens,
        2_000 + 1_000 + 500 + 300 + counters::count_message(TokenCounter::ClaudeEstimate, &next)
    );

    // The reply to that request anchors the one after it in turn.
    messages.push(reply(OPUS, "Summary.", 4_000, 100));
    let (tokens, method) = estimate(&estimator, &projection(messages.clone()));
    assert_eq!(method, EstimateMethod::Anchored);
    assert_eq!(tokens, 4_000 + 1_000 + 500 + 100);
}

#[test]
fn changing_the_side_agent_hint_budget_invalidates_a_reply_anchor() {
    let estimator = ExternalEstimator::new(OPUS, TokenCounter::ClaudeEstimate, Arc::default());
    let mut messages = vec![Message::text(Role::User, "Check the file.")];
    for (budget, method) in [
        (0, EstimateMethod::Counter),
        (65, EstimateMethod::Counter),
        (65, EstimateMethod::Anchored),
        (0, EstimateMethod::Counter),
    ] {
        let step = projection(messages.clone());
        let mut frame = costs(&estimator, &step);
        frame.reserve_request_clock();
        frame.fixed.other += budget;
        assert_eq!(estimator.request_tokens(&step, &frame).method, method);
        messages.push(reply(OPUS, "Done.", 2_000, 300));
        messages.push(Message::text(Role::User, "Check again."));
    }
}

#[test]
fn a_model_switch_compaction_edit_or_rejected_seal_drops_the_anchor() {
    let base = vec![
        Message::text(Role::User, "Read the file."),
        reply(OPUS, "Done.", 2_000, 300),
        Message::text(Role::User, "Next."),
    ];
    let anchored = |state: &Arc<ExternalChatState>, model: &str| {
        let estimator =
            ExternalEstimator::new(model, TokenCounter::ClaudeEstimate, Arc::clone(state));
        estimate(&estimator, &projection(base[..1].to_vec()));
        estimator
    };

    // Another model's route: its own estimate never reads Opus usage.
    let state = Arc::new(ExternalChatState::default());
    anchored(&state, OPUS);
    let sonnet = ExternalEstimator::new(
        "claude/claude-sonnet-5-5",
        TokenCounter::ClaudeEstimate,
        Arc::clone(&state),
    );
    assert_eq!(
        estimate(&sonnet, &projection(base.clone())).1,
        EstimateMethod::Counter
    );
    // Switching back finds Sonnet's request last, so Opus is not anchored either.
    let opus = ExternalEstimator::new(OPUS, TokenCounter::ClaudeEstimate, Arc::clone(&state));
    assert_eq!(
        estimate(&opus, &projection(base.clone())).1,
        EstimateMethod::Counter
    );

    // A reply from another model at the anchor's place.
    let state = Arc::new(ExternalChatState::default());
    let opus = anchored(&state, OPUS);
    let mut other = base.clone();
    other[1].model = Some("local-qwen4".into());
    assert_eq!(
        estimate(&opus, &projection(other)).1,
        EstimateMethod::Counter
    );

    // Compaction: a checkpoint replaces the prefix the usage measured.
    let state = Arc::new(ExternalChatState::default());
    let opus = anchored(&state, OPUS);
    let mut compacted = base.clone();
    compacted[0] = Message::text(Role::User, "Summary of earlier work.");
    assert_eq!(
        estimate(&opus, &projection(compacted)).1,
        EstimateMethod::Counter
    );

    // A changed system prompt or tools.
    let state = Arc::new(ExternalChatState::default());
    let opus = anchored(&state, OPUS);
    let mut changed = projection(base.clone());
    changed
        .system
        .sections
        .push(("custom".into(), "Be brief.".into()));
    assert_eq!(estimate(&opus, &changed).1, EstimateMethod::Counter);

    // A request that failed without a reply leaves nothing at the anchor's place.
    let state = Arc::new(ExternalChatState::default());
    let opus = anchored(&state, OPUS);
    let unanswered = vec![base[0].clone(), base[2].clone()];
    assert_eq!(
        estimate(&opus, &projection(unanswered)).1,
        EstimateMethod::Counter
    );

    // A strip-and-retry since the request advanced the chat's seal epoch.
    let state = Arc::new(ExternalChatState::default());
    let opus = anchored(&state, OPUS);
    state.seals().retire(&[]);
    assert_eq!(
        estimate(&opus, &projection(base.clone())).1,
        EstimateMethod::Counter
    );

    // A restarted daemon has a fresh state and no anchor.
    let opus = ExternalEstimator::new(OPUS, TokenCounter::ClaudeEstimate, Arc::default());
    assert_eq!(
        estimate(&opus, &projection(base.clone())).1,
        EstimateMethod::Counter
    );

    // The same history with the state intact is anchored.
    let state = Arc::new(ExternalChatState::default());
    let opus = anchored(&state, OPUS);
    assert_eq!(
        estimate(&opus, &projection(base)).1,
        EstimateMethod::Anchored
    );
}
