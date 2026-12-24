//! The real MCP client talks to a disposable stdio fixture. A response file
//! supplies exactly one JSON text block. There is no external network or node.
use super::super::reviews::Connection;
use super::*;
use crate::{
    RuntimePaths,
    journal::{Job, JournalHandle},
    mcp::{Clock, IDLE_TIMEOUT, McpServers, TurnTools},
};
use quip_agent::{bridge::StoredArtifacts, executor::ExternalTools};
use quip_store::{BlobStore, Store};
use quip_tools::{Cancellation, ToolContext, ToolError, ToolResult};
use quip_types::{
    BranchId, Command, CommandId, CommandRequest, CommandResult, ContentBlock,
    GentSecretDecision as Decision, GentSecretReview, Message, NodeId, Role, RunId, ServerResult,
};
use serde_json::{Value, json};
use std::time::Duration;
use tokio::sync::{Notify, mpsc};

const TOOL: &str = "mcp__gent__gent_secret_request";
const STUB: &str = r#"#!/bin/sh
set -eu
test "$QUIP_MCP_SCOPE" = chat
test "$QUIP_HOME" = "$PWD/state"
test "$QUIP_CONFIG_HOME" = "$PWD/config"
while IFS= read -r line; do
    field=${line#*\"id\":}
    id=${field%%[!0-9]*}
    case "$line" in
        *'"method":"initialize"'*)
            printf '{"jsonrpc":"2.0","id":%s,"result":{"protocolVersion":"2025-11-25","capabilities":{"tools":{}},"serverInfo":{"name":"gent","version":"1"}}}\n' "$id";;
        *'"method":"tools/list"'*)
            printf '{"jsonrpc":"2.0","id":%s,"result":{"tools":[{"name":"gent_identity","inputSchema":{"type":"object"}},{"name":"gent_secret_request","inputSchema":{"type":"object"}}]}}\n' "$id";;
        *'"method":"tools/call"'*)
            case "$line" in
                *'"name":"gent_identity"'*) file=identity;;
                *'"name":"gent_secret_request"'*)
                    file=status
                    echo called >> calls
                    if test -f reject; then
                        printf '{"jsonrpc":"2.0","id":%s,"error":{"code":-32602,"message":"untrusted marker"}}\n' "$id"
                        continue
                    fi
                    if test -f next-identity; then /bin/mv next-identity identity; fi
                    test -f status || exit 1;;
                *) exit 1;;
            esac
            printf '{"jsonrpc":"2.0","id":%s,"result":%s}\n' "$id" "$(/bin/cat "$file")";;
    esac
done
"#;

struct Native {
    turn: TurnTools,
    servers: McpServers,
    client: Connection,
    node: Node,
    context: ToolContext,
    arguments: Value,
    identity: Value,
    status: Value,
}

fn response(node: &Node, file: &str, body: &Value) {
    let payload = json!({"content":[{"type":"text","text":body.to_string()}],"isError":false});
    fs::write(node.file(file), payload.to_string()).unwrap();
}

