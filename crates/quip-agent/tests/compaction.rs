use quip_agent::compaction::*;
use quip_agent::context::{
    ContextEstimator, LocalEstimator, NativeProjection, SystemState, project_native,
};
use quip_types::*;
use std::collections::VecDeque;
use std::fs::Permissions;
use std::future::pending;
use std::os::unix::fs::PermissionsExt;
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};
use std::time::Duration;

fn nodes(payloads: Vec<NodePayload>) -> Vec<ConversationNode> {
    let session = SessionId::new();
    let branch = BranchId::new();
    let mut previous = None;
    payloads
        .into_iter()
        .map(|payload| {
            let node = ConversationNode {
                id: NodeId::new(),
                session_id: session,
                branch_id: branch,
                parent: previous,
                payload,
                created_at: 1,
            };
            previous = Some(node.id);
            node
        })
        .collect()
}

fn projection(messages: Vec<Message>) -> NativeProjection {
    project_native(&nodes(
        messages.into_iter().map(NodePayload::Message).collect(),
    ))
    .unwrap()
}

fn transcript(messages: &[Message]) -> String {
    let mut cursor = TranscriptCursor::new(messages);
    let mut result = String::new();
    while let Some((chunk, next)) = cursor.preview(509).unwrap() {
        result.push_str(&chunk);
        cursor = next;
    }
    result
}

fn manual<'a>(projection: &'a NativeProjection, policy: CompactionPolicy) -> CompactionPlan<'a> {
    plan_compaction(
        projection,
        41,
        policy,
        FixedContextCosts::default(),
        LocalEstimator::for_policy(policy),
        CompactionReason::Manual,
    )
    .unwrap()
    .unwrap()
}

struct RecordingProvider {
    source: String,
    offset: usize,
    accepted: Vec<String>,
    calls: usize,
    capacity: usize,
    previous: String,
}

impl SummaryProvider for RecordingProvider {
    async fn summarize<'a>(
        &'a mut self,
        request: SummaryRequest<'a>,
    ) -> Result<SummaryResponse, SummaryFailure> {
        self.calls += 1;
        assert!(
            self.source[self.offset..].starts_with(request.transcript_segment),
            "retry moved the source offset"
        );
        assert_eq!(request.previous_summary, self.previous);
        assert_eq!(request.reasoning, SummaryReasoning::Off);
        assert!(request.tools.is_empty());
        assert!(
            request.estimated_input_tokens.tokens + request.max_output_tokens
                <= request.context_window
        );
        assert!(request.transcript_segment.len() <= MAX_CHUNK_BYTES);
        if request.transcript_segment.len() > self.capacity {
            return Err(SummaryFailure::Capacity("memory admission".into()));
        }
        self.offset += request.transcript_segment.len();
        self.accepted.push(request.transcript_segment.to_owned());
        self.previous = format!(
            "Checkpoint {}: retain the goal and identifiers",
            self.accepted.len()
        );
        Ok(SummaryResponse::text(&self.previous))
    }
}

struct Scripted {
    replies: VecDeque<Result<SummaryResponse, SummaryFailure>>,
    requests: Vec<(String, String, u64)>,
}

impl Scripted {
    fn new(replies: impl IntoIterator<Item = Result<SummaryResponse, SummaryFailure>>) -> Self {
        Self {
            replies: replies.into_iter().collect(),
            requests: Vec::new(),
        }
    }
}

impl SummaryProvider for Scripted {
    async fn summarize<'a>(
        &'a mut self,
        request: SummaryRequest<'a>,
    ) -> Result<SummaryResponse, SummaryFailure> {
        assert!(
            request.estimated_input_tokens.tokens + request.max_output_tokens
                <= request.context_window
        );
        self.requests.push((
            request.transcript_segment.into(),
            request.previous_summary.into(),
            request.max_output_tokens,
        ));
        self.replies
            .pop_front()
            .expect("unexpected additional summary request")
    }
}

#[tokio::test]
async fn summary_providers_receive_shared_shell_results_only() {
    let shell = |command: &str, output: &str, exclude_from_context| {
        NodePayload::UserShell(UserShellResult {
            command: command.into(),
            output: output.into(),
            exit_code: Some(2),
            cancelled: false,
            exclude_from_context,
            truncated: true,
        })
    };
    let history = nodes(vec![
        shell("visible-command", "visible-output", false),
        shell("private-command", "private-output", true),
    ]);
    let projection = project_native(&history).unwrap();
    let policy = CompactionPolicy::mac_qwen();
    let mut compact_provider =
        Scripted::new([Ok(SummaryResponse::text("Observed the shell result."))]);
    let cancellation = Cancellation::default();
    prepare_checkpoint(
        manual(&projection, policy),
        &mut compact_provider,
        &cancellation,
    )
    .await
    .unwrap();

    let storage = tempfile::Builder::new()
        .permissions(Permissions::from_mode(0o700))
        .tempdir()
        .unwrap();
    let blobs = quip_store::BlobStore::open(storage.path().join("blobs")).unwrap();
    let mut branch_provider =
        Scripted::new([Ok(SummaryResponse::text("Observed the shell result."))]);
    summarize_abandoned_branch(
        &history,
        &blobs,
        policy,
        None,
        &mut branch_provider,
        &cancellation,
    )
    .await
    .unwrap()
    .unwrap();
    for provider in [&compact_provider, &branch_provider] {
        let [(transcript, _, _)] = provider.requests.as_slice() else {
            panic!("expected one summary request");
        };
        assert!(transcript.contains(
            "Ran `visible-command`\n```\nvisible-output\n```\n\nCommand exited with code 2\n\n[Output truncated]"
        ));
        assert!(!transcript.contains("private-command"));
        assert!(!transcript.contains("private-output"));
    }
    let mut unused_provider = Scripted::new([]);
    assert_eq!(
        summarize_abandoned_branch(
            &history[1..],
            &blobs,
            policy,
            None,
            &mut unused_provider,
            &cancellation
        )
        .await
        .unwrap(),
        None
    );
    assert!(unused_provider.requests.is_empty());
}

#[tokio::test]
async fn abandoned_branch_summary_honors_edits_and_custom_focus_without_tool_results() {
    struct BranchProvider;
    impl SummaryProvider for BranchProvider {
        async fn summarize<'a>(
            &'a mut self,
            request: SummaryRequest<'a>,
        ) -> Result<SummaryResponse, SummaryFailure> {
            assert_eq!(request.focus, Some("Keep fixture paths"));
            assert_eq!(request.reasoning, SummaryReasoning::Off);
            assert!(request.tools.is_empty());
            assert!(request.transcript_segment.contains("Edited request"));
            assert!(request.transcript_segment.contains("Read tests/fixture.rs"));
            assert!(!request.transcript_segment.contains("Raw request"));
            assert!(!request.transcript_segment.contains("Raw tool payload"));
            assert!(!request.transcript_segment.contains("Omitted note"));
            Ok(SummaryResponse::text("The test fixture was read."))
        }
    }

    let mut path = nodes(vec![
        NodePayload::Message(Message::text(Role::User, "Raw request")),
        NodePayload::Message(Message::text(Role::Assistant, "Read tests/fixture.rs")),
        NodePayload::Message(Message::text(Role::Tool, "Raw tool payload")),
        NodePayload::Message(Message::text(Role::User, "Omitted note")),
    ]);
    let session_id = path[0].session_id;
    let branch_id = path[0].branch_id;
    let original = path[0].id;
    let omitted = path[3].id;
    for (target, replacement) in [
        (original, Some(vec![ContentBlock::text("Edited request")])),
        (omitted, None),
    ] {
        path.push(ConversationNode {
            id: NodeId::new(),
            session_id,
            branch_id,
            parent: path.last().map(|node| node.id),
            created_at: 1,
            payload: NodePayload::ContextEdit {
                target,
                replacement,
            },
        });
    }
    let storage = tempfile::Builder::new()
        .permissions(Permissions::from_mode(0o700))
        .tempdir()
        .unwrap();
    let blobs = quip_store::BlobStore::open(storage.path().join("blobs")).unwrap();
    let summary = summarize_abandoned_branch(
        &path,
        &blobs,
        CompactionPolicy::mac_qwen(),
        Some("Keep fixture paths"),
        &mut BranchProvider,
        &Cancellation::default(),
    )
    .await
    .unwrap()
    .unwrap();
    assert!(summary.contains("The test fixture was read."));
}

#[test]
fn policy_preserves_mac_defaults_and_scales_without_a_context_floor() {
    let mac = CompactionPolicy::mac_qwen();
    assert_eq!(
        (
            mac.context_window,
            mac.reserve_tokens,
            mac.keep_recent_tokens,
            mac.output_tokens
        ),
        (1_048_576, 65_536, 16_384, 32_768)
    );
    assert_eq!(mac.trigger_tokens(), 983_040);
    for capacity in [2, 16, 128, 512, 2_048, 4_096, 32_768, 65_536, 131_072] {
        let policy = CompactionPolicy::for_capacity(capacity, 32_768).unwrap();
        assert_eq!(policy.context_window, capacity);
        assert!(policy.output_tokens <= policy.reserve_tokens);
        assert!(policy.reserve_tokens < capacity);
        assert!(policy.summary_retry_output_tokens < capacity);
        assert!(policy.minimum_chunk_bytes <= capacity as usize);
    }
    let limited = CompactionPolicy::for_capacity(32_768, 800).unwrap();
    assert_eq!(limited.summary_initial_output_tokens, 800);
    assert_eq!(limited.summary_retry_output_tokens, 800);
    assert!(CompactionPolicy::for_capacity(1, 100).is_err());
    assert!(CompactionPolicy::for_capacity(1_000, 0).is_err());
}

