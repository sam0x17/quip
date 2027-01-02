//! A sender may lose a receipt. Neither that nor a recipient losing its
//! in-flight model request should cause a second delivery.
use super::{
    journal::client,
    tools::{start, tools},
    *,
};
use quip_runtime::{Client, ExecutionSettings, ExternalQwenSettings, Settings, SettingsStore};
use quip_test_support::{
    bounded::bounded,
    fault::{Action, FaultPlan, wait_reached},
    http::{Reply, receive},
    provider::COMPLETIONS_PATH,
    sse,
    store_oracle::consistent,
};
use quip_types::{
    ClientAction, MailId, MailKind, NodeId, NodePayload, Run, ServerResult, SessionId, ToolState,
};
use serde_json::{Value, json};
use tokio::{
    io::AsyncWriteExt,
    net::{TcpListener, TcpStream},
};

const QUESTION: &str = "Which orchard should I visit?";

pub(super) async fn next(endpoint: &TcpListener) -> (TcpStream, Value) {
    let (mut call, _) = bounded(endpoint.accept()).await.unwrap();
    let body = receive(&mut call).await.json();
    (call, body)
}

pub(super) async fn send(mut call: TcpStream, reply: Reply) {
    let bytes = reply.body_bytes();
    let header = format!(
        "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        bytes.len()
    );
    bounded(async {
        call.write_all(header.as_bytes()).await.unwrap();
        call.write_all(&bytes).await.unwrap();
        call.shutdown().await.unwrap();
    })
    .await;
}

pub(super) async fn request(rpc: &mut Client, action: ClientAction) -> ServerResult {
    bounded(rpc.request(action)).await.unwrap()
}

pub(super) async fn active(rpc: &mut Client, session_id: SessionId) -> Run {
    let ServerResult::ActiveRun(Some(run)) =
        request(rpc, ClientAction::GetActiveRun { session_id }).await
    else {
        panic!("expected a live agent turn")
    };
    run
}

async fn one_question(rpc: &mut Client, session_id: SessionId, child: SessionId) -> MailId {
    let ServerResult::AgentInbox(items) = request(
        rpc,
        ClientAction::ReadAgentInbox {
            session_id,
            after: 0,
            limit: 10,
            unread_only: false,
            newest_first: false,
            before: None,
        },
    )
    .await
    else {
        panic!("expected inbox")
    };
    assert_eq!(items.len(), 1, "exactly one accepted question");
    let mail = &items[0].item.mail;
    assert_eq!(mail.kind, MailKind::Question);
    assert_eq!(mail.from, child);
    assert_eq!(mail.to, session_id);
    assert_eq!(mail.body, QUESTION);
    mail.id
}

async fn staged(rpc: &mut Client, root: &Run, id: MailId, body: &Value) -> NodeId {
    let messages = body["messages"].as_array().unwrap();
    let content = messages
        .iter()
        .filter(|m| m["role"] == "tool")
        .map(|m| m["content"].to_string())
        .collect::<String>();
    assert_eq!(content.matches(QUESTION).count(), 1);
    assert!(content.contains(&id.to_string()));
    let ServerResult::Mailbox(cursor) = request(
        rpc,
        ClientAction::GetMailbox {
            session_id: root.session_id,
        },
    )
    .await
    else {
        panic!("expected cursor")
    };
    assert_eq!(
        (
            cursor.read,
            cursor.consumed,
            cursor.delivered,
            cursor.accepted
        ),
        (0, 1, 1, 1)
    );
    let nodes = history(rpc, root.branch_id).await;
    let staged: Vec<_> = nodes
        .iter()
        .filter_map(|n| {
            if let NodePayload::AgentMail { items, .. } = &n.payload {
                assert_eq!(items.len(), 1);
                assert_eq!(items[0].item.mail.id, id);
                Some(n.id)
            } else {
                None
            }
        })
        .collect();
    assert_eq!(staged.len(), 1);
    staged[0]
}

#[derive(Clone, Copy, PartialEq)]
enum Crash {
    AfterSend,
    AfterStaging,
}

