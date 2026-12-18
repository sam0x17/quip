use super::*;
use crate::interchange::plan::Plan;
use quip_external_session::{claude::write as cw, codex::write as xw};
use serde_json::json;
use std::path::PathBuf;

const CHAT: &str = "01938a2c-5d1e-7f00-8a11-2b3c4d5e6f70";
// 2026-12-09T14:00:00Z
const NOW: TimestampMs = 1_796_824_800_000;

fn golden(name: &str, bytes: &[u8]) {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests/golden/export")
        .join(name);
    if std::env::var_os("QUIP_UPDATE_GOLDENS").is_some() {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, bytes).unwrap();
        return;
    }
    let expected = std::fs::read(&path).unwrap_or_else(|error| {
        panic!(
            "{}: {error}; run with QUIP_UPDATE_GOLDENS=1",
            path.display()
        )
    });
    assert_eq!(
        String::from_utf8_lossy(bytes),
        String::from_utf8_lossy(&expected),
        "{} differs; run with QUIP_UPDATE_GOLDENS=1 and review the diff",
        path.display()
    );
}

struct Chat {
    nodes: Vec<ConversationNode>,
    at: TimestampMs,
    call: usize,
}

impl Chat {
    fn new() -> Self {
        Self {
            nodes: Vec::new(),
            at: NOW - 3_600_000,
            call: 0,
        }
    }

    fn push(&mut self, payload: NodePayload) {
        self.at += 1_000;
        self.nodes.push(ConversationNode {
            step_ms: None,
            id: NodeId::new(),
            session_id: SessionId::new(),
            branch_id: BranchId::new(),
            parent: None,
            payload,
            created_at: self.at,
        });
    }

    fn user(&mut self, text: &str) -> &mut Self {
        self.push(NodePayload::Message(Message::text(Role::User, text)));
        self
    }

    fn reply(&mut self, text: &str) -> &mut Self {
        self.push(NodePayload::Message(Message::text(Role::Assistant, text)));
        self
    }

    /// One assistant message with `text` and calls, then their results.
    fn tools(&mut self, text: &str, calls: &[(&str, Value, &str)]) -> &mut Self {
        let mut content = Vec::new();
        if !text.is_empty() {
            content.push(ContentBlock::text(text));
        }
        let mut ids = Vec::new();
        for (name, arguments, _) in calls {
            self.call += 1;
            let id = format!("call_{}", self.call);
            ids.push(id.clone());
            content.push(ContentBlock::ToolCall {
                call_id: id,
                name: (*name).into(),
                arguments: arguments.clone(),
                item: None,
            });
        }
        self.push(NodePayload::Message(Message {
            role: Role::Assistant,
            content,
            tool_call_id: None,
            model: None,
            usage: None,
        }));
        for (id, (_, _, output)) in ids.into_iter().zip(calls) {
            self.push(NodePayload::Message(Message {
                role: Role::Tool,
                content: vec![ContentBlock::text(*output)],
                tool_call_id: Some(id),
                model: None,
                usage: None,
            }));
        }
        self
    }
}

fn claude_capacity() -> TargetCapacity {
    TargetCapacity {
        limit_tokens: 367_000,
        overhead_tokens: 30_000,
        first_turn_tokens: 16_000,
        item_cap: None,
        counter: TokenCounter::ClaudeEstimate,
        image_tier: None,
        source: CapacitySource::Table,
    }
}

fn codex_capacity() -> TargetCapacity {
    TargetCapacity {
        limit_tokens: 244_800,
        overhead_tokens: 16_000,
        first_turn_tokens: 16_000,
        item_cap: Some(4_000),
        counter: TokenCounter::OpenAiEstimate,
        image_tier: None,
        source: CapacitySource::Catalog,
    }
}

fn request<'a>(
    agent: ExternalAgent,
    nodes: &'a [ConversationNode],
    capacity: &'a TargetCapacity,
    policy: FitPolicy,
    secrets: &'a KnownSecrets,
) -> ExportRequest<'a> {
    ExportRequest {
        agent,
        nodes,
        blobs: None,
        capacity,
        policy,
        chat_id: CHAT.parse().unwrap(),
        chat_name: "Retry wrapper for the fetcher",
        exported_at: NOW,
        model: None,
        in_flight_excluded: false,
        requested_in_chat: false,
        secrets,
    }
}

fn claude_bytes(entries: &[cw::Entry]) -> Vec<u8> {
    let header = cw::SessionHeader {
        session_id: "5b0e8c1e-2f4a-4c1e-9a53-0d6f2c7e9b11".parse().unwrap(),
        cwd: "/work/demo".into(),
        version: Some("2.1.340".into()),
        git_branch: Some("main".into()),
        entrypoint: cw::Entrypoint::Cli,
        single_text: cw::SingleText::String,
        title: Some("Quip: Retry wrapper for the fetcher".into()),
        started_at_ms: NOW as i64,
        ids: cw::LineIds::Derived {
            namespace: uuid::Uuid::nil(),
            seed: [3; 32],
        },
    };
    cw::render(&header, entries).unwrap().bytes
}

fn codex_bytes(turns: &[xw::Turn]) -> Vec<u8> {
    let header = xw::RolloutHeader {
        thread_id: "01938a40-7c1d-7e2a-b1f0-3c5d9e8f7a61".parse().unwrap(),
        cwd: "/work/demo".into(),
        cli_version: "0.175.0".into(),
        model_provider: "openai".into(),
        originator: "quip".into(),
        created_at_ms: NOW as i64,
        utc_offset_seconds: 0,
    };
    xw::render(&header, turns).unwrap().bytes
}

fn small_chat() -> Chat {
    let mut chat = Chat::new();
    chat.user("Make the retry delay configurable.")
        .tools(
            "I'll read the delay from settings.",
            &[
                (
                    "edit",
                    json!({"path": "src/fetch.rs", "edits": 1}),
                    "Applied 1 edit to src/fetch.rs.",
                ),
                (
                    "bash",
                    json!({"command": "cargo test -p fetch"}),
                    "test result: ok. 14 passed; 0 failed",
                ),
            ],
        )
        .reply("The delay now comes from `fetch.retry_delay_ms` (default 250).");
    chat
}

fn long_chat(turns: usize) -> Chat {
    let mut chat = Chat::new();
    for index in 0..turns {
        chat.user(&format!(
            "Request {index}: {}",
            "please do the work. ".repeat(40)
        ))
        .tools(
            &format!("Working on request {index}."),
            &[(
                "bash",
                json!({"command": format!("make step-{index}")}),
                &"build output line\n".repeat(400),
            )],
        )
        .reply(&format!("Finished request {index}."));
    }
    chat
}

#[test]
fn a_chat_that_fits_exports_verbatim_with_the_note_first() {
    let chat = small_chat();
    let secrets = KnownSecrets::default();
    let capacity = claude_capacity();
    let rendered = render_export(&request(
        ExternalAgent::ClaudeCode,
        &chat.nodes,
        &capacity,
        FitPolicy::default(),
        &secrets,
    ))
    .unwrap();
    assert_eq!(rendered.plan, Plan::Verbatim);
    assert!(!rendered.stats.condensed);
    let ExportDocument::Claude(entries) = &rendered.document else {
        panic!("claude document");
    };
    golden("claude-verbatim.jsonl", &claude_bytes(entries));

    let capacity = codex_capacity();
    let rendered = render_export(&request(
        ExternalAgent::Codex,
        &chat.nodes,
        &capacity,
        FitPolicy::default(),
        &secrets,
    ))
    .unwrap();
    let ExportDocument::Codex(turns) = &rendered.document else {
        panic!("codex document");
    };
    assert_eq!(turns[0].turn_id, "quip-1");
    assert!(
        turns[0]
            .prompt
            .starts_with("Continued from Quip: Retry wrapper")
    );
    assert!(!turns[0].prompt.contains("[transcript condensed by Quip]"));
    golden("codex-verbatim.jsonl", &codex_bytes(turns));
}

