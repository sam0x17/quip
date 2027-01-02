//! Agent tool rows and mail rows (design 3.10) on whole screens: the launch
//! tree, unchanged when the children finish (AR-02); one row per agent tool
//! and its readable box (AR-03); mail of each of main's kinds as rows and as
//! custom cards (AR-04); the route badge (AR-06); the same rows after a
//! restart (AR-07); and plan rows with the `other` switch either way
//! (AR-08). The chats are built here, with fixed IDs, since IDs show as
//! short IDs in cards and in the names of agents the client cannot name.

use super::{super::*, Goldens};
use crate::{app::render::Clock, palette::TestPalette, transcript::AgentNames};
use crossterm::event::KeyEvent;
use quip_types::{
    AgentInboxItem, AgentMail, AgentMailContext, AgentMailOrigin, Appearance, MailId, MailItem,
    MailKind,
};
use serde_json::{Value, json};

const PROJECT: &str = "/work/fixture/project";
const MODEL: &str = "local-qwen4";
const OTHER: &str = "gpt-oss-120b";
const REVIEW: &str = "Review the migration in crates/quip-store for data-loss risks";
const TEST: &str = "Run the store tests and report failures";
const SIZES: [(u16, u16); 2] = [(120, 40), (80, 24)];
const NARROW: [(u16, u16); 2] = [(40, 20), (20, 12)];
/// Long ago, for a failure older than a day.
const LONG_AGO: u64 = 1_796_000_000_000;
const NOW: u64 = 1_796_890_000_000;

/// The `n`th fixed ID of a kind. `n` is scattered over the ID's last 48
/// bits, one to one, so short IDs look like real ones and differ.
fn fixed<T: std::str::FromStr>(kind: u16, n: u64) -> T
where
    T::Err: std::fmt::Debug,
{
    let n = n.wrapping_mul(0x9e37_79b9_7f4a_7c15) & 0xffff_ffff_ffff;
    format!("01a25f01-{kind:04x}-7000-8000-{n:012x}")
        .parse()
        .expect("a fixed ID")
}

/// A chat built node by node, its assistant messages written by `MODEL`.
struct Chat {
    session: Session,
    nodes: Vec<ConversationNode>,
    mails: u64,
}

impl Chat {
    fn new(id: SessionId, parent: Option<SessionId>, name: &str) -> Self {
        Self {
            session: Session {
                id,
                root_id: parent.unwrap_or(id),
                parent_id: parent,
                copied_from: None,
                cwd: PROJECT.into(),
                name: name.into(),
                environment: None,
                active_branch: fixed(2, id.0.as_u128() as u64),
                metadata_revision: 1,
                created_at: NOW,
                updated_at: NOW,
                archived: false,
                binding: None,
            },
            nodes: Vec::new(),
            mails: 0,
        }
    }

    /// The `n`th fixed ID of `kind` that belongs to this chat.
    fn own<T: std::str::FromStr>(&self, kind: u16, n: u64) -> T
    where
        T::Err: std::fmt::Debug,
    {
        fixed(
            kind,
            (self.session.id.0.as_u128() as u64 & 0xffff) << 24 | n,
        )
    }

    fn push_at(&mut self, created_at: u64, payload: NodePayload) -> &mut Self {
        let id = self.own(3, self.nodes.len() as u64);
        self.nodes.push(ConversationNode {
            step_ms: None,
            id,
            session_id: self.session.id,
            branch_id: self.session.active_branch,
            parent: self.nodes.last().map(|node| node.id),
            payload,
            created_at,
        });
        self
    }

    fn push(&mut self, payload: NodePayload) -> &mut Self {
        self.push_at(NOW, payload)
    }

    fn user(&mut self, text: &str) -> &mut Self {
        self.push(NodePayload::Message(Message::text(Role::User, text)))
    }

    fn assistant(&mut self, content: Vec<ContentBlock>) -> &mut Self {
        let mut message = Message::text(Role::Assistant, "");
        message.content = content;
        message.model = Some(MODEL.into());
        self.push(NodePayload::Message(message))
    }