#[test]
fn per_chat_ceilings_only_lower_the_configured_window() {
    let mut mac = CompactionPolicy::mac_qwen();
    mac.replay_thinking = false;
    assert_eq!(mac.with_ceiling(None).unwrap(), mac);
    assert_eq!(mac.with_ceiling(Some(1_048_576)).unwrap(), mac);
    assert_eq!(mac.with_ceiling(Some(4_194_304)).unwrap(), mac);
    let chat = mac.with_ceiling(Some(65_536)).unwrap();
    assert_eq!(
        (
            chat.context_window,
            chat.trigger_tokens(),
            chat.output_tokens,
            chat.provider_max_output_tokens,
        ),
        (65_536, 49_152, 8_192, 32_768)
    );
    assert!(!chat.replay_thinking, "replay preference must survive");
    assert!(mac.with_ceiling(Some(1)).is_err());
}

#[test]
fn ceiling_shortfalls_name_the_smallest_ceiling_that_holds_fixed_costs() {
    use quip_agent::compaction::{FixedContextCosts, MINIMUM_CONTEXT_CEILING, smallest_ceiling};
    assert_eq!(MINIMUM_CONTEXT_CEILING, 16_384);
    // A ceiling holds fixed costs that leave its summary room, an empty
    // checkpoint and one initial summary response, below the trigger: 4,252
    // tokens with the Mac profile's output limit, so 16K holds 8,036.
    let small = CompactionPolicy::for_capacity(16_384, 32_768).unwrap();
    assert_eq!(
        (small.trigger_tokens(), small.summary_room()),
        (12_288, 4_252)
    );
    assert!(small.holds_fixed(8_036));
    assert!(!small.holds_fixed(8_037));
    assert_eq!(smallest_ceiling(8_036, 1_048_576, 32_768), 16_384);
    assert_eq!(smallest_ceiling(8_037, 1_048_576, 32_768), 32_768);
    assert_eq!(smallest_ceiling(40_000, 1_048_576, 32_768), 65_536);
    // Without a smaller fit, only the maximum remains.
    assert_eq!(smallest_ceiling(30_000, 32_768, 32_768), 32_768);
    assert_eq!(smallest_ceiling(1_000, 8_192, 4_096), 8_192);

    let maximum = CompactionPolicy::mac_qwen();
    let chat = maximum.with_ceiling(Some(16_384)).unwrap();
    let fixed = |system_prompt, tool_schemas, images| FixedContextCosts {
        system_prompt,
        tool_schemas,
        images,
        other: 0,
    };
    assert_eq!(chat.trigger_tokens(), 12_288);
    assert_eq!(
        chat.ceiling_shortfall(maximum, fixed(4_000, 4_036, 0)),
        None
    );
    // Images leave with the messages that carry them, so they do not count.
    assert_eq!(
        chat.ceiling_shortfall(maximum, fixed(4_000, 4_000, 50_000)),
        None
    );
    // Fixed costs at the trigger leave no room for the summary.
    assert_eq!(
        chat.ceiling_shortfall(maximum, fixed(4_000, 8_288, 0))
            .as_deref(),
        Some(
            "the chat's 16384-token context ceiling cannot hold its system prompt and tool \
             schemas (about 12288 tokens) and a summary below the compaction trigger; choose \
             32768 tokens or more in /model"
        )
    );
    // The daemon's own window refuses them too, naming a window that holds
    // them, instead of failing to compact in the middle of a turn.
    assert_eq!(
        maximum
            .ceiling_shortfall(maximum, fixed(900_000, 100_000, 0))
            .as_deref(),
        Some(
            "the 1048576-token context cannot hold the system prompt and tool schemas (about \
             1000000 tokens) and a summary below its 983040-token compaction trigger; raise the \
             context to 2097152 tokens or more"
        )
    );
    // So does a lowered ceiling whose configured window cannot hold them.
    let linux = CompactionPolicy::for_capacity(32_768, 1_024).unwrap();
    let lowered = linux.with_ceiling(Some(16_384)).unwrap();
    assert!(
        lowered
            .ceiling_shortfall(linux, fixed(20_000, 10_000, 0))
            .unwrap()
            .starts_with("the 16384-token context cannot hold"),
    );
    // The Linux preset holds Quip's prompt and every tool with the browser.
    assert_eq!(linux.ceiling_shortfall(linux, fixed(600, 10_500, 0)), None);
}

#[test]
fn fixed_prompt_estimates_use_the_qwen_calibration() {
    use quip_agent::context::SystemState;
    let system = |content: &str, sections: Vec<(String, String)>| SystemState {
        content: content.into(),
        sections,
        tools: Vec::new(),
    };
    // Other bytes cost 2/5 of a token, plus 32 for the system message.
    let prose = FixedContextCosts::from_system(&system(&"a".repeat(1_000), Vec::new()), 0, 0);
    assert_eq!(prose.system_prompt, 400 + 32);
    // Qwen gives every digit its own token.
    let digits = FixedContextCosts::from_system(&system(&"7".repeat(1_000), Vec::new()), 0, 0);
    assert_eq!(digits.system_prompt, 1_000 + 32);
    // Each section adds the blank line that joins it.
    let sections =
        FixedContextCosts::from_system(&system("", vec![("custom".into(), "b".repeat(498))]), 0, 0);
    assert_eq!(sections.system_prompt, 200 + 32);
    // A tool costs its name, description, 64 bytes of wrapper and its
    // parameters as compact JSON: 96 bytes here, one of them a digit.
    let tool = ToolDefinition {
        name: "read".into(),
        description: "Read file 2".into(),
        parameters: serde_json::json!({"type": "object"}),
    };
    assert_eq!(tool_schema_tokens([&tool]), 1 + 38);
    let with_tool = FixedContextCosts::from_system(
        &SystemState {
            tools: vec![tool.clone(), tool],
            ..SystemState::default()
        },
        0,
        0,
    );
    assert_eq!(with_tool.tool_schemas, 2 * 39);
    // The engine's count replaces both, split in proportion to the estimate.
    let counted = FixedContextCosts {
        system_prompt: 300,
        tool_schemas: 700,
        images: 5,
        other: 7,
    }
    .with_counted_prompt(501);
    assert_eq!(
        (
            counted.system_prompt,
            counted.tool_schemas,
            counted.images,
            counted.other
        ),
        (151, 350, 5, 7)
    );
    assert_eq!(counted.prompt_and_tools(), 501);
}

#[test]
fn an_external_shortfall_names_the_smallest_choice_that_holds_fixed_costs() {
    use quip_agent::compaction::FixedContextCosts;
    let fixed = |tokens: u64| FixedContextCosts {
        system_prompt: tokens / 2,
        tool_schemas: tokens - tokens / 2,
        images: 0,
        other: 0,
    };
    // Claude's choices for a 1M model, each compacting 33,000 below it.
    let at = |window| CompactionPolicy::for_external(window, 64_000, window - 33_000).unwrap();
    let (small, medium, large) = (at(200_000), at(400_000), at(1_000_000));
    let larger = [small, medium, large];
    // A choice holds them when a summary still fits below its trigger, as
    // a local ceiling does.
    let room = small.summary_room();
    assert_eq!(small.choice_shortfall(&larger, fixed(167_000 - room)), None);
    assert!(
        small
            .choice_shortfall(&larger, fixed(167_000 - room + 1))
            .is_some()
    );
    assert_eq!(
        small.choice_shortfall(&larger, fixed(170_000)).as_deref(),
        Some(
            "the chat's 200000-token context ceiling cannot hold its system prompt and tool \
             schemas (about 170000 tokens) and a summary below the compaction trigger; choose \
             400000 tokens or more in /model"
        )
    );
    assert!(
        small
            .choice_shortfall(&larger, fixed(500_000))
            .unwrap()
            .ends_with("choose 1000000 tokens or more in /model")
    );
    // When no choice holds them the largest is named, and at the largest
    // compaction reports what it cannot fit.
    assert!(
        medium
            .choice_shortfall(&larger, fixed(990_000))
            .unwrap()
            .ends_with("choose 1000000 tokens or more in /model")
    );
    assert_eq!(large.choice_shortfall(&larger, fixed(990_000)), None);
    assert_eq!(small.choice_shortfall(&[], fixed(190_000)), None);
}

#[test]
fn estimates_label_their_method_and_include_all_fixed_costs() {
    let mut projection = projection(vec![Message::text(Role::User, "history".repeat(100))]);
    projection.system.content = "Original system instruction".into();
    projection
        .system
        .sections
        .push(("goal".into(), "Finish the declared goal".into()));
    projection.system.tools.push(ToolDefinition {
        name: "read".into(),
        description: "Read an exact path".into(),
        parameters: serde_json::json!({"type":"object","properties":{"path":{"type":"string"}}}),
    });
    let fixed = FixedContextCosts::from_system(&projection.system, 4_096, 800);
    assert!(fixed.system_prompt > 32);
    assert!(fixed.tool_schemas > 32);
    assert_eq!(fixed.images, 4_096);
    let plan = plan_compaction(
        &projection,
        7,
        CompactionPolicy::mac_qwen(),
        fixed,
        &LocalEstimator::REPLAY,
        CompactionReason::Manual,
    )
    .unwrap()
    .unwrap();
    assert_eq!(
        plan.estimated_tokens_before.tokens,
        estimate_messages(&projection.messages).tokens + fixed.total()
    );
    assert_eq!(
        plan.estimated_tokens_before.method,
        EstimateMethod::ConservativeUtf8BytesPlusOneEighth
    );
    let impossible = FixedContextCosts {
        images: u64::MAX,
        ..fixed
    };
    assert_eq!(
        plan_compaction(
            &projection,
            7,
            CompactionPolicy::mac_qwen(),
            impossible,
            &LocalEstimator::REPLAY,
            CompactionReason::Manual
        )
        .err(),
        Some(CompactionError::FixedContextTooLarge)
    );
}