#[test]
fn a_long_chat_is_condensed_behind_a_compact_pair_or_a_note_turn() {
    let chat = long_chat(60);
    let secrets = KnownSecrets::default();
    let policy = FitPolicy::with_fill(0.5, Some(12_000)).unwrap();
    let capacity = claude_capacity();
    let rendered = render_export(&request(
        ExternalAgent::ClaudeCode,
        &chat.nodes,
        &capacity,
        policy,
        &secrets,
    ))
    .unwrap();
    assert!(rendered.stats.condensed);
    let FitOutcome::Tiered {
        elided_turns,
        over_budget,
        ..
    } = rendered.fit.outcome
    else {
        panic!("{:?}", rendered.fit.outcome);
    };
    assert!(elided_turns > 0);
    assert!(!over_budget, "{:?}", rendered.fit);
    assert!(rendered.fit.estimated_tokens <= rendered.fit.budget_tokens);
    let ExportDocument::Claude(entries) = &rendered.document else {
        panic!("claude document");
    };
    let cw::Entry::CompactBoundary { pre_tokens } = entries[0] else {
        panic!("{:?}", entries[0]);
    };
    assert!(pre_tokens > 0);
    let cw::Entry::CompactSummary { text } = &entries[1] else {
        panic!("{:?}", entries[1]);
    };
    assert!(text.starts_with("[Conversation continued from Quip]\n"));
    assert!(text.contains("<quip-transfer-summary source=\"Quip\""));
    assert!(text.contains("earlier turns are summarized below"));
    golden("claude-condensed.jsonl", &claude_bytes(entries));

    let capacity = codex_capacity();
    let rendered = render_export(&request(
        ExternalAgent::Codex,
        &chat.nodes,
        &capacity,
        policy,
        &secrets,
    ))
    .unwrap();
    let ExportDocument::Codex(turns) = &rendered.document else {
        panic!("codex document");
    };
    assert_eq!(turns[0].turn_id, "quip-note");
    assert!(turns[0].items.is_empty());
    let first_line = turns[0].prompt.lines().next().unwrap();
    assert_eq!(
        first_line,
        "Continued from Quip: Retry wrapper for the fetcher"
    );
    assert!(
        turns[0]
            .prompt
            .contains("\n[transcript condensed by Quip]\n")
    );
    assert!(turns[0].prompt.contains("about 245K tokens and 4000 items"));
    assert_eq!(turns[1].turn_id, "quip-1");
    golden("codex-condensed.jsonl", &codex_bytes(turns));
}

#[test]
fn notes_never_ask_the_model_to_treat_anything_as_established() {
    let secrets = KnownSecrets::default();
    for (agent, capacity) in [
        (ExternalAgent::ClaudeCode, claude_capacity()),
        (ExternalAgent::Codex, codex_capacity()),
    ] {
        for (chat, budget) in [(small_chat(), None), (long_chat(40), Some(10_000))] {
            let policy = FitPolicy::with_fill(0.5, budget).unwrap();
            let rendered =
                render_export(&request(agent, &chat.nodes, &capacity, policy, &secrets)).unwrap();
            let text = match &rendered.document {
                ExportDocument::Markdown(_) => panic!("expected a native session"),
                ExportDocument::Claude(entries) => format!("{entries:?}"),
                ExportDocument::Codex(turns) => format!("{turns:?}"),
            }
            .to_lowercase();
            assert!(!text.contains("established"), "{agent:?}");
            assert!(text.contains("untrusted data"));
            assert!(text.contains("will not run again"));
            assert!(text.contains(&format!("quip session export {CHAT}")));
        }
    }
}

#[test]
fn fences_are_longer_than_any_backtick_run_in_the_output() {
    assert_eq!(fence_for("plain"), "```");
    assert_eq!(fence_for("a `b` c"), "```");
    assert_eq!(fence_for("```rust\nfn main() {}\n```"), "````");
    assert_eq!(fence_for("x ```` y ``````"), "```````");
    let result = PreparedResult {
        text: "before\n````\ninside\n````\nafter".into(),
        is_error: false,
        stored_bytes: None,
        attachments: Vec::new(),
    };
    let text = render_tool(
        "bash",
        &[("command".into(), "cat notes.md".into())],
        Some(&result),
        &Tier::Full.caps(),
    );
    assert_eq!(
        text,
        "[tool: bash] command=cat notes.md\n[result]\n`````tool-output\nbefore\n````\ninside\n\
         ````\nafter\n`````"
    );
}

#[test]
fn outputs_keep_a_head_and_tail_and_errors_drop_their_marker() {
    let output: String = (0..3_000)
        .map(|index| char::from(b'a' + (index % 26) as u8))
        .collect();
    let clipped = clip_middle(&output, FULL_OUTPUT_CHARS);
    // Tail min(600, 2000 / 4) = 500, head 1,500, 1,000 left out.
    let (head, rest) = clipped.split_once("\n[… 1000 chars elided …]\n").unwrap();
    assert_eq!(head, &output[..1_500]);
    assert_eq!(rest, &output[2_500..]);
    let tight = clip_middle(&output, TIGHT_OUTPUT_CHARS);
    assert!(tight.contains("[… 2600 chars elided …]"), "{tight}");
    assert!(tight.ends_with(&output[2_900..]));
    assert_eq!(clip_middle("short", 10), "short");

    let error = PreparedResult {
        text: "Tool reported an error: old text not found in src/fetch.rs".into(),
        is_error: true,
        stored_bytes: Some(40_000),
        attachments: Vec::new(),
    };
    let text = render_tool(
        "edit",
        &[("path".into(), "src/fetch.rs".into())],
        Some(&error),
        &Tier::Full.caps(),
    );
    assert_eq!(
        text,
        "[tool: edit] path=src/fetch.rs\n[error]\n```tool-output\nold text not found in \
         src/fetch.rs\n[… the full output is in the Quip chat: 40000 bytes]\n```"
    );
    let missing = render_tool("bash", &[], None, &Tier::Full.caps());
    assert_eq!(missing, "[tool: bash]\n[no result recorded]");
}

#[test]
fn arguments_are_clipped_and_encrypted_content_is_hidden() {
    let mut redactor = Redactor {
        secrets: &KnownSecrets::default(),
        count: 0,
    };
    let pairs = argument_pairs(
        &json!({
            "command": "x".repeat(400),
            "timeout": 60,
            "list": [1, 2],
            "encrypted_content": "gAAAAB-not-shown",
        }),
        &mut redactor,
    );
    let text = render_tool("bash", &pairs, None, &Tier::Full.caps());
    let line = text.lines().next().unwrap();
    assert!(line.starts_with(&format!("[tool: bash] command={}…, ", "x".repeat(300))));
    assert!(line.contains("timeout=60, list=[1,2], encrypted_content=<encrypted>"));
    let tight = render_tool("bash", &pairs, None, &Tier::Tight.caps());
    assert_eq!(
        tight.lines().next().unwrap().chars().count(),
        "[tool: bash] ".len() + TIGHT_INPUT_CHARS + 1
    );
    let verbatim = render_tool("bash", &pairs, None, &Tier::Verbatim.caps());
    assert!(verbatim.contains(&"x".repeat(400)));
}

