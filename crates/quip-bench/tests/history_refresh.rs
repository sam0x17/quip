//! The terminal follows its chat's newest page through a daemon (performance
//! design R-P3): after each commit it reads only the nodes after the newest
//! one it shows, and its transcript stays the one a terminal that attaches
//! afresh draws, when a page's oldest nodes leave it, when more arrive
//! between two refreshes than a page holds, and after a branch switch.

use quip_bench::daemon::JournalDaemon;
use quip_runtime::{Client, RuntimePaths};
use quip_test_support::dirs::RuntimeDirs;
use quip_tui::bench::{HeadlessChat, Hooks, attach_headless};
use quip_types::{
    Branch, BranchId, ClientAction, Command, CommandRequest, CommandResult, Message, NodeId,
    NodePayload, Role, ServerResult, Session, SessionId,
};
use std::time::Duration;

const LIMIT: Duration = Duration::from_secs(30);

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

/// The text of message `index`, which no other message's text contains.
fn text(index: usize) -> String {
    format!("Message {index:04}.")
}

/// Appends `count` messages to the chat's active branch, a question and an
/// answer in turn, numbered from `first`. Returns the last one's ID.
async fn append(client: &mut Client, id: SessionId, first: usize, count: usize) -> NodeId {
    let mut last = None;
    for index in first..first + count {
        let (_, branch) = chat(client, id).await;
        let role = if index % 2 == 0 {
            Role::User
        } else {
            Role::Assistant
        };
        let node = NodeId::new();
        execute(
            client,
            Command::AppendNode {
                session_id: id,
                branch_id: branch.id,
                expected_revision: branch.context_revision,
                id: node,
                payload: NodePayload::Message(Message::text(role, text(index))),
                lease: None,
                consume_mail: None,
            },
        )
        .await;
        last = Some(node);
    }
    last.expect("one message at least")
}

/// Selects the position at `node`, on a new branch.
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

/// Ends a wait at the first frame showing `text`.
struct Shows(String);

impl Hooks for Shows {
    fn after_frame(&mut self, chat: &HeadlessChat) -> bool {
        chat.screen_contains(&self.0)
    }
}

/// Waits until `chat` shows `text`.
async fn shown(chat: &mut HeadlessChat, text: String) {
    let mut hooks = Shows(text);
    chat.wait(&mut hooks, LIMIT)
        .await
        .unwrap_or_else(|error| panic!("{} was not shown: {error}\n{}", hooks.0, chat.screen()));
}

/// Checks that `chat`, which shows `text`, draws the transcript a terminal
/// attaching now draws, at three widths.
async fn same_as_a_new_attach(
    chat: &mut HeadlessChat,
    paths: &RuntimePaths,
    id: SessionId,
    text: String,
) {
    let mut hooks = Shows(text);
    let (mut fresh, _) = attach_headless(paths.clone(), id, 100, 30, &mut hooks, LIMIT)
        .await
        .unwrap_or_else(|error| panic!("{} was not shown on attach: {error}", hooks.0));
    for width in [40, 100, 160] {
        assert_eq!(
            chat.transcript_rows(width).text(),
            fresh.transcript_rows(width).text(),
            "the rows at width {width} once {} is shown",
            hooks.0
        );
    }
}

#[test]
fn the_followed_page_draws_what_a_new_attach_draws() {
    let dirs = RuntimeDirs::new("refresh");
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
                name: "Refresh".into(),
                environment: None,
                tools: None,
            },
        )
        .await;
        let mut count = 96;
        let fork = append(&mut client, id, 0, count).await;
        let mut hooks = Shows(text(count - 1));
        let (mut followed, _) = attach_headless(paths.clone(), id, 100, 30, &mut hooks, LIMIT)
            .await
            .unwrap();
        same_as_a_new_attach(&mut followed, &paths, id, text(count - 1)).await;

        // One message, a few, enough to push the page's oldest out of it,
        // and more than a page holds between two refreshes.
        for added in [1, 3, 10, 120, 2] {
            append(&mut client, id, count, added).await;
            count += added;
            shown(&mut followed, text(count - 1)).await;
            same_as_a_new_attach(&mut followed, &paths, id, text(count - 1)).await;
        }

        // Another branch is read in full, and then followed.
        navigate(&mut client, id, fork).await;
        let from = 10_000;
        append(&mut client, id, from, 2).await;
        shown(&mut followed, text(from + 1)).await;
        same_as_a_new_attach(&mut followed, &paths, id, text(from + 1)).await;
        append(&mut client, id, from + 2, 5).await;
        shown(&mut followed, text(from + 6)).await;
        same_as_a_new_attach(&mut followed, &paths, id, text(from + 6)).await;
    });
    drop(runtime);
    drop(daemon);
}
