//! MCP sessions over stdio and Streamable HTTP, against the shared fakes in
//! `quip-test-support`. The package leaves this file out, because the
//! harness is a workspace-only development dependency.
#![cfg(feature = "mcp")]

use quip_test_support::{
    bounded::{DEFAULT, eventually},
    ledger::EffectLedger,
    mcp::{CallBehavior, FakeMcpHttp, HttpCall, HttpScript, StdioScript, UNAUTHORIZED_BODY},
    script::pids,
};
use quip_tools::{
    ArtifactSink, Cancellation, ObserverFuture, ProcessObserver, ToolContext, ToolError,
    ToolLimits,
    mcp::{McpEndpoint, McpError, McpSession},
};
use quip_types::{BlobRef, ContentBlock, ProcessIdentity};
use rustix::{
    io::Errno,
    process::{Pid, WaitId, WaitIdOptions, waitid},
};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{cell::Cell, ffi::OsString, io::Read, path::Path, sync::Arc, time::Duration};
use tokio::time::timeout;

struct TestSink;

impl ArtifactSink for TestSink {
    fn store(
        &self,
        media_type: &str,
        reader: &mut dyn Read,
        limit: u64,
    ) -> Result<BlobRef, ToolError> {
        let mut bytes = Vec::new();
        reader.take(limit + 1).read_to_end(&mut bytes)?;
        assert!(bytes.len() as u64 <= limit);
        let hash = Sha256::digest(&bytes);
        Ok(BlobRef {
            sha256: hash.iter().map(|byte| format!("{byte:02x}")).collect(),
            byte_length: bytes.len() as u64,
            media_type: media_type.into(),
        })
    }

    fn open(&self, _: &BlobRef) -> Result<Box<dyn Read + Send>, ToolError> {
        unreachable!("these tests only store attachments")
    }
}

impl ProcessObserver for TestSink {
    fn spawned(&self, _: ProcessIdentity) -> ObserverFuture<'_> {
        Box::pin(async { Ok(()) })
    }
}

fn tool_context() -> ToolContext {
    ToolContext {
        cwd: std::env::current_dir().unwrap(),
        shell: "/bin/sh".into(),
        exec_helper: "/unused-helper".into(),
        environment: Vec::new(),
        limits: ToolLimits::default(),
        artifacts: Arc::new(TestSink),
        process_observer: Arc::new(TestSink),
        jobs: None,
    }
}

/// An endpoint that runs `server` in `cwd` with `environment`.
fn stdio(server: &StdioScript, cwd: &Path, environment: Vec<(OsString, OsString)>) -> McpEndpoint {
    let (executable, args) = server.command();
    McpEndpoint::Stdio {
        executable,
        args: args.into_iter().map(Into::into).collect(),
        cwd: cwd.into(),
        environment,
    }
}