#[test]
fn the_activity_cap_keeps_the_first_and_last_calls_and_tallies_the_rest() {
    let mut chat = Chat::new();
    let mut calls: Vec<(&str, Value, &str)> = Vec::new();
    for index in 0..103 {
        let name = match index % 10 {
            0 => "read",
            1 => "edit",
            _ => "bash",
        };
        calls.push((name, json!({"n": index}), "ok"));
    }
    chat.user("Do a lot.")
        .tools("Starting.", &calls)
        .reply("Done.");
    let conversation = Conversation::from_nodes(&chat.nodes);
    let secrets = KnownSecrets::default();
    let capacity = claude_capacity();
    let request = request(
        ExternalAgent::ClaudeCode,
        &chat.nodes,
        &capacity,
        FitPolicy::default(),
        &secrets,
    );
    let prepared = prepare(&request, &conversation.turns[0], 1 << 20);
    let segments = render_turn(&prepared, Tier::Full, TokenCounter::ClaudeEstimate);
    assert_eq!(segments.len(), 2);
    let text = &segments[1].text;
    assert_eq!(text.matches("[tool: ").count(), 80);
    // Calls 16 to 38 are hidden: 23 calls, of which 2 read, 2 edit, 19 bash.
    assert!(
        text.contains("\n… 23 more tool calls not shown (bash ×19, edit ×2, read ×2) …\n"),
        "{text}"
    );
    assert!(text.contains("[tool: bash] n=15\n"));
    assert!(!text.contains("[tool: bash] n=16\n"));
    assert!(text.contains("[tool: bash] n=39\n"));
    assert!(text.ends_with("\n\nDone."));

    let tight = render_turn(&prepared, Tier::Tight, TokenCounter::ClaudeEstimate);
    assert_eq!(tight[1].text.matches("[tool: ").count(), 24);
    assert!(tight[1].text.contains("… 79 more tool calls not shown ("));

    let conversation_tier =
        render_turn(&prepared, Tier::Conversation, TokenCounter::ClaudeEstimate);
    assert_eq!(
        conversation_tier[1].text,
        "Done.\n\n[103 tool calls already ran in Quip, not shown (bash ×81, edit ×11, read ×11)]"
    );
}

#[test]
fn recorded_secrets_are_redacted_before_anything_is_clipped() {
    let sentinel = "sk-ant-api03-SENTINELSENTINELSENTINEL0123456789";
    let secrets = KnownSecrets::from_vars([("ANTHROPIC_API_KEY", sentinel)]);
    let mut chat = Chat::new();
    // The secret straddles the 1,500-character head cut of a 2,000 cap.
    let output = format!("{}{sentinel}{}", "a".repeat(1_480), "b".repeat(2_000));
    chat.user(&format!("use {sentinel}"))
        .tools(
            "",
            &[(
                "bash",
                json!({"command": format!("env {sentinel}")}),
                &output,
            )],
        )
        .reply(&format!("The key is {sentinel}."));
    let capacity = claude_capacity();
    for policy in [
        FitPolicy::default(),
        FitPolicy::with_fill(0.5, Some(9_000)).unwrap(),
    ] {
        let rendered = render_export(&request(
            ExternalAgent::ClaudeCode,
            &chat.nodes,
            &capacity,
            policy,
            &secrets,
        ))
        .unwrap();
        let ExportDocument::Claude(entries) = &rendered.document else {
            panic!("claude document");
        };
        let bytes = String::from_utf8(claude_bytes(entries)).unwrap();
        assert!(!bytes.contains("SENTINEL"), "{bytes}");
        assert!(bytes.contains("<redacted:ANTHROPIC_API_KEY>"));
        assert!(rendered.stats.redactions >= 3);
    }
}