#[test]
fn lazy_cursor_preserves_unicode_and_streams_large_json_arguments() {
    let arguments = serde_json::json!({"quoted\nkey": ["🙂\n\t\"\\\u{0001}".repeat(10_000), true, null, {"number": 42}]});
    let message = Message {
        role: Role::Assistant,
        content: vec![ContentBlock::ToolCall {
            call_id: "call-one".into(),
            name: "write".into(),
            arguments: arguments.clone(),
            item: None,
        }],
        tool_call_id: None,
        model: None,
        usage: None,
    };
    let messages = [message];
    let expected_json = serde_json::to_string(&arguments).unwrap();
    let expected = transcript(&messages);
    assert!(expected.contains(&expected_json));
    for limit in [4, 7, 31, 4_096] {
        let mut cursor = TranscriptCursor::new(&messages);
        let mut pieces = Vec::new();
        while let Some((piece, next)) = cursor.preview(limit).unwrap() {
            assert!(!piece.is_empty() && piece.len() <= limit);
            pieces.push(piece);
            cursor = next;
        }
        assert_eq!(pieces.concat(), expected);
    }
    assert!(
        TranscriptCursor::new(&messages)
            .preview(usize::MAX)
            .unwrap()
            .unwrap()
            .0
            .len()
            <= MAX_CHUNK_BYTES
    );
}

#[tokio::test]
async fn capacity_bisection_covers_every_byte_and_carries_the_rolling_summary() {
    let projection = projection(vec![Message::text(Role::User, "A🦊B\n".repeat(5_000))]);
    let original = projection.clone();
    let mut policy = CompactionPolicy::mac_qwen();
    policy.chunk_bytes = 9_000;
    policy.minimum_chunk_bytes = 512;
    let plan = manual(&projection, policy);
    let source = transcript(plan.messages_to_summarize());
    let mut provider = RecordingProvider {
        source: source.clone(),
        offset: 0,
        accepted: Vec::new(),
        calls: 0,
        capacity: 2_500,
        previous: String::new(),
    };
    let result = prepare_checkpoint(plan, &mut provider, &Cancellation::default())
        .await
        .unwrap();
    assert_eq!(provider.accepted.concat(), source);
    assert_eq!(result.summarized_bytes, source.len() as u64);
    assert_eq!(result.summary, provider.previous);
    assert!(provider.calls > provider.accepted.len());
    assert_eq!(result.source_revision, 41);
    assert!(result.matches_revision(41));
    assert!(!result.matches_revision(42));
    assert_eq!(
        projection, original,
        "preparation must not change source history"
    );
}

#[tokio::test]
async fn an_existing_checkpoint_is_carried_once_and_system_state_is_preserved() {
    let patch = SystemPatch {
        text: Some("Keep the original system rules".into()),
        ..SystemPatch::default()
    };
    let history = nodes(vec![
        NodePayload::Message(Message::text(Role::User, "raw old history")),
        NodePayload::Compaction {
            summary: "Previous goal and decisions".into(),
            first_kept: None,
            source_revision: 9,
            system_checkpoint: patch.clone(),
            controller_notes: None,
        },
        NodePayload::Message(Message::text(Role::User, "New work 🦊".repeat(1_000))),
    ]);
    let projection = project_native(&history).unwrap();
    let plan = manual(&projection, CompactionPolicy::mac_qwen());
    assert_eq!(plan.previous_summary(), "Previous goal and decisions");
    let source = transcript(plan.messages_to_summarize());
    assert!(!source.contains("Previous goal"));
    assert!(!source.contains("raw old history"));
    let mut provider = RecordingProvider {
        source: source.clone(),
        offset: 0,
        accepted: Vec::new(),
        calls: 0,
        capacity: usize::MAX,
        previous: plan.previous_summary().to_owned(),
    };
    let result = prepare_checkpoint(plan, &mut provider, &Cancellation::default())
        .await
        .unwrap();
    assert_eq!(result.system_checkpoint.text, patch.text);
    assert_eq!(result.summarized_bytes, source.len() as u64);
}

fn checkpoint_projection(summary: &str, tail: Vec<Message>) -> NativeProjection {
    let mut payloads = vec![NodePayload::Compaction {
        summary: summary.into(),
        first_kept: None,
        source_revision: 9,
        system_checkpoint: SystemPatch::default(),
        controller_notes: None,
    }];
    payloads.extend(tail.into_iter().map(NodePayload::Message));
    project_native(&nodes(payloads)).unwrap()
}

#[tokio::test]
async fn reconstructed_checkpoint_fits_including_wrapper_and_output_reserve() {
    let history = projection(vec![Message::text(Role::User, "history")]);
    let mut policy = CompactionPolicy::for_capacity(4_096, 1_000).unwrap();
    policy.reserve_tokens = policy.output_tokens;
    let fixed = FixedContextCosts {
        system_prompt: 2_500,
        ..FixedContextCosts::default()
    };
    let plan = || {
        plan_compaction(
            &history,
            41,
            policy,
            fixed,
            LocalEstimator::for_policy(policy),
            CompactionReason::CapacityRecovery,
        )
        .unwrap()
        .unwrap()
    };
    let mut provider = Scripted::new([Ok(SummaryResponse::text("x".repeat(900)))]);
    assert!(matches!(
        prepare_checkpoint(plan(), &mut provider, &Cancellation::default()).await,
        Err(CompactionError::SummaryTooLarge { .. })
    ));
    let plan = plan();
    let maximum_bytes = (plan.maximum_summary_tokens * 8 / 9) as usize;
    let mut provider = Scripted::new([Ok(SummaryResponse::text("x".repeat(maximum_bytes - 1)))]);
    let prepared = prepare_checkpoint(plan, &mut provider, &Cancellation::default())
        .await
        .unwrap();
    let rebuilt = project_native(&nodes(vec![prepared.into_payload()])).unwrap();
    let input = estimate_messages(&rebuilt.messages).tokens + fixed.total();
    assert!(input <= policy.trigger_tokens());
    assert!(input + policy.output_tokens <= policy.context_window);
}

#[tokio::test]
async fn prior_summary_can_exceed_new_output_cap_when_it_fits_the_request() {
    let prior = "p".repeat(1_000);
    let history = checkpoint_projection(&prior, vec![Message::text(Role::User, "new work")]);
    let plan = plan_compaction(
        &history,
        41,
        CompactionPolicy::for_capacity(4_096, 4_096).unwrap(),
        FixedContextCosts::default(),
        &LocalEstimator::REPLAY,
        CompactionReason::CapacityRecovery,
    )
    .unwrap()
    .unwrap();
    assert!(estimate_text(&prior).tokens > plan.maximum_summary_tokens);
    assert_eq!(plan.previous_summary(), prior);
    assert_eq!(plan.messages_to_summarize().len(), 1);
    let mut provider = Scripted::new([Ok(SummaryResponse::text("Smaller checkpoint"))]);
    let prepared = prepare_checkpoint(plan, &mut provider, &Cancellation::default())
        .await
        .unwrap();
    assert_eq!(provider.requests[0].1, prior);
    assert!(!provider.requests[0].0.contains(&prior));
    assert_eq!(prepared.summary, "Smaller checkpoint");
    assert!(prepared.matches_revision(41));
    assert_eq!(prepared.first_kept, None);
}

#[tokio::test]
async fn threshold_can_shrink_only_the_prior_checkpoint_and_retain_the_entire_tail() {
    let prior = "p".repeat(6_000);
    let history = checkpoint_projection(&prior, vec![Message::text(Role::User, "new work")]);
    let policy = CompactionPolicy::for_capacity(16_384, 4_096).unwrap();
    let fixed = FixedContextCosts {
        system_prompt: 6_000,
        ..FixedContextCosts::default()
    };
    let plan = plan_compaction(
        &history,
        41,
        policy,
        fixed,
        LocalEstimator::for_policy(policy),
        CompactionReason::Threshold,
    )
    .unwrap()
    .unwrap();
    let ids = history.message_source_ids().collect::<Vec<_>>();
    assert_eq!(plan.first_kept, Some(ids[1]));
    assert_eq!(plan.messages_to_summarize().len(), 1);
    assert_eq!(plan.previous_summary(), "");
    let mut provider = Scripted::new([Ok(SummaryResponse::text("Smaller old summary"))]);
    let prepared = prepare_checkpoint(plan, &mut provider, &Cancellation::default())
        .await
        .unwrap();
    assert_eq!(prepared.first_kept, Some(ids[1]));
    assert!(provider.requests[0].0.contains(&prior));
    assert!(!provider.requests[0].0.contains("new work"));
}