#[tokio::test]
async fn stdio_tracks_notifications_results_and_policy() {
    let root = tempfile::tempdir().unwrap();
    let ledger = EffectLedger::new(root.path().join("calls"));
    let notifications = root.path().join("notifications");
    let server = StdioScript::new("fixture")
        .require_env("QUIP_FIXTURE_ENV", "value with spaces")
        .arg("argument with spaces")
        .tool("echo", json!({"type": "object"}))
        .tool("cancel_me", json!({"type": "object"}))
        // The call changes the listed tools and says so before answering.
        .on_call(
            "echo",
            CallBehavior::withdraw(CallBehavior::notification_then(CallBehavior::Result(
                json!({
                    "content": [{"type": "text", "text": "echoed"}],
                    "structuredContent": {"answer": 42},
                }),
            ))),
        )
        .on_call("cancel_me", CallBehavior::Hang)
        .ledger(&ledger.path)
        .notification_log(&notifications)
        .pid_file(root.path().join("pid"));
    let mut session = McpSession::new(
        "fixture".into(),
        stdio(
            &server,
            root.path(),
            vec![("QUIP_FIXTURE_ENV".into(), "value with spaces".into())],
        ),
    )
    .unwrap();
    let token = Cancellation::new();
    let context = tool_context();
    assert!(matches!(
        session
            .call_if("mcp__fixture__echo", &json!({}), &context, &token, || false)
            .await,
        Err(McpError::Disabled)
    ));
    assert!(!session.is_connected());

    let defs = session.definitions(&token).await.unwrap();
    assert_eq!(defs.len(), 2);
    assert_eq!(defs[0].name, "mcp__fixture__echo");
    let checks = Cell::new(0);
    assert!(matches!(
        session
            .call_if("mcp__fixture__echo", &json!({}), &context, &token, || {
                let count = checks.get() + 1;
                checks.set(count);
                count == 1
            })
            .await,
        Err(McpError::Disabled)
    ));
    assert!(ledger.entries().is_empty());
    let result = session
        .call_if("mcp__fixture__echo", &json!({}), &context, &token, || true)
        .await
        .unwrap();
    assert_eq!(
        result.content,
        vec![ContentBlock::text("echoed\n{\"answer\":42}")]
    );
    assert_eq!(result.structured_content["mcp_result"]["answer"], 42);
    // The session is connected, so it needs discovery once the server said
    // that its tools changed.
    timeout(Duration::from_secs(2), async {
        while !session.needs_discovery() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    assert!(matches!(
        session
            .call_advertised_if("mcp__fixture__echo", &json!({}), &context, &token, || true)
            .await,
        Err(McpError::StaleDiscovery)
    ));
    assert!(matches!(
        session
            .call_if("mcp__fixture__echo", &json!({}), &context, &token, || true)
            .await,
        Err(McpError::InvalidCall)
    ));
    assert_eq!(ledger.entries(), ["echo"]);

    let cancel = Cancellation::new();
    let arguments = json!({});
    let dispatch = session.call_if(
        "mcp__fixture__cancel_me",
        &arguments,
        &context,
        &cancel,
        || true,
    );
    let signal = async {
        eventually("the server to receive the call", DEFAULT, || {
            ledger.count("cancel_me") == 1
        })
        .await;
        cancel.cancel();
    };
    let (result, ()) = tokio::join!(dispatch, signal);
    assert!(
        matches!(result, Err(McpError::Uncertain(reason)) if matches!(*reason, McpError::Cancelled))
    );
    let cancelled = cancelled(&notifications).await;
    assert!(cancelled["params"]["requestId"].is_number());

    let mut context = context;
    context.limits.max_execution_time = Duration::from_millis(100);
    let result = session
        .call_if(
            "mcp__fixture__cancel_me",
            &arguments,
            &context,
            &token,
            || true,
        )
        .await;
    assert!(
        matches!(result, Err(McpError::Uncertain(reason)) if matches!(*reason, McpError::Timeout))
    );
    assert_eq!(ledger.entries(), ["echo", "cancel_me", "cancel_me"]);

    assert!(session.close());
    assert!(!session.is_connected());
    assert_child_reaped(&pids(&root.path().join("pid")));
}

#[tokio::test]
async fn cancelled_stdio_handshake_reaps_child() {
    let root = tempfile::tempdir().unwrap();
    let pid_file = root.path().join("pid");
    let server = StdioScript::new("fixture")
        .stall_handshake()
        .pid_file(&pid_file);
    let mut session =
        McpSession::new("fixture".into(), stdio(&server, root.path(), Vec::new())).unwrap();
    let cancellation = Cancellation::new();
    let (result, ()) = tokio::join!(session.definitions(&cancellation), async {
        eventually("the server to start", DEFAULT, || {
            !pids(&pid_file).is_empty()
        })
        .await;
        cancellation.cancel();
    });
    assert!(matches!(result, Err(McpError::Cancelled)));
    assert!(!session.is_connected());
    assert_child_reaped(&pids(&pid_file));
}

/// Checks that the one process the server recorded has been reaped.
fn assert_child_reaped(pids: &[u32]) {
    let [pid] = pids else {
        panic!("expected one server process: {pids:?}");
    };
    let pid = Pid::from_raw(i32::try_from(*pid).unwrap()).unwrap();
    assert!(matches!(
        waitid(
            WaitId::Pid(pid),
            WaitIdOptions::EXITED | WaitIdOptions::NOHANG | WaitIdOptions::NOWAIT
        ),
        Err(Errno::CHILD)
    ));
}

/// The cancellation notification the server logged.
async fn cancelled(log: &Path) -> Value {
    let find = || {
        std::fs::read_to_string(log)
            .unwrap_or_default()
            .lines()
            .filter_map(|line| serde_json::from_str::<Value>(line).ok())
            .find(|notification| notification["method"] == "notifications/cancelled")
    };
    eventually("the cancellation notification", DEFAULT, || {
        find().is_some()
    })
    .await;
    find().unwrap()
}

#[tokio::test]
async fn standard_http_discovers_pages_and_receives_sse() {
    // The fake checks the protocol version and method headers of every
    // request after discovery.
    let server = FakeMcpHttp::start(
        HttpScript::new("fixture")
            .tool("check.name", json!({"type": "object"}))
            .tool("second", json!({"type": "object"}))
            .page_size(1)
            .require_bearer("test-only")
            .on_call(
                "check.name",
                HttpCall::Sse(json!({
                    "resultType": "complete",
                    "content": [{"type": "text", "text": "SSE reply"}],
                    "isError": true,
                })),
            )
            .on_call(
                "second",
                HttpCall::Json(json!({"resultType": "input_required", "requestState": "sealed"})),
            ),
    )
    .await;

    let mut session = McpSession::new(
        "fixture".into(),
        McpEndpoint::Http {
            url: server.url(),
            bearer_token: Some("test-only".into()),
        },
    )
    .unwrap();
    let token = Cancellation::new();
    let definitions = session.definitions(&token).await.unwrap();
    assert_eq!(definitions.len(), 2);
    assert!(definitions[0].name.starts_with("mcp__fixture__check_name_"));
    let result = session
        .call_if(
            &definitions[0].name,
            &json!({"input":"x"}),
            &tool_context(),
            &token,
            || true,
        )
        .await
        .unwrap();
    assert_eq!(result.content, vec![ContentBlock::text("SSE reply")]);
    assert!(result.is_error);
    let result = session
        .call_if(
            &definitions[1].name,
            &json!({}),
            &tool_context(),
            &token,
            || true,
        )
        .await;
    assert!(
        matches!(result, Err(McpError::Uncertain(error)) if matches!(*error, McpError::Protocol("server requested another tool input round")))
    );
    assert_eq!(
        server.methods(),
        [
            "server/discover",
            "tools/list",
            "tools/list",
            "tools/call",
            "tools/call"
        ]
    );
    assert_eq!(server.calls()[0]["arguments"], json!({"input":"x"}));
    assert!(
        server
            .authorizations()
            .iter()
            .all(|header| header.as_deref() == Some("Bearer test-only"))
    );
    server.finish().await;
}

#[tokio::test]
async fn expired_http_session_fails_once_then_reconnects_for_next_call() {
    // Discovery gets method-not-found, so the client falls back to
    // initialize; the fake checks the session ID and protocol version of
    // every later request.
    let server = FakeMcpHttp::start(
        HttpScript::new("fixture")
            .legacy_sessions()
            .tool("touch", json!({"type": "object"}))
            .on_call("touch", HttpCall::ExpireSession)
            .on_call(
                "touch",
                HttpCall::Json(
                    json!({"content":[{"type":"text","text":"second authorized call"}]}),
                ),
            ),
    )
    .await;
    let counts = || {
        let methods = server.methods();
        let count = |method: &str| methods.iter().filter(|seen| *seen == method).count();
        (count("initialize"), count("tools/call"))
    };

    let mut session = McpSession::new(
        "fixture".into(),
        McpEndpoint::Http {
            url: server.url(),
            bearer_token: None,
        },
    )
    .unwrap();
    let token = Cancellation::new();
    let context = tool_context();
    let call_name = "mcp__fixture__touch";
    let result = session
        .call_if(call_name, &json!({}), &context, &token, || true)
        .await;
    assert!(
        matches!(result, Err(McpError::Uncertain(error)) if matches!(*error, McpError::Expired))
    );
    assert_eq!(counts(), (1, 1));
    assert!(!session.is_connected());
    let result = session
        .call_if(call_name, &json!({}), &context, &token, || true)
        .await
        .unwrap();
    assert_eq!(
        result.content,
        vec![ContentBlock::text("second authorized call")]
    );
    assert_eq!(counts(), (2, 2));
    server.finish().await;
}

#[tokio::test]
async fn http_auth_failure_is_actionable_and_redacted() {
    let server = FakeMcpHttp::start(HttpScript::new("fixture").require_bearer("expected")).await;
    let mut session = McpSession::new(
        "fixture".into(),
        McpEndpoint::Http {
            url: server.url(),
            bearer_token: None,
        },
    )
    .unwrap();
    let error = session.definitions(&Cancellation::new()).await.unwrap_err();
    assert!(matches!(error, McpError::Authentication), "{error:?}");
    assert!(!format!("{error:?}").contains("SECRET_RESPONSE_FROM_FIXTURE"));
    assert!(UNAUTHORIZED_BODY.contains("SECRET_RESPONSE_FROM_FIXTURE"));
    // The refusal reached the client from the server, and the client sent
    // no credentials it was not given.
    let headers = server.authorizations();
    assert!(!headers.is_empty());
    assert!(headers.iter().all(Option::is_none), "{headers:?}");
    server.finish().await;
}

#[test]
fn credential_and_name_validation_does_not_display_secrets() {
    let error = McpSession::new(
        "fixture".into(),
        McpEndpoint::Http {
            url: "https://user:SECRET@localhost/mcp".into(),
            bearer_token: None,
        },
    )
    .err()
    .unwrap();
    assert!(matches!(error, McpError::Configuration(_)));
    assert!(!format!("{error:?}").contains("SECRET"));
    assert!(
        McpSession::new(
            "x__y".into(),
            McpEndpoint::Http {
                url: "http://127.0.0.1/mcp".into(),
                bearer_token: None
            },
        )
        .is_err()
    );
}
