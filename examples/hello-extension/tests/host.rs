//! Drives the example binary through the process host used by the Quip daemon,
//! and checks its wire behavior with the synchronous SDK codec.

use quip_tools::{
    extension::{
        Capability, ErrorCode, Identity, PanelOutput, Request, RequestId, Response, read_response,
        write_request,
    },
    native::{
        Cancellation,
        extension::{ExtensionHostError, ExtensionLaunch, ExtensionSession},
    },
};
use quip_types::ContentBlock;
use serde_json::json;
use std::{
    io::BufReader,
    path::Path,
    process::{Command, Stdio},
    time::Duration,
};

const BINARY: &str = env!("CARGO_BIN_EXE_quip-hello-extension");

fn session(cwd: &Path, args: &[&str], timeout: Duration) -> ExtensionSession {
    ExtensionSession::new(
        "hello",
        ExtensionLaunch {
            executable: BINARY.into(),
            args: args.iter().map(Into::into).collect(),
            cwd: cwd.to_path_buf(),
            environment: vec![("PWD".into(), cwd.into())],
            call_timeout: timeout,
            verify: Vec::new(),
        },
    )
    .unwrap()
}

fn text(result: &quip_tools::ToolResult) -> &str {
    match &result.content[..] {
        [ContentBlock::Text { text, .. }] => text,
        other => panic!("unexpected content {other:?}"),
    }
}

#[tokio::test]
async fn tool_command_and_panel_share_one_process_per_session() {
    let cwd = tempfile::tempdir().unwrap();
    let cwd = cwd.path().canonicalize().unwrap();
    let cancellation = Cancellation::new();
    let mut session = session(&cwd, &[], Duration::from_secs(10));
    let description = session.start(&cancellation).await.unwrap().clone();
    assert_eq!(description.identity.name, "quip-hello-extension");
    assert_eq!(
        description.capabilities,
        Capability::ALL.into_iter().collect()
    );
    assert_eq!(description.definitions.len(), 1);
    assert_eq!(description.definitions[0].name, "ext__hello__greet");

    let result = session
        .call_tool(
            "ext__hello__greet",
            &json!({"name": "Ada"}),
            &cancellation,
            || true,
        )
        .await
        .unwrap();
    assert!(!result.is_error);
    assert_eq!(
        text(&result),
        "Hello, Ada!\nThis process has greeted 1 time(s)."
    );
    let invalid = session
        .call_tool("ext__hello__greet", &json!({}), &cancellation, || true)
        .await
        .unwrap_err();
    assert!(matches!(
        invalid,
        ExtensionHostError::Remote {
            code: ErrorCode::InvalidArguments,
            ..
        }
    ));
    assert!(!invalid.effect_uncertain());

    let reply = session
        .run_command("hello", " Grace ", &cancellation, || true)
        .await
        .unwrap();
    assert_eq!(
        reply.output,
        "Hello, Grace!\nThis process has greeted 2 time(s)."
    );
    assert_eq!(
        reply.panel,
        Some(PanelOutput::new(
            "status",
            [
                "Greetings: 2".to_owned(),
                "Last name: Grace".to_owned(),
                format!("Working directory: {}", cwd.display()),
            ]
        ))
    );
    session.shutdown().await;
    assert!(!session.is_running());
}

#[tokio::test]
async fn cancellation_reaches_the_tool_and_keeps_the_process() {
    let cwd = tempfile::tempdir().unwrap();
    let cancellation = Cancellation::new();
    let mut session = session(cwd.path(), &[], Duration::from_secs(30));
    session.start(&cancellation).await.unwrap();
    let cancel = cancellation.clone();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(200)).await;
        cancel.cancel();
    });
    let error = session
        .call_tool(
            "ext__hello__greet",
            &json!({"name": "Ada", "delay_ms": 20000}),
            &cancellation,
            || true,
        )
        .await
        .unwrap_err();
    assert!(matches!(
        error,
        ExtensionHostError::Remote {
            code: ErrorCode::Cancelled,
            ..
        }
    ));
    assert!(session.is_running());
    session.shutdown().await;
}