#[tokio::test]
async fn oversized_and_checkpoint_only_histories_stream_without_losing_prior_bytes() {
    for prior in ["Small checkpoint".to_owned(), "Old goal 🦊\n".repeat(2_000)] {
        for tail in [vec![], vec![Message::text(Role::User, "new work")]] {
            for reason in [CompactionReason::Manual, CompactionReason::CapacityRecovery] {
                if !tail.is_empty() && prior.len() < 1_000 {
                    continue;
                }
                let history = checkpoint_projection(&prior, tail.clone());
                let original = history.clone();
                let plan = plan_compaction(
                    &history,
                    41,
                    CompactionPolicy::for_capacity(4_096, 4_096).unwrap(),
                    FixedContextCosts::default(),
                    &LocalEstimator::REPLAY,
                    reason,
                )
                .unwrap()
                .unwrap();
                assert_eq!(plan.previous_summary(), "");
                let source = transcript(plan.messages_to_summarize());
                assert!(source.contains(&prior));
                let mut provider = RecordingProvider {
                    source: source.clone(),
                    offset: 0,
                    accepted: Vec::new(),
                    calls: 0,
                    capacity: 512,
                    previous: String::new(),
                };
                let prepared = prepare_checkpoint(plan, &mut provider, &Cancellation::default())
                    .await
                    .unwrap();
                assert_eq!(provider.accepted.concat(), source);
                assert_eq!(prepared.summarized_bytes, source.len() as u64);
                assert!(prepared.matches_revision(41));
                assert!(!prepared.matches_revision(42));
                if reason == CompactionReason::CapacityRecovery {
                    assert_eq!(prepared.first_kept, None);
                }
                assert_eq!(history, original);
            }
        }
    }
}

#[tokio::test]
async fn failed_recovery_preserves_the_existing_checkpoint() {
    let history = checkpoint_projection(&"Old goal 🦊".repeat(2_000), vec![]);
    let original = history.clone();
    let plan = plan_compaction(
        &history,
        41,
        CompactionPolicy::for_capacity(4_096, 4_096).unwrap(),
        FixedContextCosts::default(),
        &LocalEstimator::REPLAY,
        CompactionReason::CapacityRecovery,
    )
    .unwrap()
    .unwrap();
    let failure = SummaryFailure::Transport("unavailable".into());
    let mut provider = Scripted::new([Err(failure.clone())]);
    let result = prepare_checkpoint(plan, &mut provider, &Cancellation::default()).await;
    assert_eq!(result.unwrap_err(), CompactionError::Provider(failure));
    assert_eq!(history, original);
    assert_eq!(provider.requests.len(), 1);
}

fn tool_history(result: String) -> NativeProjection {
    let call = Message {
        role: Role::Assistant,
        content: vec![ContentBlock::ToolCall {
            call_id: "tool-1".into(),
            name: "read".into(),
            arguments: serde_json::json!({"path":"fixture"}),
            item: None,
        }],
        tool_call_id: None,
        model: None,
        usage: None,
    };
    let mut reply = Message::text(Role::Tool, result);
    reply.tool_call_id = Some("tool-1".into());
    projection(vec![
        Message::text(Role::User, "Earlier goal and work".repeat(20)),
        call,
        reply,
    ])
}

#[test]
fn retention_keeps_whole_tool_groups_and_capacity_recovery_summarizes_giant_tail() {
    let history = tool_history("small tool result".repeat(30));
    let mut policy = CompactionPolicy::mac_qwen();
    policy.keep_recent_tokens = 10;
    let plan = manual(&history, policy);
    let ids = history.message_source_ids().collect::<Vec<_>>();
    assert_eq!(plan.first_kept, Some(ids[1]));
    assert_eq!(plan.messages_to_summarize().len(), 1);
    let giant = tool_history("oversized tool output 🦊".repeat(20_000));
    let plan = plan_compaction(
        &giant,
        19,
        CompactionPolicy::for_capacity(32_768, 32_768).unwrap(),
        FixedContextCosts::default(),
        &LocalEstimator::REPLAY,
        CompactionReason::CapacityRecovery,
    )
    .unwrap()
    .unwrap();
    assert_eq!(plan.first_kept, None);
    assert_eq!(plan.messages_to_summarize().len(), 3);
    assert_eq!(plan.estimated_retained_tokens.tokens, 0);
}

#[test]
fn pending_tool_calls_and_invalid_source_boundaries_are_never_summarized() {
    let mut history = tool_history("result".into());
    history.tool_groups.last_mut().unwrap().complete = false;
    assert!(matches!(
        plan_compaction(
            &history,
            1,
            CompactionPolicy::mac_qwen(),
            FixedContextCosts::default(),
            &LocalEstimator::REPLAY,
            CompactionReason::Manual
        ),
        Err(CompactionError::InvalidProjection(_))
    ));
    let mut history = tool_history("result".into());
    history.sources[0].message_count = 2;
    assert!(matches!(
        plan_compaction(
            &history,
            1,
            CompactionPolicy::mac_qwen(),
            FixedContextCosts::default(),
            &LocalEstimator::REPLAY,
            CompactionReason::Manual
        ),
        Err(CompactionError::InvalidProjection(_))
    ));
}

#[tokio::test]
async fn truncation_retries_same_source_once_with_larger_actual_profile_output() {
    let history = projection(vec![Message::text(Role::User, "history")]);
    let short = SummaryResponse {
        finish: SummaryFinish::Length,
        content: vec![ContentBlock::text("partial")],
    };
    let mut provider = Scripted::new([Ok(short.clone()), Ok(SummaryResponse::text("complete"))]);
    let result = prepare_checkpoint(
        manual(
            &history,
            CompactionPolicy::for_capacity(32_768, 32_768).unwrap(),
        ),
        &mut provider,
        &Cancellation::default(),
    )
    .await
    .unwrap();
    assert_eq!(result.summary, "complete");
    assert_eq!(
        provider
            .requests
            .iter()
            .map(|item| item.2)
            .collect::<Vec<_>>(),
        [4_096, 8_192]
    );
    assert_eq!(provider.requests[0].0, provider.requests[1].0);
    assert_eq!(provider.requests[0].1, provider.requests[1].1);
    let mut provider = Scripted::new([Ok(short.clone()), Ok(short.clone())]);
    assert_eq!(
        prepare_checkpoint(
            manual(&history, CompactionPolicy::mac_qwen()),
            &mut provider,
            &Cancellation::default()
        )
        .await
        .unwrap_err(),
        CompactionError::TruncatedSummary
    );
    assert_eq!(provider.requests.len(), 2);
    let mut provider = Scripted::new([Ok(short)]);
    assert_eq!(
        prepare_checkpoint(
            manual(
                &history,
                CompactionPolicy::for_capacity(4_096, 800).unwrap()
            ),
            &mut provider,
            &Cancellation::default()
        )
        .await
        .unwrap_err(),
        CompactionError::TruncatedSummary
    );
    assert_eq!(provider.requests[0].2, 800);
    assert_eq!(provider.requests.len(), 1);
}

#[tokio::test]
async fn invalid_summaries_never_produce_a_checkpoint() {
    let history = projection(vec![Message::text(Role::User, "history")]);
    let invalid = [
        (
            SummaryResponse::text(" \n\t "),
            CompactionError::EmptySummary,
        ),
        (
            SummaryResponse {
                finish: SummaryFinish::Aborted,
                content: vec![ContentBlock::text("partial")],
            },
            CompactionError::Cancelled,
        ),
        (
            SummaryResponse {
                finish: SummaryFinish::Stop,
                content: vec![ContentBlock::ToolCall {
                    call_id: "a".into(),
                    name: "bash".into(),
                    arguments: serde_json::json!({}),
                    item: None,
                }],
            },
            CompactionError::ToolCallingSummary,
        ),
        (
            SummaryResponse {
                finish: SummaryFinish::Stop,
                content: vec![ContentBlock::Image {
                    source: BlobRef {
                        sha256: "aa".into(),
                        byte_length: 1,
                        media_type: "image/png".into(),
                    },
                }],
            },
            CompactionError::InvalidSummary,
        ),
    ];
    for (reply, expected) in invalid {
        let mut provider = Scripted::new([Ok(reply)]);
        let error = prepare_checkpoint(
            manual(&history, CompactionPolicy::mac_qwen()),
            &mut provider,
            &Cancellation::default(),
        )
        .await
        .unwrap_err();
        assert_eq!(error, expected);
        assert_eq!(provider.requests.len(), 1);
    }
    let mut provider = Scripted::new([Ok(SummaryResponse::text("x".repeat(40_000)))]);
    assert!(matches!(
        prepare_checkpoint(
            manual(&history, CompactionPolicy::mac_qwen()),
            &mut provider,
            &Cancellation::default()
        )
        .await,
        Err(CompactionError::SummaryTooLarge { .. })
    ));
    assert_eq!(provider.requests.len(), 1);
}

#[tokio::test]
async fn truncated_tool_calls_and_nontext_content_are_rejected_without_retry() {
    let history = projection(vec![Message::text(Role::User, "history")]);
    for (block, error) in [
        (
            ContentBlock::ToolCall {
                call_id: "a".into(),
                name: "bash".into(),
                arguments: serde_json::json!({}),
                item: None,
            },
            CompactionError::ToolCallingSummary,
        ),
        (
            ContentBlock::Image {
                source: BlobRef {
                    sha256: "aa".into(),
                    byte_length: 1,
                    media_type: "image/png".into(),
                },
            },
            CompactionError::InvalidSummary,
        ),
    ] {
        let mut provider = Scripted::new([Ok(SummaryResponse {
            finish: SummaryFinish::Length,
            content: vec![ContentBlock::text("partial"), block],
        })]);
        let result = prepare_checkpoint(
            manual(&history, CompactionPolicy::mac_qwen()),
            &mut provider,
            &Cancellation::default(),
        )
        .await;
        assert_eq!(result.unwrap_err(), error);
        assert_eq!(provider.requests.len(), 1);
    }
}