    fn result_at(
        &mut self,
        created_at: u64,
        call_id: &str,
        output: &str,
        failed: bool,
    ) -> &mut Self {
        let mut message = Message::text(Role::Tool, output);
        if failed {
            message
                .content
                .insert(0, ContentBlock::text("Tool reported an error:\n"));
        }
        message.tool_call_id = Some(call_id.into());
        self.push_at(created_at, NodePayload::Message(message))
    }

    fn result(&mut self, call_id: &str, output: &str) -> &mut Self {
        self.result_at(NOW, call_id, output, false)
    }

    fn mail(
        &mut self,
        from: SessionId,
        kind: MailKind,
        body: &str,
        origin: Option<AgentMailOrigin>,
    ) -> &mut Self {
        self.mails += 1;
        let id: MailId = self.own(4, self.mails);
        let item = AgentInboxItem::new(
            MailItem {
                sequence: self.mails,
                mail: AgentMail {
                    id,
                    from,
                    to: self.session.id,
                    reply_to: None,
                    kind,
                    body: body.into(),
                    attachments: Vec::new(),
                },
            },
            origin.map(|origin| AgentMailContext::new(id, id, origin)),
        );
        self.push(NodePayload::AgentMail {
            items: vec![item],
            framing: None,
            envelope: None,
        })
    }

    /// An app attached to the chat, with `names` from the worker and the
    /// dark test palette.
    fn attached(&self, appearance: Appearance, names: &AgentNames) -> App {
        let mut app = App {
            fullscreen: true,
            launch_cwd: PROJECT.into(),
            profile: Some(DisplayProfile {
                model: MODEL.into(),
                thinking: "high".into(),
                context_tokens: 1_048_576,
                automatic_compaction: true,
                context_policy: None,
            }),
            clock: Clock::Fixed {
                since_start: Duration::ZERO,
                now_ms: NOW + 1_000,
            },
            ..App::default()
        };
        app.apply_appearance(appearance);
        app.update(Update::Attached {
            ephemeral: false,
            session: Box::new(self.session.clone()),
            branch: Branch {
                id: self.session.active_branch,
                session_id: self.session.id,
                head: self.nodes.last().map(|node| node.id),
                context_revision: self.nodes.len() as u64,
            },
            nodes: self.nodes.clone(),
            run: None,
            summaries: Vec::new(),
            names: names.clone(),
        });
        app.git_branch = Some("main".into());
        app
    }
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
        json!({ "name": name, "objective": objective, "workspace": "worktree",
            "permissions": { "files": "read_write", "shell": true, "browser": false, "spawn": false } }),
    )
}

/// The daemon's record of a spawned agent, as `agent_spawn` returns it.
fn spawned(child: SessionId, parent: SessionId, model: &str) -> String {
    json!({
        "command_id": fixed::<SessionId>(5, child.0.as_u128() as u64),
        "first_event": 4,
        "last_event": 5,
        "result": { "kind": "agent", "data": {
            "id": child,
            "parent_id": parent,
            "root_id": parent,
            "branch_id": fixed::<SessionId>(2, child.0.as_u128() as u64),
            "parent_goal": null,
            "depth": 1,
            "objective": REVIEW,
            "model": model,
            "permissions": { "files": "read_write", "shell": true, "browser": false, "spawn": false },
            "workspace": {
                "kind": "worktree",
                "directory": "/work/fixture/worktrees/agent",
                "branch": "agent/review",
                "base_commit": "0123456789abcdef0123456789abcdef01234567"
            },
            "state": "pending",
            "reason": null,
            "result": null,
            "revision": 1,
            "created_at": NOW,
            "updated_at": NOW
        }}
    })
    .to_string()
}

fn delivered(n: u64) -> String {
    let id: MailId = fixed(6, n);
    json!([{ "id": id, "correlation_id": id, "origin": "agent" }, n]).to_string()
}