#[tokio::test]
async fn host_failures_are_typed_and_stop_the_process() {
    let cwd = tempfile::tempdir().unwrap();
    let cancellation = Cancellation::new();
    for (fault, expected) in [
        ("--fault=crash-on-tool", "exited"),
        ("--fault=malformed-on-tool", "malformed"),
        ("--fault=hang-on-tool", "timed out"),
    ] {
        let mut session = session(cwd.path(), &[fault], Duration::from_millis(500));
        let error = session
            .call_tool(
                "ext__hello__greet",
                &json!({"name": "Ada"}),
                &cancellation,
                || true,
            )
            .await
            .unwrap_err();
        assert!(error.effect_uncertain(), "{fault}: {error}");
        assert!(error.to_string().contains(expected), "{fault}: {error}");
        assert!(!session.is_running(), "{fault}");
    }

    let mut session = session(
        cwd.path(),
        &["--fault=undeclared-panel"],
        Duration::from_secs(10),
    );
    let error = session
        .run_command("hello", "", &cancellation, || true)
        .await
        .unwrap_err();
    assert!(
        error.to_string().contains("undeclared panel secret"),
        "{error}"
    );
    assert!(!session.is_running());

    // A command that ignores cancellation is stopped after the grace period.
    let mut session = crate::session(
        cwd.path(),
        &["--fault=hang-on-command"],
        Duration::from_secs(60),
    );
    session.start(&cancellation).await.unwrap();
    let cancel = Cancellation::new();
    let trigger = cancel.clone();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(100)).await;
        trigger.cancel();
    });
    let started = std::time::Instant::now();
    let error = session
        .run_command("hello", "", &cancel, || true)
        .await
        .unwrap_err();
    assert!(error.effect_uncertain(), "{error}");
    assert!(error.to_string().contains("after cancellation"), "{error}");
    assert!(started.elapsed() < Duration::from_secs(10));
    assert!(!session.is_running());
}

#[test]
fn speaks_the_wire_protocol_and_exits_on_shutdown() {
    let mut child = Command::new(BINARY)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let mut input = child.stdin.take().unwrap();
    let mut output = BufReader::new(child.stdout.take().unwrap());
    write_request(
        &mut input,
        &Request::Hello {
            min_protocol: 1,
            max_protocol: 1,
            host: Identity {
                name: "test".into(),
                version: "1".into(),
            },
            capabilities: vec![Capability::Tools],
        },
    )
    .unwrap();
    let Some(Response::Hello {
        protocol,
        capabilities,
        ..
    }) = read_response(&mut output).unwrap()
    else {
        panic!("expected hello");
    };
    assert_eq!((protocol, capabilities), (1, vec![Capability::Tools]));
    write_request(&mut input, &Request::Describe { id: RequestId(1) }).unwrap();
    let Some(Response::Manifest { manifest, .. }) = read_response(&mut output).unwrap() else {
        panic!("expected manifest");
    };
    // The host offered only tools, so the command and panel are withheld.
    assert_eq!(manifest.tools.len(), 1);
    assert!(manifest.commands.is_empty() && manifest.panels.is_empty());
    write_request(
        &mut input,
        &Request::RunCommand {
            id: RequestId(2),
            command: "hello".into(),
            arguments: String::new(),
        },
    )
    .unwrap();
    assert!(matches!(
        read_response(&mut output).unwrap(),
        Some(Response::Error {
            id: RequestId(2),
            code: ErrorCode::UnknownCommand,
            ..
        })
    ));
    write_request(&mut input, &Request::Shutdown).unwrap();
    assert!(child.wait().unwrap().success());
    assert!(read_response(&mut output).unwrap().is_none());
}