#[tokio::test]
async fn permanent_capacity_failure_is_bounded_at_the_unchanged_source_offset() {
    let history = projection(vec![Message::text(Role::User, "x".repeat(20_000))]);
    let mut policy = CompactionPolicy::mac_qwen();
    policy.chunk_bytes = 16_384;
    policy.minimum_chunk_bytes = 4_096;
    let mut provider =
        Scripted::new((0..3).map(|_| Err(SummaryFailure::Capacity("prefill rejected".into()))));
    assert_eq!(
        prepare_checkpoint(
            manual(&history, policy),
            &mut provider,
            &Cancellation::default()
        )
        .await
        .unwrap_err(),
        CompactionError::CapacityExhausted {
            chunk_bytes: 4_096,
            attempts: 3
        }
    );
    assert_eq!(
        provider
            .requests
            .iter()
            .map(|item| item.0.len())
            .collect::<Vec<_>>(),
        [16_384, 8_192, 4_096]
    );
    assert!(provider.requests[0].0.starts_with(&provider.requests[1].0));
    assert!(provider.requests[1].0.starts_with(&provider.requests[2].0));
}

#[tokio::test]
async fn outage_and_authentication_errors_do_not_loop() {
    let history = projection(vec![Message::text(Role::User, "history")]);
    for failure in [
        SummaryFailure::Transport("unavailable".into()),
        SummaryFailure::Authentication("unauthorized".into()),
        SummaryFailure::InvalidRequest("bad request".into()),
    ] {
        let mut provider = Scripted::new([Err(failure.clone())]);
        let result = tokio::time::timeout(
            Duration::from_millis(500),
            prepare_checkpoint(
                manual(&history, CompactionPolicy::mac_qwen()),
                &mut provider,
                &Cancellation::default(),
            ),
        )
        .await
        .unwrap();
        assert_eq!(result.unwrap_err(), CompactionError::Provider(failure));
        assert_eq!(provider.requests.len(), 1);
    }
}

#[tokio::test]
async fn cancellation_before_request_and_between_chunks_returns_no_checkpoint() {
    let history = projection(vec![Message::text(Role::User, "x".repeat(20_000))]);
    let cancellation = Cancellation::default();
    cancellation.cancel();
    let mut provider = Scripted::new([]);
    assert_eq!(
        prepare_checkpoint(
            manual(&history, CompactionPolicy::mac_qwen()),
            &mut provider,
            &cancellation
        )
        .await
        .unwrap_err(),
        CompactionError::Cancelled
    );
    assert!(provider.requests.is_empty());
    let mut policy = CompactionPolicy::mac_qwen();
    policy.chunk_bytes = 4_096;
    let cancellation = Cancellation::default();
    let mut provider = Scripted::new([Ok(SummaryResponse::text("first segment"))]);
    let result = prepare_checkpoint_with_progress(
        manual(&history, policy),
        &mut provider,
        &cancellation,
        |_| cancellation.cancel(),
    )
    .await;
    assert_eq!(result.unwrap_err(), CompactionError::Cancelled);
    assert_eq!(provider.requests.len(), 1);
}

struct BlockedProvider {
    entered: Arc<tokio::sync::Notify>,
    dropped: Arc<AtomicBool>,
}
struct DropSignal(Arc<AtomicBool>);
impl Drop for DropSignal {
    fn drop(&mut self) {
        self.0.store(true, Ordering::SeqCst);
    }
}
impl SummaryProvider for BlockedProvider {
    async fn summarize<'a>(
        &'a mut self,
        _request: SummaryRequest<'a>,
    ) -> Result<SummaryResponse, SummaryFailure> {
        let _drop = DropSignal(self.dropped.clone());
        self.entered.notify_one();
        pending().await
    }
}

#[tokio::test]
async fn cancellation_interrupts_a_pending_summary_and_drops_its_future() {
    let history = projection(vec![Message::text(Role::User, "history")]);
    let entered = Arc::new(tokio::sync::Notify::new());
    let dropped = Arc::new(AtomicBool::new(false));
    let mut provider = BlockedProvider {
        entered: entered.clone(),
        dropped: dropped.clone(),
    };
    let cancellation = Cancellation::default();
    let preparation = prepare_checkpoint(
        manual(&history, CompactionPolicy::mac_qwen()),
        &mut provider,
        &cancellation,
    );
    let trigger = async {
        entered.notified().await;
        cancellation.cancel();
    };
    let (result, ()) = tokio::time::timeout(Duration::from_millis(500), async {
        tokio::join!(preparation, trigger)
    })
    .await
    .unwrap();
    assert_eq!(result.unwrap_err(), CompactionError::Cancelled);
    assert!(dropped.load(Ordering::SeqCst));
}

#[tokio::test]
async fn long_compaction_has_resource_bounds_but_no_default_work_budget() {
    let history = projection(vec![Message::text(Role::User, "x".repeat(20_000))]);
    let mut policy = CompactionPolicy::mac_qwen();
    policy.chunk_bytes = 128;
    policy.minimum_chunk_bytes = 16;
    let plan = manual(&history, policy);
    let source = transcript(plan.messages_to_summarize());
    let mut provider = RecordingProvider {
        source: source.clone(),
        offset: 0,
        accepted: Vec::new(),
        calls: 0,
        capacity: 128,
        previous: String::new(),
    };
    let result = prepare_checkpoint(plan, &mut provider, &Cancellation::default())
        .await
        .unwrap();
    assert!(result.chunks > 64);
    assert_eq!(result.summarized_bytes, source.len() as u64);
    assert_eq!(provider.accepted.concat(), source);
}

fn image_prompt(text: &str, images: usize) -> Message {
    let mut message = Message::text(Role::User, text);
    message
        .content
        .extend((0..images).map(|index| ContentBlock::Image {
            source: BlobRef {
                sha256: format!("{index:064x}"),
                byte_length: 3 * 1024 * 1024,
                media_type: "image/png".into(),
            },
        }));
    message
}

/// Vision tokens per message for a 1920 x 1080 screenshot on every backend.
const SCREENSHOT: u64 = 2_042;

fn image_costs(history: &NativeProjection, system_prompt: u64) -> ContextCosts {
    ContextCosts {
        fixed: FixedContextCosts {
            system_prompt,
            ..FixedContextCosts::default()
        },
        message_images: history
            .messages
            .iter()
            .map(|message| {
                SCREENSHOT
                    * message
                        .content
                        .iter()
                        .filter(|block| matches!(block, ContentBlock::Image { .. }))
                        .count() as u64
            })
            .collect(),
    }
}

/// Alternating screenshot prompts and short answers, then a final prompt.
fn screenshot_nodes(turns: usize, newest: Message) -> Vec<ConversationNode> {
    let mut messages = Vec::new();
    for turn in 0..turns {
        messages.push(image_prompt(&format!("Turn {turn}: what changed?"), 1));
        messages.push(Message::text(Role::Assistant, "A dialog opened."));
    }
    messages.push(newest);
    nodes(messages.into_iter().map(NodePayload::Message).collect())
}

fn screenshot_turns(turns: usize, newest: Message) -> NativeProjection {
    project_native(&screenshot_nodes(turns, newest)).unwrap()
}

#[tokio::test]
async fn summarizing_a_message_frees_its_image_tokens() {
    let policy = CompactionPolicy::for_capacity(32_768, 4_096).unwrap();
    let mut chain = screenshot_nodes(12, image_prompt("Turn 12: and now?", 1));
    let history = project_native(&chain).unwrap();
    let costs = image_costs(&history, 10_000);
    let images = costs.message_images.iter().sum::<u64>();
    assert!(costs.fixed.total() + images > policy.trigger_tokens());
    // Charging every image as fixed leaves no room for any summary.
    assert_eq!(
        plan_compaction(
            &history,
            41,
            policy,
            FixedContextCosts {
                images,
                ..costs.fixed
            },
            LocalEstimator::for_policy(policy),
            CompactionReason::Threshold,
        )
        .err(),
        Some(CompactionError::FixedContextTooLarge)
    );
    let plan = plan_compaction(
        &history,
        41,
        policy,
        costs.clone(),
        LocalEstimator::for_policy(policy),
        CompactionReason::Threshold,
    )
    .unwrap()
    .unwrap();
    let ids = history.message_source_ids().collect::<Vec<_>>();
    assert_eq!(plan.first_kept, ids.last().copied());
    assert_eq!(
        plan.estimated_tokens_before.tokens,
        estimate_messages(&history.messages).tokens + costs.total()
    );
    let newest = history.messages.last().unwrap();
    assert_eq!(
        plan.estimated_retained_tokens.tokens,
        estimate_messages(std::slice::from_ref(newest)).tokens + SCREENSHOT
    );
    assert_eq!(plan.fixed_costs, costs.fixed);
    assert_eq!(
        plan.messages_to_summarize().len(),
        history.messages.len() - 1
    );
    let mut provider = Scripted::new([Ok(SummaryResponse::text("Earlier screenshots."))]);
    let prepared = prepare_checkpoint(plan, &mut provider, &Cancellation::default())
        .await
        .unwrap();
    let head = chain.last().unwrap().clone();
    chain.push(ConversationNode {
        id: NodeId::new(),
        parent: Some(head.id),
        payload: prepared.into_payload(),
        ..head
    });
    let rebuilt = project_native(&chain).unwrap();
    assert_eq!(rebuilt.messages.len(), 2);
    assert_eq!(rebuilt.messages[1], *newest);
    let input = estimate_messages(&rebuilt.messages).tokens + image_costs(&rebuilt, 10_000).total();
    assert!(input <= policy.trigger_tokens());
}

