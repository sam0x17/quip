//! The footer's token totals (performance design R-P8) through a daemon and
//! the headless client: after the first frame they count the whole
//! chat as its session statistics do, an abandoned branch and an imported
//! usage entry included, and they stay equal to the statistics as replies
//! arrive and when another branch is selected. Claude and Codex replies and
//! an imported session file show the totals the reference agent's footer
//! shows for them.

use quip_bench::daemon::JournalDaemon;
use quip_runtime::{Client, RuntimePaths, import_session};
use quip_test_support::dirs::RuntimeDirs;
use quip_tui::bench::{HeadlessChat, Hooks, attach_headless};
use quip_types::{
    Branch, BranchId, ClientAction, Command, CommandRequest, CommandResult, ImportedMetadata,
    Message, NodeId, NodePayload, Role, ServerResult, Session, SessionId, TokenUsage,
};
use std::time::Duration;

const LIMIT: Duration = Duration::from_secs(30);

fn usage(input: u64, output: u64, cache_read: u64, cache_write: u64) -> TokenUsage {
    TokenUsage {
        input,
        output,
        cache_read,
        cache_write,
        generation: None,
    }
}

async fn ask(client: &mut Client, action: ClientAction) -> ServerResult {
    client.request(action).await.expect("daemon request")
}

async fn execute(client: &mut Client, command: Command) -> CommandResult {
    let request = ClientAction::Execute(Box::new(CommandRequest::new(command)));
    match ask(client, request).await {
        ServerResult::Command(outcome) => outcome.result,
        other => panic!("unexpected answer {other:?}"),
    }
}

async fn chat(client: &mut Client, id: SessionId) -> (Session, Branch) {
    let ServerResult::Session(session) =
        ask(client, ClientAction::GetSession { session_id: id }).await
    else {
        panic!("expected the chat");
    };
    let branch_id = session.active_branch;
    let ServerResult::Branch(branch) = ask(client, ClientAction::GetBranch { branch_id }).await
    else {
        panic!("expected its branch");
    };
    (session, branch)
}

/// Appends `payload` to the chat's active branch.
async fn append(client: &mut Client, id: SessionId, payload: NodePayload) -> NodeId {
    let (_, branch) = chat(client, id).await;
    let node = NodeId::new();
    execute(
        client,
        Command::AppendNode {
            session_id: id,
            branch_id: branch.id,
            expected_revision: branch.context_revision,
            id: node,
            payload,
            lease: None,
            consume_mail: None,
        },
    )
    .await;
    node
}

/// A question and its answer, which used `usage`. Returns the answer.
async fn turn(client: &mut Client, id: SessionId, answer: &str, usage: TokenUsage) -> NodeId {
    turn_from(client, id, None, answer, usage).await
}

/// [`turn`] with an answer from `model`.
async fn turn_from(
    client: &mut Client,
    id: SessionId,
    model: Option<&str>,
    answer: &str,
    usage: TokenUsage,
) -> NodeId {
    append(
        client,
        id,
        NodePayload::Message(Message::text(Role::User, "A question.")),
    )
    .await;
    let reply = Message {
        model: model.map(str::to_owned),
        usage: Some(usage),
        ..Message::text(Role::Assistant, answer)
    };
    append(client, id, NodePayload::Message(reply)).await
}

/// Selects the position at `node`, on a new branch when none ends there.
async fn navigate(client: &mut Client, id: SessionId, node: NodeId) {
    let (session, branch) = chat(client, id).await;
    execute(
        client,
        Command::NavigateTree {
            session_id: id,
            expected_revision: session.metadata_revision,
            expected_context_revision: branch.context_revision,
            node_id: node,
            branch_id: BranchId::new(),
        },
    )
    .await;
}

async fn statistics(client: &mut Client, id: SessionId) -> TokenUsage {
    match ask(
        client,
        ClientAction::GetSessionStats {
            session_id: id,
            aggregate_only: false,
        },
    )
    .await
    {
        ServerResult::SessionStats(stats) => stats.usage,
        other => panic!("unexpected answer {other:?}"),
    }
}

