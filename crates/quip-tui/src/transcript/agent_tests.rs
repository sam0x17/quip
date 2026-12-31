//! Agent tool rows and mail rows (design 3.10): the launch block and tree
//! (AR-02), one row per agent tool (AR-03), mail rows and cards (AR-04 for
//! main's kinds), the route badge (AR-06), rows that depend on the journal
//! alone (AR-07), plan rows (AR-08), the width drop order (4.8) and the
//! readable boxes that Ctrl+O and a click open.

use super::super::*;
use super::{Receipt, names_in, short};
use crate::transcript::group::Live;
use quip_types::{
    AgentInboxItem, AgentMail, AgentMailContext, AgentMailOrigin, Appearance, BranchId, MailId,
    MailItem, MailKind, Message, SessionId,
};
use serde_json::{Value, json};
use std::time::Duration;

const SPAWNER: &str = "qwen3-coder-30b";
const OTHER: &str = "gpt-oss-120b";
const REVIEW: &str = "Review the migration in crates/quip-store for data-loss risks";
const TEST: &str = "Run the store tests and report failures";

/// A chat built node by node, its assistant messages written by `model`.
struct Chat {
    nodes: Vec<ConversationNode>,
    model: Option<String>,
    session: SessionId,
}

impl Default for Chat {
    fn default() -> Self {
        Self {
            nodes: Vec::new(),
            model: Some(SPAWNER.into()),
            session: SessionId::new(),
        }
    }
}

impl Chat {
    fn push(&mut self, payload: NodePayload) -> NodeId {
        let node = ConversationNode {
            step_ms: None,
            id: NodeId::new(),
            session_id: self.session,
            branch_id: BranchId::new(),
            parent: None,
            payload,
            created_at: 1,
        };
        let id = node.id;
        self.nodes.push(node);
        id
    }

    fn user(&mut self, text: &str) -> &mut Self {
        self.push(NodePayload::Message(Message::text(Role::User, text)));
        self
    }

    fn assistant(&mut self, content: Vec<ContentBlock>) -> &mut Self {
        let mut message = Message::text(Role::Assistant, "");
        message.content = content;
        message.model.clone_from(&self.model);
        self.push(NodePayload::Message(message));
        self
    }

    fn result(&mut self, call_id: &str, output: &str, failed: bool) -> &mut Self {
        let mut message = Message::text(Role::Tool, output);
        if failed {
            message
                .content
                .insert(0, ContentBlock::text("Tool reported an error:\n"));
        }
        message.tool_call_id = Some(call_id.into());
        self.push(NodePayload::Message(message));
        self
    }

    /// One delivered message in a node of its own.
    fn mail(
        &mut self,
        from: SessionId,
        kind: MailKind,
        body: &str,
        origin: Option<AgentMailOrigin>,
    ) -> MailId {
        let id = MailId::new();
        self.push(NodePayload::AgentMail {
            items: vec![inbox(id, from, kind, body, origin)],
            framing: None,
            envelope: None,
        });
        id
    }

    fn transcript(&self, appearance: Appearance, names: &AgentNames) -> Transcript {
        let mut transcript = Transcript::new();
        transcript.set_visibility(!appearance.hide_thinking, appearance.expand_tool_output);
        transcript.set_collapse(appearance.collapse);
        transcript.set_agent_names(names);
        transcript.replace(&self.nodes);
        transcript
    }
}

fn inbox(
    id: MailId,
    from: SessionId,
    kind: MailKind,
    body: &str,
    origin: Option<AgentMailOrigin>,
) -> AgentInboxItem {
    AgentInboxItem::new(
        MailItem {
            sequence: 1,
            mail: AgentMail {
                id,
                from,
                to: SessionId::new(),
                reply_to: None,
                kind,
                body: body.into(),
                attachments: Vec::new(),
            },
        },
        origin.map(|origin| AgentMailContext::new(id, id, origin)),
    )
}

fn call(call_id: &str, name: &str, arguments: Value) -> ContentBlock {
    ContentBlock::ToolCall {
        call_id: call_id.into(),
        name: name.into(),
        arguments,
        item: None,
    }
}

fn spawn(call_id: &str, name: &str, objective: &str) -> ContentBlock {
    call(
        call_id,
        "agent_spawn",
        json!({ "name": name, "objective": objective, "workspace": "worktree" }),
    )
}

/// What the daemon returns for a spawn or interrupt: the agent's record.
fn agent_record(child: SessionId, model: &str, state: &str) -> String {
    json!({
        "command_id": quip_types::CommandId::new(),
        "first_event": 4,
        "last_event": 5,
        "result": { "kind": "agent", "data": {
            "id": child,
            "parent_id": SessionId::new(),
            "root_id": SessionId::new(),
            "branch_id": BranchId::new(),
            "parent_goal": null,
            "depth": 1,
            "objective": REVIEW,
            "model": model,
            "permissions": { "files": "read_write", "shell": true, "browser": false, "spawn": false },
            "workspace": {
                "kind": "worktree",
                "directory": "/tmp/quip/worktrees/reviewer",
                "branch": "agent/reviewer",
                "base_commit": "0123456789abcdef0123456789abcdef01234567"
            },
            "state": state,
            "reason": null,
            "result": null,
            "revision": 1,
            "created_at": 1,
            "updated_at": 1
        }}
    })
    .to_string()
}

/// What the daemon returns for a send or follow-up: what its delivery
/// decided, then the delivery context and the recipient's mailbox sequence.
fn delivered(mail: MailId) -> String {
    delivered_as(mail, "Sent.")
}

fn delivered_as(mail: MailId, delivery: &str) -> String {
    let details = json!([{ "id": mail, "correlation_id": mail, "origin": "agent" }, 3]);
    format!("{delivery}\n{details}")
}

fn text(transcript: &mut Transcript, width: u16) -> Vec<String> {
    transcript
        .rows(width)
        .iter()
        .map(|line| line.to_string().trim_end().to_owned())
        .collect()
}

/// The rows from the first that contains `from`, without blank rows.
fn shown(transcript: &mut Transcript, width: u16, from: &str) -> Vec<String> {
    let rows = text(transcript, width);
    let start = rows
        .iter()
        .position(|row| row.contains(from))
        .unwrap_or_else(|| panic!("no row shows {from:?}:\n{}", rows.join("\n")));
    rows[start..]
        .iter()
        .filter(|row| !row.is_empty())
        .cloned()
        .collect()
}

/// Click the item drawn on the first row that contains `on`.
fn click(transcript: &mut Transcript, width: u16, on: &str) {
    let rows = text(transcript, width);
    let row = rows
        .iter()
        .position(|row| row.contains(on))
        .unwrap_or_else(|| panic!("no row shows {on:?}:\n{}", rows.join("\n")));
    assert!(
        transcript.click(row, 3, width),
        "nothing to click on {on:?}:\n{}",
        rows.join("\n")
    );
}

/// The parent `main`, two children and their names.
struct Family {
    main: SessionId,
    reviewer: SessionId,
    tester: SessionId,
    names: AgentNames,
}

impl Family {
    fn new() -> Self {
        let (main, reviewer, tester) = (SessionId::new(), SessionId::new(), SessionId::new());
        let names = [
            (main, "main".to_owned()),
            (reviewer, "Reviewer".to_owned()),
            (tester, "Tester".to_owned()),
        ]
        .into_iter()
        .collect();
        Self {
            main,
            reviewer,
            tester,
            names,
        }
    }
}

/// AR-02: one spawn is a launch block; two in one message are a launch
/// tree with names padded to one column, and neither changes when the
/// children report back.
#[test]
fn spawns_are_a_launch_block_or_tree_that_never_changes() {
    let family = Family::new();
    let mut chat = Chat::default();
    chat.user("Review and test the store.")
        .assistant(vec![spawn("s1", "Reviewer", REVIEW)])
        .result(
            "s1",
            &agent_record(family.reviewer, SPAWNER, "pending"),
            false,
        );
    for appearance in [Appearance::default(), Appearance::full()] {
        let mut transcript = chat.transcript(appearance.clone(), &family.names);
        assert_eq!(
            shown(&mut transcript, 120, "⏺"),
            [
                format!(" ⏺ Reviewer({REVIEW})"),
                "   ⎿  Started in the background · /agents to manage".to_owned(),
            ],
            "{appearance:?}"
        );
    }

    let mut chat = Chat::default();
    chat.user("Review and test the store.")
        .assistant(vec![
            spawn("s1", "Reviewer", REVIEW),
            spawn("s2", "Tester", &format!("{TEST}\nThen say which failed.")),
        ])
        .result(
            "s1",
            &agent_record(family.reviewer, SPAWNER, "pending"),
            false,
        )
        .result(
            "s2",
            &agent_record(family.tester, SPAWNER, "pending"),
            false,
        );
    let tree = [
        " ⏺ 2 agents started (/agents to manage)".to_owned(),
        format!("    ├ Reviewer  {REVIEW}"),
        format!("    └ Tester    {TEST}"),
    ];
    let mut transcript = chat.transcript(Appearance::default(), &family.names);
    assert_eq!(shown(&mut transcript, 120, "⏺"), tree);
    let before = text(&mut transcript, 120);
    // The children finish and report back: the tree above is unchanged.
    chat.mail(
        family.reviewer,
        MailKind::Result,
        "No data-loss risks found.",
        Some(AgentMailOrigin::Agent),
    );
    chat.mail(
        family.tester,
        MailKind::Result,
        "All 212 store tests pass.",
        Some(AgentMailOrigin::Agent),
    );
    let mut transcript = chat.transcript(Appearance::default(), &family.names);
    let after = text(&mut transcript, 120);
    assert_eq!(after[..before.len()], before[..]);
    assert_eq!(
        after[before.len()..],
        [
            " ⏺ Reviewer reported its result: No data-loss risks found.",
            " ⏺ Tester reported its result: All 212 store tests pass.",
        ]
    );

    // Hidden thinking between two spawns is the `Thinking...` row, which
    // ends the run: each spawn is a launch block.
    let mut chat = Chat::default();
    chat.user("Review and test the store.")
        .assistant(vec![spawn("s1", "Reviewer", REVIEW)])
        .result(
            "s1",
            &agent_record(family.reviewer, SPAWNER, "pending"),
            false,
        )
        .assistant(vec![
            ContentBlock::Thinking {
                text: "And a tester.".into(),
                seal: None,
            },
            spawn("s2", "Tester", TEST),
        ])
        .result(
            "s2",
            &agent_record(family.tester, SPAWNER, "pending"),
            false,
        );
    let mut transcript = chat.transcript(Appearance::default(), &family.names);
    assert_eq!(
        shown(&mut transcript, 120, "⏺"),
        [
            format!(" ⏺ Reviewer({REVIEW})"),
            "   ⎿  Started in the background · /agents to manage".to_owned(),
            " Thinking...".to_owned(),
            format!(" ⏺ Tester({TEST})"),
            "   ⎿  Started in the background · /agents to manage".to_owned(),
        ]
    );
}

/// AR-06: the child's model follows line 2 only when it is not the
/// spawner's, from the recorded agent, or the arguments before a result.
#[test]
fn full_window_spawn_shows_the_saved_grant_or_a_deferred_window() {
    let family = Family::new();
    for (size, fallback, expected) in [
        (Some(262_144), false, "256K window"),
        (Some(262_144), true, "256K window"),
        (Some(170_496), false, "170496 tokens"),
        (None, false, "Window set on first request"),
    ] {
        let mut record: Value =
            serde_json::from_str(&agent_record(family.reviewer, SPAWNER, "pending")).unwrap();
        record["result"]["data"]["context"] = json!({"requested":"full","window_tokens":size});
        if fallback {
            record["result"]["data"]["context"]["fallback"] = json!(true);
        }
        let mut chat = Chat::default();
        chat.user("Review the plan.")
            .assistant(vec![call(
                "s",
                "agent_spawn",
                json!({"name":"Reviewer","objective":REVIEW,"context":"full"}),
            )])
            .result("s", &record.to_string(), false);
        let mut transcript = chat.transcript(Appearance::default(), &family.names);
        let rows = shown(&mut transcript, 120, "⏺");
        assert!(rows[1].contains(expected), "{rows:?}");
        assert_eq!(
            rows.iter()
                .any(|row| row.contains("unmeasured window of 262144 tokens")),
            fallback
        );
        let narrow = shown(&mut transcript, 47, "⏺");
        assert_eq!(narrow.join(" ").contains("unmeasured"), fallback);
    }
}