#[test]
fn threshold_shrinks_the_summary_to_keep_the_newest_image_prompt() {
    let policy = CompactionPolicy::for_capacity(32_768, 4_096).unwrap();
    let history = screenshot_turns(4, image_prompt("Compare these four.", 4));
    let costs = image_costs(&history, 10_000);
    let plan = plan_compaction(
        &history,
        41,
        policy,
        costs.clone(),
        LocalEstimator::for_policy(policy),
        CompactionReason::Threshold,
    )
    .unwrap()
    .unwrap();
    let ids = history.message_source_ids().collect::<Vec<_>>();
    assert_eq!(plan.first_kept, ids.last().copied());
    let retained = plan.estimated_retained_tokens.tokens;
    assert!(retained > 4 * SCREENSHOT);
    // The projected checkpoint message wraps the summary.
    let wrapper = estimate_messages(&checkpoint_projection("", vec![]).messages).tokens;
    let available = policy.trigger_tokens() - costs.fixed.total() - wrapper;
    // The default 8,192-token summary budget would leave too little room.
    assert!(available - 8_192 < retained);
    assert_eq!(plan.maximum_summary_tokens, available - retained);
    assert!(plan.maximum_summary_tokens >= policy.summary_initial_output_tokens);

    // The same newest prompt without images is summarized as before.
    let mut text = history.clone();
    text.messages.last_mut().unwrap().content.truncate(1);
    let mut text_costs = costs.clone();
    *text_costs.message_images.last_mut().unwrap() = 0;
    text.messages.last_mut().unwrap().content[0] =
        ContentBlock::text("x".repeat((retained * 8 / 9) as usize));
    let plan = plan_compaction(
        &text,
        41,
        policy,
        text_costs,
        LocalEstimator::for_policy(policy),
        CompactionReason::Threshold,
    )
    .unwrap()
    .unwrap();
    assert_eq!(plan.first_kept, None);
    assert_eq!(plan.maximum_summary_tokens, 8_192);
}

#[test]
fn an_image_prompt_that_cannot_fit_beside_a_minimal_summary_is_never_summarized() {
    let policy = CompactionPolicy::for_capacity(32_768, 4_096).unwrap();
    let history = screenshot_turns(1, image_prompt("Compare all of these.", 8));
    let costs = image_costs(&history, 10_000);
    for reason in [
        CompactionReason::Threshold,
        CompactionReason::RequestLimit,
        CompactionReason::CapacityRecovery,
    ] {
        let Err(CompactionError::NewestMessageTooLarge { tokens, limit }) = plan_compaction(
            &history,
            41,
            policy,
            costs.clone(),
            LocalEstimator::for_policy(policy),
            reason,
        ) else {
            panic!("{reason:?} must refuse to summarize the newest images");
        };
        assert!(tokens > 8 * SCREENSHOT);
        assert!(limit < tokens);
        assert!(limit + policy.summary_initial_output_tokens < policy.trigger_tokens());
    }
    // The user asked for manual compaction, which summarizes everything.
    let plan = plan_compaction(
        &history,
        41,
        policy,
        costs,
        LocalEstimator::for_policy(policy),
        CompactionReason::Manual,
    )
    .unwrap()
    .unwrap();
    assert_eq!(plan.first_kept, None);
}

#[test]
fn capacity_recovery_keeps_only_a_final_image_prompt() {
    let policy = CompactionPolicy::for_capacity(32_768, 4_096).unwrap();
    let ids = |history: &NativeProjection| history.message_source_ids().collect::<Vec<_>>();
    let history = screenshot_turns(3, image_prompt("Turn 3: and now?", 1));
    let plan = plan_compaction(
        &history,
        41,
        policy,
        image_costs(&history, 10_000),
        LocalEstimator::for_policy(policy),
        CompactionReason::CapacityRecovery,
    )
    .unwrap()
    .unwrap();
    assert_eq!(plan.first_kept, ids(&history).last().copied());
    assert_eq!(plan.messages_to_summarize().len(), 6);
    // A final text prompt is summarized with everything else, as before.
    let text = screenshot_turns(3, Message::text(Role::User, "Turn 3: and now?"));
    let plan = plan_compaction(
        &text,
        41,
        policy,
        image_costs(&text, 10_000),
        LocalEstimator::for_policy(policy),
        CompactionReason::CapacityRecovery,
    )
    .unwrap()
    .unwrap();
    assert_eq!(plan.first_kept, None);
    // A lone image prompt leaves nothing to summarize.
    let alone = projection(vec![image_prompt("Only this", 1)]);
    assert!(
        plan_compaction(
            &alone,
            41,
            policy,
            image_costs(&alone, 10_000),
            LocalEstimator::for_policy(policy),
            CompactionReason::CapacityRecovery
        )
        .unwrap()
        .is_none()
    );
}

#[test]
fn request_limits_keep_only_the_newest_unit_and_need_older_messages() {
    let policy = CompactionPolicy::mac_qwen();
    let history = screenshot_turns(16, image_prompt("Turn 16: and now?", 1));
    let costs = image_costs(&history, 10_000);
    // Far below the threshold, so only a non-token limit can call for this.
    assert!(
        plan_compaction(
            &history,
            41,
            policy,
            costs.clone(),
            LocalEstimator::for_policy(policy),
            CompactionReason::Threshold
        )
        .unwrap()
        .is_none()
    );
    let plan = plan_compaction(
        &history,
        41,
        policy,
        costs,
        LocalEstimator::for_policy(policy),
        CompactionReason::RequestLimit,
    )
    .unwrap()
    .unwrap();
    let ids = history.message_source_ids().collect::<Vec<_>>();
    assert_eq!(plan.first_kept, ids.last().copied());
    assert_eq!(plan.messages_to_summarize().len(), 32);
    assert_eq!(
        plan.estimated_retained_tokens.tokens,
        estimate_messages(&history.messages[32..]).tokens + SCREENSHOT
    );

    // Nothing older remains to summarize.
    let alone = projection(vec![image_prompt("Seventeen screenshots", 17)]);
    assert!(
        plan_compaction(
            &alone,
            41,
            policy,
            image_costs(&alone, 10_000),
            LocalEstimator::for_policy(policy),
            CompactionReason::RequestLimit
        )
        .unwrap()
        .is_none()
    );
}

#[test]
fn image_costs_must_cover_every_message() {
    let history = screenshot_turns(2, image_prompt("Turn 2", 1));
    let mut costs = image_costs(&history, 0);
    costs.message_images.pop();
    assert!(matches!(
        plan_compaction(
            &history,
            41,
            CompactionPolicy::mac_qwen(),
            costs,
            &LocalEstimator::REPLAY,
            CompactionReason::Manual
        ),
        Err(CompactionError::InvalidProjection(_))
    ));
}

fn reasoning_history() -> NativeProjection {
    let mut answer = Message::text(Role::Assistant, "The answer is in src/lib.rs.");
    answer.content.insert(
        0,
        ContentBlock::thinking("Look for the parser first. ".repeat(40)),
    );
    let mut history = projection(vec![
        Message::text(Role::User, "Where is the parser?"),
        answer,
        image_prompt("And in this screenshot?", 2),
    ]);
    history.system.content = "Original system instruction".into();
    history
        .system
        .sections
        .push(("goal".into(), "Finish the declared goal".into()));
    history.system.tools.push(ToolDefinition {
        name: "read".into(),
        description: "Read an exact path".into(),
        parameters: serde_json::json!({"type":"object","properties":{"path":{"type":"string"}}}),
    });
    history
}