/// The footer's counts for `usage`, the statistics' totals, whose input
/// holds the cached part of the prompt that `R` and `W` show.
fn expected(usage: &TokenUsage) -> String {
    let format = |count: u64| match count {
        0..=999 => count.to_string(),
        1000..=9999 => format!("{:.1}k", count as f64 / 1000.0),
        _ => format!("{}k", (count + 500) / 1000),
    };
    let uncached = usage.input - usage.cache_read - usage.cache_write;
    [
        ("↑", uncached),
        ("↓", usage.output),
        ("R", usage.cache_read),
        ("W", usage.cache_write),
    ]
    .into_iter()
    .filter(|(_, count)| *count > 0)
    .map(|(prefix, count)| format!("{prefix}{}", format(count)))
    .collect::<Vec<_>>()
    .join(" ")
}

/// A resumed journal-only chat has no model profile. Its pending context
/// marker stays at the left edge of the footer, before the usage counters.
fn footer(screen: &str) -> Option<String> {
    let line = screen.lines().last()?.strip_prefix("… ")?;
    let counts = line
        .split_whitespace()
        .take_while(|part| {
            let mut chars = part.chars();
            matches!(chars.next(), Some('↑' | '↓' | 'R' | 'W'))
                && chars.next().is_some_and(|ch| ch.is_ascii_digit())
        })
        .collect::<Vec<_>>();
    Some(counts.join(" "))
}

/// Stop when the requested answer and its expected counts are both visible.
struct Shows<'a> {
    text: &'a str,
    expected: Option<String>,
    footer: Option<String>,
}

impl Hooks for Shows<'_> {
    fn after_frame(&mut self, chat: &HeadlessChat) -> bool {
        let screen = chat.screen();
        if !screen.contains(self.text) {
            return false;
        }
        self.footer = footer(&screen);
        self.expected.is_none() || self.expected == self.footer
    }
}

/// Wait until the background count reaches the footer.
async fn shown(chat: &mut HeadlessChat, text: &str, whole: &TokenUsage) -> Option<String> {
    let mut hooks = Shows {
        text,
        expected: Some(expected(whole)),
        footer: None,
    };
    chat.wait(&mut hooks, LIMIT)
        .await
        .unwrap_or_else(|error| panic!("{text} was not shown: {error}\n{}", chat.screen()));
    hooks.footer
}

#[test]
fn the_footer_counts_the_whole_chat_as_its_statistics_do() {
    let dirs = RuntimeDirs::new("totals");
    let paths = RuntimePaths::new(&dirs.state, &dirs.config).unwrap();
    let daemon = JournalDaemon::start(paths.clone()).unwrap();
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    runtime.block_on(async {
        let mut client = Client::connect(&paths).await.unwrap();
        let id = SessionId::new();
        execute(
            &mut client,
            Command::CreateSession {
                id,
                branch_id: BranchId::new(),
                parent_id: None,
                cwd: dirs.cwd.to_string_lossy().into_owned(),
                name: "Totals".into(),
                environment: None,
                tools: None,
            },
        )
        .await;
        // Native usage: the prompt holds its cached part.
        let first = turn(
            &mut client,
            id,
            "The first answer.",
            usage(1_000, 50, 800, 0),
        )
        .await;
        let second = turn(
            &mut client,
            id,
            "The second answer.",
            usage(1_200, 60, 1_000, 100),
        )
        .await;
        // The second answer's branch is left for one from the first.
        navigate(&mut client, id, first).await;
        turn(&mut client, id, "The third answer.", usage(900, 30, 700, 0)).await;
        // An imported entry keeps its cache beside the prompt.
        append(
            &mut client,
            id,
            NodePayload::ImportedMetadata(ImportedMetadata::Usage(usage(20, 5, 10, 0))),
        )
        .await;
        let whole = statistics(&mut client, id).await;
        assert_eq!(whole, usage(3_130, 145, 2_510, 100));

        // The first frame counts the page. The background update adds
        // the reply on the other branch without another history read.
        let mut hooks = Shows {
            text: "The third answer.",
            expected: None,
            footer: None,
        };
        let (mut chat, _) = attach_headless(paths.clone(), id, 120, 40, &mut hooks, LIMIT)
            .await
            .unwrap();
        assert_eq!(hooks.footer.as_deref(), Some("↑420 ↓85 R1.5k"));
        hooks.expected = Some(expected(&whole));
        chat.wait(&mut hooks, LIMIT).await.unwrap();
        assert_eq!(hooks.footer.as_deref(), Some("↑520 ↓145 R2.5k W100"));
        assert_eq!(hooks.footer, Some(expected(&whole)));

        // A reply adds what the statistics add.
        turn(
            &mut client,
            id,
            "The fourth answer.",
            usage(500, 20, 400, 0),
        )
        .await;
        let whole = statistics(&mut client, id).await;
        assert_eq!(
            shown(&mut chat, "The fourth answer.", &whole).await,
            Some(expected(&whole))
        );

        // Another branch shows the same chat's totals, and its replies add
        // to them.
        navigate(&mut client, id, second).await;
        assert_eq!(
            shown(&mut chat, "The second answer.", &whole).await,
            Some(expected(&whole))
        );
        turn(&mut client, id, "The fifth answer.", usage(100, 10, 0, 0)).await;
        let whole = statistics(&mut client, id).await;
        assert_eq!(whole, usage(3_730, 175, 2_910, 100));
        assert_eq!(
            shown(&mut chat, "The fifth answer.", &whole).await,
            Some("↑720 ↓175 R2.9k W100".into())
        );
        drop(chat);
    });
    drop(daemon);
}