async fn exercise(crash: Crash) {
    let dirs = RuntimeDirs::new("mail-crash");
    let endpoint = TcpListener::bind("127.0.0.1:0").await.unwrap();
    SettingsStore::open(&dirs.config)
        .unwrap()
        .initialize(Settings {
            execution: ExecutionSettings::ExternalQwen(ExternalQwenSettings {
                endpoint: format!(
                    "http://{}{}",
                    endpoint.local_addr().unwrap(),
                    COMPLETIONS_PATH
                ),
                max_active_runs: 1,
                inference_slots: 1,
                context_tokens: 65536,
                output_tokens: 4096,
                ..Default::default()
            }),
            ..Settings::default()
        })
        .unwrap();
    let fault = FaultPlan::new()
        .daemon("journal.commit.after/agent.send_mail", Action::Pause)
        .markers(dirs.path());
    let spawn =
        |plan: Option<&FaultPlan>| ProcessDaemon::spawn(Path::new(QUIP), &dirs, &[], &[], plan);
    let mut daemon = spawn((crash == Crash::AfterSend).then_some(&fault));
    daemon.ready().await;
    let mut rpc = client(&dirs).await;
    let root = start(&dirs, &mut rpc).await;
    let parent = root.session_id;
    let (call, _) = next(&endpoint).await;
    send(
        call,
        sse::reply_then_tool(
            "spawn",
            "agent_spawn",
            json!({"objective":"Choose an orchard","workspace":"research"}),
        ),
    )
    .await;
    let (call, _) = next(&endpoint).await;
    let ServerResult::Agents(children) = request(
        &mut rpc,
        ClientAction::ListAgents {
            parent_id: parent,
            after: None,
            limit: 10,
            visible_only: false,
            include_capacity: false,
        },
    )
    .await
    else {
        panic!("expected children")
    };
    assert_eq!(children.len(), 1);
    let child = children[0].id;
    send(
        call,
        sse::tool(
            "wait",
            "agent_wait",
            json!({"kind":"child","agent_id":child}),
        ),
    )
    .await;
    let (call, _) = next(&endpoint).await;
    let sender = active(&mut rpc, child).await;
    send(
        call,
        sse::tool(
            "ask",
            "agent_send",
            json!({"recipient":parent,"kind":"question","body":QUESTION}),
        ),
    )
    .await;
    if crash == Crash::AfterSend {
        assert_eq!(
            wait_reached(dirs.path(), "journal.commit.after", DEFAULT).await,
            daemon.id()
        );
        daemon.sigkill();
        daemon = spawn(None);
        daemon.ready().await;
        rpc = client(&dirs).await;
    }
    let (call, body) = next(&endpoint).await;
    let id = one_question(&mut rpc, parent, child).await;
    let calls = tools(&mut rpc, sender.id).await;
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].name, "agent_send");
    assert_eq!(calls[0].state, ToolState::Settled);
    assert_eq!(MailId(calls[0].id.0), id);
    assert!(!calls[0].outcome.as_ref().unwrap().is_error);
    // A recovered sender can yield directly to the parent. If it owns
    // the next request, let it register its wait first.
    let is_parent = body["messages"].as_array().unwrap().iter().any(|m| {
        m["tool_calls"].as_array().is_some_and(|calls| {
            calls
                .iter()
                .any(|c| c["function"]["name"] == "quip_agent_mail")
        })
    });
    let (call, body) = if is_parent {
        (call, body)
    } else {
        send(
            call,
            sse::tool(
                "wait_answer",
                "agent_wait",
                json!({"kind":"answer","correlation_id":id}),
            ),
        )
        .await;
        next(&endpoint).await
    };
    let node = staged(&mut rpc, &root, id, &body).await;
    let call = if crash == Crash::AfterStaging {
        daemon.sigkill();
        drop(call);
        daemon = spawn(None);
        daemon.ready().await;
        rpc = client(&dirs).await;
        let (call, body) = next(&endpoint).await;
        assert_eq!(staged(&mut rpc, &root, id, &body).await, node);
        call
    } else {
        call
    };
    send(
        call,
        sse::tool(
            "reply",
            "agent_send",
            json!({
                "recipient":child,"kind":"answer","reply_to":id,"body":"Visit the apple orchard."
            }),
        ),
    )
    .await;
    let (_pending, _) = next(&endpoint).await;
    let ServerResult::Mailbox(cursor) =
        request(&mut rpc, ClientAction::GetMailbox { session_id: parent }).await
    else {
        panic!("expected cursor after answering")
    };
    assert_eq!(
        (
            cursor.read,
            cursor.consumed,
            cursor.delivered,
            cursor.accepted
        ),
        (1, 1, 1, 1)
    );
    assert_eq!(one_question(&mut rpc, parent, child).await, id);
    daemon.sigkill();
    consistent(&dirs.state.join("journal.sqlite3"));
}

#[tokio::test]
async fn sigkill_after_the_mail_commit_delivers_exactly_once() {
    exercise(Crash::AfterSend).await;
}

#[tokio::test]
async fn sigkill_after_staging_does_not_restage_mail() {
    exercise(Crash::AfterStaging).await;
}