#[test]
fn the_local_estimator_reproduces_the_previous_estimates() {
    // Per fixture: each message's tokens with thinking replayed and without,
    // the request's tokens both ways, and the system prompt and tool schema
    // costs. The message and request numbers are the ones the local estimate
    // gave before the estimator existed, and the fixed costs those of the
    // calibrated fixed-prompt estimate; a change to the count that both
    // share fails here even when the two still agree.
    type Pinned = (&'static [u64], &'static [u64], [u64; 2], [u64; 2]);
    let fixtures: [(NativeProjection, Pinned); 5] = [
        (
            reasoning_history(),
            (
                &[58, 1_301, 309],
                &[58, 72, 309],
                [15_752, 14_523],
                [54, 58],
            ),
        ),
        (
            tool_history("small tool result".repeat(30)),
            (
                &[508, 103, 616],
                &[508, 103, 616],
                [11_227, 11_227],
                [32, 0],
            ),
        ),
        (
            tool_history("oversized tool output 🦊".repeat(20_000)),
            (
                &[508, 103, 585_042],
                &[508, 103, 585_042],
                [595_653, 595_653],
                [32, 0],
            ),
        ),
        (
            screenshot_turns(4, image_prompt("Compare these four.", 4)),
            (
                &[183, 59, 183, 59, 183, 59, 183, 59, 552],
                &[183, 59, 183, 59, 183, 59, 183, 59, 552],
                [27_856, 27_856],
                [32, 0],
            ),
        ),
        (
            checkpoint_projection("Prior summary", vec![Message::text(Role::User, "Continue")]),
            (&[170, 44], &[170, 44], [10_214, 10_214], [32, 0]),
        ),
    ];
    for (history, (replayed, without, requests, [system_prompt, tool_schemas])) in &fixtures {
        let costs = image_costs(history, 10_000);
        for (replay, pinned, request) in
            [(true, replayed, requests[0]), (false, without, requests[1])]
        {
            let estimator = LocalEstimator::new(replay);
            let tokens = history
                .messages
                .iter()
                .map(|message| estimator.message_tokens(message))
                .collect::<Vec<_>>();
            assert_eq!(&tokens, pinned, "replay: {replay}");
            let total = pinned.iter().sum::<u64>();
            assert_eq!(estimator.messages_tokens(&history.messages), total);
            assert_eq!(
                estimate_messages_for_context(&history.messages, replay).tokens,
                total
            );
            assert_eq!(
                estimator.request_tokens(history, &costs),
                TokenEstimate {
                    tokens: request,
                    method: EstimateMethod::ConservativeUtf8BytesPlusOneEighth,
                }
            );
            assert_eq!(request, total + costs.total());
            assert_eq!(
                estimator.fixed_costs(&history.system),
                FixedContextCosts {
                    system_prompt: *system_prompt,
                    tool_schemas: *tool_schemas,
                    images: 0,
                    other: 0,
                }
            );
            assert_eq!(
                estimator.fixed_costs(&history.system),
                FixedContextCosts::from_system(&history.system, 0, 0)
            );
        }
    }
    let fixtures = fixtures.map(|(history, _)| history);
    let reasoning = &fixtures[0];
    assert!(
        LocalEstimator::REPLAY.messages_tokens(&reasoning.messages)
            > LocalEstimator::WITHOUT_THINKING.messages_tokens(&reasoning.messages),
        "thinking counts only when it is replayed"
    );
    let mut policy = CompactionPolicy::mac_qwen();
    assert_eq!(*LocalEstimator::for_policy(policy), LocalEstimator::REPLAY);
    policy.replay_thinking = false;
    assert_eq!(
        *LocalEstimator::for_policy(policy),
        LocalEstimator::WITHOUT_THINKING
    );
}

#[test]
fn sealed_thinking_stays_out_of_local_estimates_and_summary_transcripts() {
    let blobs = quip_store::BlobStore::in_memory();
    let long = "SEALED-BLOB-REASONING ".repeat(1_000);
    let source = blobs
        .put(long.as_bytes(), "text/plain", long.len() as u64)
        .unwrap();
    let seal = || {
        Some(Box::new(ReasoningSeal {
            family: SealFamily::Anthropic,
            model: "claude-opus-5-5".into(),
            endpoint: "3f9c0a61d2b84e07".into(),
            kind: SealKind::Signature,
            payload: "SEAL-PAYLOAD".into(),
            item_id: None,
            summary: Vec::new(),
        }))
    };
    let mut unsealed = Message::text(Role::Assistant, "answer");
    unsealed
        .content
        .insert(0, ContentBlock::thinking("unsealed reasoning"));
    let mut sealed = unsealed.clone();
    sealed.content.splice(
        0..0,
        [
            ContentBlock::Thinking {
                text: "SEALED-REASONING ".repeat(50),
                seal: seal(),
            },
            ContentBlock::TextBlob {
                source,
                preview: "SEALED-BLOB-REASONING".into(),
                kind: TextBlobKind::Thinking,
                seal: seal(),
                item: None,
            },
        ],
    );
    sealed.content.push(ContentBlock::Thinking {
        text: "SEALED-FOREIGN".into(),
        seal: Some(Box::new(ReasoningSeal::unreadable())),
    });
    for replay in [true, false] {
        let estimator = LocalEstimator::new(replay);
        assert_eq!(
            estimator.message_tokens(&sealed),
            estimator.message_tokens(&unsealed),
            "replay: {replay}"
        );
    }
    assert!(
        LocalEstimator::REPLAY.message_tokens(&unsealed)
            > LocalEstimator::WITHOUT_THINKING.message_tokens(&unsealed),
        "unsealed thinking still counts when it is replayed"
    );
    let transcript = |message: &Message| {
        let mut cursor = TranscriptCursor::with_blobs(std::slice::from_ref(message), &blobs);
        let mut result = String::new();
        while let Some((chunk, next)) = cursor.preview(509).unwrap() {
            result.push_str(&chunk);
            cursor = next;
        }
        result
    };
    let summarized = transcript(&sealed);
    assert!(!summarized.contains("SEALED"), "{summarized}");
    assert!(summarized.contains("unsealed reasoning") && summarized.contains("answer"));
    assert_eq!(summarized, transcript(&unsealed));
}

/// Charges every message `per_message` tokens, and a summary containing
/// `large` far more than any window, so a test can see where each number
/// came from.
struct Flat {
    per_message: u64,
    large: &'static str,
}

impl ContextEstimator for Flat {
    fn request_tokens(&self, projection: &NativeProjection, costs: &ContextCosts) -> TokenEstimate {
        TokenEstimate {
            tokens: self.messages_tokens(&projection.messages) + costs.total(),
            method: EstimateMethod::ConservativeUtf8BytesPlusOneEighth,
        }
    }

    fn message_tokens(&self, message: &Message) -> u64 {
        let large = message.content.iter().any(
            |block| matches!(block, ContentBlock::Text { text, .. } if text.contains(self.large)),
        );
        if large { 1 << 40 } else { self.per_message }
    }

    fn fixed_costs(&self, _: &SystemState) -> FixedContextCosts {
        FixedContextCosts::default()
    }
}

#[tokio::test]
async fn plans_size_the_threshold_retention_and_summary_with_their_estimator() {
    let history = projection(
        (0..6)
            .map(|turn| {
                let role = if turn % 2 == 0 {
                    Role::User
                } else {
                    Role::Assistant
                };
                Message::text(role, format!("Turn {turn}: ").repeat(1_000))
            })
            .collect(),
    );
    let ids = history.message_source_ids().collect::<Vec<_>>();
    let mut policy = CompactionPolicy::for_capacity(65_536, 4_096).unwrap();
    policy.keep_recent_tokens = 250;
    let fixed = FixedContextCosts::default();
    let local = plan_compaction(
        &history,
        41,
        policy,
        fixed,
        LocalEstimator::for_policy(policy),
        CompactionReason::Threshold,
    )
    .unwrap()
    .expect("about 54K local tokens pass the 48K trigger");
    assert_eq!(
        local.estimated_tokens_before.tokens,
        estimate_messages(&history.messages).tokens
    );
    // No single local message fits 250 tokens, so only the newest is kept.
    assert_eq!(local.first_kept, ids.last().copied());

    let flat = Flat {
        per_message: 100,
        large: "LARGE-SUMMARY",
    };
    assert!(
        plan_compaction(
            &history,
            41,
            policy,
            fixed,
            &flat,
            CompactionReason::Threshold,
        )
        .unwrap()
        .is_none(),
        "600 tokens never reach the trigger"
    );
    let plan = plan_compaction(&history, 41, policy, fixed, &flat, CompactionReason::Manual)
        .unwrap()
        .unwrap();
    assert_eq!(plan.estimated_tokens_before.tokens, 600);
    assert_eq!(plan.estimated_retained_tokens.tokens, 200);
    assert_eq!(plan.first_kept, Some(ids[4]));
    assert_eq!(plan.messages_to_summarize().len(), 4);
    let mut provider = Scripted::new([Ok(SummaryResponse::text("Short summary."))]);
    prepare_checkpoint(plan, &mut provider, &Cancellation::default())
        .await
        .unwrap();

    // The summary check counts the checkpoint with the same estimator.
    let plan = plan_compaction(&history, 41, policy, fixed, &flat, CompactionReason::Manual)
        .unwrap()
        .unwrap();
    let mut provider = Scripted::new([Ok(SummaryResponse::text("A LARGE-SUMMARY."))]);
    assert!(matches!(
        prepare_checkpoint(plan, &mut provider, &Cancellation::default()).await,
        Err(CompactionError::SummaryTooLarge { tokens, .. }) if tokens == 1 << 40
    ));
}

#[test]
fn external_policies_trigger_at_the_cli_threshold_less_the_output_reserve() {
    // EP §5.7's worked numbers for a 128K-output Claude model; Claude Code
    // compacts 33,000 tokens below the window.
    for (window, output, trigger) in [
        (400_000, 32_768, 367_000),
        (200_000, 25_000, 167_000),
        (1_000_000, 32_768, 967_000),
    ] {
        let policy = CompactionPolicy::for_external(window, 128_000, window - 33_000).unwrap();
        assert_eq!(policy.context_window, window);
        assert_eq!(policy.output_tokens, output, "{window}");
        assert_eq!(policy.trigger_tokens(), trigger, "{window}");
        assert_eq!(policy.reserve_tokens, window - trigger);
    }
    // A CLI threshold above the window less the output reserve is lowered to it.
    let policy = CompactionPolicy::for_external(100_000, 64_000, 99_000).unwrap();
    assert_eq!(policy.output_tokens, 12_500);
    assert_eq!(policy.trigger_tokens(), 87_500);
}