/// The root chat `main`, its children, and the names the worker sends.
struct Family {
    main: SessionId,
    reviewer: SessionId,
    tester: SessionId,
    names: AgentNames,
}

fn family() -> Family {
    let (main, reviewer, tester) = (fixed(1, 1), fixed(1, 2), fixed(1, 3));
    let names = [
        (main, "main".to_owned()),
        (reviewer, "Reviewer".to_owned()),
        (tester, "Tester".to_owned()),
    ]
    .into_iter()
    .collect();
    Family {
        main,
        reviewer,
        tester,
        names,
    }
}

fn transcript_text(app: &mut App, width: u16) -> Vec<String> {
    app.transcript
        .rows(width)
        .iter()
        .map(|row| row.to_string().trim_end().to_owned())
        .collect()
}

/// The transcript rows from the first that contains `from`.
fn rows_from(app: &mut App, width: u16, from: &str) -> Vec<String> {
    let rows = transcript_text(app, width);
    let start = rows
        .iter()
        .position(|row| row.contains(from))
        .unwrap_or_else(|| panic!("no row shows {from:?}:\n{}", rows.join("\n")));
    rows[start..].to_vec()
}

fn control(app: &mut App, character: char) {
    let (actions, _received) = mpsc::channel(16);
    app.key(
        KeyEvent::new(KeyCode::Char(character), KeyModifiers::CONTROL),
        &actions,
    );
}

/// AR-02: two spawns in one message are one launch tree with names and
/// objectives, cut at narrow widths, and the tree reads the same once the
/// children have reported their results.
#[test]
fn launch_tree_screens_match_their_goldens() {
    let _palette = TestPalette::Dark.install();
    let mut goldens = Goldens::new();
    let family = family();
    let mut chat = Chat::new(family.main, None, "");
    chat.user("Review and test the store migration.")
        .assistant(vec![
            ContentBlock::text("Starting a reviewer and a tester."),
            spawn("s1", "Reviewer", REVIEW),
            spawn("s2", "Tester", TEST),
        ])
        .result("s1", &spawned(family.reviewer, family.main, MODEL))
        .result("s2", &spawned(family.tester, family.main, MODEL));
    let mut trees = Vec::new();
    for (width, height) in SIZES.into_iter().chain(NARROW) {
        let mut app = chat.attached(Appearance::default(), &family.names);
        goldens.check("agents-tree-01-started", &mut app, width, height);
        trees.push(rows_from(&mut app, width, "agents started")[..3].to_vec());
    }
    chat.mail(
        family.reviewer,
        MailKind::Result,
        "No data-loss risks: every drop has a backfill.",
        Some(AgentMailOrigin::Agent),
    )
    .mail(
        family.tester,
        MailKind::Result,
        "All 212 store tests pass.",
        Some(AgentMailOrigin::Agent),
    )
    .assistant(vec![ContentBlock::text(
        "Both agents finished; the migration is safe.",
    )]);
    for ((width, height), tree) in SIZES.into_iter().chain(NARROW).zip(trees) {
        let mut app = chat.attached(Appearance::default(), &family.names);
        goldens.check("agents-tree-02-finished", &mut app, width, height);
        assert_eq!(rows_from(&mut app, width, "agents started")[..3], tree);
    }
    goldens.finish("agents-tree-");
}