/// Claude and Codex replies keep the cached part of the prompt apart from
/// their input, so the footer's `↑` is their input as recorded, as the
/// reference agent shows it, on the first frame and after a local reply,
/// whose input holds the cache.
#[test]
fn claude_and_codex_replies_show_their_recorded_input() {
    let dirs = RuntimeDirs::new("totals-external");
    let paths = RuntimePaths::new(&dirs.state, &dirs.config).unwrap();
    let daemon = JournalDaemon::start(paths.clone()).unwrap();
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    runtime.block_on(async {
        let mut client = Client::connect(&paths).await.unwrap();
        let id = SessionId::new();
        execute(
            &mut client,
            Command::CreateSession {
                id,
                branch_id: BranchId::new(),
                parent_id: None,
                cwd: dirs.cwd.to_string_lossy().into_owned(),
                name: "External totals".into(),
                environment: None,
                tools: None,
            },
        )
        .await;
        turn_from(
            &mut client,
            id,
            Some("claude/claude-opus-5-5"),
            "The Claude answer.",
            usage(14, 41, 4_096, 322),
        )
        .await;
        turn_from(
            &mut client,
            id,
            Some("codex/gpt-5.5"),
            "The Codex answer.",
            usage(1_104, 58, 4_096, 0),
        )
        .await;
        let whole = statistics(&mut client, id).await;
        assert_eq!(whole, usage(9_632, 99, 8_192, 322));

        let mut hooks = Shows {
            text: "The Codex answer.",
            expected: Some(expected(&whole)),
            footer: None,
        };
        let (mut chat, _) = attach_headless(paths.clone(), id, 120, 40, &mut hooks, LIMIT)
            .await
            .unwrap();
        assert_eq!(hooks.footer.as_deref(), Some("↑1.1k ↓99 R8.2k W322"));
        assert_eq!(hooks.footer, Some(expected(&whole)));

        // A local model's reply, whose input holds its cache, adds what is
        // left once the cache is taken out.
        turn_from(
            &mut client,
            id,
            Some("local-qwen4"),
            "The local answer.",
            usage(2_000, 10, 1_500, 0),
        )
        .await;
        let whole = statistics(&mut client, id).await;
        assert_eq!(
            shown(&mut chat, "The local answer.", &whole)
                .await
                .as_deref(),
            Some("↑1.6k ↓109 R9.7k W322")
        );
        assert_eq!(expected(&whole), "↑1.6k ↓109 R9.7k W322");
        drop(chat);
    });
    drop(daemon);
}