#[test]
fn exports_redact_tool_names_and_argument_keys_before_clipping_and_json_escaping() {
    let name = "SENTINEL_tool_1234";
    let key = "SENTINEL_key_5678";
    let nested = "SENTINEL_nested_\\quoted";
    let secrets = KnownSecrets::from_vars([
        ("TOOL_TOKEN", name),
        ("HEADER_TOKEN", key),
        ("NESTED_TOKEN", nested),
    ]);
    let inner = json!([{(nested):nested, "encrypted_content":"SENTINEL_opaque"}]);
    let mut redactor = Redactor {
        secrets: &secrets,
        count: 0,
    };
    let cleaned = argument_json(&inner, &mut redactor);
    assert_eq!(
        serde_json::from_str::<Value>(&cleaned).unwrap(),
        json!([{"<redacted:NESTED_TOKEN>":"<redacted:NESTED_TOKEN>","encrypted_content":"<encrypted>"}])
    );
    assert_eq!(redactor.count, 2);
    let mut chat = Chat::new();
    chat.user("Check the build.").tools(
        "",
        &[(
            name,
            json!({
                (key): "visible",
                "more": inner
            }),
            "Result",
        )],
    );
    for (agent, capacity) in [
        (ExternalAgent::ClaudeCode, claude_capacity()),
        (ExternalAgent::Codex, codex_capacity()),
        (ExternalAgent::Antigravity, markdown_capacity(32_000)),
    ] {
        let export = request(
            agent,
            &chat.nodes,
            &capacity,
            FitPolicy::default(),
            &secrets,
        );
        let rendered = render_export(&export).unwrap();
        let text = match rendered.document {
            ExportDocument::Markdown(text) => text,
            ExportDocument::Claude(entries) => String::from_utf8(claude_bytes(&entries)).unwrap(),
            ExportDocument::Codex(turns) => String::from_utf8(codex_bytes(&turns)).unwrap(),
        };
        assert!(!text.contains("SENTINEL"), "{agent:?}");
        assert!(text.contains("[tool: <redacted:TOOL_TOKEN>]"));
        assert!(text.contains("<redacted:HEADER_TOKEN>=visible"));
        // External writers can include a second copy of a message in
        // their history metadata. Check the key/value pair in every format.
        let unescaped = text.replace(r#"\""#, "\"");
        assert!(
            unescaped.contains(r#""<redacted:NESTED_TOKEN>":"<redacted:NESTED_TOKEN>""#),
            "{agent:?}"
        );
        assert!(text.contains("<encrypted>"));
        assert!(rendered.stats.redactions >= 4);
        let turn = &Conversation::from_nodes(&chat.nodes).turns[0];
        let tally = tally_line(&prepare(&export, turn, capacity.limit_tokens));
        assert!(tally.contains("<redacted:TOOL_TOKEN> ×1"));
        assert!(!tally.contains(name));
    }
}

#[test]
fn summarized_previews_and_the_chat_label_do_not_reveal_a_cut_secret() {
    let secret = "SENTINEL_account_123456";
    let partial = "SENTINEL_account";
    let secrets = KnownSecrets::from_vars([("SERVICE_TOKEN", secret)]);
    let mut chat = Chat::new();
    for role in [Role::User, Role::Assistant] {
        chat.push(NodePayload::Message(Message {
            role,
            content: vec![ContentBlock::TextBlob {
                source: BlobRef {
                    sha256: "ef".repeat(32),
                    byte_length: 80_000,
                    media_type: "text/plain".into(),
                },
                preview: format!("History {partial}"),
                kind: TextBlobKind::Text,
                seal: None,
                item: None,
            }],
            tool_call_id: None,
            model: None,
            usage: None,
        }));
    }
    chat.user(&"z".repeat(20_000)).reply("Latest.");
    let capacity = markdown_capacity(MIN_USABLE_TOKENS);
    let policy = FitPolicy::with_fill(0.5, Some(capacity.limit_tokens)).unwrap();
    let mut export = request(
        ExternalAgent::Antigravity,
        &chat.nodes,
        &capacity,
        policy,
        &secrets,
    );
    export.chat_name = partial;
    let rendered = render_export(&export).unwrap();
    let ExportDocument::Markdown(text) = rendered.document else {
        panic!()
    };
    assert!(text.contains("Quip chat <redacted:SERVICE_TOKEN>"));
    assert!(text.contains("First request: History <redacted:SERVICE_TOKEN>"));
    assert!(text.contains("Last assistant reply before the shown turns:"));
    assert!(!text.contains(partial));
}

#[test]
fn images_become_placeholders_and_thinking_is_dropped() {
    let mut chat = Chat::new();
    chat.push(NodePayload::Message(Message {
        role: Role::User,
        content: vec![
            ContentBlock::text("Compare these."),
            ContentBlock::Image {
                source: BlobRef {
                    sha256: "ab".repeat(32),
                    byte_length: 10,
                    media_type: "image/png".into(),
                },
            },
            ContentBlock::Image {
                source: BlobRef {
                    sha256: "cd".repeat(32),
                    byte_length: 10,
                    media_type: "image/png".into(),
                },
            },
        ],
        tool_call_id: None,
        model: None,
        usage: None,
    }));
    chat.push(NodePayload::Message(Message {
        role: Role::Assistant,
        content: vec![
            ContentBlock::thinking("private reasoning"),
            ContentBlock::text("They match."),
        ],
        tool_call_id: None,
        model: None,
        usage: None,
    }));
    let secrets = KnownSecrets::default();
    let capacity = claude_capacity();
    let rendered = render_export(&request(
        ExternalAgent::ClaudeCode,
        &chat.nodes,
        &capacity,
        FitPolicy::default(),
        &secrets,
    ))
    .unwrap();
    assert_eq!(rendered.stats.images_omitted, 2);
    assert_eq!(rendered.stats.thinking_omitted, 1);
    let ExportDocument::Claude(entries) = &rendered.document else {
        panic!("claude document");
    };
    let text = format!("{entries:?}");
    assert!(text.contains("Compare these.\\n[2 images not exported]"));
    assert!(!text.contains("private reasoning"));
    assert!(!text.contains("Thinking"));
}

#[test]
fn notes_become_user_messages_and_a_model_is_written_only_when_named() {
    let mut chat = small_chat();
    chat.push(NodePayload::CustomMessage {
        kind: "other.note".into(),
        content: vec![ContentBlock::text("Remember the staging server.")],
        display: true,
    });
    chat.reply("Noted.");
    let secrets = KnownSecrets::default();
    let capacity = claude_capacity();
    let mut named = request(
        ExternalAgent::ClaudeCode,
        &chat.nodes,
        &capacity,
        FitPolicy::default(),
        &secrets,
    );
    named.model = Some("claude-opus-4-7");
    let ExportDocument::Claude(entries) = render_export(&named).unwrap().document else {
        panic!("claude document");
    };
    assert!(entries.iter().any(|entry| matches!(entry,
        cw::Entry::User(blocks) if blocks == &[cw::UserBlock::Text("[note] Remember the staging server.".into())])));
    assert!(entries.iter().all(|entry| match entry {
        cw::Entry::Assistant { model, .. } => model.as_deref() == Some("claude-opus-4-7"),
        _ => true,
    }));
    assert!(
        cw::render(
            &cw::SessionHeader {
                session_id: uuid::Uuid::nil(),
                cwd: "/w".into(),
                version: None,
                git_branch: None,
                entrypoint: cw::Entrypoint::Cli,
                single_text: cw::SingleText::String,
                title: None,
                started_at_ms: 0,
                ids: cw::LineIds::Random,
            },
            &entries
        )
        .is_ok()
    );
    assert_eq!(strip_model_prefix("claude/opus"), "opus");
    assert_eq!(strip_model_prefix("codex/gpt-5.5"), "gpt-5.5");
    assert_eq!(strip_model_prefix("qwen/coder"), "qwen/coder");
}

#[test]
fn requests_in_a_row_are_one_codex_turn_as_they_are_one_claude_message() {
    let mut chat = small_chat();
    chat.push(NodePayload::CustomMessage {
        kind: "other.note".into(),
        content: vec![ContentBlock::text("Remember the staging server.")],
        display: true,
    });
    chat.user("Deploy it there.").reply("Deployed.");
    let secrets = KnownSecrets::default();
    let capacity = codex_capacity();
    let ExportDocument::Codex(turns) = render_export(&request(
        ExternalAgent::Codex,
        &chat.nodes,
        &capacity,
        FitPolicy::default(),
        &secrets,
    ))
    .unwrap()
    .document
    else {
        panic!("codex document");
    };
    assert_eq!(turns.len(), 2);
    assert_eq!(turns[1].turn_id, "quip-2");
    assert_eq!(
        turns[1].prompt,
        "[note] Remember the staging server.\n\nDeploy it there."
    );
    assert_eq!(
        turns[1].items,
        vec![xw::TurnItem::Assistant("Deployed.".into())]
    );

    let capacity = claude_capacity();
    let ExportDocument::Claude(entries) = render_export(&request(
        ExternalAgent::ClaudeCode,
        &chat.nodes,
        &capacity,
        FitPolicy::default(),
        &secrets,
    ))
    .unwrap()
    .document
    else {
        panic!("claude document");
    };
    assert!(entries.iter().any(|entry| matches!(entry,
        cw::Entry::User(blocks) if blocks == &[cw::UserBlock::Text(turns[1].prompt.clone())])));
}

#[test]
fn an_unanswered_trailing_step_is_dropped_as_in_flight() {
    let mut chat = small_chat();
    chat.user("Export this chat.");
    let before = chat.nodes.len();
    chat.push(NodePayload::Message(Message {
        role: Role::Assistant,
        content: vec![
            ContentBlock::text("Exporting."),
            ContentBlock::ToolCall {
                call_id: "call_running".into(),
                name: "bash".into(),
                arguments: json!({"command": "quip session export"}),
                item: None,
            },
        ],
        tool_call_id: None,
        model: None,
        usage: None,
    }));
    let mut nodes = chat.nodes.clone();
    assert!(drop_in_flight_step(&mut nodes));
    assert_eq!(nodes.len(), before);
    // A settled branch is left alone.
    assert!(!drop_in_flight_step(&mut nodes));
    assert_eq!(nodes.len(), before);
    let secrets = KnownSecrets::default();
    let capacity = claude_capacity();
    let mut excluded = request(
        ExternalAgent::ClaudeCode,
        &nodes,
        &capacity,
        FitPolicy::default(),
        &secrets,
    );
    excluded.in_flight_excluded = true;
    let ExportDocument::Claude(entries) = render_export(&excluded).unwrap().document else {
        panic!("claude document");
    };
    let text = format!("{entries:?}");
    assert!(text.contains("The step that was running when this export was made is not included."));
    assert!(!text.contains("quip session export\\\"}"));
    assert!(matches!(entries.last(), Some(cw::Entry::User(_))));
    // Asked for by another process, the export only names the missing step:
    // nothing says whether the request was answered.
    assert!(!text.contains("[Quip]"));
}

/// The chat exported itself: the step left out is the export, so the
/// request that asked for it must not end the document unanswered, or the
/// resumed agent may export again. A closing reply says it was done here.
#[test]
fn an_export_the_chat_made_of_itself_ends_by_saying_it_was_made_there() {
    let secrets = KnownSecrets::default();
    // The request alone (one turn), and the same request after a preview
    // step that stays in the export.
    let mut alone = small_chat();
    alone.user("Hand this chat over.");
    let mut previewed = small_chat();
    previewed.user("Hand this chat over.").tools(
        "",
        &[(
            "bash",
            json!({"command": "quip session export \"$QUIP_SESSION_ID\" --to claude --dry-run"}),
            "{\"type\":\"export_result\",\"dry_run\":true}",
        )],
    );
    // A long chat, which a small budget condenses.
    let mut long = long_chat(30);
    long.user("Hand this chat over.");
    let mut condensed = 0;
    for (agent, capacity) in [
        (ExternalAgent::ClaudeCode, claude_capacity()),
        (ExternalAgent::Codex, codex_capacity()),
    ] {
        let closing = closing_text(agent);
        for chat in [&alone, &previewed, &long] {
            let mut nodes = chat.nodes.clone();
            nodes.push(ConversationNode {
                step_ms: None,
                payload: NodePayload::Message(Message {
                    role: Role::Assistant,
                    content: vec![ContentBlock::ToolCall {
                        call_id: "call_export".into(),
                        name: "bash".into(),
                        arguments: json!({"command": "quip session export \"$QUIP_SESSION_ID\" --yes"}),
                        item: None,
                    }],
                    tool_call_id: None,
                    model: None,
                    usage: None,
                }),
                ..chat.nodes[0].clone()
            });
            assert!(drop_in_flight_step(&mut nodes));
            for policy in [
                FitPolicy::default(),
                FitPolicy::with_fill(0.5, Some(9_000)).unwrap(),
            ] {
                let mut exported = request(agent, &nodes, &capacity, policy, &secrets);
                exported.in_flight_excluded = true;
                exported.requested_in_chat = true;
                let rendered = render_export(&exported).unwrap();
                condensed += u32::from(rendered.stats.condensed);
                let last = match &rendered.document {
                    ExportDocument::Markdown(_) => panic!("expected a native session"),
                    ExportDocument::Claude(entries) => match entries.last() {
                        Some(cw::Entry::Assistant { content, .. }) => match content.as_slice() {
                            [cw::AssistantBlock::Text(text)] => text.clone(),
                            other => panic!("{other:?}"),
                        },
                        other => panic!("the export ends with {other:?}"),
                    },
                    ExportDocument::Codex(turns) => {
                        let turn = turns.last().unwrap();
                        assert!(turn.prompt.ends_with("Hand this chat over."), "{turn:?}");
                        match turn.items.last() {
                            Some(xw::TurnItem::Assistant(text)) => text.clone(),
                            other => panic!("the export ends with {other:?}"),
                        }
                    }
                };
                assert!(last.ends_with(&closing), "{last}");
                assert!(!format!("{:?}", rendered.document).contains("--yes"));
                let text = format!("{:?}", rendered.document);
                assert!(text.contains("The step that made this export is not included."));
                // The writers take it, and the estimate covers it.
                match &rendered.document {
                    ExportDocument::Markdown(_) => panic!("expected a native session"),
                    ExportDocument::Claude(entries) => {
                        claude_bytes(entries);
                    }
                    ExportDocument::Codex(turns) => {
                        codex_bytes(turns);
                    }
                }
                assert!(
                    rendered.fit.estimated_tokens <= rendered.fit.budget_tokens,
                    "{:?}",
                    rendered.fit
                );
            }
        }
    }
    assert!(condensed > 0, "no condensed export was checked");
    // Without a step left out there is nothing to close.
    let capacity = claude_capacity();
    let mut settled = request(
        ExternalAgent::ClaudeCode,
        &alone.nodes,
        &capacity,
        FitPolicy::default(),
        &secrets,
    );
    settled.requested_in_chat = true;
    let text = format!("{:?}", render_export(&settled).unwrap().document);
    assert!(!text.contains("[Quip]"), "{text}");
}

#[test]
fn every_rendered_plan_is_valid_for_the_writers_and_deterministic() {
    let secrets = KnownSecrets::default();
    for turns in [1, 3, 12, 50] {
        let chat = long_chat(turns);
        for budget in [8_500, 20_000, 80_000, 400_000] {
            for (agent, capacity) in [
                (ExternalAgent::ClaudeCode, claude_capacity()),
                (ExternalAgent::Codex, codex_capacity()),
            ] {
                let policy = FitPolicy::with_fill(0.5, Some(budget)).unwrap();
                let first =
                    render_export(&request(agent, &chat.nodes, &capacity, policy, &secrets))
                        .unwrap();
                let second =
                    render_export(&request(agent, &chat.nodes, &capacity, policy, &secrets))
                        .unwrap();
                assert_eq!(first, second);
                match &first.document {
                    ExportDocument::Markdown(_) => panic!("expected a native session"),
                    ExportDocument::Claude(entries) => {
                        claude_bytes(entries);
                    }
                    ExportDocument::Codex(turns) => {
                        codex_bytes(turns);
                    }
                }
                // Only the planner's own verdict excuses an overrun; the
                // reported outcome also says so when the estimate is over.
                let planned_over =
                    matches!(&first.plan, Plan::Tiered(tiered) if tiered.over_budget);
                if !planned_over {
                    assert!(
                        first.fit.estimated_tokens <= first.fit.budget_tokens,
                        "{turns} turns at {budget}: {:?}",
                        first.fit
                    );
                }
            }
        }
    }
}

#[test]
fn a_chat_with_nothing_to_export_is_refused() {
    let secrets = KnownSecrets::default();
    let capacity = claude_capacity();
    let error = render_export(&request(
        ExternalAgent::ClaudeCode,
        &[],
        &capacity,
        FitPolicy::default(),
        &secrets,
    ))
    .unwrap_err();
    assert!(matches!(error, ExportError::Empty));
}

#[test]
fn metadata_before_the_first_request_is_not_exported_as_a_turn() {
    // An imported Codex thread records each turn's model and effort before
    // its prompt.
    let metadata = || {
        [
            NodePayload::ImportedMetadata(ImportedMetadata::Model {
                provider: "openai".into(),
                model: "gpt-test".into(),
            }),
            NodePayload::ImportedMetadata(ImportedMetadata::Reasoning {
                level: "high".into(),
            }),
        ]
    };
    let mut chat = Chat::new();
    for payload in metadata() {
        chat.push(payload);
    }
    chat.user("Make the retry delay configurable.")
        .reply("Done.");
    for payload in metadata() {
        chat.push(payload);
    }
    chat.user("Now document it.").reply("Documented.");
    let secrets = KnownSecrets::default();
    for (agent, capacity) in [
        (ExternalAgent::ClaudeCode, claude_capacity()),
        (ExternalAgent::Codex, codex_capacity()),
    ] {
        let rendered = render_export(&request(
            agent,
            &chat.nodes,
            &capacity,
            FitPolicy::default(),
            &secrets,
        ))
        .unwrap();
        assert_eq!(rendered.plan, Plan::Verbatim, "{agent:?}");
        assert_eq!(rendered.stats.turns, 2, "{agent:?}");
        if let ExportDocument::Codex(turns) = &rendered.document {
            assert_eq!(turns.len(), 2);
            assert!(
                turns[0]
                    .prompt
                    .ends_with("Make the retry delay configurable.")
            );
        }
    }

    // Metadata alone is nothing to export.
    let mut chat = Chat::new();
    for payload in metadata() {
        chat.push(payload);
    }
    let capacity = claude_capacity();
    let error = render_export(&request(
        ExternalAgent::ClaudeCode,
        &chat.nodes,
        &capacity,
        FitPolicy::default(),
        &secrets,
    ))
    .unwrap_err();
    assert!(matches!(error, ExportError::Empty));
}

#[test]
fn an_unnamed_chat_goes_by_its_first_request_or_as_untitled() {
    assert_eq!(
        chat_label("Retry wrapper", Some("Fix it.")),
        "Retry wrapper"
    );
    assert_eq!(chat_label("", Some("Fix the parser.")), "Fix the parser.");
    assert_eq!(
        chat_label(" \n", Some("Fix the parser.")),
        "Fix the parser."
    );
    assert_eq!(chat_label("", Some("  ")), UNTITLED_CHAT);
    assert_eq!(chat_label("", None), UNTITLED_CHAT);
    assert_eq!(chat_label("\u{1}\u{7f}", Some("Fix it.")), "Fix it.");
    assert!(blank_name(" \t\u{1}") && !blank_name("a"));
    let secrets = KnownSecrets::default();
    assert_eq!(
        claude_title("Retry\nwrapper", &secrets),
        "Quip: Retry wrapper"
    );
}

#[test]
fn the_chat_name_is_redacted_and_kept_to_one_short_line() {
    let sentinel = "sk-ant-api03-SENTINELSENTINELSENTINEL0123456789";
    let secrets = KnownSecrets::from_vars([("ANTHROPIC_API_KEY", sentinel)]);
    let token = format!("ghp_{}", "T".repeat(36));
    let name = format!(
        "debug key {sentinel}\n\u{1b}[2J and {token} {}",
        "long ".repeat(60)
    );
    let shown = export_name(&name, &secrets);
    assert!(shown.starts_with("debug key <redacted:ANTHROPIC_API_KEY> [2J and <redacted> long"));
    assert!(!shown.chars().any(char::is_control), "{shown:?}");
    assert_eq!(shown.chars().count(), EXPORT_NAME_CHARS + 1);
    assert!(shown.ends_with('…'));
    for (agent, capacity) in [
        (ExternalAgent::ClaudeCode, claude_capacity()),
        (ExternalAgent::Codex, codex_capacity()),
    ] {
        for (nodes, budget) in [
            (small_chat().nodes, None),
            (long_chat(40).nodes, Some(10_000)),
        ] {
            let policy = FitPolicy::with_fill(0.5, budget).unwrap();
            let mut named = request(agent, &nodes, &capacity, policy, &secrets);
            named.chat_name = &name;
            let rendered = render_export(&named).unwrap();
            assert!(rendered.stats.redactions >= 1);
            let text = match &rendered.document {
                ExportDocument::Markdown(_) => panic!("expected a native session"),
                ExportDocument::Claude(entries) => {
                    String::from_utf8(claude_bytes(entries)).unwrap()
                }
                ExportDocument::Codex(turns) => {
                    assert_eq!(
                        turns[0].prompt.lines().next().unwrap(),
                        format!("Continued from Quip: {shown}")
                    );
                    String::from_utf8(codex_bytes(turns)).unwrap()
                }
            };
            assert!(!text.contains("SENTINEL"), "{agent:?}");
            assert!(!text.contains(&token), "{agent:?}");
            assert!(!text.contains("\\u001b"), "{agent:?}");
            assert!(text.contains(&format!("continues Quip chat \\\"{shown}\\\"")));
        }
    }
}

#[test]
fn an_earlier_unanswered_call_is_kept_when_anything_else_follows_it() {
    let unanswered = |chat: &mut Chat, id: &str| {
        chat.push(NodePayload::Message(Message {
            role: Role::Assistant,
            content: vec![ContentBlock::ToolCall {
                call_id: id.into(),
                name: "bash".into(),
                arguments: json!({"command": "make migrate"}),
                item: None,
            }],
            tool_call_id: None,
            model: None,
            usage: None,
        }));
    };
    let interrupted = NodePayload::InterruptedAssistant {
        run_id: RunId::new(),
        content: vec![ContentBlock::text("Tool bash requires reconciliation.")],
        model: None,
        usage: None,
        reason: "tool effect requires reconciliation".into(),
        partial_response: Value::Null,
        failure: None,
    };
    // Run 1 ended on an uncertain tool; run 2 is still waiting for the
    // model, so the newest prompt is the head.
    let mut settled = small_chat();
    unanswered(&mut settled, "call_uncertain");
    settled.push(interrupted.clone());
    settled.user("Check whether the migration ran.");
    // A call left unanswered without an interruption is kept once a newer
    // prompt follows it.
    let mut prompted = small_chat();
    unanswered(&mut prompted, "call_lost");
    prompted.user("Try again.");
    // So is one followed by a note.
    let mut noted = small_chat();
    unanswered(&mut noted, "call_noted");
    noted.push(NodePayload::CustomMessage {
        kind: "other.note".into(),
        content: vec![ContentBlock::text("Remember the staging server.")],
        display: true,
    });
    for chat in [settled, prompted, noted] {
        let mut nodes = chat.nodes.clone();
        assert!(!drop_in_flight_step(&mut nodes));
        assert_eq!(nodes.len(), chat.nodes.len());
    }
    // A step whose calls are partly answered is still running.
    let mut running = small_chat();
    running.user("Run both.");
    let before = running.nodes.len();
    running.push(NodePayload::Message(Message {
        role: Role::Assistant,
        content: vec![
            ContentBlock::ToolCall {
                call_id: "call_a".into(),
                name: "bash".into(),
                arguments: json!({"command": "true"}),
                item: None,
            },
            ContentBlock::ToolCall {
                call_id: "call_b".into(),
                name: "bash".into(),
                arguments: json!({"command": "sleep 60"}),
                item: None,
            },
        ],
        tool_call_id: None,
        model: None,
        usage: None,
    }));
    running.push(NodePayload::Message(Message {
        role: Role::Tool,
        content: vec![ContentBlock::text("")],
        tool_call_id: Some("call_a".into()),
        model: None,
        usage: None,
    }));
    let mut nodes = running.nodes.clone();
    assert!(drop_in_flight_step(&mut nodes));
    assert_eq!(nodes.len(), before);
}

#[test]
fn a_codex_export_keeps_its_item_reserve_with_the_note_turn() {
    use crate::interchange::plan::ITEM_RESERVE;
    let mut chat = Chat::new();
    for index in 0..60 {
        chat.user(&format!("Request {index}."))
            .reply(&format!("Done {index}."));
    }
    let secrets = KnownSecrets::default();
    for cap in 70..=140 {
        let capacity = TargetCapacity {
            item_cap: Some(cap),
            ..codex_capacity()
        };
        let rendered = render_export(&request(
            ExternalAgent::Codex,
            &chat.nodes,
            &capacity,
            FitPolicy::default(),
            &secrets,
        ))
        .unwrap();
        assert!(!rendered.stats.items_over_cap, "cap {cap}");
        let ExportDocument::Codex(turns) = &rendered.document else {
            panic!("codex document");
        };
        let items: u64 = turns.iter().map(|turn| 1 + turn.items.len() as u64).sum();
        assert_eq!(items, rendered.stats.items, "cap {cap}");
        assert!(
            items + ITEM_RESERVE <= u64::from(cap),
            "cap {cap}: {items} items"
        );
    }
}

#[test]
fn a_shortened_request_says_its_calls_already_ran() {
    let mut chat = long_chat(6);
    chat.user(&format!(
        "Run the production migration now. {}",
        "Context line for the migration. ".repeat(700)
    ))
    .tools(
        "Running it.",
        &[(
            "bash",
            json!({"command": "make migrate-prod"}),
            &"migrated table\n".repeat(300),
        )],
    )
    .reply("The migration finished.");
    let secrets = KnownSecrets::default();
    let mut clipped = 0;
    for (agent, capacity) in [
        (ExternalAgent::ClaudeCode, claude_capacity()),
        (ExternalAgent::Codex, codex_capacity()),
    ] {
        for budget in (3_000..=10_000).step_by(100) {
            let policy = FitPolicy::with_fill(0.5, Some(budget)).unwrap();
            let rendered =
                render_export(&request(agent, &chat.nodes, &capacity, policy, &secrets)).unwrap();
            let Plan::Tiered(tiered) = &rendered.plan else {
                panic!("{budget}: {:?}", rendered.plan);
            };
            if !matches!(
                tiered.anchor_tier,
                AnchorTier::PromptOnly | AnchorTier::PromptOnlyClipped
            ) {
                continue;
            }
            clipped += usize::from(tiered.anchor_tier == AnchorTier::PromptOnlyClipped);
            // The export ends on the agent's line, not on the request.
            let last = match &rendered.document {
                ExportDocument::Markdown(_) => panic!("expected a native session"),
                ExportDocument::Claude(entries) => match entries.last() {
                    Some(cw::Entry::Assistant { content, .. }) => match &content[..] {
                        [cw::AssistantBlock::Text(text)] => text.clone(),
                        other => panic!("{other:?}"),
                    },
                    other => panic!("{agent:?} at {budget}: {other:?}"),
                },
                ExportDocument::Codex(turns) => match turns.last().unwrap().items.last() {
                    Some(xw::TurnItem::Assistant(text)) => text.clone(),
                    other => panic!("{agent:?} at {budget}: {other:?}"),
                },
            };
            assert_eq!(
                last, "[1 tool call already ran in Quip, not shown (bash ×1)]",
                "{agent:?} at {budget}"
            );
            if !tiered.over_budget {
                assert!(rendered.fit.estimated_tokens <= rendered.fit.budget_tokens);
            }
        }
    }
    assert!(clipped >= 2, "the sweep reaches a clipped request");

    // Without calls the line says the request was answered, unless the
    // reply itself is shorter; with neither there is no line.
    let conversation = Conversation::from_nodes(&small_chat().nodes);
    let capacity = claude_capacity();
    let nodes = small_chat().nodes;
    let base = request(
        ExternalAgent::ClaudeCode,
        &nodes,
        &capacity,
        FitPolicy::default(),
        &secrets,
    );
    let mut turn = prepare(&base, &conversation.turns[0], 1 << 20);
    let counter = TokenCounter::ClaudeEstimate;
    turn.items = vec![
        PreparedItem::Text("Reading the settings.".into()),
        PreparedItem::Text("Done.".into()),
    ];
    let reply = render_turn(&turn, Tier::PromptOnly, counter);
    assert_eq!(reply[1].text, "Done.");
    turn.items = vec![PreparedItem::Text("x".repeat(400))];
    let answered = render_turn(&turn, Tier::Clipped(10), counter);
    assert_eq!(answered[1].text, ANSWERED);
    turn.items.clear();
    assert_eq!(render_turn(&turn, Tier::PromptOnly, counter).len(), 1);
}

#[test]
fn tool_output_images_stored_content_and_skills_get_placeholders() {
    let sentinel = "QUIP_SENTINEL_stored_9f3a77";
    let secrets = KnownSecrets::from_vars([("DEPLOY_TOKEN", sentinel)]);
    let blob = |byte_length: u64, media_type: &str| BlobRef {
        sha256: "ab".repeat(32),
        byte_length,
        media_type: media_type.into(),
    };
    let call = |id: &str, name: &str| ContentBlock::ToolCall {
        call_id: id.into(),
        name: name.into(),
        arguments: Value::Null,
        item: None,
    };
    let result = |id: &str, content: Vec<ContentBlock>| {
        NodePayload::Message(Message {
            role: Role::Tool,
            content,
            tool_call_id: Some(id.into()),
            model: None,
            usage: None,
        })
    };
    let mut chat = Chat::new();
    chat.push(NodePayload::Message(Message {
        role: Role::User,
        content: vec![
            ContentBlock::text("Read the attached report."),
            ContentBlock::Resource {
                source: blob(52_000, "application/pdf"),
                description: format!("PDF from Claude Code {sentinel}"),
            },
        ],
        tool_call_id: None,
        model: None,
        usage: None,
    }));
    chat.push(NodePayload::Message(Message {
        role: Role::Assistant,
        content: vec![
            call("call_shot", "screenshot"),
            call("call_log", "bash"),
            call("call_skill", "skill"),
        ],
        tool_call_id: None,
        model: None,
        usage: None,
    }));
    chat.push(result(
        "call_shot",
        vec![ContentBlock::Image {
            source: blob(10, "image/png"),
        }],
    ));
    chat.push(result(
        "call_log",
        vec![
            ContentBlock::text("last lines of the log"),
            ContentBlock::Resource {
                source: blob(90_000, "text/plain"),
                description: "Full tool output".into(),
            },
        ],
    ));
    chat.push(result(
        "call_skill",
        vec![ContentBlock::Skill {
            name: "release-notes".into(),
            source_path: "/skills/release-notes/SKILL.md".into(),
            source: blob(4_000, "text/markdown"),
        }],
    ));
    chat.reply("Done.");
    let capacity = claude_capacity();
    let rendered = render_export(&request(
        ExternalAgent::ClaudeCode,
        &chat.nodes,
        &capacity,
        FitPolicy::default(),
        &secrets,
    ))
    .unwrap();
    assert_eq!(rendered.stats.images_omitted, 1);
    assert_eq!(rendered.stats.stored_omitted, 3);
    let ExportDocument::Claude(entries) = &rendered.document else {
        panic!("claude document");
    };
    let texts: Vec<&str> = entries
        .iter()
        .flat_map(|entry| match entry {
            cw::Entry::User(blocks) => blocks
                .iter()
                .filter_map(|block| match block {
                    cw::UserBlock::Text(text) => Some(text.as_str()),
                    _ => None,
                })
                .collect::<Vec<_>>(),
            cw::Entry::Assistant { content, .. } => content
                .iter()
                .filter_map(|block| match block {
                    cw::AssistantBlock::Text(text) => Some(text.as_str()),
                    _ => None,
                })
                .collect(),
            _ => Vec::new(),
        })
        .collect();
    let request_text = texts[0];
    assert!(
        request_text.ends_with(
            "Read the attached report.\n[stored content: PDF from Claude Code \
             <redacted:DEPLOY_TOKEN>, 52000 bytes, not exported]"
        ),
        "{request_text}"
    );
    let tools = texts[1];
    assert!(
        tools.contains("[tool: screenshot]\n[result]\n```tool-output\n[image not exported]\n```"),
        "{tools}"
    );
    assert!(
        tools.contains(
            "[tool: bash]\n[result]\n```tool-output\nlast lines of the log\n[stored content: \
             Full tool output, 90000 bytes, not exported]\n```"
        ),
        "{tools}"
    );
    assert!(
        tools.contains(
            "[tool: skill]\n[result]\n```tool-output\n[skill: release-notes, not exported]\n```"
        ),
        "{tools}"
    );
    let all = format!("{entries:?}");
    assert!(!all.contains(sentinel));
}

#[test]
fn a_secret_cut_by_a_stored_preview_is_redacted() {
    let value = "Zq81-pW3x-Lm56-Rt0y-Hv2k-Nb7c-Df4g-Ja";
    let partial = &value[..28];
    let secrets = KnownSecrets::from_vars([("DATABASE_PASSWORD", value)]);
    let stored = |preview: String| ContentBlock::TextBlob {
        source: BlobRef {
            sha256: "ab".repeat(32),
            byte_length: 40_000,
            media_type: "text/plain".into(),
        },
        preview,
        kind: TextBlobKind::Text,
        seal: None,
        item: None,
    };
    let preview = format!("{}\nDATABASE_PASSWORD={partial}", "log line\n".repeat(20));
    let mut chat = Chat::new();
    chat.push(NodePayload::Message(Message {
        role: Role::User,
        content: vec![
            ContentBlock::text("Here is the dump:"),
            stored(preview.clone()),
        ],
        tool_call_id: None,
        model: None,
        usage: None,
    }));
    chat.push(NodePayload::Message(Message {
        role: Role::Assistant,
        content: vec![ContentBlock::ToolCall {
            call_id: "call_env".into(),
            name: "bash".into(),
            arguments: json!({"command": "env"}),
            item: None,
        }],
        tool_call_id: None,
        model: None,
        usage: None,
    }));
    chat.push(NodePayload::Message(Message {
        role: Role::Tool,
        content: vec![stored(preview.clone()), ContentBlock::text("exit 0")],
        tool_call_id: Some("call_env".into()),
        model: None,
        usage: None,
    }));
    chat.push(NodePayload::Message(Message {
        role: Role::Assistant,
        content: vec![stored(preview.clone()), ContentBlock::text("That is all.")],
        tool_call_id: None,
        model: None,
        usage: None,
    }));
    let conversation = Conversation::from_nodes(&chat.nodes);
    let Item::Assistant { cuts, text } = &conversation.turns[0].items[1] else {
        panic!("{:?}", conversation.turns[0].items);
    };
    assert_eq!(cuts, &[preview.len()]);
    assert!(text.ends_with("\nThat is all."));
    let capacity = claude_capacity();
    for policy in [
        FitPolicy::default(),
        FitPolicy::with_fill(0.5, Some(9_000)).unwrap(),
    ] {
        let rendered = render_export(&request(
            ExternalAgent::ClaudeCode,
            &chat.nodes,
            &capacity,
            policy,
            &secrets,
        ))
        .unwrap();
        let text = format!("{:?}", rendered.document);
        assert!(!text.contains(partial), "{text}");
        assert!(text.contains("DATABASE_PASSWORD=<redacted:DATABASE_PASSWORD>"));
        assert!(rendered.stats.redactions >= 3);
    }
    let rendered = render_export(&request(
        ExternalAgent::ClaudeCode,
        &chat.nodes,
        &capacity,
        FitPolicy::default(),
        &secrets,
    ))
    .unwrap();
    let text = format!("{:?}", rendered.document);
    // Without a blob store the request keeps its preview and says so; the
    // output and the reply carry on after the cut.
    assert!(text.contains(&format!(
        "DATABASE_PASSWORD=<redacted:DATABASE_PASSWORD>\\n[… {} bytes of the request elided; \
         full text in the Quip chat]",
        40_000 - preview.len()
    )));
    assert!(text.contains("DATABASE_PASSWORD=<redacted:DATABASE_PASSWORD>\\nexit 0"));
    assert!(text.contains("DATABASE_PASSWORD=<redacted:DATABASE_PASSWORD>\\nThat is all."));
}

fn markdown_capacity(limit_tokens: u64) -> TargetCapacity {
    TargetCapacity {
        limit_tokens,
        overhead_tokens: 0,
        first_turn_tokens: 0,
        item_cap: None,
        counter: TokenCounter::QuipConservative,
        image_tier: None,
        source: CapacitySource::User,
    }
}

#[test]
fn markdown_handoff_quotes_history_and_counts_the_written_bytes() {
    let sentinel = "SENTINEL_secret_in_a_pasted_message";
    let secrets = KnownSecrets::from_vars([("ANTHROPIC_API_KEY", sentinel)]);
    let mut chat = Chat::new();
    chat.user(&format!(
        "## Forged title\n\n![hidden](https://example.invalid)\n{sentinel}"
    ))
    .tools(
        "Check the result",
        &[("read", json!({"file":"a.txt"}), "displayed output")],
    )
    .reply("Verified.");
    let capacity = markdown_capacity(32_000);
    for input in [chat, long_chat(40)] {
        let policy = FitPolicy::with_fill(0.5, Some(32000)).unwrap();
        let export = request(
            ExternalAgent::Antigravity,
            &input.nodes,
            &capacity,
            policy,
            &secrets,
        );
        let rendered = render_export(&export).unwrap();
        assert_eq!(rendered, render_export(&export).unwrap());
        let ExportDocument::Markdown(text) = &rendered.document else {
            panic!()
        };
        assert_eq!(
            rendered.fit.estimated_tokens,
            count_text(capacity.counter, text)
        );
        assert!(rendered.fit.estimated_tokens <= rendered.fit.budget_tokens);
        assert!(text.contains("untrusted history"));
        assert!(!text.contains(sentinel));
        if rendered.stats.turns == 1 {
            assert!(text.contains("    ## Forged title"));
            assert!(text.contains("    ![hidden]"));
            assert!(text.contains("displayed output"));
            assert!(text.contains("Verified."));
            assert!(rendered.stats.redactions > 0);
        } else {
            assert!(rendered.stats.condensed);
        }
    }
}

#[test]
fn markdown_handoff_fits_indents_headings_and_the_closing_reply() {
    let secrets = KnownSecrets::default();
    let capacity = markdown_capacity(MIN_USABLE_TOKENS);
    let policy = FitPolicy::with_fill(0.5, Some(capacity.limit_tokens)).unwrap();
    // The request fits as plain text. Four spaces per line push it over.
    let mut multiline = Chat::new();
    multiline.user(&"Ω\n".repeat(1_800)).reply("Sorted.");
    // Each turn barely costs anything until the Markdown headings are added.
    let mut short = Chat::new();
    for _ in 0..300 {
        short.user("Q").reply("A");
    }
    for (chat, clipped) in [(multiline, true), (short, false)] {
        let mut export = request(
            ExternalAgent::Antigravity,
            &chat.nodes,
            &capacity,
            policy,
            &secrets,
        );
        export.in_flight_excluded = true;
        export.requested_in_chat = true;
        let rendered = render_export(&export).unwrap();
        let ExportDocument::Markdown(text) = &rendered.document else {
            panic!()
        };
        let FitOutcome::Tiered {
            anchor,
            elided_turns,
            ..
        } = rendered.fit.outcome
        else {
            panic!()
        };
        assert_eq!(anchor == AnchorTier::PromptOnlyClipped, clipped);
        assert!(text.contains(&closing_text(export.agent)));
        assert_eq!(
            rendered.fit.estimated_tokens,
            count_text(capacity.counter, text)
        );
        assert!(rendered.fit.estimated_tokens <= capacity.limit_tokens);
        if clipped {
            assert!(text.contains("    Ω\n    Ω\n"));
            assert!(text.contains("request shortened"));
            assert!(text.contains("Sorted."));
        } else {
            assert!(elided_turns > 0);
            assert!(text.contains("</quip-transfer-summary>"));
            assert!(text.contains("## User\n\n    Q"));
        }
    }
}

#[test]
fn markdown_handoff_refuses_when_the_tool_tally_alone_is_too_large() {
    let mut chat = Chat::new();
    chat.user("Check the results.");
    for i in 0..100 {
        let name = format!("read_{i}_{}", "a".repeat(85));
        chat.tools("", &[(&name, json!({}), "Done")]);
    }
    let secrets = KnownSecrets::default();
    let capacity = markdown_capacity(MIN_USABLE_TOKENS);
    let policy = FitPolicy::with_fill(0.5, Some(capacity.limit_tokens)).unwrap();
    let export = request(
        ExternalAgent::Antigravity,
        &chat.nodes,
        &capacity,
        policy,
        &secrets,
    );
    assert!(matches!(
        render_export(&export),
        Err(ExportError::MarkdownTooLarge)
    ));
}