#[test]
fn the_route_badge_shows_only_a_model_other_than_the_spawners() {
    let family = Family::new();
    let mut chat = Chat::default();
    chat.user("Review it twice.")
        .assistant(vec![call(
            "s1",
            "agent_spawn",
            json!({ "name": "Reviewer", "objective": REVIEW, "model": OTHER }),
        )])
        .result(
            "s1",
            &agent_record(family.reviewer, OTHER, "pending"),
            false,
        )
        .assistant(vec![ContentBlock::text("And on my own model.")])
        .assistant(vec![spawn("s2", "Tester", TEST)])
        .result(
            "s2",
            &agent_record(family.tester, SPAWNER, "pending"),
            false,
        );
    let mut transcript = chat.transcript(Appearance::default(), &family.names);
    let rows = shown(&mut transcript, 120, "⏺");
    assert_eq!(
        rows[..2],
        [
            format!(" ⏺ Reviewer({REVIEW})"),
            format!("   ⎿  Started in the background · {OTHER} · /agents to manage"),
        ]
    );
    assert_eq!(
        rows[3..],
        [
            format!(" ⏺ Tester({TEST})"),
            "   ⎿  Started in the background · /agents to manage".to_owned(),
        ]
    );

    // In a launch tree the badge follows the branch's objective, which is
    // cut first, to eight columns, before the badge is dropped.
    let mut chat = Chat::default();
    chat.user("Review it on the larger model and test it on yours.")
        .assistant(vec![
            call(
                "s1",
                "agent_spawn",
                json!({ "name": "Reviewer", "objective": REVIEW, "model": OTHER }),
            ),
            spawn("s2", "Tester", TEST),
        ])
        .result(
            "s1",
            &agent_record(family.reviewer, OTHER, "pending"),
            false,
        )
        .result(
            "s2",
            &agent_record(family.tester, SPAWNER, "pending"),
            false,
        );
    let mut transcript = chat.transcript(Appearance::default(), &family.names);
    for (width, reviewer, tester) in [
        (
            120,
            format!("    ├ Reviewer  {REVIEW} · {OTHER}"),
            format!("    └ Tester    {TEST}"),
        ),
        (
            60,
            format!("    ├ Reviewer  Review the migration in cra… · {OTHER}"),
            "    └ Tester    Run the store tests and report failures".to_owned(),
        ),
        (
            40,
            format!("    ├ Reviewer  Review… · {OTHER}"),
            "    └ Tester    Run the store tests an…".to_owned(),
        ),
        (
            39,
            "    ├ Reviewer  Review the migration…".to_owned(),
            "    └ Tester    Run the store tests a…".to_owned(),
        ),
    ] {
        let rows = shown(&mut transcript, width, "agents started");
        assert_eq!(rows[1..], [reviewer, tester], "at {width}");
    }
}

/// 4.8: line 1 is cut to one row with `…`; line 2 drops the badge, then
/// the manage hint, then cuts its words; the tree cuts objectives. No row
/// wraps.
#[test]
fn narrow_agent_rows_drop_the_badge_then_the_hint_and_never_wrap() {
    let family = Family::new();
    let mut chat = Chat::default();
    chat.user("Review it.")
        .assistant(vec![spawn("s1", "Reviewer", REVIEW)])
        .result(
            "s1",
            &agent_record(family.reviewer, OTHER, "pending"),
            false,
        );
    let mut transcript = chat.transcript(Appearance::default(), &family.names);
    let expect = [
        (
            80,
            [
                " ⏺ Reviewer(Review the migration in crates/quip-store for data-loss risks)",
                "   ⎿  Started in the background · gpt-oss-120b · /agents to manage",
            ],
        ),
        (
            60,
            [
                " ⏺ Reviewer(Review the migration in crates/quip-store for…)",
                "   ⎿  Started in the background · /agents to manage",
            ],
        ),
        (
            40,
            [
                " ⏺ Reviewer(Review the migration in c…)",
                "   ⎿  Started in the background",
            ],
        ),
        (20, [" ⏺ Reviewer(Revie…)", "   ⎿  Started in t…"]),
    ];
    for (width, rows) in expect {
        assert_eq!(shown(&mut transcript, width, "⏺"), rows, "at {width}");
    }

    let mut chat = Chat::default();
    chat.user("Review and test.").assistant(vec![
        spawn("s1", "Reviewer", REVIEW),
        spawn("s2", "A very long agent name indeed", TEST),
    ]);
    chat.result(
        "s1",
        &agent_record(family.reviewer, SPAWNER, "pending"),
        false,
    )
    .result(
        "s2",
        &agent_record(family.tester, SPAWNER, "pending"),
        false,
    );
    let mut transcript = chat.transcript(Appearance::default(), &family.names);
    assert_eq!(
        shown(&mut transcript, 40, "⏺"),
        [
            " ⏺ 2 agents started (/agents to manage)",
            "    ├ Reviewer          Review the mig…",
            "    └ A very long age…  Run the store…",
        ]
    );
    assert_eq!(shown(&mut transcript, 30, "⏺")[0], " ⏺ 2 agents started");
    for width in [1, 4, 12, 20, 40] {
        for row in text(&mut transcript, width) {
            assert!(
                unicode_width::UnicodeWidthStr::width(row.as_str()) <= usize::from(width),
                "{row:?} at {width}"
            );
        }
    }
}