impl Native {
    async fn new(direct: bool) -> Self {
        let node = Node::new();
        node.config(OPT_IN);
        fs::write(node.file("bin/gent"), STUB).unwrap();
        let paths = RuntimePaths::new(node.file("state"), node.file("config")).unwrap();
        let mut servers = McpServers::with_clock(
            node.settings.clone(),
            String::new(),
            true,
            Arc::new(Notify::new()),
            Clock::system(),
            IDLE_TIMEOUT,
        );
        servers.gent = node.discovery.clone();
        let mut store = Store::in_memory().unwrap();
        let session_id = node.id;
        let branch_id = BranchId::new();
        store
            .execute(
                &CommandRequest::new(Command::CreateSession {
                    id: session_id,
                    branch_id,
                    parent_id: None,
                    cwd: node.file("home").to_str().unwrap().into(),
                    name: "Test".into(),
                    environment: None,
                    tools: None,
                }),
                1,
            )
            .unwrap();
        let start = CommandRequest::new(Command::BeginTurn {
            id: RunId::new(),
            session_id,
            branch_id,
            expected_revision: 0,
            user_node_id: NodeId::new(),
            message: Message::text(Role::User, "Begin"),
            from_queue: None,
            supersede: None,
        });
        let CommandResult::Run(run) = store.execute(&start, 2).unwrap().result else {
            unreachable!()
        };
        let (tx, mut jobs) = mpsc::channel::<Job>(8);
        let journal = JournalHandle::new(tx);
        tokio::spawn(async move {
            while let Some(job) = jobs.recv().await {
                job(&mut store);
            }
        });
        servers.native = Some((journal.clone(), paths.clone()));
        let client = servers.reviews.connection(&journal, &node.settings);
        assert!(client.poll(session_id).await.is_none());
        let ticket = client.submit(&start).unwrap();
        servers.reviews.applied(ticket, start.id, &run);
        let mut context = ToolContext {
            cwd: node.file("home"),
            shell: "/bin/sh".into(),
            exec_helper: "/bin/false".into(),
            environment: vec![("HOME".into(), node.file("home").into())],
            limits: Default::default(),
            artifacts: Arc::new(StoredArtifacts(Arc::new(BlobStore::in_memory()))),
            process_observer: Arc::new(super::super::registration::NoShell),
            jobs: None,
        };
        context.set_session_id(&session_id.to_string());
        context.set_quip_dirs(&paths.state, &paths.config);
        let turn = servers.turn(session_id, run.lease(), &context.environment, false, None);
        let definitions = turn.definitions(&Cancellation::new()).await;
        assert!(definitions.iter().any(|d| d.name == TOOL));
        let request = CommandId::new();
        let chat = SessionId::new();
        let host = SessionId::new();
        let identity = json!({"agent":{"id":chat,"provider":"quip","node_id":host,"revoked":false},
            "access_route":{"mode":"native_stdio"},"cluster_id":SessionId::new(),"registration_generation":2,
            "node_kind":"native","node_name":"fixture","node_suspended":false,"messaging_enabled":true,
            "transport_node":host,"transport_node_name":"fixture"});
        let mut arguments = json!({"request_id":request,"purpose":"Unit test"});
        let mut status = json!({"state":"pending","created":true,"version":1,"request_id":request,
            "chat_id":chat,"node_name":"fixture","node_id":host,"registration_generation":2,
            "expires_at":request.0.get_timestamp().unwrap().to_unix().0+300,
            "next_action":"untrusted marker","command":format!("gent secret enter {request}")});
        if direct {
            let recipient = SessionId::new();
            arguments["recipient"] = json!(recipient);
            status["recipient"] = json!({"chat_id":recipient,"node_id":SessionId::new(),"generation":1,
                "node_name":"receiver","chat_name":"example"});
        }
        response(&node, "identity", &identity);
        response(&node, "status", &status);
        Self {
            turn,
            servers,
            client,
            node,
            context,
            arguments,
            identity,
            status,
        }
    }

    // Drop the adapter and advance the connection clock past its timeout.
    // The request still has almost five minutes left on its wall clock.
    async fn after_idle(mut self) -> Self {
        let lease = self.turn.lease;
        drop(self.turn);
        let later = self.servers.clock.now() + IDLE_TIMEOUT + Duration::from_secs(30);
        self.servers.clock = Clock(Arc::new(move || later));
        self.servers.reap();
        assert!(self.servers.tracks(self.node.id));
        assert!(
            self.servers.chats()[&self.node.id]
                .existing_slot("gent")
                .is_none()
        );
        self.turn = self
            .servers
            .turn(self.node.id, lease, &self.context.environment, false, None);
        assert!(
            self.turn
                .definitions(&Cancellation::new())
                .await
                .iter()
                .any(|d| d.name == TOOL)
        );
        self
    }

    fn calls(&self) -> usize {
        fs::read_to_string(self.node.file("calls"))
            .unwrap_or_default()
            .lines()
            .count()
    }

    async fn call(&self) -> Result<ToolResult, ToolError> {
        self.turn
            .call(TOOL, &self.arguments, &self.context, &Cancellation::new())
            .await
    }

    async fn authorize_transfer(&self, decision: Decision) -> Result<ToolResult, ToolError> {
        let (result, ()) = tokio::join!(self.call(), async {
            let review = self.poll().await;
            assert!(review.authorize);
            assert_eq!(
                review.request_id,
                self.arguments["request_id"].as_str().unwrap()
            );
            assert!(
                self.client
                    .decide(self.node.id, review.id, decision)
                    .await
                    .is_some()
            );
        });
        result
    }