/// One entry of a session file, the format the importer reads.
fn entry(id: &str, parent: Option<&str>, kind: &str, fields: serde_json::Value) -> String {
    let mut entry = serde_json::json!({
        "type": kind,
        "id": id,
        "parentId": parent,
        "timestamp": "2026-01-01T00:00:00.000Z",
    });
    for (key, value) in fields.as_object().expect("fields") {
        entry[key] = value.clone();
    }
    entry.to_string()
}

/// A session file's usage, which keeps the cache apart from the input.
fn file_usage(input: u64, output: u64, cache_read: u64, cache_write: u64) -> serde_json::Value {
    serde_json::json!({
        "input": input,
        "output": output,
        "cacheRead": cache_read,
        "cacheWrite": cache_write,
        "totalTokens": input + output + cache_read + cache_write,
        "cost": {"input": 0, "output": 0, "cacheRead": 0, "cacheWrite": 0, "total": 0},
    })
}

fn said(role: &str, text: &str, usage: Option<serde_json::Value>) -> serde_json::Value {
    let mut message = serde_json::json!({
        "role": role,
        "content": [{"type": "text", "text": text}],
        "timestamp": 1_767_225_600_000_u64,
    });
    if let Some(usage) = usage {
        message["provider"] = "anthropic".into();
        message["model"] = "claude-opus-5-5".into();
        message["usage"] = usage;
    }
    serde_json::json!({ "message": message })
}

/// An imported session file is counted from the file, as the reference
/// agent's footer counts it: the usage of every assistant reply, an
/// abandoned branch's included, of a branch summary, of a compaction and of
/// a usage entry, each with its cache apart from its input. The footer's
/// `↑` is the sum of the inputs as the file records them.
#[test]
fn an_imported_session_shows_the_totals_its_file_records() {
    let dirs = RuntimeDirs::new("totals-import");
    let paths = RuntimePaths::new(&dirs.state, &dirs.config).unwrap();
    let daemon = JournalDaemon::start(paths.clone()).unwrap();
    let cwd = dirs.cwd.to_string_lossy().into_owned();
    let file = dirs.root.path().join("imported.jsonl");
    let lines = [
        serde_json::json!({
            "type": "session",
            "version": 3,
            "id": "footer-import",
            "timestamp": "2026-01-01T00:00:00.000Z",
            "cwd": cwd,
        })
        .to_string(),
        entry(
            "01",
            None,
            "message",
            said("user", "An imported question.", None),
        ),
        entry(
            "02",
            Some("01"),
            "message",
            said(
                "assistant",
                "The first imported answer.",
                Some(file_usage(14, 41, 4_096, 322)),
            ),
        ),
        // A branch left behind, and the summary of it the next one starts
        // with.
        entry(
            "03",
            Some("02"),
            "message",
            said("user", "An abandoned question.", None),
        ),
        entry(
            "04",
            Some("03"),
            "message",
            said(
                "assistant",
                "The abandoned answer.",
                Some(file_usage(30, 5, 4_000, 0)),
            ),
        ),
        entry(
            "05",
            Some("02"),
            "branch_summary",
            serde_json::json!({
                "fromId": "04",
                "summary": "The abandoned path.",
                "usage": file_usage(40, 6, 0, 0),
            }),
        ),
        entry(
            "06",
            Some("05"),
            "message",
            said("user", "A kept question.", None),
        ),
        entry(
            "07",
            Some("06"),
            "message",
            said(
                "assistant",
                "The kept answer.",
                Some(file_usage(20, 4, 4_300, 50)),
            ),
        ),
        entry(
            "08",
            Some("07"),
            "compaction",
            serde_json::json!({
                "summary": "The earlier work.",
                "firstKeptEntryId": "06",
                "tokensBefore": 9_000,
                "usage": file_usage(200, 30, 0, 0),
            }),
        ),
        entry(
            "09",
            Some("08"),
            "usage",
            serde_json::json!({
                "provider": "anthropic",
                "model": "claude-opus-5-5",
                "usage": file_usage(5, 1, 9, 0),
            }),
        ),
        entry(
            "0a",
            Some("09"),
            "message",
            said("user", "A last question.", None),
        ),
        entry(
            "0b",
            Some("0a"),
            "message",
            said(
                "assistant",
                "The last imported answer.",
                Some(file_usage(7, 3, 4_400, 0)),
            ),
        ),
    ];
    std::fs::write(&file, lines.join("\n") + "\n").unwrap();
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    runtime.block_on(async {
        let mut client = Client::connect(&paths).await.unwrap();
        let id = import_session(&mut client, &paths, &file, Some(&dirs.cwd))
            .await
            .unwrap()
            .session
            .id;
        let whole = statistics(&mut client, id).await;
        // Each prompt whole: its input, cache read and cache write.
        assert_eq!(whole, usage(316 + 16_805 + 372, 90, 16_805, 372));
        let mut hooks = Shows {
            text: "The last imported answer.",
            expected: Some(expected(&whole)),
            footer: None,
        };
        let (chat, _) = attach_headless(paths.clone(), id, 120, 40, &mut hooks, LIMIT)
            .await
            .unwrap();
        assert_eq!(hooks.footer.as_deref(), Some("↑316 ↓90 R17k W372"));
        drop(chat);
    });
    drop(daemon);
}