/// A format 2 mail batch from a child, one message per body.
fn mail_batch(bodies: &[String]) -> (NodePayload, Vec<MailId>) {
    let (child, parent) = (SessionId::new(), SessionId::new());
    let items = bodies
        .iter()
        .enumerate()
        .map(|(index, body)| {
            let id = MailId::new();
            AgentInboxItem {
                item: MailItem {
                    sequence: index as u64 + 1,
                    mail: AgentMail {
                        id,
                        from: child,
                        to: parent,
                        reply_to: None,
                        kind: MailKind::Result,
                        body: body.clone(),
                        attachments: Vec::new(),
                    },
                },
                context: Some(AgentMailContext::new(id, id, AgentMailOrigin::Agent)),
                accepted_at: None,
                state: None,
            }
        })
        .collect::<Vec<_>>();
    let ids = items.iter().map(|item| item.item.mail.id).collect();
    let envelope = MailEnvelope {
        format: MailEnvelope::FORMAT,
        staged_at: 1,
        ..MailEnvelope::default()
    };
    (
        NodePayload::AgentMail {
            items,
            framing: None,
            envelope: Some(Box::new(envelope)),
        },
        ids,
    )
}

/// Append `payload` to the end of `history`'s path.
fn append(history: &mut Vec<ConversationNode>, payload: NodePayload) {
    let last = history.last().unwrap();
    let node = ConversationNode {
        id: NodeId::new(),
        session_id: last.session_id,
        branch_id: last.branch_id,
        parent: Some(last.id),
        payload,
        created_at: 1,
    };
    history.push(node);
}

async fn checkpoint(plan: CompactionPlan<'_>) -> NodePayload {
    let mut provider = Scripted::new([Ok(SummaryResponse::text(
        "The user set a goal and the older work is done.",
    ))]);
    prepare_checkpoint(plan, &mut provider, &Cancellation::default())
        .await
        .unwrap()
        .into_payload()
}

#[tokio::test]
async fn compaction_keeps_the_newest_unread_mail() {
    let (read, _) = mail_batch(&["An older result the model already read.".into()]);
    let (unread, _) = mail_batch(&["The newest result: the build passed on λ.".into()]);
    let mut history = nodes(vec![
        NodePayload::Message(Message::text(
            Role::User,
            "Earlier goal and work".repeat(200),
        )),
        read,
        NodePayload::Message(Message::text(Role::Assistant, "I read it.".repeat(100))),
        unread,
    ]);
    let mail = history[3].id;
    let projection = project_native(&history).unwrap();
    let newest = projection.unread_mail.clone().unwrap();
    assert_eq!((newest.node_id, newest.start), (mail, 4));
    assert_eq!(newest.excerpt, None, "a short message is its own excerpt");
    let plan = plan_compaction(
        &projection,
        41,
        CompactionPolicy::mac_qwen(),
        FixedContextCosts::default(),
        &LocalEstimator::REPLAY,
        CompactionReason::CapacityRecovery,
    )
    .unwrap()
    .unwrap();
    assert_eq!(plan.first_kept, Some(mail));
    assert_eq!(plan.excerpted_mail, None);
    let summarized = transcript(plan.messages_to_summarize());
    assert!(summarized.contains("An older result"));
    assert!(!summarized.contains("The newest result"));
    append(&mut history, checkpoint(plan).await);
    let after = project_native(&history).unwrap();
    assert_eq!(after.messages.len(), 3);
    assert_eq!(after.messages[1..], projection.messages[4..]);
    assert_eq!(after.unread_mail.map(|unread| unread.node_id), Some(mail));

    // A model response reads the mail; capacity recovery then summarizes
    // it like everything else.
    append(
        &mut history,
        NodePayload::Message(Message::text(Role::Assistant, "Noted.")),
    );
    let replied = project_native(&history).unwrap();
    assert_eq!(replied.unread_mail, None);
    let plan = plan_compaction(
        &replied,
        42,
        CompactionPolicy::mac_qwen(),
        FixedContextCosts::default(),
        &LocalEstimator::REPLAY,
        CompactionReason::CapacityRecovery,
    )
    .unwrap()
    .unwrap();
    assert_eq!(plan.first_kept, None);
}

/// A second recovery right after the first, when the retried request still
/// does not fit, keeps the mail the first one kept: the earlier summary is
/// summarized again in its place.
#[tokio::test]
async fn a_second_capacity_recovery_keeps_the_unread_mail() {
    let (read, _) = mail_batch(&["An older result the model already read.".into()]);
    let (unread, _) = mail_batch(&["The newest result: the build passed on λ.".into()]);
    let mut history = nodes(vec![
        NodePayload::Message(Message::text(
            Role::User,
            "Earlier goal and work".repeat(200),
        )),
        read,
        NodePayload::Message(Message::text(Role::Assistant, "I read it.".repeat(100))),
        unread,
    ]);
    let mail = history[3].id;
    let recover = |projection| {
        plan_compaction(
            projection,
            41,
            CompactionPolicy::mac_qwen(),
            FixedContextCosts::default(),
            &LocalEstimator::REPLAY,
            CompactionReason::CapacityRecovery,
        )
        .unwrap()
        .unwrap()
    };
    let first = project_native(&history).unwrap();
    append(&mut history, checkpoint(recover(&first)).await);
    let after = project_native(&history).unwrap();
    assert_eq!(after.unread_mail.as_ref().unwrap().start, 1);

    let plan = recover(&after);
    assert_eq!(plan.first_kept, Some(mail));
    assert_eq!(plan.previous_summary(), "");
    let summarized = transcript(plan.messages_to_summarize());
    assert!(
        summarized.contains("The user set a goal and the older work is done."),
        "{summarized}"
    );
    assert!(!summarized.contains("The newest result"), "{summarized}");
    append(&mut history, checkpoint(plan).await);
    let again = project_native(&history).unwrap();
    assert_eq!(again.messages[1..], first.messages[4..]);
    assert_eq!(again.unread_mail.map(|unread| unread.node_id), Some(mail));
}

#[test]
fn request_limit_compaction_keeps_the_newest_unread_mail() {
    let (unread, _) = mail_batch(&["The child found the failing test.".into()]);
    let history = nodes(vec![
        NodePayload::Message(Message::text(
            Role::User,
            "Earlier goal and work".repeat(200),
        )),
        NodePayload::Message(Message::text(Role::Assistant, "Working on it.".repeat(100))),
        unread,
        NodePayload::Message(Message::text(Role::User, "And check the logs.")),
    ]);
    let projection = project_native(&history).unwrap();
    assert_eq!(
        projection.unread_mail.as_ref().map(|unread| unread.node_id),
        Some(history[2].id),
        "a user message does not read mail"
    );
    let plan = plan_compaction(
        &projection,
        41,
        CompactionPolicy::mac_qwen(),
        FixedContextCosts::default(),
        &LocalEstimator::REPLAY,
        CompactionReason::RequestLimit,
    )
    .unwrap()
    .unwrap();
    // Without the mail, only the newest unit, the user's message, would stay.
    assert_eq!(plan.first_kept, Some(history[2].id));
    assert_eq!(plan.messages_to_summarize().len(), 2);
    assert_eq!(
        plan.estimated_retained_tokens.tokens,
        estimate_messages(&projection.messages[2..]).tokens
    );
}

#[tokio::test]
async fn capacity_recovery_projects_an_oversized_batch_as_excerpts() {
    let bodies = ["first", "second"].map(|name| {
        format!("The {name} report begins here. ") + &"Measured detail line. ".repeat(6_000)
    });
    let (batch, ids) = mail_batch(&bodies);
    let mut history = nodes(vec![
        NodePayload::Message(Message::text(
            Role::User,
            "Earlier goal and work".repeat(200),
        )),
        batch,
    ]);
    let mail = history[1].id;
    let policy = CompactionPolicy::for_capacity(32_768, 32_768).unwrap();
    let projection = project_native(&history).unwrap();
    assert!(projection.unread_mail.as_ref().unwrap().excerpt.is_some());
    let plan = plan_compaction(
        &projection,
        41,
        policy,
        FixedContextCosts::default(),
        LocalEstimator::for_policy(policy),
        CompactionReason::CapacityRecovery,
    )
    .unwrap()
    .unwrap();
    assert_eq!(plan.first_kept, Some(mail));
    assert_eq!(plan.excerpted_mail, Some(mail));
    assert!(plan.estimated_retained_tokens.tokens < 8_192);
    append(&mut history, checkpoint(plan).await);
    let after = project_native(&history).unwrap();
    assert_eq!(after.excerpted_mail, Some(mail));
    let text = after.messages[2]
        .content
        .iter()
        .filter_map(|block| match block {
            ContentBlock::Text { text, .. } => Some(text.as_str()),
            _ => None,
        })
        .collect::<String>();
    for (id, body) in ids.iter().zip(&bodies) {
        let shown = &body[..2048];
        assert!(text.contains(shown.trim_end()));
        assert!(text.contains(&format!(
            "[Excerpt: the first 2048 of {} bytes. Read the whole message with agent_mail_read {{\"mail\": [\"{id}\"]}}.]",
            body.len()
        )));
    }
    assert!(text.len() < 8 * 1024, "{} bytes", text.len());
    assert!(
        estimate_messages(&after.messages).tokens <= policy.trigger_tokens(),
        "the retried request fits"
    );
}