/// The chat of AR-03: each kind of `agent_send` main can make, a wait for
/// a child and for an answer, a pause and two follow-ups.
fn tools(family: &Family) -> Chat {
    let question: MailId = fixed(6, 2);
    let mut chat = Chat::new(family.main, None, "");
    let send = |call_id: &str, to: SessionId, kind: &str, body: &str| {
        call(
            call_id,
            "agent_send",
            json!({ "recipient": to, "kind": kind, "body": body }),
        )
    };
    chat.user("Coordinate the reviewer and the tester.")
        .assistant(vec![
            ContentBlock::text("Coordinating them."),
            send(
                "m1",
                family.tester,
                "update",
                "The schema changed in crates/quip-store.\nRebase before testing.",
            ),
            send("m2", family.reviewer, "question", "Is dropping the old column reversible?"),
            call(
                "m3",
                "agent_send",
                json!({ "recipient": family.tester, "kind": "answer", "body": "Yes, keep the fixtures.",
                    "reply_to": question }),
            ),
            send("m4", family.tester, "redirect", "Stop and test the migrations only."),
            call("w1", "agent_wait", json!({ "kind": "child", "agent_id": family.tester })),
            call("w2", "agent_wait", json!({ "kind": "answer", "correlation_id": question })),
            call("i1", "agent_interrupt", json!({ "agent_id": family.reviewer })),
            call(
                "f1",
                "agent_follow_up",
                json!({ "agent_id": family.reviewer, "objective": "Now review the rollback script." }),
            ),
            call("f2", "agent_follow_up", json!({ "agent_id": family.tester, "objective": " " })),
        ]);
    for (n, call_id) in ["m1", "m2", "m3", "m4", "f1", "f2"].into_iter().enumerate() {
        chat.result(call_id, &delivered(n as u64 + 10));
    }
    chat.result("w1", r#"{"waiting":true,"dependency":{"kind":"child"}}"#)
        .result("w2", r#"{"waiting":false,"dependency":{"kind":"answer"}}"#);
    let mut paused = spawned(family.reviewer, family.main, MODEL);
    paused = paused.replace(r#""state":"pending""#, r#""state":"paused""#);
    chat.result("i1", &paused);
    chat
}

/// AR-03: one row per agent tool, with names and no IDs; Ctrl+O opens each
/// into a readable box with the body and its delivery text; Ctrl+O again
/// returns the rows.
#[test]
fn agent_tool_screens_match_their_goldens() {
    let _palette = TestPalette::Dark.install();
    let mut goldens = Goldens::new();
    let family = family();
    let chat = tools(&family);
    for (width, height) in SIZES {
        let mut app = chat.attached(Appearance::default(), &family.names);
        let rows = transcript_text(&mut app, width);
        goldens.check("agents-tools-01-rows", &mut app, width, height);
        for id in [family.main, family.reviewer, family.tester] {
            assert!(rows.iter().all(|row| !row.contains(&id.to_string())));
        }
        control(&mut app, 'o');
        goldens.check("agents-tools-02-expanded", &mut app, width, height);
        let expanded = transcript_text(&mut app, width);
        assert!(
            expanded.iter().all(|row| !row.contains('{')),
            "{expanded:#?}"
        );
        control(&mut app, 'o');
        assert_eq!(transcript_text(&mut app, width)[..rows.len()], rows);
    }
    let mut app = chat.attached(Appearance::default(), &family.names);
    control(&mut app, 'o');
    goldens.check("agents-tools-03-expanded-tall", &mut app, 120, 100);
    goldens.finish("agents-tools-");
}

/// AR-06: a spawn on another model shows that model after line 2's first
/// words, or after its objective on a launch tree's branch; a spawn on the
/// spawner's own model shows none.
#[test]
fn route_badge_screens_match_their_goldens() {
    let _palette = TestPalette::Dark.install();
    let mut goldens = Goldens::new();
    let family = family();
    let mut chat = Chat::new(family.main, None, "");
    chat.user("Review it on the larger model, then test it on yours.")
        .assistant(vec![call(
            "s1",
            "agent_spawn",
            json!({ "name": "Reviewer", "objective": REVIEW, "model": OTHER }),
        )])
        .result("s1", &spawned(family.reviewer, family.main, OTHER))
        .assistant(vec![ContentBlock::text("And a tester on my own model.")])
        .assistant(vec![spawn("s2", "Tester", TEST)])
        .result("s2", &spawned(family.tester, family.main, MODEL));
    for (width, height) in SIZES.into_iter().chain(NARROW) {
        let mut app = chat.attached(Appearance::default(), &family.names);
        goldens.check("agents-badge-01", &mut app, width, height);
    }
    let mut app = chat.attached(Appearance::default(), &family.names);
    let rows = transcript_text(&mut app, 120);
    assert_eq!(
        rows.iter().filter(|row| row.contains(OTHER)).count(),
        1,
        "{rows:#?}"
    );
    // In a launch tree the badge follows the objective on its branch.
    let mut chat = Chat::new(family.main, None, "");
    chat.user("Review it on the larger model and test it on yours.")
        .assistant(vec![
            call(
                "s1",
                "agent_spawn",
                json!({ "name": "Reviewer", "objective": REVIEW, "model": OTHER }),
            ),
            spawn("s2", "Tester", TEST),
        ])
        .result("s1", &spawned(family.reviewer, family.main, OTHER))
        .result("s2", &spawned(family.tester, family.main, MODEL));
    for (width, height) in SIZES.into_iter().chain(NARROW) {
        let mut app = chat.attached(Appearance::default(), &family.names);
        goldens.check("agents-badge-02-tree", &mut app, width, height);
    }
    let mut app = chat.attached(Appearance::default(), &family.names);
    let rows = rows_from(&mut app, 120, "agents started");
    assert_eq!(rows[1], format!("    ├ Reviewer  {REVIEW} · {OTHER}"));
    assert_eq!(rows[2], format!("    └ Tester    {TEST}"));
    goldens.finish("agents-badge-");
}

/// Ctrl+O toggles the tool boxes. A longer entry keeps its disclosure
/// marker and the short update stays open on both sides of the toggle.
#[test]
fn hidden_thinking_screens_match_their_goldens() {
    let _palette = TestPalette::Dark.install();
    let mut goldens = Goldens::new();
    let family = family();
    let thinking = |text: &str| ContentBlock::Thinking {
        text: text.into(),
        seal: None,
    };
    let mut chat = Chat::new(family.main, None, "");
    chat.user("Wait for the tester, then check the tree.")
        .assistant(vec![
            thinking("The tester needs time.\nWait for the reply.\nThen check the tree."),
            call(
                "w1",
                "agent_wait",
                json!({ "kind": "child", "agent_id": family.tester }),
            ),
        ])
        .result("w1", r#"{"waiting":false,"dependency":{"kind":"child"}}"#)
        .assistant(vec![
            thinking("Now check the tree is clean."),
            call("b1", "bash", json!({ "command": "git status --short" })),
        ])
        .result("b1", "")
        .assistant(vec![ContentBlock::text(
            "The tester finished and the tree is clean.",
        )]);
    let mut appearance = Appearance::full();
    appearance.hide_thinking = true;
    for (width, height) in SIZES {
        let mut app = chat.attached(appearance.clone(), &family.names);
        goldens.check("agents-thinking-01-hidden", &mut app, width, height);
        let rows = transcript_text(&mut app, width);
        let labels = |rows: &[String]| {
            rows.iter()
                .filter(|row| row.as_str() == " [+] Thinking...")
                .count()
        };
        assert_eq!(labels(&rows), 1, "{rows:#?}");
        assert!(
            rows.iter()
                .any(|row| row.contains("Now check the tree is clean."))
        );
        control(&mut app, 'o');
        let rows = transcript_text(&mut app, width);
        assert_eq!(labels(&rows), 1);
        assert!(
            rows.iter()
                .any(|row| row.contains("Now check the tree is clean."))
        );
    }
    goldens.finish("agents-thinking-");
}

/// AR-04 for main's kinds, in the root chat and in a child: updates,
/// results and answers are one row; a question shows ten lines of its body
/// and the upstream hint; a redirect into the child and the user's own message to
/// it show their whole body. With `mail` off, as in the full preset, every
/// message is the upstream `Agent activity` card with its origin, kind, sender and
/// short ID.
#[test]
fn mail_screens_match_their_goldens() {
    let _palette = TestPalette::Dark.install();
    let mut goldens = Goldens::new();
    let family = family();
    let stranger: SessionId = fixed(1, 9);
    let question: Vec<String> = (1..=12)
        .map(|line| format!("{line}. Is step {line} of the migration reversible?"))
        .collect();
    let agent = Some(AgentMailOrigin::Agent);
    let mut root = Chat::new(family.main, None, "");
    root.user("Wait for the agents.")
        .mail(
            family.tester,
            MailKind::Update,
            "Halfway: 106 of 212 tests run.\nNo failures yet.",
            agent,
        )
        .mail(
            family.reviewer,
            MailKind::Question,
            &question.join("\n"),
            agent,
        )
        .mail(
            family.tester,
            MailKind::Answer,
            "Yes: the fixtures cover the backfill.",
            agent,
        )
        .mail(
            family.tester,
            MailKind::Result,
            "All 212 store tests pass.",
            agent,
        )
        .mail(
            stranger,
            MailKind::Update,
            "Mail from before agent-comms.",
            None,
        );
    for (width, height) in SIZES {
        let mut app = root.attached(Appearance::default(), &family.names);
        goldens.check("agents-mail-01-rows", &mut app, width, height);
        let mut app = root.attached(Appearance::full(), &family.names);
        goldens.check("agents-mail-02-cards", &mut app, width, height);
    }
    let mut app = root.attached(Appearance::full(), &family.names);
    goldens.check("agents-mail-02-cards-tall", &mut app, 120, 80);
    let mut app = root.attached(Appearance::default(), &family.names);
    control(&mut app, 'o');
    goldens.check("agents-mail-03-ctrl-o", &mut app, 120, 80);

    let mut child = Chat::new(family.tester, Some(family.main), "Tester");
    child
        .user(TEST)
        .mail(
            family.main,
            MailKind::Redirect,
            "Stop the full run.\nTest only crates/quip-store/src/migrations.rs.",
            agent,
        )
        .mail(
            family.main,
            MailKind::Update,
            "Also check the rollback script.\nThanks.",
            Some(AgentMailOrigin::User),
        )
        .assistant(vec![call(
            "r1",
            "agent_send",
            json!({ "recipient": family.main, "kind": "result", "body": "All 212 store tests pass." }),
        )])
        .result("r1", &delivered(30));
    let names: AgentNames = [(family.main, "main".to_owned())].into_iter().collect();
    for (width, height) in SIZES {
        let mut app = child.attached(Appearance::default(), &names);
        goldens.check("agents-mail-04-child", &mut app, width, height);
    }
    goldens.finish("agents-mail-");
}

/// The chat of AR-07: forty children started over eight turns, one
/// reopened after it finished, and a spawn refused long ago.
fn replay() -> (Chat, AgentNames) {
    let family = family();
    let mut names = family.names.clone();
    let mut chat = Chat::new(family.main, None, "");
    chat.user("Start a refused agent.")
        .assistant(vec![spawn("bad", "Late", "Too late")])
        .result_at(LONG_AGO, "bad", "The chat has too many agents.", true)
        .user("Start forty workers, five at a time.");
    let mut first = None;
    for batch in 0..8u64 {
        let spawns = (0..5)
            .map(|index| {
                let number = batch * 5 + index;
                spawn(
                    &format!("s{number}"),
                    &format!("Worker {number}"),
                    &format!("Survey part {number}"),
                )
            })
            .collect();
        chat.assistant(spawns);
        for index in 0..5 {
            let number = batch * 5 + index;
            let child: SessionId = fixed(1, 100 + number);
            first.get_or_insert(child);
            names.insert(child, format!("Worker {number}"));
            chat.result(&format!("s{number}"), &spawned(child, family.main, MODEL));
        }
        let finished: SessionId = fixed(1, 100 + batch * 5);
        chat.mail(
            finished,
            MailKind::Result,
            &format!("Part {} surveyed.", batch * 5),
            Some(AgentMailOrigin::Agent),
        );
    }
    let first = first.expect("a worker");
    chat.assistant(vec![call(
        "again",
        "agent_follow_up",
        json!({ "agent_id": first, "objective": "Survey part 0 again with the new data." }),
    )])
    .result("again", &delivered(40))
    .mail(
        first,
        MailKind::Result,
        "Part 0 surveyed again.",
        Some(AgentMailOrigin::Agent),
    );
    (chat, names)
}

/// AR-07: every agent row is drawn from the journal and the names alone,
/// so the history as it arrived, one node at a time, draws the rows a
/// restarted TUI draws at once. That no drawn row changes on the way is
/// tested node by node in the transcript's tests.
#[test]
fn replay_screens_match_their_goldens() {
    let _palette = TestPalette::Dark.install();
    let mut goldens = Goldens::new();
    let (chat, names) = replay();
    let mut app = chat.attached(Appearance::default(), &names);
    goldens.check("agents-replay-01-tall", &mut app, 120, 120);
    for (width, height) in [(80, 24), (120, 40)] {
        goldens.check("agents-replay-01", &mut app, width, height);
        let before = transcript_text(&mut app, width);
        // The history as it arrived, one node at a time.
        let mut live = Chat::new(chat.session.id, None, "").attached(Appearance::default(), &names);
        for count in 1..=chat.nodes.len() {
            live.update(Update::History {
                branch: Branch {
                    id: chat.session.active_branch,
                    session_id: chat.session.id,
                    head: chat.nodes.get(count - 1).map(|node| node.id),
                    context_revision: count as u64,
                },
                nodes: chat.nodes[..count].to_vec(),
                older: false,
                summaries: Vec::new(),
                names: names.clone(),
            });
            transcript_text(&mut live, width);
        }
        assert_eq!(transcript_text(&mut live, width), before);
        assert!(
            before.contains(&" ⏺ Reopened Worker 0: Survey part 0 again with the new data.".into())
        );
    }
    goldens.finish("agents-replay-");
}

fn plan(call_id: &str, children: Value) -> ContentBlock {
    call(
        call_id,
        "propose_plan",
        json!({
            "summary": "Split the store migration into three reversible steps.",
            "steps": ["Add the new column", "Backfill it in batches", "Drop the old column"],
            "children": children,
        }),
    )
}

/// AR-08: a plan is one always-visible row per outcome, the same with the
/// `other` switch on and off; Ctrl+O shows the steps and the grant.
#[test]
fn plan_screens_match_their_goldens() {
    let _palette = TestPalette::Dark.install();
    let mut goldens = Goldens::new();
    let family = family();
    let children = json!([
        { "model": OTHER, "effort": "high", "context": "128k", "count": 2, "purpose": "Review each step" },
        { "model": MODEL, "count": 1, "purpose": "Run the store tests" },
    ]);
    let mut chat = Chat::new(family.main, None, "");
    for (n, (result, failed)) in [
        ("Approved at 14:03 (plan 7f3a91c2).", false),
        ("The user did not approve the plan. Keep planning.", false),
        ("The user declined the plan.", false),
        ("Not shown: no client was attached to approve it.", true),
    ]
    .into_iter()
    .enumerate()
    {
        let call_id = format!("plan{n}");
        chat.user(&format!("Plan the migration, take {}.", n + 1))
            .assistant(vec![plan(&call_id, children.clone())])
            .result_at(NOW, &call_id, result, failed);
    }
    let mut other_off = Appearance::default();
    other_off.collapse.other = false;
    let mut rows = Vec::new();
    for appearance in [Appearance::default(), other_off] {
        let mut app = chat.attached(appearance, &family.names);
        rows.push(transcript_text(&mut app, 120));
    }
    assert_eq!(rows[0], rows[1], "the `other` switch changes no plan row");
    for (width, height) in SIZES {
        let mut app = chat.attached(Appearance::default(), &family.names);
        goldens.check("agents-plan-01-rows", &mut app, width, height);
    }
    let mut app = chat.attached(Appearance::default(), &family.names);
    control(&mut app, 'o');
    goldens.check("agents-plan-02-expanded", &mut app, 120, 100);
    goldens.finish("agents-plan-");
}