/// Another terminal appends to an inactive branch. No visible head,
/// navigation or subsequent active reply should be needed to see its usage.
#[test]
fn the_footer_follows_an_inactive_branch_without_a_visible_change() {
    let dirs = RuntimeDirs::new("totals-inactive");
    let paths = RuntimePaths::new(&dirs.state, &dirs.config).unwrap();
    let _daemon = JournalDaemon::start(paths.clone()).unwrap();
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
        .block_on(async {
            let mut writer = Client::connect(&paths).await.unwrap();
            let id = SessionId::new();
            execute(
                &mut writer,
                Command::CreateSession {
                    id,
                    branch_id: BranchId::new(),
                    parent_id: None,
                    cwd: dirs.cwd.to_string_lossy().into_owned(),
                    name: "Two readers".into(),
                    environment: None,
                    tools: None,
                },
            )
            .await;
            let first = turn(&mut writer, id, "Shared reply.", usage(20, 10, 0, 0)).await;
            turn(&mut writer, id, "Earlier reply.", usage(30, 5, 0, 0)).await;
            let (_, old) = chat(&mut writer, id).await;
            navigate(&mut writer, id, first).await;
            let visible = turn(&mut writer, id, "Current reply.", usage(55, 15, 0, 0)).await;
            let mut hooks = Shows {
                text: "Current reply.",
                expected: Some("↑105 ↓30".into()),
                footer: None,
            };
            let (mut reader, _) = attach_headless(paths, id, 120, 40, &mut hooks, LIMIT)
                .await
                .unwrap();
            assert_eq!(hooks.footer, hooks.expected);
            let reply = Message {
                usage: Some(usage(60, 9, 30, 5)),
                ..Message::text(Role::Assistant, "Other reply.")
            };
            execute(
                &mut writer,
                Command::AppendNode {
                    session_id: id,
                    branch_id: old.id,
                    expected_revision: old.context_revision,
                    id: NodeId::new(),
                    payload: NodePayload::Message(reply),
                    lease: None,
                    consume_mail: None,
                },
            )
            .await;
            assert_eq!(chat(&mut writer, id).await.1.head, Some(visible));
            let whole = statistics(&mut writer, id).await;
            assert_eq!(whole, usage(165, 39, 30, 5));
            assert_eq!(
                shown(&mut reader, "Current reply.", &whole).await,
                Some("↑130 ↓39 R30 W5".into())
            );
            assert!(!reader.screen().contains("Other reply."));
            turn(&mut writer, id, "Current follow-up.", usage(40, 3, 0, 0)).await;
            let whole = statistics(&mut writer, id).await;
            assert_eq!(
                shown(&mut reader, "Current follow-up.", &whole).await,
                Some("↑170 ↓42 R30 W5".into())
            );
        });
}