    async fn poll(&self) -> Box<GentSecretReview> {
        tokio::time::timeout(Duration::from_secs(4), async {
            loop {
                if let Some(review) = self.client.poll(self.node.id).await {
                    return review;
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("the active terminal received no review")
    }

    fn finished(&self) {
        let mut status = self.status.clone();
        status["created"] = false.into();
        status.as_object_mut().unwrap().remove("command");
        status["message_id"] = json!(SessionId::new());
        if let Some(peer) = self.arguments.get("recipient") {
            assert_eq!(status["recipient"]["chat_id"], *peer);
            status["state"] = "sent".into();
        } else {
            status["state"] = "installed".into();
            status["path"] = json!(
                self.node
                    .file("secrets")
                    .join(self.arguments["request_id"].as_str().unwrap())
            );
        }
        response(&self.node, "status", &status);
    }
}

fn parsed(result: ToolResult) -> Value {
    let [ContentBlock::Text { text, .. }] = result.content.as_slice() else {
        panic!()
    };
    assert!(!result.is_error, "{text}");
    assert!(!text.contains("untrusted marker"));
    serde_json::from_str(text).unwrap()
}

#[tokio::test]
async fn only_fresh_entry_opens_and_only_followup_status_confirms_installation() {
    let f = Native::new(false).await;
    let session = f.node.id;
    let (result, ()) = tokio::join!(f.call(), async {
        let review = f.poll().await;
        assert!(!review.authorize);
        assert_eq!(f.calls(), 1);
        let Some(ServerResult::GentSecretReviewed {
            launch: Some(launch),
        }) = f.client.decide(session, review.id, Decision::Open).await
        else {
            panic!()
        };
        assert_eq!(launch.executable, f.node.file("bin/gent"));
        assert_eq!(
            launch.binary,
            quip_types::GentFileStamp::from(fs::metadata(&launch.executable).unwrap())
        );
        assert_eq!(launch.home, f.node.discovery.node);
        assert_eq!(launch.request_id, review.request_id);
        assert_eq!(launch.chat_id, review.chat_id);
        assert_eq!(f.poll().await, review);
        assert!(
            f.client
                .decide(session, review.id, Decision::Open)
                .await
                .is_none()
        );
        f.finished();
        assert!(
            f.client
                .decide(session, review.id, Decision::Done)
                .await
                .is_some()
        );
    });
    assert_eq!(parsed(result.unwrap())["state"], "installed");
    assert_eq!(f.calls(), 2);
    let mut replay = f.status.clone();
    replay["created"] = false.into();
    response(&f.node, "status", &replay);
    let status = tokio::time::timeout(Duration::from_secs(3), f.call())
        .await
        .unwrap();
    assert_eq!(parsed(status.unwrap())["state"], "pending");
    assert!(f.client.poll(session).await.is_none());
}

#[tokio::test]
async fn collector_requires_prior_consent_and_checks_manual_delivery_by_id() {
    let f = Native::new(true).await;
    let session = f.node.id;
    let (result, ()) = tokio::join!(f.call(), async {
        let review = f.poll().await;
        assert!(review.authorize);
        assert_eq!(
            review.recipient.as_deref(),
            f.arguments["recipient"].as_str()
        );
        assert_eq!(f.calls(), 0);
        assert!(
            f.client
                .decide(session, review.id, Decision::Allow)
                .await
                .is_some()
        );
        let next = f.poll().await;
        assert!(!next.authorize);
        assert!(next.recipient.as_ref().unwrap().contains("receiver"));
        f.finished();
        assert!(
            f.client
                .decide(session, next.id, Decision::Done)
                .await
                .is_some()
        );
    });
    let status = parsed(result.unwrap());
    assert_eq!(status["state"], "sent");
    assert!(status.get("path").is_none());
    assert_eq!(
        parsed(
            tokio::time::timeout(Duration::from_secs(3), f.call())
                .await
                .unwrap()
                .unwrap()
        ),
        status
    );
}

#[tokio::test]
async fn revoked_registration_untrusted_server_and_declined_transfers_cannot_launch() {
    let f = Native::new(true).await;
    let (result, ()) = tokio::join!(f.call(), async {
        let review = f.poll().await;
        assert!(
            f.client
                .decide(f.node.id, review.id, Decision::Skip)
                .await
                .is_some()
        );
    });
    assert!(result.unwrap().is_error);
    assert_eq!(f.calls(), 0);
    let f = Native::new(false).await;
    let (result, ()) = tokio::join!(f.call(), async {
        let review = f.poll().await;
        let mut changed = f.identity.clone();
        changed["registration_generation"] = json!(3);
        response(&f.node, "identity", &changed);
        assert!(
            f.client
                .decide(f.node.id, review.id, Decision::Open)
                .await
                .is_none()
        );
    });
    assert!(result.unwrap().is_error);
    let folder = f.node.file("home/.quip");
    fs::create_dir(&folder).unwrap();
    fs::write(
        folder.join("mcp.json"),
        r#"{"mcpServers":{"gent":{"command":"other"}}}"#,
    )
    .unwrap();
    assert!(f.call().await.unwrap().is_error);
    assert_eq!(f.calls(), 1);
}

#[tokio::test]
async fn skipped_entry_and_a_repeated_created_flag_never_reoffer_input() {
    let f = Native::new(false).await;
    let (result, ()) = tokio::join!(f.call(), async {
        let review = f.poll().await;
        assert!(
            f.client
                .decide(f.node.id, review.id, Decision::Skip)
                .await
                .is_some()
        );
    });
    let result = parsed(result.unwrap());
    assert!(result.get("command").is_none());
    assert!(result["next_action"].as_str().unwrap().contains("skipped"));
    let retry = tokio::time::timeout(Duration::from_secs(3), f.call())
        .await
        .unwrap();
    assert!(retry.unwrap().is_error);
    assert!(f.client.poll(f.node.id).await.is_none());
    let mut pending = f.status.clone();
    pending["created"] = false.into();
    response(&f.node, "status", &pending);
    let status = parsed(f.call().await.unwrap());
    assert_eq!(status["state"], "pending");
    assert!(status.get("command").is_none());
    assert_eq!(status["next_action"], result["next_action"]);
    assert!(f.client.poll(f.node.id).await.is_none());
    f.finished();
    assert_eq!(parsed(f.call().await.unwrap())["state"], "installed");
}

#[tokio::test]
async fn idle_reap_drops_the_connection_but_keeps_live_skips_and_declines() {
    let f = Native::new(true).await;
    declined(f.authorize_transfer(Decision::Skip).await.unwrap());
    let mut f = f.after_idle().await;
    f.arguments.as_object_mut().unwrap().remove("recipient");
    declined(f.call().await.unwrap());
    assert_eq!(f.calls(), 0);

    let f = Native::new(false).await;
    let (result, ()) = tokio::join!(f.call(), async {
        let review = f.poll().await;
        assert!(
            f.client
                .decide(f.node.id, review.id, Decision::Skip)
                .await
                .is_some()
        );
    });
    assert!(parsed(result.unwrap()).get("command").is_none());
    let f = f.after_idle().await;
    let mut pending = f.status.clone();
    pending["created"] = false.into();
    response(&f.node, "status", &pending);
    let status = parsed(f.call().await.unwrap());
    assert_eq!(status["state"], "pending");
    assert!(status.get("command").is_none());
    assert!(status["next_action"].as_str().unwrap().contains("skipped"));
    assert_eq!(f.calls(), 2);
}

#[tokio::test]
async fn native_parameter_refusal_is_sanitized_without_blocking_the_turn() {
    let f = Native::new(false).await;
    fs::write(f.node.file("reject"), "").unwrap();
    let result = f.call().await.unwrap();
    assert!(result.is_error);
    assert!(matches!(result.content.as_slice(),
        [ContentBlock::Text { text, .. }] if text.contains("did not run") && !text.contains("untrusted marker")));
    assert_eq!(f.calls(), 1);
    assert!(f.client.poll(f.node.id).await.is_none());
}

#[tokio::test]
async fn missing_or_unverifiable_receipts_still_require_reconciliation() {
    for disconnect in [false, true] {
        let f = Native::new(false).await;
        if disconnect {
            fs::remove_file(f.node.file("status")).unwrap();
        } else {
            response(&f.node, "status", &json!({"message":"untrusted marker"}));
        }
        let result = tokio::time::timeout(Duration::from_secs(4), f.call())
            .await
            .unwrap();
        assert!(
            matches!(result, Err(ToolError::Uncertain(reason)) if !reason.contains("untrusted marker"))
        );
        assert_eq!(f.calls(), 1);
        assert!(f.client.poll(f.node.id).await.is_none());
    }
}

#[tokio::test]
async fn disabling_gent_during_private_entry_revokes_the_open_review() {
    let f = Native::new(false).await;
    let session = f.node.id;
    let (result, ()) = tokio::join!(f.call(), async {
        let review = f.poll().await;
        assert!(matches!(
            f.client.decide(session, review.id, Decision::Open).await,
            Some(ServerResult::GentSecretReviewed { launch: Some(_) })
        ));
        f.node.update(|settings| settings.mcp.auto_gent = false);
        tokio::time::timeout(Duration::from_secs(5), async {
            while f.client.poll(session).await.is_some() {
                tokio::time::sleep(Duration::from_millis(25)).await;
            }
        })
        .await
        .expect("the helper lost permission but retained its review");
        assert!(
            f.client
                .decide(session, review.id, Decision::Done)
                .await
                .is_none()
        );
    });
    assert!(result.unwrap().is_error);
    assert_eq!(f.calls(), 1);
}

#[tokio::test]
async fn unaffiliated_terminal_gets_only_the_manual_route_for_this_chat() {
    let f = Native::new(false).await;
    f.client.disconnect();
    let result = parsed(f.call().await.unwrap());
    assert_eq!(result["node_name"], "fixture");
    assert_eq!(result["command"], f.status["command"]);
    assert!(f.client.poll(f.node.id).await.is_none());
    let remote = Native::new(true).await;
    remote.client.disconnect();
    assert!(remote.call().await.unwrap().is_error);
    assert_eq!(remote.calls(), 0);
}

fn declined(result: ToolResult) {
    assert!(result.is_error);
    assert!(matches!(result.content.as_slice(),
        [ContentBlock::Text { text, .. }] if text.contains("declined") && text.contains("Do not ask again")));
}

#[tokio::test]
async fn declined_transfer_stays_closed_across_other_requests_and_recipient_changes() {
    let mut f = Native::new(true).await;
    let original = f.arguments.clone();
    declined(f.authorize_transfer(Decision::Skip).await.unwrap());
    f.arguments["request_id"] = json!(CommandId::new());
    declined(f.authorize_transfer(Decision::Skip).await.unwrap());
    f.arguments = original;
    for change in [false, true] {
        if change {
            f.arguments.as_object_mut().unwrap().remove("recipient");
        }
        let result = tokio::time::timeout(Duration::from_secs(3), f.call())
            .await
            .unwrap();
        declined(result.unwrap());
        assert_eq!(f.calls(), 0);
        assert!(f.client.poll(f.node.id).await.is_none());
    }
}

#[tokio::test]
async fn only_a_verified_transfer_receipt_authorizes_status_without_another_review() {
    for case in [
        "refused",
        "application error",
        "wrong recipient",
        "changed identity",
    ] {
        let f = Native::new(true).await;
        match case {
            "refused" => fs::write(f.node.file("reject"), "").unwrap(),
            "application error" => {
                // Gent v1 returns isError for application failures. That
                // alone does not establish how far the operation got.
                let error =
                    json!({"isError":true,"content":[{"type":"text","text":"untrusted marker"}]});
                fs::write(f.node.file("status"), error.to_string()).unwrap();
            }
            "wrong recipient" => {
                let mut changed = f.status.clone();
                changed["recipient"]["chat_id"] = json!(SessionId::new());
                response(&f.node, "status", &changed);
            }
            "changed identity" => {
                let mut changed = f.identity.clone();
                changed["registration_generation"] = json!(3);
                response(&f.node, "next-identity", &changed);
            }
            _ => unreachable!(),
        }
        let result = f.authorize_transfer(Decision::Allow).await;
        if case == "refused" {
            assert!(result.unwrap().is_error);
        } else {
            assert!(
                matches!(result, Err(ToolError::Uncertain(reason)) if !reason.contains("untrusted marker"))
            );
        }
        assert_eq!(f.calls(), 1);
        // Restore the original binding. A later attempt still has to ask.
        response(&f.node, "identity", &f.identity);
        declined(f.authorize_transfer(Decision::Skip).await.unwrap());
        assert_eq!(f.calls(), 1);
        assert!(f.client.poll(f.node.id).await.is_none());
    }
}