/// AR-03: each other agent tool is one row that names agents, never their
/// IDs; an agent the client has no name for is its short ID.
#[test]
fn each_agent_tool_is_one_row_with_names_and_no_ids() {
    let family = Family::new();
    let stranger = SessionId::new();
    let question = MailId::new();
    let mut chat = Chat::default();
    let send = |call_id: &str, to: SessionId, kind: &str, body: &str| {
        call(
            call_id,
            "agent_send",
            json!({ "recipient": to, "kind": kind, "body": body }),
        )
    };
    chat.user("Coordinate them.").assistant(vec![
        send(
            "m1",
            family.tester,
            "update",
            "The schema changed.\nRebase first.",
        ),
        send("m2", family.reviewer, "question", "Is the drop reversible?"),
        send("m3", family.tester, "answer", "Yes, keep the fixtures."),
        send(
            "m4",
            family.tester,
            "redirect",
            "Stop and test the migrations only.",
        ),
        send("m5", family.main, "result", "Both children finished."),
        call(
            "w1",
            "agent_wait",
            json!({ "kind": "child", "agent_id": family.tester }),
        ),
        call(
            "w2",
            "agent_wait",
            json!({ "kind": "answer", "correlation_id": question }),
        ),
        call(
            "i1",
            "agent_interrupt",
            json!({ "agent_id": family.tester }),
        ),
        call(
            "f1",
            "agent_follow_up",
            json!({ "agent_id": family.reviewer, "objective": "Now review the rollback." }),
        ),
        call(
            "f2",
            "agent_follow_up",
            json!({ "agent_id": stranger, "objective": " " }),
        ),
    ]);
    for call_id in ["m1", "m2", "m3", "m4", "m5", "f1", "f2"] {
        chat.result(call_id, &delivered(MailId::new()), false);
    }
    chat.result("w1", r#"{"waiting":true,"dependency":{}}"#, false)
        .result("w2", r#"{"waiting":false,"dependency":{}}"#, false)
        .result("i1", &agent_record(family.tester, SPAWNER, "paused"), false);
    let mut transcript = chat.transcript(Appearance::default(), &family.names);
    let rows = shown(&mut transcript, 120, "⏺");
    assert_eq!(
        rows,
        [
            " ⏺ Sent Tester an update: The schema changed.",
            " ⏺ Asked Reviewer: Is the drop reversible?",
            " ⏺ Answered Tester: Yes, keep the fixtures.",
            " ⏺ Redirected Tester: Stop and test the migrations only.",
            " ⏺ Reported the result to main: Both children finished.",
            " ⏺ Wait for Tester",
            &format!(" ⏺ Wait for an answer (question {})", short(question)),
            " ⏺ Paused Tester",
            " ⏺ Reopened Reviewer: Now review the rollback.",
            &format!(" ⏺ Resumed agent {}", short(stranger)),
        ]
    );
    for id in [family.main, family.reviewer, family.tester] {
        assert!(rows.iter().all(|row| !row.contains(&id.to_string())));
    }
    // The same rows in the full preset: no switch governs agent tools.
    let mut full = chat.transcript(Appearance::full(), &family.names);
    assert_eq!(shown(&mut full, 120, "⏺"), rows);
}

#[test]
fn agent_interrupt_close_distinguishes_requests_from_confirmed_cancellation() {
    let family = Family::new();
    for (receipt, expected) in [
        (
            agent_record(family.tester, SPAWNER, "cancelled"),
            " ⏺ Closed Tester",
        ),
        (
            agent_record(family.tester, SPAWNER, "paused"),
            " ⏺ Requested closure of Tester",
        ),
        (
            agent_record(family.reviewer, SPAWNER, "cancelled"),
            " ⏺ Requested closure of Tester",
        ),
    ] {
        let mut chat = Chat::default();
        chat.user("Stop Tester.")
            .assistant(vec![call(
                "close",
                "agent_interrupt",
                json!({"agent_id":family.tester, "mode":"close"}),
            )])
            .result("close", &receipt, false);
        let mut transcript = chat.transcript(Appearance::default(), &family.names);
        assert_eq!(shown(&mut transcript, 120, "⏺"), [expected]);
        transcript.set_visibility(false, true);
        let expanded = shown(&mut transcript, 120, "agent_interrupt");
        assert_eq!(
            expanded[1],
            " Permanently stops Tester and its unfinished descendants"
        );
    }
}

/// A timer can end early. Its row records the requested duration and
/// registration, even when replayed after a newer message.
#[test]
fn timer_rows_report_registration_without_claiming_elapsed_time() {
    let mut chat = Chat::default();
    let args = json!({ "kind": "timer", "timeout_seconds": 1200 });
    chat.user("Check again later.")
        .assistant(vec![call("w1", "agent_wait", args.clone())])
        .result(
            "w1",
            &json!({ "waiting": true, "dependency": args }).to_string(),
            false,
        )
        .user("Check now.");
    let mut transcript = chat.transcript(Appearance::default(), &AgentNames::new());
    let compact = text(&mut transcript, 120);
    assert!(
        compact.contains(&" ⏺ Set timer for 20m 0s".to_owned()),
        "{compact:#?}"
    );
    transcript.set_visibility(false, true);
    let rows = shown(&mut transcript, 120, "agent_wait");
    assert_eq!(
        rows[..3],
        [
            " agent_wait timer for 20m 0s",
            " Wait until the timer expires or a message arrives.",
            " Timer set",
        ]
    );
    transcript.set_visibility(false, false);
    assert_eq!(text(&mut transcript, 120), compact);
}

#[test]
fn timer_requests_need_a_positive_receipt_to_claim_registration() {
    for output in [r#"{"waiting":false}"#, "No receipt available"] {
        let mut chat = Chat::default();
        chat.user("Check again later.")
            .assistant(vec![call(
                "w1",
                "agent_wait",
                json!({ "kind": "timer", "timeout_seconds": 5 }),
            )])
            .result("w1", output, false);
        let mut transcript = chat.transcript(Appearance::default(), &AgentNames::new());
        assert_eq!(
            shown(&mut transcript, 120, "⏺"),
            [" ⏺ Requested timer for 5s"]
        );
    }
}

#[test]
fn child_history_reads_name_the_agent_without_showing_search_terms() {
    let family = Family::new();
    let mut chat = Chat::default();
    let read = |id| {
        call(
            id,
            "read_history",
            json!({
                "agent_id": family.tester,
                "keyword": "fixture search",
            }),
        )
    };
    chat.user("Check progress")
        .assistant(vec![read("h1")])
        .result("h1", "child page", false)
        .assistant(vec![ContentBlock::text("One more page.")])
        .assistant(vec![read("h2"), read("h3")])
        .result("h2", "older page", false)
        .result("h3", "oldest page", false);
    let mut transcript = chat.transcript(Appearance::default(), &family.names);
    let rows = text(&mut transcript, 120).join("\n");
    assert!(rows.contains("Read Tester's history"), "{rows}");
    assert!(rows.contains("Read 2 history pages (Tester)"), "{rows}");
    assert!(!rows.contains("fixture search") && !rows.contains("child page"));
    assert!(super::AgentCall::parse("read_history", &json!({})).is_none());
}

/// `agent_list` and `agent_result` fold into activity rows with `reads`,
/// and are readable full boxes without it.
#[test]
fn agent_list_and_result_fold_into_activity_rows() {
    let family = Family::new();
    let mut chat = Chat::default();
    chat.user("How are they doing?")
        .assistant(vec![call("l1", "agent_list", json!({}))])
        .result(
            "l1",
            &json!([
                { "id": family.reviewer, "state": "running", "objective": REVIEW, "workspace": { "kind": "research" } },
                { "id": family.tester, "state": "complete", "objective": TEST, "workspace": { "kind": "shared" } }
            ])
            .to_string(),
            false,
        )
        .assistant(vec![ContentBlock::text("Tester finished.")])
        .assistant(vec![call("r1", "agent_result", json!({ "agent_id": family.tester }))])
        .result(
            "r1",
            &json!([family.tester, "complete", null, {
                "summary": "All 212 store tests pass.",
                "commit": "abc1234",
                "diff": null,
                "checks": [{ "command": "cargo test -p quip-store", "exit_code": 0 }],
                "changed_paths": ["crates/quip-store/src/migrations.rs"],
                "unresolved": []
            }])
            .to_string(),
            false,
        );
    let mut transcript = chat.transcript(Appearance::default(), &family.names);
    let rows = text(&mut transcript, 120);
    assert!(
        rows.contains(&" Checked 2 agents (Reviewer, Tester)".to_owned()),
        "{rows:#?}"
    );
    assert!(
        rows.contains(&" Read Tester's result".to_owned()),
        "{rows:#?}"
    );

    let mut full = chat.transcript(Appearance::full(), &family.names);
    full.set_visibility(true, true);
    let rows = text(&mut full, 120);
    for expected in [
        format!(" Reviewer · running · {REVIEW}"),
        format!(" Tester · complete · {TEST}"),
        " Tester is complete".to_owned(),
        " Summary: All 212 store tests pass.".to_owned(),
        " Changed: crates/quip-store/src/migrations.rs".to_owned(),
        " Check: cargo test -p quip-store · exit 0".to_owned(),
        " Commit: abc1234".to_owned(),
    ] {
        assert!(rows.contains(&expected), "{expected:?} in {rows:#?}");
    }
    assert!(rows.iter().all(|row| !row.contains('{')), "{rows:#?}");

    // Several results name the agents in call order.
    let result = |call_id: &str, agent: SessionId, state: &str, reason: Value| {
        (
            call(call_id, "agent_result", json!({ "agent_id": agent })),
            json!([agent, state, reason, null]).to_string(),
        )
    };
    let (r1, r1_result) = result("r1", family.tester, "failed", json!("boom"));
    let (r2, r2_result) = result("r2", family.reviewer, "cancelled", Value::Null);
    let mut chat = Chat::default();
    chat.user("How are they doing?")
        .assistant(vec![call("l1", "agent_list", json!({})), r1.clone()])
        .result("l1", "[]", false)
        .result("r1", &r1_result, false)
        .assistant(vec![ContentBlock::text("And the reviewer?")])
        .assistant(vec![r1, r2, call("l2", "agent_list", json!({}))])
        .result("r1", &r1_result, false)
        .result("r2", &r2_result, false)
        .result("l2", "[]", false);
    let mut transcript = chat.transcript(Appearance::default(), &family.names);
    let rows = text(&mut transcript, 120);
    for expected in [
        " [+] Checked agents, read Tester's result",
        " [+] Read 2 agent results, checked agents (Tester, Reviewer)",
    ] {
        assert!(
            rows.contains(&expected.to_owned()),
            "{expected:?} in {rows:#?}"
        );
    }
    // States read as sentences.
    let mut full = chat.transcript(Appearance::full(), &family.names);
    full.set_visibility(true, true);
    let rows = text(&mut full, 120);
    for expected in [" Tester failed: boom", " Reviewer was cancelled"] {
        assert!(
            rows.contains(&expected.to_owned()),
            "{expected:?} in {rows:#?}"
        );
    }
}

#[test]
fn folded_agent_names_refresh_and_appear_once_per_small_group() {
    let mut family = Family::new();
    let builder = SessionId::new();
    let fourth = SessionId::new();
    let list = |ids: &[SessionId]| {
        Value::Array(
            ids.iter()
                .map(|id| json!({"id":id,"objective":"test"}))
                .collect(),
        )
        .to_string()
    };
    let children = [family.reviewer, family.tester, builder];
    let result = json!([family.tester, "running", null, null]).to_string();
    let read = |id| call(id, "agent_result", json!({"agent_id":family.tester}));
    let mut chat = Chat::default();
    chat.user("Who?")
        .assistant(vec![
            call("a", "agent_list", json!({})),
            read("b"),
            read("c"),
        ])
        .result("a", &list(&children), false)
        .result("b", &result, false)
        .result("c", &result, false)
        .assistant(vec![ContentBlock::text("Checking once more.")])
        .assistant(vec![call("d", "agent_list", json!({})), read("e")])
        .result("d", &list(&children), false)
        .result("e", &result, false)
        .assistant(vec![ContentBlock::text("Another agent joined.")])
        .assistant(vec![call("f", "agent_list", json!({}))])
        .result(
            "f",
            &list(&[family.reviewer, family.tester, builder, fourth]),
            false,
        );
    let mut transcript = chat.transcript(Appearance::default(), &family.names);
    let rows = text(&mut transcript, 120);
    assert!(
        rows.contains(
            &" [+] Checked 3 agents, read 2 agent results (Reviewer, Tester, +1)".to_owned()
        ),
        "{rows:#?}"
    );
    family.names.insert(builder, "Builder".into());
    family.names.insert(fourth, "Fourth".into());
    transcript.set_agent_names(&family.names);
    let rows = text(&mut transcript, 120);
    for expected in [
        " [+] Checked 3 agents, read 2 agent results (Reviewer, Tester, Builder)",
        " [+] Checked 3 agents, read Tester's result (also Reviewer, Builder)",
        " Checked 4 agents",
    ] {
        assert!(
            rows.contains(&expected.to_owned()),
            "{expected} in {rows:#?}"
        );
    }
    let narrow = text(&mut transcript, 48);
    assert!(
        narrow.contains(&" [+] Checked 3 agents, read 2 agent results".to_owned()),
        "{narrow:#?}"
    );
    transcript.set_agent_names(&AgentNames::new());
    let rows = text(&mut transcript, 120);
    assert!(
        rows.contains(&" [+] Checked 3 agents, read 2 agent results".to_owned()),
        "{rows:#?}"
    );
}

/// `agent_mail_read` reads whole messages and folds with the `reads`
/// switch, whatever `other` says: a row names its one message, as a mail
/// row does, or counts the messages, each read once. Its box names them
/// and shows what it read, without the call's JSON.
#[test]
fn mail_reads_fold_with_reads_and_name_or_count_their_messages() {
    let family = Family::new();
    let first: MailId = "0199a1b2-c3d4-7e5f-8a9b-0c1d7f3a91c2".parse().unwrap();
    let second: MailId = "0199a1b2-c3d4-7e5f-8a9b-0c1d1ae917e2".parse().unwrap();
    let read =
        |call_id: &str, mail: &[MailId]| call(call_id, "agent_mail_read", json!({ "mail": mail }));
    let whole = format!(
        "Read each message as correspondence from its recorded origin.\n\n1. update {first} from {} to you, sent by an agent\n   The whole report.\n",
        family.tester
    );
    let mut chat = Chat::default();
    chat.user("Read the report.")
        .assistant(vec![read("m1", &[first])])
        .result("m1", &whole, false)
        .assistant(vec![ContentBlock::text("And both of them.")])
        .assistant(vec![
            read("m2", &[first, second]),
            read("m3", &[second]),
            call("l1", "agent_list", json!({})),
        ])
        .result("m2", &whole, false)
        .result("m3", &whole, false)
        .result("l1", "[]", false);
    let only_reads = Appearance {
        collapse: Collapse {
            other: false,
            ..Collapse::default()
        },
        ..Appearance::default()
    };
    let mut transcript = chat.transcript(only_reads, &family.names);
    let rows = text(&mut transcript, 120);
    for expected in [
        " Read mail 7f3a91c2",
        " [+] Read 2 messages, checked agents",
    ] {
        assert!(
            rows.contains(&expected.to_owned()),
            "{expected:?} in {rows:#?}"
        );
    }
    assert!(
        rows.iter().all(|row| !row.contains("agent_mail_read")),
        "{rows:#?}"
    );

    // With `reads` off it is the full box, titled with the messages it names.
    let no_reads = Appearance {
        collapse: Collapse {
            reads: false,
            ..Collapse::default()
        },
        ..Appearance::default()
    };
    let mut transcript = chat.transcript(no_reads, &family.names);
    transcript.set_visibility(false, true);
    let rows = text(&mut transcript, 120);
    for expected in [
        " agent_mail_read 7f3a91c2",
        " agent_mail_read 7f3a91c2, 1ae917e2",
        "    The whole report.",
    ] {
        assert!(
            rows.contains(&expected.to_owned()),
            "{expected:?} in {rows:#?}"
        );
    }
    assert!(rows.iter().all(|row| !row.contains('{')), "{rows:#?}");
}

/// AR-03 and 3.10: Ctrl+O, or a click, opens an agent row into a full box
/// that says what was asked and what was done, never raw JSON; a second
/// Ctrl+O returns the rows exactly.
#[test]
fn opened_agent_rows_are_readable_boxes_without_raw_json() {
    let family = Family::new();
    let mail = MailId::new();
    let mut chat = Chat::default();
    chat.user("Start a reviewer.")
        .assistant(vec![call(
            "s1",
            "agent_spawn",
            json!({ "name": "Reviewer", "objective": format!("{REVIEW}\nList each risk."), "model": OTHER }),
        )])
        .result("s1", &agent_record(family.reviewer, OTHER, "pending"), false)
        .assistant(vec![ContentBlock::text("Telling the tester.")])
        .assistant(vec![call(
            "m1",
            "agent_send",
            json!({ "recipient": family.tester, "kind": "update", "body": "The schema changed.\nRebase first." }),
        )])
        .result("m1", &delivered(mail), false);
    let mut transcript = chat.transcript(Appearance::default(), &family.names);
    let compact = text(&mut transcript, 120);
    transcript.set_visibility(false, true);
    let rows = shown(&mut transcript, 120, "agent_spawn");
    assert_eq!(
        rows,
        [
            " agent_spawn Reviewer",
            " Objective:",
            &format!(" {REVIEW}"),
            " List each risk.",
            " Workspace: worktree on agent/reviewer",
            &format!(" Model: {OTHER}"),
            " Permissions: read and write files, shell",
            " Started in the background · /agents to manage",
            " Telling the tester.",
            " agent_send Tester · update",
            " The schema changed.",
            " Rebase first.",
            &format!(" Sent to Tester · mail {}", short(mail)),
        ]
    );
    transcript.set_visibility(false, false);
    assert_eq!(text(&mut transcript, 120), compact);
    // A click opens one row into its box at the collapsed level, then its
    // expanded box, then returns to the row.
    click(&mut transcript, 120, "Sent Tester an update");
    let rows = shown(&mut transcript, 120, "agent_send");
    assert_eq!(
        rows[..2],
        [" agent_send Tester · update", " The schema changed."]
    );
    click(&mut transcript, 120, "agent_send");
    assert!(
        text(&mut transcript, 120).contains(&format!(" Sent to Tester · mail {}", short(mail)))
    );
    click(&mut transcript, 120, "agent_send");
    assert_eq!(text(&mut transcript, 120), compact);
}

/// A send's box names the mail it delivered, under either form of its
/// result, and repeats what its delivery decided when that was more than
/// `Sent.`.
#[test]
fn a_send_box_names_its_mail_and_any_hold() {
    let family = Family::new();
    let held = "Sent and held: Tester is blocked (provider error).";
    for (result, last) in [
        (
            json!([{ "id": MailId::new(), "correlation_id": MailId::new(), "origin": "agent" }, 3])
                .to_string(),
            None,
        ),
        (delivered_as(MailId::new(), held), Some(held)),
    ] {
        let mut chat = Chat::default();
        chat.user("Tell the tester.")
            .assistant(vec![call(
                "m1",
                "agent_send",
                json!({ "recipient": family.tester, "kind": "update", "body": "Rebase first." }),
            )])
            .result("m1", &result, false);
        let mut transcript = chat.transcript(Appearance::default(), &family.names);
        transcript.set_visibility(false, true);
        let rows = shown(&mut transcript, 120, "agent_send");
        assert!(rows[2].starts_with(" Sent to Tester · mail "), "{rows:#?}");
        assert_eq!(rows.get(3).map(|row| row.trim()), last, "{rows:#?}");
    }
}

/// The rows of a transcript of the full preset, Ctrl+O on or off.
fn legacy_rows(chat: &Chat, names: &AgentNames, expanded: bool) -> Vec<String> {
    let mut transcript = chat.transcript(Appearance::full(), names);
    transcript.set_visibility(true, expanded);
    text(&mut transcript, 120)
}

/// A receipt too large for the window's share is cut, not dropped: a list
/// keeps its first children and counts the rest, and a result keeps its
/// checks and unresolved items and the start of its summary. Every entry
/// stays within the node limit.
#[test]
fn large_receipts_are_cut_and_keep_checks_and_unresolved_items() {
    let family = Family::new();
    let child = |id: SessionId, objective: String| {
        json!({ "id": id, "state": "running", "objective": objective,
            "workspace": { "kind": "shared" } })
    };
    // 24 children with long objectives, as much as a result under 16 KiB
    // holds, and 40 with short ones.
    let long: Vec<SessionId> = (0..24).map(|_| SessionId::new()).collect();
    let listed: Vec<Value> = long
        .iter()
        .enumerate()
        .map(|(index, id)| child(*id, format!("Survey part {index} {}", "x".repeat(480))))
        .collect();
    let many: Vec<Value> = (0..40)
        .map(|index| child(SessionId::new(), format!("Short task {index}")))
        .collect();
    let words: Vec<String> = (0..1700).map(|index| format!("word{index}")).collect();
    let mut chat = Chat::default();
    chat.user("How did they do?")
        .assistant(vec![
            call("l1", "agent_list", json!({})),
            call("l2", "agent_list", json!({})),
            call("r1", "agent_result", json!({ "agent_id": family.tester })),
        ])
        .result("l1", &Value::Array(listed).to_string(), false)
        .result("l2", &Value::Array(many).to_string(), false)
        .result(
            "r1",
            &json!([family.tester, "failed", "boom", {
                "summary": words.join(" "),
                "commit": null,
                "diff": null,
                "checks": [{ "command": "cargo test", "exit_code": 1 }],
                "changed_paths": ["src/lib.rs"],
                "unresolved": ["The flaky test still fails."]
            }])
            .to_string(),
            false,
        );
    assert!(chat.nodes.iter().all(|node| match &node.payload {
        NodePayload::Message(message) => message.content.iter().all(|block| match block {
            ContentBlock::Text { text, .. } =>
                text.len() <= quip_types::MAX_TEXT_BLOB_PREVIEW_BYTES,
            _ => true,
        }),
        _ => true,
    }));
    let transcript = chat.transcript(Appearance::full(), &family.names);
    assert!(
        transcript
            .entries
            .iter()
            .all(|entry| entry.bytes <= MAX_NODE_BYTES)
    );
    for expanded in [false, true] {
        let rows = legacy_rows(&chat, &family.names, expanded);
        let first = format!(" agent {} · running · Survey part 0", short(long[0]));
        assert!(rows.contains(&first), "{expanded}: {rows:#?}");
        // A listed objective keeps its first 200 bytes and ends with `…`.
        let start = rows.iter().position(|row| *row == first).unwrap();
        let objective: String = rows[start + 1..]
            .iter()
            .take_while(|row| !row.contains("Survey part 1"))
            .map(|row| row.trim())
            .collect();
        assert_eq!(
            objective,
            format!("{}…", "x".repeat(200 - "Survey part 0 ".len()))
        );
        assert!(rows.iter().all(|row| !row.contains('{')), "{rows:#?}");
        assert!(
            rows.contains(&" Tester failed: boom".to_owned()),
            "{rows:#?}"
        );
        if expanded {
            let shown = |what: &str| rows.iter().filter(|row| row.contains(what)).count();
            assert_eq!(shown("Survey part"), 24, "{rows:#?}");
            assert_eq!(shown("Short task"), 32, "{rows:#?}");
            assert!(rows.contains(&" … 8 more agents".to_owned()), "{rows:#?}");
            for expected in [
                " Changed: src/lib.rs",
                " Check: cargo test · exit 1",
                " Unresolved: The flaky test still fails.",
            ] {
                assert!(
                    rows.contains(&expected.to_owned()),
                    "{expected:?} in {rows:#?}"
                );
            }
            assert!(
                rows.iter().any(|row| row.contains("word0 word1 word2")),
                "{rows:#?}"
            );
            assert!(rows.iter().any(|row| row.contains("[Preview truncated")));
        }
    }
}

/// Cutting a receipt to its share keeps what fits and counts the rest: a
/// list's first children, and a result's checks, unresolved items and
/// changed paths within half the share before its summary.
#[test]
fn receipts_fit_their_share_and_count_what_they_leave_out() {
    let list = json!(
        (0..32)
            .map(|index| json!({ "id": SessionId::new(), "state": "running",
            "objective": format!("{index:03} {}", "y".repeat(300)) }))
            .collect::<Vec<_>>()
    );
    let mut receipt =
        Receipt::parse(&[ContentBlock::text(list.to_string())]).expect("a list receipt");
    receipt.fit(2048);
    assert!(receipt.bytes() <= 2048);
    let Receipt::List(children) = &receipt else {
        panic!("{receipt:?}");
    };
    assert_eq!(children.items.len(), 8);
    assert_eq!(children.more, 24);

    let items = |prefix: &str| -> Vec<String> {
        (0..40)
            .map(|index| format!("{prefix} {index:02} {}", "z".repeat(200)))
            .collect()
    };
    let checks: Vec<Value> = items("check")
        .into_iter()
        .map(|command| json!({ "command": command, "exit_code": 1 }))
        .collect();
    let result = json!([SessionId::new(), "complete", null, {
        "summary": "s".repeat(6000),
        "checks": checks,
        "changed_paths": items("path"),
        "unresolved": items("open"),
    }]);
    let mut receipt =
        Receipt::parse(&[ContentBlock::text(result.to_string())]).expect("a result receipt");
    receipt.fit(8192);
    assert!(receipt.bytes() <= 8192, "{}", receipt.bytes());
    let Receipt::Result {
        result: Some(outcome),
        ..
    } = &receipt
    else {
        panic!("{receipt:?}");
    };
    // 32 of each were read; the checks fill half the share first.
    assert_eq!(outcome.checks.items.len() + outcome.checks.more, 40);
    assert!(!outcome.checks.items.is_empty());
    assert_eq!(outcome.unresolved.items.len() + outcome.unresolved.more, 40);
    assert_eq!(outcome.changed.items.len() + outcome.changed.more, 40);
    assert!(outcome.summary.starts_with("sss"));
    assert!(outcome.summary.ends_with(TRUNCATED));
}

/// An agent call's result that is not a receipt, such as a result over
/// 16 KiB that the executor saved as a blob, shows its stored text with
/// the fallback caps, as a tool without a renderer does, so the box is
/// never empty.
#[test]
fn agent_boxes_fall_back_to_the_stored_result() {
    let family = Family::new();
    let mut chat = Chat::default();
    chat.user("How did the tester do?").assistant(vec![
        call("r1", "agent_result", json!({ "agent_id": family.tester })),
        call("l1", "agent_list", json!({})),
    ]);
    let mut message = Message::text(Role::Tool, "");
    message.content = vec![ContentBlock::TextBlob {
        source: quip_types::BlobRef {
            sha256: "c".repeat(64),
            byte_length: 40_000,
            media_type: "text/plain".into(),
        },
        preview: format!(
            "[\"{}\",\"complete\",null,{{\"summary\":\"All",
            family.tester
        ),
        kind: quip_types::TextBlobKind::Text,
        seal: None,
        item: None,
    }];
    message.tool_call_id = Some("r1".into());
    chat.push(NodePayload::Message(message));
    let lines: Vec<String> = (1..=12).map(|line| format!("child {line}")).collect();
    chat.result("l1", &lines.join("\n"), false);
    let rows = legacy_rows(&chat, &family.names, false);
    let result = rows
        .iter()
        .position(|row| row == " agent_result Tester")
        .unwrap_or_else(|| panic!("{rows:#?}"));
    assert_eq!(
        rows[result + 2],
        format!(
            " [\"{}\",\"complete\",null,{{\"summary\":\"All",
            family.tester
        )
    );
    assert_eq!(
        rows[result + 3],
        format!(" [Full saved text: 40000 bytes; blob {}]", "c".repeat(64))
    );
    let list = rows
        .iter()
        .position(|row| row == " agent_list")
        .unwrap_or_else(|| panic!("{rows:#?}"));
    assert_eq!(rows[list + 2], " child 1");
    assert_eq!(rows[list + 11], " child 10");
    assert_eq!(rows[list + 12], " ... (2 more lines, ctrl+o to expand)");
    let rows = legacy_rows(&chat, &family.names, true);
    assert!(rows.contains(&" child 12".to_owned()), "{rows:#?}");
    // With `reads` on, the same box opens from the row.
    let mut transcript = chat.transcript(Appearance::default(), &family.names);
    click(&mut transcript, 120, "checked agents");
    let rows = shown(&mut transcript, 120, "agent_result Tester");
    assert!(
        rows.iter().any(|row| row.contains("[Full saved text")),
        "{rows:#?}"
    );
}

/// A refused or failed agent call is an error box with the refusal text,
/// whatever the switches say.
#[test]
fn failed_agent_calls_are_error_boxes() {
    let family = Family::new();
    let mut chat = Chat::default();
    chat.user("Start one.")
        .assistant(vec![spawn("s1", "Reviewer", REVIEW)])
        .result("s1", "Spawning agents is not allowed in this chat.", true);
    for appearance in [Appearance::default(), Appearance::full()] {
        let mut transcript = chat.transcript(appearance.clone(), &family.names);
        let rows = shown(&mut transcript, 120, "agent_spawn");
        assert_eq!(
            rows,
            [
                " agent_spawn Reviewer",
                " Spawning agents is not allowed in this chat.",
            ],
            "{appearance:?}"
        );
        assert!(
            !text(&mut transcript, 120)
                .iter()
                .any(|row| row.contains('⏺'))
        );
    }
}

/// Hidden thinking before an agent row keeps its `Thinking...` row: only a
/// message of folded calls absorbs it (design 3.3, D7), and an agent row is
/// not folded. With every switch off nothing is absorbed, and
/// Ctrl+O does not change thinking.
#[test]
fn hidden_thinking_before_an_agent_row_keeps_its_label() {
    let family = Family::new();
    let mut chat = Chat::default();
    let thinking = |text: &str| ContentBlock::Thinking {
        text: text.into(),
        seal: None,
    };
    chat.user("Wait, then check.")
        .assistant(vec![
            thinking("The tester needs time."),
            call(
                "w1",
                "agent_wait",
                json!({ "kind": "child", "agent_id": family.tester }),
            ),
        ])
        .result("w1", r#"{"waiting":false,"dependency":{}}"#, false)
        .assistant(vec![
            thinking("Check the tree."),
            call("b1", "bash", json!({ "command": "true" })),
        ])
        .result("b1", "", false);
    let mut custom = Appearance::full();
    custom.hide_thinking = true;
    for (appearance, last) in [(custom, " $ true"), (Appearance::default(), " Ran true")] {
        let mut transcript = chat.transcript(appearance.clone(), &family.names);
        let rows = shown(&mut transcript, 120, "Thinking...");
        assert_eq!(
            rows[..2],
            [" Thinking...", " ⏺ Wait for Tester"],
            "{appearance:?}"
        );
        let expected: &[&str] = if appearance.collapse == Collapse::none() {
            // The full box of a command that printed nothing says so.
            &[" Thinking...", last, " (no output)"]
        } else {
            // The command's message has only a folded call, which absorbs it.
            &[last]
        };
        assert_eq!(rows[2..], *expected, "{appearance:?}");
        if appearance.collapse == Collapse::none() {
            let collapsed = text(&mut transcript, 120);
            transcript.set_visibility(false, true);
            let thinking = |rows: &[String]| {
                rows.iter()
                    .filter(|row| row.as_str() == " Thinking...")
                    .count()
            };
            assert_eq!(thinking(&text(&mut transcript, 120)), thinking(&collapsed));
        }
    }
}

/// The rows of the last `rows` call with the live calls in place.
fn with_live(transcript: &mut Transcript, width: u16) -> Vec<String> {
    let rows = text(transcript, width);
    let since = |_: &str| Some(Duration::from_secs(3));
    let live = Live { elapsed: &since };
    let overlay: Vec<String> = transcript
        .live_rows(width, &live)
        .iter()
        .map(|line| line.to_string().trim_end().to_owned())
        .collect();
    let at = transcript.live_row().unwrap_or(rows.len());
    rows[..at]
        .iter()
        .chain(&overlay)
        .chain(&rows[at..])
        .filter(|row| !row.is_empty())
        .cloned()
        .collect()
}

/// While pending, an agent call is a live row in the present tense, in
/// every preset; Ctrl+O shows a pending box instead.
#[test]
fn pending_agent_calls_are_live_rows() {
    let family = Family::new();
    let cases = [
        (spawn("p", "Reviewer", REVIEW), "Starting Reviewer…"),
        (
            call(
                "p",
                "agent_send",
                json!({ "recipient": family.tester, "kind": "update", "body": "Hi" }),
            ),
            "Messaging Tester",
        ),
        (
            call(
                "p",
                "agent_wait",
                json!({ "kind": "child", "agent_id": family.tester }),
            ),
            "Waiting for Tester",
        ),
        (
            call(
                "p",
                "agent_wait",
                json!({ "kind": "timer", "timeout_seconds": 152 }),
            ),
            "Setting timer for 2m 32s",
        ),
        (
            call("p", "agent_interrupt", json!({ "agent_id": family.tester })),
            "Pausing Tester",
        ),
        (
            call(
                "p",
                "agent_interrupt",
                json!({ "agent_id": family.tester, "mode": "close" }),
            ),
            "Closing Tester",
        ),
        (
            call(
                "p",
                "agent_follow_up",
                json!({ "agent_id": family.tester, "objective": "Again." }),
            ),
            "Reopening Tester",
        ),
        (call("p", "agent_list", json!({})), "Checking agents"),
        (
            call("p", "agent_result", json!({ "agent_id": family.tester })),
            "Reading Tester's result",
        ),
        (
            call(
                "p",
                "agent_mail_read",
                json!({ "mail": ["0199a1b2-c3d4-7e5f-8a9b-0c1d7f3a91c2"] }),
            ),
            "Reading mail 7f3a91c2",
        ),
        (
            call(
                "p",
                "agent_mail_read",
                json!({ "mail": [MailId::new(), MailId::new()] }),
            ),
            "Reading 2 messages",
        ),
        (
            call(
                "p",
                "propose_plan",
                json!({ "summary": "Fix it.", "steps": ["One"] }),
            ),
            "Proposing a plan",
        ),
    ];
    for (block, words) in cases {
        let mut chat = Chat::default();
        chat.user("Go.").assistant(vec![block]);
        let mut transcript = chat.transcript(Appearance::default(), &family.names);
        transcript.set_live(true);
        assert_eq!(
            with_live(&mut transcript, 120).last().map(String::as_str),
            Some(format!(" {words} · 3s").as_str()),
        );
        transcript.set_visibility(false, true);
        let rows = with_live(&mut transcript, 120);
        assert!(!rows.iter().any(|row| row.contains('⠋')), "{rows:#?}");
    }
}

fn plan(children: Value) -> ContentBlock {
    call(
        "plan",
        "propose_plan",
        json!({
            "summary": "Split the store migration.",
            "steps": ["Add the column", "Backfill it", "Drop the old one"],
            "children": children,
        }),
    )
}

/// AR-08: a plan is one always-visible row stating its outcome; opened,
/// its box shows the steps and the grant facts.
#[test]
fn plan_rows_state_the_outcome_and_open_into_the_grant() {
    let family = Family::new();
    let children = json!([
        { "model": OTHER, "effort": "high", "context": "128k", "count": 2, "purpose": "Review each step" },
        { "model": SPAWNER, "count": 1, "purpose": "Run the tests" },
    ]);
    let cases = [
        (
            "Approved at 14:03 (plan 7f3a91c2).",
            false,
            " ⏺ Plan approved 14:03: 3 steps · 2 sub-agents on other models (plan 7f3a91c2)",
        ),
        (
            "The user did not approve the plan. Keep planning.",
            false,
            " ⏺ Plan not approved: keep planning",
        ),
        ("The user declined the plan.", false, " ⏺ Plan declined"),
        // A text this build does not know is quoted, not read as an answer.
        (
            "Something the TUI does not know.\nSecond line.",
            false,
            " ⏺ Plan: Something the TUI does not know.",
        ),
        (
            "Not shown: no client was attached to approve it.",
            true,
            " ⏺ Plan not shown: no client was attached to approve it.",
        ),
    ];
    for (result, failed, row) in cases {
        let mut chat = Chat::default();
        chat.user("Plan it.")
            .assistant(vec![plan(children.clone())])
            .result("plan", result, failed);
        for appearance in [Appearance::default(), Appearance::full()] {
            let mut transcript = chat.transcript(appearance.clone(), &family.names);
            assert_eq!(shown(&mut transcript, 120, "⏺"), [row], "{appearance:?}");
        }
    }
    // Without sub-agents on other models, the row counts only the steps.
    let mut chat = Chat::default();
    chat.user("Plan it.")
        .assistant(vec![plan(json!([{ "model": SPAWNER, "count": 1 }]))])
        .result("plan", "Approved at 09:15 (plan 0c11).", false);
    let mut transcript = chat.transcript(Appearance::default(), &family.names);
    assert_eq!(
        shown(&mut transcript, 120, "⏺"),
        [" ⏺ Plan approved 09:15: 3 steps (plan 0c11)"]
    );

    let mut chat = Chat::default();
    chat.user("Plan it.")
        .assistant(vec![plan(children)])
        .result("plan", "Approved at 14:03 (plan 7f3a91c2).", false);
    let mut transcript = chat.transcript(Appearance::default(), &family.names);
    transcript.set_visibility(false, true);
    assert_eq!(
        shown(&mut transcript, 120, "propose_plan"),
        [
            " propose_plan 3 steps · 2 sub-agents on other models",
            " Summary: Split the store migration.",
            " Steps:",
            " 1. Add the column",
            " 2. Backfill it",
            " 3. Drop the old one",
            " Sub-agents:",
            &format!(" 2 × {OTHER} · effort high · context 128k: Review each step"),
            &format!(" 1 × {SPAWNER}: Run the tests"),
            " Approved at 14:03 (plan 7f3a91c2).",
        ]
    );
}

/// AR-04 for main's kinds: an update, result or answer is one row; a
/// question shows its body up to ten lines and the expand hint; a parent's
/// redirect and the user's own message show the whole body.
#[test]
fn mail_rows_name_the_sender_and_show_questions_and_instructions() {
    let family = Family::new();
    let mut chat = Chat::default();
    let question: Vec<String> = (1..=12).map(|line| format!("Line {line}")).collect();
    chat.user("Wait for them.");
    let agent = Some(AgentMailOrigin::Agent);
    chat.mail(
        family.tester,
        MailKind::Update,
        "Halfway.\nMore soon.",
        agent,
    );
    chat.mail(family.tester, MailKind::Result, "All tests pass.", agent);
    chat.mail(
        family.reviewer,
        MailKind::Answer,
        "\nYes, it is reversible.",
        agent,
    );
    chat.mail(
        family.reviewer,
        MailKind::Question,
        &question.join("\n"),
        agent,
    );
    chat.mail(
        family.main,
        MailKind::Redirect,
        "Stop.\nTest the migrations.",
        agent,
    );
    chat.mail(
        family.main,
        MailKind::Update,
        "\n\n   \nAlso check the rollback.\nThanks.",
        Some(AgentMailOrigin::User),
    );
    let stranger = SessionId::new();
    chat.mail(stranger, MailKind::Update, "From before agent-comms.", None);
    let mut transcript = chat.transcript(Appearance::default(), &family.names);
    let mut expected = vec![
        " ⏺ Tester: Halfway.".to_owned(),
        " ⏺ Tester reported its result: All tests pass.".to_owned(),
        " ⏺ Reviewer answered: Yes, it is reversible.".to_owned(),
        " ⏺ Reviewer asks:".to_owned(),
    ];
    expected.extend(question[..10].iter().map(|line| format!("   {line}")));
    expected.extend([
        "   ... (2 more lines, ctrl+o to expand)".to_owned(),
        " ⏺ main redirected you:".to_owned(),
        "   Stop.".to_owned(),
        "   Test the migrations.".to_owned(),
        " ⏺ You, from main:".to_owned(),
        "   Also check the rollback.".to_owned(),
        "   Thanks.".to_owned(),
        format!(" ⏺ agent {}: From before agent-comms.", short(stranger)),
    ]);
    assert_eq!(shown(&mut transcript, 120, "⏺"), expected);
    // Rows follow each other without blank rows.
    let rows = text(&mut transcript, 120);
    let first = rows.iter().position(|row| row.contains('⏺')).unwrap();
    assert!(rows[first..].iter().all(|row| !row.is_empty()), "{rows:#?}");
}

fn reading(chat: &Chat, job: quip_types::JobId, body: &str) -> AgentInboxItem {
    let mut item = inbox(
        MailId::new(),
        chat.session,
        MailKind::Status,
        body,
        Some(AgentMailOrigin::System),
    );
    item.item.mail.to = chat.session;
    item.context.as_mut().unwrap().event = Some(quip_types::MailEvent::Monitor { job, offset: 8 });
    item
}

fn monitor_batch(chat: &mut Chat, job: quip_types::JobId, offsets: std::ops::Range<u64>) {
    let mut items = Vec::new();
    let mut accepted = Vec::new();
    for n in offsets {
        let mut item = reading(chat, job, &format!("Monitor event: sample-{n} · traffic"));
        item.context.as_mut().unwrap().event =
            Some(quip_types::MailEvent::Monitor { job, offset: n + 1 });
        accepted.push(quip_types::MailTime {
            mail: item.item.mail.id,
            at: 10_500_000 + n * 1000,
            clock: None,
        });
        items.push(item);
    }
    chat.push(NodePayload::AgentMail {
        items,
        framing: None,
        envelope: Some(Box::new(MailEnvelope {
            format: MailEnvelope::FORMAT,
            staged_at: 10_700_000,
            accepted,
            ..MailEnvelope::default()
        })),
    });
}

#[test]
fn monitor_runs_stop_at_chat_steps_and_expand_independently() {
    let mut chat = Chat::default();
    let job = quip_types::JobId::new();
    chat.user("Check traffic.");
    monitor_batch(&mut chat, job, 0..2);
    monitor_batch(&mut chat, job, 2..5);
    chat.assistant(vec![ContentBlock::text("Traffic looks normal.")]);
    monitor_batch(&mut chat, job, 5..8);
    let mut transcript = chat.transcript(Appearance::default(), &AgentNames::new());
    let collapsed = text(&mut transcript, 100).join("\n");
    let first = format!(
        "[+] 02:55:04Z · Monitor {} · 5 events · sample-4",
        short(job)
    );
    let second = format!(
        "[+] 02:55:07Z · Monitor {} · 3 events · sample-7",
        short(job)
    );
    let middle = collapsed.find("Traffic looks normal.").unwrap();
    assert!(collapsed.find(&first).unwrap() < middle);
    assert!(middle < collapsed.find(&second).unwrap());
    assert_eq!(collapsed.matches("sample-").count(), 2);

    click(&mut transcript, 100, "5 events");
    let expanded = text(&mut transcript, 100).join("\n");
    assert!(expanded.contains(&second));
    assert!(!expanded.contains("sample-5"));
    assert_eq!(expanded.matches("sample-").count(), 6);
    let mut before_chat = expanded.split("Traffic looks normal.").next().unwrap();
    for n in 0..5 {
        before_chat = before_chat.split_once(&format!("sample-{n}")).unwrap().1;
    }
    click(&mut transcript, 100, "sample-2");
    assert_eq!(text(&mut transcript, 100).join("\n"), collapsed);
    click(&mut transcript, 100, "3 events");
    let other = text(&mut transcript, 100).join("\n");
    assert!(other.contains(&first));
    assert_eq!(other.matches("sample-").count(), 4);
    assert_eq!(other.matches("1970-01-01").count(), 3);
}

#[test]
fn adjacent_monitors_with_the_same_label_split_by_job_and_never_rejoin() {
    let mut chat = Chat::default();
    let a = quip_types::JobId::new();
    let b = quip_types::JobId::new();
    let jobs = [a, a, b, b, a];
    let items = jobs
        .into_iter()
        .map(|job| reading(&chat, job, "Monitor event: stable · my watch"))
        .collect();
    chat.push(NodePayload::AgentMail {
        items,
        framing: None,
        envelope: None,
    });
    let mut transcript = chat.transcript(Appearance::default(), &AgentNames::new());
    let lines = shown(&mut transcript, 90, "[+]");
    assert_eq!(
        lines,
        [
            format!("[+] Monitor {} · 2 events · stable · my watch", short(a)),
            format!("[+] Monitor {} · 2 events · stable · my watch", short(b)),
            format!("[+] Monitor {} · stable · my watch", short(a)),
        ]
    );
    click(&mut transcript, 90, &short(b));
    let all = text(&mut transcript, 90).join("\n");
    assert_eq!(all.matches("[-] Monitor").count(), 1);
    assert_eq!(all.matches("[+] Monitor").count(), 2);
    assert_eq!(all.matches("stable · my watch").count(), 4);
    assert!(!all.contains(" UTC "));
}

#[test]
fn an_open_monitor_run_grows_without_changing_its_click_target() {
    let mut chat = Chat::default();
    let job = quip_types::JobId::new();
    monitor_batch(&mut chat, job, 0..1);
    let mut transcript = chat.transcript(Appearance::default(), &AgentNames::new());
    click(&mut transcript, 80, "sample-0");
    monitor_batch(&mut chat, job, 1..4);
    transcript.follow(&chat.nodes[..1], &chat.nodes);
    let open = text(&mut transcript, 52).join("\n");
    assert_eq!(open.matches("sample-").count(), 4);
    assert_eq!(open.matches("[-] Monitor").count(), 1);
    click(&mut transcript, 52, "sample-3");
    let closed = text(&mut transcript, 52).join("\n");
    assert_eq!(closed.matches("sample-").count(), 1);
    assert!(closed.contains("02:55:03Z"));
    assert!(closed.contains("4 events"));
    assert!(closed.contains("sample-3"));
}

#[test]
fn full_mail_display_preserves_all_monitor_readings_without_a_toggle() {
    let mut chat = Chat::default();
    let job = quip_types::JobId::new();
    monitor_batch(&mut chat, job, 0..5);
    let mut appearance = Appearance::default();
    appearance.collapse.mail = false;
    let mut transcript = chat.transcript(appearance, &AgentNames::new());
    let all = text(&mut transcript, 80).join("\n");
    assert_eq!(all.matches("sample-").count(), 5);
    assert_eq!(all.matches(&short(job)).count(), 1);
    assert!(all.contains("5 events"));
    assert_eq!(all.matches("1970-01-01 02:55:").count(), 5);
    assert!(!all.contains("[+]") && !all.contains("[-]"));
    assert!(
        transcript
            .regions()
            .iter()
            .all(|r| !matches!(r.item, Item::Monitor(_)))
    );
}

#[test]
fn a_full_pending_watch_keeps_every_sample_including_same_second_readings() {
    let mut chat = Chat::default();
    chat.user("Watch the queue.");
    let job = quip_types::JobId::new();
    let pending: Vec<_> = (0..120)
        .map(|i| quip_types::MonitorReading {
            id: MailId::new(),
            job,
            body: format!("Monitor event: item-{i:03} · queue"),
            offset: i + 1,
            accepted_at: 10_503_000 + i,
        })
        .collect();
    let mut transcript = chat.transcript(Appearance::default(), &AgentNames::new());
    transcript.set_monitor_readings(Some(chat.session), &pending[..119]);
    assert!(
        text(&mut transcript, 80)
            .join("\n")
            .contains("119 events · item-118")
    );
    transcript.set_monitor_readings(Some(chat.session), &pending);
    let folded = text(&mut transcript, 80).join("\n");
    assert_eq!(folded.matches("item-").count(), 1);
    assert!(folded.contains("02:55:03Z"));
    assert!(folded.contains("120 events · item-119"));
    click(&mut transcript, 80, "[+]");
    let open = text(&mut transcript, 80).join("\n");
    let lines: Vec<_> = open.lines().filter(|s| s.contains("item-")).collect();
    assert_eq!(lines.len(), 120);
    for (i, line) in lines.iter().enumerate() {
        assert!(
            line.ends_with(&format!("02:55:03 UTC · item-{i:03} · queue")),
            "{line}"
        );
    }
    click(&mut transcript, 80, "item-070");
    assert_eq!(text(&mut transcript, 80).join("\n"), folded);

    // A whole watch of long readings at a narrow width exceeds the
    // transcript row limit. Keep the timestamp and start of every event.
    let mut long = pending;
    for reading in &mut long {
        reading.body.push_str(&" x".repeat(1000));
    }
    transcript.set_monitor_readings(Some(chat.session), &long);
    click(&mut transcript, 56, "item-119");
    let narrow = text(&mut transcript, 56).join("\n");
    assert!(narrow.contains("120 events"));
    assert_eq!(narrow.matches("02:55:03 UTC · item-").count(), 120);
    assert!(narrow.contains('…'));
    let wide = text(&mut transcript, 120).join("\n");
    assert_eq!(wide.matches("02:55:03 UTC · item-").count(), 120);
    assert!(!wide.contains('…'));
}

#[test]
fn a_user_reply_separates_delivered_and_pending_readings_of_one_job() {
    let mut chat = Chat::default();
    let job = quip_types::JobId::new();
    monitor_batch(&mut chat, job, 0..2);
    chat.user("Keep watching.");
    let next = quip_types::MonitorReading {
        id: MailId::new(),
        job,
        offset: 3,
        body: "Monitor event: no change · traffic".into(),
        accepted_at: 10_510_000,
    };
    let mut transcript = chat.transcript(Appearance::default(), &AgentNames::new());
    transcript.set_monitor_readings(Some(chat.session), &[next]);
    let rows = text(&mut transcript, 90).join("\n");
    assert_eq!(rows.matches("[+]").count(), 2);
    assert!(rows.find("2 events · sample-1").unwrap() < rows.find("Keep watching.").unwrap());
    assert!(rows.find("Keep watching.").unwrap() < rows.find("no change").unwrap());
    click(&mut transcript, 90, "no change");
    assert!(!text(&mut transcript, 90).join("\n").contains("sample-0"));
}

#[test]
fn quiet_monitor_readings_are_clickable_before_delivery_and_remain_open_afterward() {
    let mut chat = Chat::default();
    chat.user("Watch the requests.");
    let job = quip_types::JobId::new();
    let body = "Monitor event: \x1b[32m7/7\x1b[0m · **requests**";
    let item = reading(&chat, job, body);
    let id = item.item.mail.id;
    let first = quip_types::MonitorReading {
        id,
        job,
        body: body.into(),
        offset: 8,
        accepted_at: 10_503_000,
    };
    let second = quip_types::MonitorReading {
        id: MailId::new(),
        offset: 16,
        accepted_at: first.accepted_at + 60_000,
        ..first.clone()
    };
    let mut transcript = chat.transcript(Appearance::default(), &AgentNames::new());
    let pending = [first.clone(), first.clone(), second.clone()];
    transcript.set_monitor_readings(Some(chat.session), &pending);
    assert_eq!(
        shown(&mut transcript, 80, "[+]"),
        [format!(
            "[+] 02:56:03Z · Monitor {} · 2 events · 7/7 · **requests**",
            short(job)
        )]
    );
    assert_eq!(transcript.latest_id(), Some(chat.nodes[0].id));
    let renders = transcript.renders();
    transcript.set_monitor_readings(Some(chat.session), &pending);
    transcript.rows(80);
    assert_eq!(transcript.renders(), renders);
    click(&mut transcript, 80, "02:56:03Z");
    let open = |transcript: &mut Transcript| {
        let rows = text(transcript, 120).join("\n");
        assert_eq!(rows.matches("[-] Monitor ").count(), 1, "{rows}");
        assert_eq!(rows.matches("7/7 · **requests**").count(), 2, "{rows}");
        assert!(rows.contains(&format!("[-] Monitor {} · 2 events", short(job))));
        assert!(rows.contains("1970-01-01 02:55:03 UTC"));
        assert!(rows.contains("1970-01-01 02:56:03 UTC"));
        assert!(!rows.contains("Woken by mail"));
    };
    open(&mut transcript);
    chat.push(NodePayload::AgentMail {
        items: vec![item],
        framing: None,
        envelope: Some(Box::new(MailEnvelope {
            format: MailEnvelope::FORMAT,
            staged_at: 10_700_000,
            accepted: vec![quip_types::MailTime {
                mail: id,
                at: first.accepted_at,
                clock: None,
            }],
            ..MailEnvelope::default()
        })),
    });
    // History and the next mailbox snapshot arrive on separate frames.
    transcript.follow(&chat.nodes[..1], &chat.nodes);
    open(&mut transcript);
    transcript.set_monitor_readings(Some(chat.session), &[second]);
    open(&mut transcript);
    click(&mut transcript, 120, "[-] Monitor");
    assert_eq!(shown(&mut transcript, 120, "[+]").len(), 1);
    transcript.set_monitor_readings(None, &[]);
    let rows = shown(&mut transcript, 120, "[+]");
    assert_eq!(
        rows,
        [format!(
            "[+] 02:55:03Z · Monitor {} · 7/7 · **requests**",
            short(job)
        )]
    );
}

#[test]
fn a_full_monitor_batch_keeps_every_row_and_the_open_reading_on_delivery() {
    let mut chat = Chat::default();
    chat.user("Watch the requests.");
    let job = quip_types::JobId::new();
    let mut pending = Vec::new();
    let mut accepted = Vec::new();
    let mut items = Vec::new();
    for index in 0..64_u64 {
        let output = format!("item-{index:02} {} tail-{index:02}", "x ".repeat(1016));
        assert_eq!(output.len(), 2048);
        let body = format!("Monitor event: {output} · {}", "a".repeat(120));
        let mut item = reading(&chat, job, &body);
        let id = item.item.mail.id;
        let at = 1_000 * index;
        let offset = 2049 * (index + 1);
        item.item.sequence = index + 1;
        let context = item.context.as_mut().unwrap();
        context.quiet = true;
        context.event = Some(quip_types::MailEvent::Monitor { job, offset });
        pending.push(quip_types::MonitorReading {
            id,
            job,
            offset,
            body,
            accepted_at: at,
        });
        accepted.push(quip_types::MailTime {
            mail: id,
            at,
            clock: None,
        });
        items.push(item);
    }
    let mut transcript = chat.transcript(Appearance::default(), &AgentNames::new());
    transcript.set_monitor_readings(Some(chat.session), &pending);
    click(&mut transcript, 120, "item-63");
    let check = |transcript: &mut Transcript| {
        let rows = text(transcript, 120).join("\n");
        assert_eq!(rows.matches("1970-01-01 00:").count(), 64);
        assert_eq!(rows.matches("[-] Monitor ").count(), 1);
        assert!(rows.contains("tail-63"));
        assert!(rows.contains("00:01:03 UTC"));
        assert!(!rows.contains("Preview truncated"));
    };
    check(&mut transcript);
    chat.push(NodePayload::AgentMail {
        items,
        framing: None,
        envelope: Some(Box::new(MailEnvelope {
            format: MailEnvelope::FORMAT,
            staged_at: 64 * 1_000,
            accepted,
            ..MailEnvelope::default()
        })),
    });
    // The daemon can consume the pending batch between the client's
    // history and mailbox reads. The next history frame restores it.
    transcript.set_monitor_readings(Some(chat.session), &[]);
    assert!(!text(&mut transcript, 120).join("\n").contains("item-63"));
    transcript.follow(&chat.nodes[..1], &chat.nodes);
    check(&mut transcript);
    assert!(transcript.bytes >= 64 * 2048);
    assert!(transcript.bytes <= MAX_WINDOW_BYTES);
}

#[test]
fn exhausted_mail_previews_leave_later_monitor_readings_visible() {
    let mut chat = Chat::default();
    let sender = SessionId::new();
    let ordinary = |body: &str| {
        inbox(
            MailId::new(),
            sender,
            MailKind::Update,
            body,
            Some(AgentMailOrigin::Agent),
        )
    };
    let items = vec![
        ordinary(&"x".repeat(MAX_SCAN_BYTES + 1)),
        ordinary("past the ordinary limit"),
        reading(&chat, quip_types::JobId::new(), "Monitor event: recovered"),
    ];
    chat.push(NodePayload::AgentMail {
        items,
        framing: None,
        envelope: None,
    });
    let mut transcript = chat.transcript(Appearance::default(), &AgentNames::new());
    let rows = text(&mut transcript, 120).join("\n");
    assert!(!rows.contains("past the ordinary limit"));
    assert!(rows.contains(" · recovered"));
}

#[test]
fn monitor_previews_stamp_identical_readings_at_their_own_receipt_minute() {
    let mut chat = Chat::default();
    let job = quip_types::JobId::new();
    let items: Vec<_> = (0..2)
        .map(|_| reading(&chat, job, "Monitor event: 7/7 · requests"))
        .collect();
    let accepted = items
        .iter()
        .zip([10_503_000, 10_563_000])
        .map(|(item, at)| quip_types::MailTime {
            mail: item.item.mail.id,
            at,
            clock: None,
        })
        .collect();
    chat.push(NodePayload::AgentMail {
        items,
        framing: None,
        envelope: Some(Box::new(MailEnvelope {
            format: MailEnvelope::FORMAT,
            staged_at: 10_700_000,
            accepted,
            ..MailEnvelope::default()
        })),
    });
    let mut transcript = chat.transcript(Appearance::default(), &AgentNames::new());
    let rows = shown(&mut transcript, 80, "[+]");
    assert_eq!(
        rows,
        [format!(
            "[+] 02:56:03Z · Monitor {} · 2 events · 7/7 · requests",
            short(job)
        )]
    );
    click(&mut transcript, 80, "2 events");
    let rows = text(&mut transcript, 80).join("\n");
    assert_eq!(rows.matches("7/7 · requests").count(), 2);
    assert!(rows.find("02:55:03 UTC").unwrap() < rows.find("02:56:03 UTC").unwrap());
}

#[test]
fn monitor_readings_wrap_with_their_label_and_expand_as_literal_text() {
    let job = quip_types::JobId::new();
    let mut chat = Chat::default();
    chat.user("Watch this for 30 minutes.")
        .assistant(vec![ContentBlock::text("Watching.")]);
    let body =
        "Monitor event: 02:55Z A=23/23 B=7/7 C=4/4 D=1/1 **ok** · requests per minute, 30 min";
    let item = reading(&chat, job, &body.replace("**ok**", "\x1b[32m**ok**\x1b[0m"));
    let id = item.item.mail.id;
    chat.push(NodePayload::AgentMail {
        items: vec![item],
        framing: None,
        envelope: Some(Box::new(MailEnvelope {
            format: MailEnvelope::FORMAT,
            staged_at: 10_540_000,
            accepted: vec![quip_types::MailTime {
                mail: id,
                at: 10_503_000,
                clock: None,
            }],
            ..MailEnvelope::default()
        })),
    });
    let mut transcript = chat.transcript(Appearance::default(), &AgentNames::new());
    let wide = text(&mut transcript, 120);
    assert!(!wide.join("\n").contains("Woken by mail"));
    let preview = format!(
        "02:55:03Z · Monitor {} · A=23/23 B=7/7 C=4/4 D=1/1 **ok** · requests per minute, 30 min",
        short(job)
    );
    assert_eq!(
        shown(&mut transcript, 120, "[+]"),
        [format!("[+] {preview}")]
    );
    let rows = text(&mut transcript, 56);
    let first = rows.iter().position(|row| row.contains("[+]")).unwrap();
    let sources = transcript.row_sources();
    assert_eq!(sources[first].start, 4);
    assert_eq!(sources[first].wraps, Some(1));
    assert_eq!(sources[first + 1].start, 4);
    assert_eq!(sources[first + 1].wraps, None);
    let start = rows[first].strip_prefix("[+] ").unwrap();
    let end = rows[first + 1].strip_prefix("    ").unwrap();
    assert_eq!(format!("{start} {end}"), preview);
    click(&mut transcript, 56, "requests per minute");
    let card = shown(&mut transcript, 120, "[-] Monitor");
    assert!(card[0].contains(&short(job)));
    assert_eq!(
        card[1],
        format!(
            " 1970-01-01 02:55:03 UTC · {}",
            body.strip_prefix("Monitor event: ").unwrap()
        )
    );
    assert_eq!(card.len(), 2);
    click(&mut transcript, 120, "**ok**");
    assert_eq!(text(&mut transcript, 120), wide);
}

#[test]
fn long_monitor_readings_have_a_bounded_preview_and_clickable_remainder() {
    let mut chat = Chat::default();
    let body = format!("Monitor event: {} · final label", "OK ".repeat(200));
    let item = reading(&chat, quip_types::JobId::new(), &body);
    chat.push(NodePayload::AgentMail {
        items: vec![item],
        framing: None,
        envelope: None,
    });
    let mut transcript = chat.transcript(Appearance::default(), &AgentNames::new());
    let rows = shown(&mut transcript, 64, "[+]");
    assert_eq!(rows.len(), 4);
    assert!(rows[3].contains("ctrl+o to expand"));
    click(&mut transcript, 64, "ctrl+o to expand");
    let card = text(&mut transcript, 64).join("\n");
    assert!(card.contains("label"));
    assert!(!card.contains(" UTC "));
}

#[test]
fn monitor_shaped_mail_keeps_its_sender_and_mixed_batches_keep_their_wake_label() {
    let family = Family::new();
    let mut chat = Chat::default();
    let event = reading(
        &chat,
        quip_types::JobId::new(),
        "Monitor event: 12 · counts",
    );
    let mut other = inbox(
        MailId::new(),
        family.tester,
        MailKind::Status,
        "Monitor event: 13 · counts",
        Some(AgentMailOrigin::Agent),
    );
    other.item.mail.to = chat.session;
    chat.push(NodePayload::AgentMail {
        items: vec![event, other],
        framing: None,
        envelope: None,
    });
    let mut transcript = chat.transcript(Appearance::default(), &family.names);
    let rows = text(&mut transcript, 80).join("\n");
    assert!(rows.contains("Woken by mail from"), "{rows}");
    assert!(
        rows.contains("⏺ Tester: Monitor event: 13 · counts"),
        "{rows}"
    );
}

/// AR-04 and 3.2: with `mail` off, as in the full preset, each message is
/// a custom card titled `Agent activity` with its origin, kind, sender
/// and short ID; with it on, Ctrl+O or a click opens a row into that card.
#[test]
fn mail_cards_show_origin_kind_sender_and_short_id() {
    let family = Family::new();
    let mut chat = Chat::default();
    chat.user("Wait for them.");
    let update = chat.mail(
        family.tester,
        MailKind::Update,
        "Halfway.\n\n- **12** of 20 done",
        Some(AgentMailOrigin::Agent),
    );
    let legacy = chat.mail(family.reviewer, MailKind::Result, "Done.", None);
    let card = [
        " Agent activity".to_owned(),
        format!(" Agent update from Tester · {}", short(update)),
        " Halfway.".to_owned(),
        " - 12 of 20 done".to_owned(),
        " Agent activity".to_owned(),
        format!(" Legacy result from Reviewer · {}", short(legacy)),
        " Done.".to_owned(),
    ];
    let mut full = chat.transcript(Appearance::full(), &family.names);
    assert_eq!(shown(&mut full, 80, "Agent activity"), card);
    assert!(
        full.regions()
            .iter()
            .all(|region| !matches!(region.item, Item::Mail { .. }))
    );

    let mut transcript = chat.transcript(Appearance::default(), &family.names);
    let compact = text(&mut transcript, 80);
    transcript.set_visibility(false, true);
    assert_eq!(shown(&mut transcript, 80, "Agent activity"), card);
    transcript.set_visibility(false, false);
    assert_eq!(text(&mut transcript, 80), compact);
    click(&mut transcript, 80, "Tester: Halfway.");
    assert_eq!(
        shown(&mut transcript, 80, "Agent activity"),
        card[..4]
            .iter()
            .cloned()
            .chain([" ⏺ Reviewer reported its result: Done.".to_owned()])
            .collect::<Vec<_>>()
    );
    click(&mut transcript, 80, "Halfway.");
    assert_eq!(text(&mut transcript, 80), compact);
}

/// Mail from outside Quip (gent-host) names its sender's label, marked
/// external, with whether it expects a reply: never the user and never a
/// note from Quip.
#[test]
fn external_mail_rows_and_cards_name_the_sender_outside_quip() {
    let family = Family::new();
    let mut chat = Chat::default();
    chat.user("Wait for Gent.");
    let message = MailId::new().0;
    let external = |chat: &mut Chat, expects_reply: bool, body: &str| {
        let id = MailId::new();
        let mut item = inbox(
            id,
            chat.session,
            MailKind::Update,
            body,
            Some(AgentMailOrigin::External),
        );
        item.item.mail.to = chat.session;
        if let Some(context) = item.context.as_mut() {
            context.external = Some(quip_types::ExternalMail {
                label: "gent:alice".into(),
                message_id: message,
                expects_reply,
            });
        }
        chat.push(NodePayload::AgentMail {
            items: vec![item],
            framing: None,
            envelope: None,
        });
        id
    };
    let asks = external(&mut chat, true, "Can you review PR 12?\nIt is small.");
    external(&mut chat, false, "Deployed.");
    let mut transcript = chat.transcript(Appearance::default(), &family.names);
    assert_eq!(
        shown(&mut transcript, 120, "⏺"),
        [
            " ⏺ gent:alice · external, expects a reply:",
            "   Can you review PR 12?",
            "   It is small.",
            " ⏺ gent:alice · external:",
            "   Deployed.",
        ]
    );
    let mut full = chat.transcript(Appearance::full(), &family.names);
    let cards = shown(&mut full, 160, "Agent activity");
    assert_eq!(
        cards[1],
        format!(
            " External update from gent:alice · {} · message {message} · expects a reply",
            short(asks)
        )
    );
    assert!(cards.iter().all(|row| !row.contains("You")), "{cards:#?}");
}

/// AR-07: rows depend on the journal and names alone, so a chat drawn
/// piece by piece reads the same as one drawn at once after a restart, and
/// so does every click; a reopened child and forty children over time
/// included.
#[test]
fn agent_rows_read_the_same_on_replay_and_piece_by_piece() {
    let family = Family::new();
    let mut chat = Chat::default();
    let mut names = family.names.clone();
    chat.user("Start them all.");
    let mut children = Vec::new();
    for batch in 0..8 {
        let spawns = (0..5)
            .map(|index| {
                let number = batch * 5 + index;
                spawn(
                    &format!("s{number}"),
                    &format!("Worker {number}"),
                    &format!("Task {number}"),
                )
            })
            .collect();
        chat.assistant(spawns);
        for index in 0..5 {
            let number = batch * 5 + index;
            let child = SessionId::new();
            names.insert(child, format!("Worker {number}"));
            children.push(child);
            chat.result(
                &format!("s{number}"),
                &agent_record(child, SPAWNER, "pending"),
                false,
            );
        }
        chat.assistant(vec![ContentBlock::text(format!("Batch {batch} started."))]);
        chat.mail(
            children[batch * 5],
            MailKind::Result,
            "Done.",
            Some(AgentMailOrigin::Agent),
        );
    }
    chat.assistant(vec![call(
        "f",
        "agent_follow_up",
        json!({ "agent_id": children[0], "objective": "Do it again." }),
    )])
    .result("f", &delivered(MailId::new()), false)
    .assistant(vec![spawn("bad", "Late", "Too late")])
    .result("bad", "The chat has too many agents.", true)
    .mail(
        family.reviewer,
        MailKind::Question,
        "Ready?",
        Some(AgentMailOrigin::Agent),
    );

    for appearance in [Appearance::default(), Appearance::full()] {
        for width in [20, 80, 120] {
            let mut fresh = chat.transcript(appearance.clone(), &names);
            let rows = fresh.rows(width).to_vec();
            let mut incremental = Transcript::new();
            incremental.set_visibility(!appearance.hide_thinking, false);
            incremental.set_collapse(appearance.collapse);
            for node in &chat.nodes {
                incremental.append(node);
                incremental.rows(width);
            }
            // Names arrive after the first paint of a page drawn without.
            incremental.set_agent_names(&names);
            assert_eq!(incremental.rows(width), rows, "{appearance:?} at {width}");
            assert_eq!(incremental.regions(), fresh.regions());
            let clicks = incremental.regions().len();
            for index in (0..clicks).chain([0]) {
                let start = incremental.regions()[index].rows.start;
                assert!(incremental.click(start, 1, width));
                let mut fresh = chat.transcript(appearance.clone(), &names);
                fresh.overrides.clone_from(&incremental.overrides);
                let rows = incremental.rows(width).to_vec();
                assert_eq!(
                    rows,
                    fresh.rows(width),
                    "{appearance:?} at {width} click {index}"
                );
                assert_eq!(incremental.regions(), fresh.regions());
            }
        }
    }
    let mut transcript = chat.transcript(Appearance::default(), &names);
    let rows = shown(&mut transcript, 120, "⏺ 5 agents started");
    assert_eq!(rows[1], "    ├ Worker 0  Task 0");
    assert!(
        rows.contains(&" ⏺ Reopened Worker 0: Do it again.".to_owned()),
        "{rows:#?}"
    );
}

/// AR-02, AR-07 and 3.10: a drawn agent row never changes. Fed node by
/// node while a run is live, the rows each draw leaves above the live calls
/// begin every later draw: a spawn that settles while a later spawn of its
/// message is pending waits among the live calls until the launch tree is
/// complete, and spawns of separate messages never share a tree.
#[test]
fn drawn_agent_rows_never_change_as_nodes_arrive() {
    let family = Family::new();
    let builder = SessionId::new();
    let mut names = family.names.clone();
    names.insert(builder, "Builder".into());
    let mut chat = Chat::default();
    chat.user("Review and test the store.")
        .assistant(vec![
            ContentBlock::text("Starting a reviewer and a tester."),
            spawn("s1", "Reviewer", REVIEW),
            spawn("s2", "Tester", TEST),
            call(
                "w1",
                "agent_wait",
                json!({ "kind": "child", "agent_id": family.tester }),
            ),
        ])
        .result(
            "s1",
            &agent_record(family.reviewer, SPAWNER, "pending"),
            false,
        )
        .result(
            "s2",
            &agent_record(family.tester, SPAWNER, "pending"),
            false,
        )
        .result("w1", r#"{"waiting":true,"dependency":{}}"#, false);
    chat.mail(
        family.tester,
        MailKind::Result,
        "All tests pass.",
        Some(AgentMailOrigin::Agent),
    );
    // Two spawns in separate messages, nothing visible between them.
    chat.assistant(vec![spawn("s3", "Builder", "Build the release")])
        .result("s3", &agent_record(builder, OTHER, "pending"), false)
        .assistant(vec![spawn("s4", "Tester", TEST)])
        .result(
            "s4",
            &agent_record(family.tester, SPAWNER, "pending"),
            false,
        )
        .assistant(vec![call(
            "m1",
            "agent_send",
            json!({ "recipient": family.reviewer, "kind": "question", "body": "Done yet?" }),
        )])
        .result("m1", &delivered(MailId::new()), false)
        .assistant(vec![ContentBlock::text("All started.")]);
    for appearance in [Appearance::default(), Appearance::full()] {
        for width in [40, 120] {
            let mut transcript = Transcript::new();
            transcript.set_visibility(!appearance.hide_thinking, false);
            transcript.set_collapse(appearance.collapse);
            transcript.set_agent_names(&names);
            transcript.set_live(true);
            let mut drawn: Vec<Vec<String>> = Vec::new();
            for (count, node) in chat.nodes.iter().enumerate() {
                transcript.append(node);
                let rows = text(&mut transcript, width);
                let at = transcript.live_row().unwrap_or(rows.len());
                for (step, earlier) in drawn.iter().enumerate() {
                    assert!(
                        rows.starts_with(earlier),
                        "{appearance:?} at {width}: node {count} changed what node {step} drew:\n{}\n---\n{}",
                        earlier.join("\n"),
                        rows.join("\n")
                    );
                }
                drawn.push(rows[..at].to_vec());
            }
            transcript.set_live(false);
            let rows = text(&mut transcript, width);
            assert_eq!(
                rows,
                text(&mut chat.transcript(appearance.clone(), &names), width)
            );
        }
    }
    let mut transcript = chat.transcript(Appearance::default(), &names);
    assert_eq!(
        shown(&mut transcript, 120, "⏺"),
        [
            " ⏺ 2 agents started (/agents to manage)".to_owned(),
            format!("    ├ Reviewer  {REVIEW}"),
            format!("    └ Tester    {TEST}"),
            " ⏺ Wait for Tester".to_owned(),
            " ⏺ Tester reported its result: All tests pass.".to_owned(),
            " ⏺ Builder(Build the release)".to_owned(),
            format!("   ⎿  Started in the background · {OTHER} · /agents to manage"),
            format!(" ⏺ Tester({TEST})"),
            "   ⎿  Started in the background · /agents to manage".to_owned(),
            " ⏺ Asked Reviewer: Done yet?".to_owned(),
            " All started.".to_owned(),
        ]
    );
}

#[test]
fn a_spawn_clock_survives_the_live_overlay_and_a_grouped_launch_tree() {
    let family = Family::new();
    let mut chat = Chat::default();
    chat.assistant(vec![
        spawn("s1", "Reviewer", REVIEW),
        spawn("s2", "Tester", TEST),
    ])
    .result(
        "s1",
        &agent_record(family.reviewer, SPAWNER, "pending"),
        false,
    );
    chat.nodes[1].step_ms = Some(1000);
    let mut transcript = chat.transcript(Appearance::default(), &family.names);
    transcript.set_live(true);
    transcript.refresh_finish_labels(1, 0, 160);
    transcript.rows(160);
    let at = transcript.live_row().unwrap();
    let live = transcript.live_rows(160, &Live { elapsed: &|_| None });
    let label = live
        .iter()
        .position(|line| line.to_string().contains("finished just now"))
        .unwrap();
    transcript.finish_viewport(at + label..at + label + 1);
    assert!(transcript.finish_labels_due(60_001));

    chat.result(
        "s2",
        &agent_record(family.tester, SPAWNER, "pending"),
        false,
    );
    chat.nodes[2].created_at = 20_001;
    chat.nodes[2].step_ms = Some(2000);
    transcript.append(&chat.nodes[2]);
    transcript.set_live(false);
    transcript.refresh_finish_labels(20_001, 0, 160);
    let tree = text(&mut transcript, 160);
    assert!(transcript.live_row().is_none());
    let joined = tree.concat();
    assert!(joined.contains("2 agents started"));
    assert_eq!(joined.matches("finished just now").count(), 2);
    transcript.finish_viewport(0..tree.len());
    assert!(transcript.finish_labels_due(60_001));

    transcript.refresh_finish_labels(60_001, 0, 160);
    let older = text(&mut transcript, 160);
    let joined = older.concat();
    assert!(joined.contains("1s, finished 1 minute ago"));
    assert!(joined.contains("2s, finished just now"));
    transcript.finish_viewport(0..older.len());
    assert!(!transcript.finish_labels_due(80_000));
    assert!(transcript.finish_labels_due(80_001));
}

/// While a later spawn of its message is pending, a settled spawn waits
/// among the live calls as its launch block, which a click opens into its
/// box; once every spawn has settled, the tree is drawn once.
#[test]
fn a_settled_spawn_waits_with_the_live_calls_for_its_tree() {
    let family = Family::new();
    let mut chat = Chat::default();
    chat.user("Review and test the store.")
        .assistant(vec![
            spawn("s1", "Reviewer", REVIEW),
            spawn("s2", "Tester", TEST),
        ])
        .result(
            "s1",
            &agent_record(family.reviewer, SPAWNER, "pending"),
            false,
        );
    let mut transcript = chat.transcript(Appearance::default(), &family.names);
    transcript.set_live(true);
    let rows = with_live(&mut transcript, 120);
    let start = rows.iter().position(|row| row.contains('⏺')).unwrap();
    assert_eq!(
        rows[start..],
        [
            format!(" ⏺ Reviewer({REVIEW})"),
            "   ⎿  Started in the background · /agents to manage".to_owned(),
            " Starting Tester… · 3s".to_owned(),
        ]
    );
    assert_eq!(transcript.live_calls(), ["s1", "s2"]);
    // Only the pending spawn has a time to keep.
    assert_eq!(
        transcript
            .live_call_rows()
            .iter()
            .map(|(id, _)| id.as_str())
            .collect::<Vec<_>>(),
        ["s2"]
    );
    // A click on the waiting block opens its box, and another closes it.
    let row = transcript.live_row().unwrap() + 1;
    assert!(transcript.click(row, 3, 120));
    let rows = with_live(&mut transcript, 120);
    assert!(
        rows.contains(&" agent_spawn Reviewer".to_owned()),
        "{rows:#?}"
    );
    assert!(
        rows.contains(&" Starting Tester… · 3s".to_owned()),
        "{rows:#?}"
    );
    // Under Ctrl+O both are boxes.
    transcript.set_visibility(false, true);
    let rows = with_live(&mut transcript, 120);
    assert!(
        rows.contains(&" agent_spawn Reviewer".to_owned()),
        "{rows:#?}"
    );
    assert!(!rows.iter().any(|row| row.contains('⠋')), "{rows:#?}");
    // With the run over, a pending spawn is no reason to wait.
    transcript.set_visibility(false, false);
    transcript.set_live(false);
    let rows = text(&mut transcript, 120);
    assert!(transcript.live_calls().is_empty());
    assert!(
        rows.contains(&format!(" ⏺ Reviewer({REVIEW})")),
        "{rows:#?}"
    );
}

/// New names draw the rows that show them again; the same names draw
/// nothing again.
#[test]
fn rows_are_drawn_again_only_when_names_change() {
    let family = Family::new();
    let mut chat = Chat::default();
    chat.user("Tell the tester.")
        .assistant(vec![call(
            "m1",
            "agent_send",
            json!({ "recipient": family.tester, "kind": "update", "body": "Go." }),
        )])
        .result("m1", &delivered(MailId::new()), false);
    let mut transcript = chat.transcript(Appearance::default(), &AgentNames::new());
    assert_eq!(
        shown(&mut transcript, 80, "⏺"),
        [format!(
            " ⏺ Sent agent {} an update: Go.",
            short(family.tester)
        )]
    );
    let before = transcript.cache.drawn;
    transcript.set_agent_names(&AgentNames::new());
    transcript.rows(80);
    assert_eq!(transcript.cache.drawn, before);
    transcript.set_agent_names(&family.names);
    assert_eq!(
        shown(&mut transcript, 80, "⏺"),
        [" ⏺ Sent Tester an update: Go."]
    );
    // A name is terminal-safe and bounded.
    let mut names = AgentNames::new();
    names.insert(family.tester, format!("Te\x1b[31mster{}", "x".repeat(100)));
    transcript.set_agent_names(&names);
    let rows = text(&mut transcript, 200);
    assert!(rows.iter().all(|row| !row.contains('\x1b')), "{rows:#?}");
}

/// 3.14: names that change draw again only the pieces that show one of
/// the agents whose name changed, not the window, which a spawn's result
/// changes every time.
#[test]
fn a_changed_name_draws_again_only_the_pieces_that_show_it() {
    let family = Family::new();
    let mut chat = Chat::default();
    for index in 0..60 {
        chat.user(&format!("Question {index}"))
            .assistant(vec![ContentBlock::text(format!("Answer **{index}**"))]);
    }
    chat.assistant(vec![
        call(
            "m1",
            "agent_send",
            json!({ "recipient": family.tester, "kind": "update", "body": "Go." }),
        ),
        call("l1", "agent_list", json!({})),
    ])
    .result("m1", &delivered(MailId::new()), false)
    .result(
        "l1",
        &json!([{ "id": family.tester, "state": "running", "objective": TEST }]).to_string(),
        false,
    );
    chat.mail(
        family.reviewer,
        MailKind::Update,
        "Halfway.",
        Some(AgentMailOrigin::Agent),
    );
    let mut names: AgentNames = [(family.reviewer, "Reviewer".to_owned())].into();
    let mut transcript = chat.transcript(Appearance::default(), &names);
    // Ctrl+O opens the list's box, which names the children it lists.
    transcript.set_visibility(false, true);
    transcript.rows(120);
    let first = transcript.cache.drawn;
    assert!(first > 120, "{first}");
    let start = chat.nodes.len();
    chat.assistant(vec![spawn("s1", "Tester", TEST)]).result(
        "s1",
        &agent_record(family.tester, SPAWNER, "pending"),
        false,
    );
    for node in &chat.nodes[start..] {
        transcript.append(node);
    }
    transcript.rows(120);
    let appended = transcript.cache.drawn;
    // The spawn's result names the child: the send's row and the list's
    // box show it, and nothing else is drawn again.
    names.insert(family.tester, "Tester".into());
    transcript.set_agent_names(&names);
    let rows = text(&mut transcript, 120);
    assert_eq!(transcript.cache.drawn - appended, 2);
    assert!(
        rows.contains(&" Tester · running · Run the store tests and report failures".to_owned())
    );
    // The name leaves the map with its spawn: the same two again.
    names.remove(&family.tester);
    transcript.set_agent_names(&names);
    transcript.rows(120);
    assert_eq!(transcript.cache.drawn - appended, 4);
    // The mail's sender gets a new name: its piece alone.
    names.insert(family.reviewer, "Critic".into());
    transcript.set_agent_names(&names);
    let rows = text(&mut transcript, 120);
    assert_eq!(transcript.cache.drawn - appended, 5);
    assert!(
        rows.iter()
            .any(|row| row.contains("Agent update from Critic")),
        "{rows:#?}"
    );
    // The same names draw nothing again.
    transcript.set_agent_names(&names);
    transcript.rows(120);
    assert_eq!(transcript.cache.drawn - appended, 5);
}

#[test]
fn an_automatically_named_agent_keeps_its_name_from_launch_through_wait_and_replay() {
    let child = SessionId::new();
    let mut chat = Chat::default();
    chat.user("Go.")
        .assistant(vec![call("s", "agent_spawn", json!({ "objective": TEST }))])
        .result("s", &agent_record(child, SPAWNER, "pending"), false)
        .assistant(vec![call(
            "w",
            "agent_wait",
            json!({ "kind": "child", "agent_id": child }),
        )]);
    let (mut names, referred, waited_for) = names_in(&chat.nodes);
    assert_eq!(referred, [child]);
    assert_eq!(waited_for, Some(child));
    let mut transcript = chat.transcript(Appearance::default(), &names);
    transcript.set_live(true);
    let fallback = with_live(&mut transcript, 120);
    assert!(fallback.contains(&format!(" Waiting for agent {} · 3s", short(child))));
    names.insert(child, "  ".into());
    transcript.set_agent_names(&names);
    assert_eq!(with_live(&mut transcript, 120), fallback);
    names.insert(child, "Boltzmann".into());
    transcript.set_agent_names(&names);
    let live = with_live(&mut transcript, 120);
    assert!(live.contains(&format!(" ⏺ Boltzmann({TEST})")));
    assert!(live.contains(&" Waiting for Boltzmann · 3s".to_owned()));

    chat.result("w", r#"{"waiting":true}"#, false);
    transcript.append(chat.nodes.last().unwrap());
    transcript.set_live(false);
    let mut replay = chat.transcript(Appearance::default(), &names);
    let settled = text(&mut transcript, 120);
    assert!(settled.contains(&" ⏺ Wait for Boltzmann".to_owned()));
    assert_eq!(text(&mut replay, 120), settled);
    replay.set_visibility(false, true);
    let expanded = text(&mut replay, 120);
    assert!(expanded.contains(&" agent_spawn Boltzmann".to_owned()));
    assert!(expanded.contains(&" agent_wait Boltzmann".to_owned()));
}

#[test]
fn a_launch_tree_distinguishes_explicit_and_assigned_names() {
    let first = SessionId::new();
    let second = SessionId::new();
    let mut chat = Chat::default();
    chat.user("Go.")
        .assistant(vec![
            spawn("s1", "Agent", REVIEW),
            call("s2", "agent_spawn", json!({ "objective": TEST })),
        ])
        .result("s1", &agent_record(first, SPAWNER, "pending"), false)
        .result("s2", &agent_record(second, SPAWNER, "pending"), false);
    let (mut names, referred, waited_for) = names_in(&chat.nodes);
    assert_eq!(referred, [second]);
    assert_eq!(waited_for, None);
    assert_eq!(names.get(&first).map(String::as_str), Some("Agent"));
    let mut transcript = chat.transcript(Appearance::default(), &names);
    transcript.rows(120);
    names.insert(second, "Wittgenstein".into());
    transcript.set_agent_names(&names);
    let rows = text(&mut transcript, 120);
    assert!(rows.iter().any(|row| row.contains("├ Agent ")));
    assert!(rows.contains(&format!("    └ Wittgenstein  {TEST}")));
}

/// The names the nodes give and the agents the client must ask about.
#[test]
fn names_in_reads_spawn_names_and_lists_the_agents_referred_to() {
    let family = Family::new();
    let listed = SessionId::new();
    let sender = SessionId::new();
    let mut chat = Chat::default();
    chat.user("Go.")
        .assistant(vec![
            spawn("s1", "Reviewer", REVIEW),
            call("s2", "agent_spawn", json!({ "objective": TEST })),
            call(
                "m1",
                "agent_send",
                json!({ "recipient": family.tester, "kind": "update", "body": "Hi" }),
            ),
            call("w1", "agent_wait", json!({ "kind": "child", "agent_id": family.reviewer })),
            call("l1", "agent_list", json!({})),
        ])
        .result("s1", &agent_record(family.reviewer, SPAWNER, "pending"), false)
        .result("s2", &agent_record(family.main, SPAWNER, "pending"), false)
        .result("m1", &delivered(MailId::new()), false)
        .result(
            "l1",
            &json!([{ "id": listed, "state": "running", "objective": "x", "workspace": { "kind": "shared" } }])
                .to_string(),
            false,
        );
    chat.mail(
        sender,
        MailKind::Update,
        "Hello.",
        Some(AgentMailOrigin::Agent),
    );
    let (known, referred, waited_for) = names_in(&chat.nodes);
    assert_eq!(
        known.get(&family.reviewer).map(String::as_str),
        Some("Reviewer")
    );
    assert!(!known.contains_key(&family.main));
    assert_eq!(referred, [family.tester, family.main, listed, sender]);
    assert_eq!(waited_for, None, "the spawn already named the child");
}

#[test]
fn a_full_window_keeps_the_last_child_wait_among_its_references() {
    let mut chat = Chat::default();
    let mut expected: Vec<_> = (0..256).map(|_| SessionId::new()).collect();
    for &sender in &expected {
        chat.mail(sender, MailKind::Update, "Hello.", None);
    }
    let child = SessionId::new();
    chat.assistant(vec![
        call(
            "earlier",
            "agent_wait",
            json!({"kind": "child", "agent_id": SessionId::new()}),
        ),
        call(
            "last",
            "agent_wait",
            json!({"kind": "child", "agent_id": child}),
        ),
        call(
            "bad",
            "agent_wait",
            json!({"kind": "child", "agent_id": "?"}),
        ),
        call(
            "timer",
            "agent_wait",
            json!({"kind": "timer", "timeout_seconds": 1}),
        ),
    ]);
    let (_, referred, waited_for) = names_in(&chat.nodes);
    expected[255] = child;
    assert_eq!(referred, expected);
    assert_eq!(waited_for, Some(child));
}
