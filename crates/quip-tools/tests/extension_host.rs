//! Native extension sessions against the shared extension fake in
//! `quip-test-support`. The package leaves this file out, because the
//! harness is a workspace-only development dependency.
#![cfg(feature = "native")]

use quip_test_support::{
    extension::{self as fake, ExtensionScript, InvokeBehavior, SHUTDOWN_ENTRY},
    ledger::EffectLedger,
    script::{environment, pids as recorded_pids},
};
use quip_tools::{
    Cancellation,
    extension::{ErrorCode, PanelOutput},
    native::extension::{ExtensionHostError, ExtensionLaunch, ExtensionSession},
};
use quip_types::ContentBlock;
use serde_json::json;
use std::{ffi::OsStr, path::Path, time::Duration};

/// A deterministic extension written against the wire format. `mode`
/// selects a fault for the tool call or command; the extension records its
/// PIDs, its environment and the requests that can have effects.
fn script(directory: &Path, mode: &str) -> ExtensionScript {
    let echo = match mode {
        "crash" => InvokeBehavior::Exit(3),
        "malformed" => InvokeBehavior::NonJson,
        // Stops reading, so only the host's kill ends it.
        "hang" => InvokeBehavior::Stall,
        // Keeps reading, so it acknowledges a cancel.
        "wait" => InvokeBehavior::Hang,
        "wrong-id" => InvokeBehavior::WrongId,
        _ => InvokeBehavior::Output("first line\n\tsecond line".into()),
    };
    let show = match mode {
        "undeclared" => fake::CommandReply::new("").panel("secret", &["x"]),
        _ => fake::CommandReply::new("shown").panel("summary", &["one", "two"]),
    };
    let script = ExtensionScript::new("fake")
        .tool("echo", json!({"type": "object"}))
        .slash_command("show")
        .panel("summary", "Summary")
        .on_invoke("echo", echo)
        .on_slash_command("show", show)
        .pid_file(directory.join("pids"))
        .env_dump(directory.join("environment"))
        .ledger(directory.join("calls"));
    match mode {
        "old-protocol" => script.protocol(7),
        // Stops reading after describe, so a large request fills the pipe.
        "stall" => script.stop_reading_after_describe(),
        _ => script,
    }
}

fn session(directory: &Path, mode: &str, timeout: Duration) -> ExtensionSession {
    let (executable, args) = script(directory, mode).command();
    ExtensionSession::new(
        "fake",
        ExtensionLaunch {
            executable,
            args: args.into_iter().map(Into::into).collect(),
            cwd: directory.to_path_buf(),
            environment: vec![
                ("PATH".into(), "/usr/bin:/bin".into()),
                ("PWD".into(), directory.into()),
                ("CHAT_VALUE".into(), "from-chat".into()),
            ],
            call_timeout: timeout,
        },
    )
    .unwrap()
}

fn pids(directory: &Path) -> Vec<u32> {
    recorded_pids(&directory.join("pids"))
}

fn alive(pid: u32) -> bool {
    rustix::process::test_kill_process(
        rustix::process::Pid::from_raw(i32::try_from(pid).unwrap()).unwrap(),
    )
    .is_ok()
}

/// The ledger: tool names, `/<command>`, and the shutdown entry.
fn calls(directory: &Path) -> Vec<String> {
    EffectLedger::new(directory.join("calls")).entries()
}

#[tokio::test]
async fn starts_lazily_dispatches_and_shuts_down_with_a_clean_environment() {
    let directory = tempfile::tempdir().unwrap();
    let cancellation = Cancellation::new();
    let mut session = session(directory.path(), "ok", Duration::from_secs(5));
    assert!(!session.is_running());
    assert!(pids(directory.path()).is_empty());

    let description = session.start(&cancellation).await.unwrap();
    assert_eq!(description.identity.name, "fake");
    assert_eq!(description.definitions[0].name, "ext__fake__echo");
    let environment = environment(&directory.path().join("environment"));
    assert_eq!(
        environment
            .get(OsStr::new("PWD"))
            .map(|value| value.as_os_str()),
        Some(directory.path().as_os_str())
    );
    assert_eq!(
        environment
            .get(OsStr::new("CHAT_VALUE"))
            .map(|value| value.as_os_str()),
        Some(OsStr::new("from-chat"))
    );
    assert!(!environment.contains_key(OsStr::new("HOME")));

    let result = session
        .call_tool(
            "ext__fake__echo",
            &json!({"text": "hi"}),
            &cancellation,
            || true,
        )
        .await
        .unwrap();
    assert!(!result.is_error);
    assert!(matches!(
        &result.content[0],
        ContentBlock::Text { text } if text == "first line\n\tsecond line"
    ));
    let reply = session
        .run_command("show", "", &cancellation)
        .await
        .unwrap();
    assert_eq!(
        reply.panel,
        Some(PanelOutput::new("summary", ["one", "two"]))
    );
    assert!(matches!(
        session.run_command("missing", "", &cancellation).await,
        Err(ExtensionHostError::NotAdvertised(_))
    ));
    assert!(matches!(
        session
            .call_tool("ext__fake__other", &json!({}), &cancellation, || true)
            .await,
        Err(ExtensionHostError::NotAdvertised(_))
    ));

    let pid = pids(directory.path())[0];
    session.shutdown().await;
    assert!(!alive(pid));
    // Requests refused as not advertised never reached the process.
    assert_eq!(calls(directory.path()), ["echo", "/show", SHUTDOWN_ENTRY]);
    assert_eq!(pids(directory.path()).len(), 1);
}

#[tokio::test]
async fn refusal_happens_before_startup_or_dispatch() {
    let directory = tempfile::tempdir().unwrap();
    let cancellation = Cancellation::new();
    let mut session = session(directory.path(), "ok", Duration::from_secs(5));
    assert!(matches!(
        session
            .call_tool("ext__fake__echo", &json!({}), &cancellation, || false)
            .await,
        Err(ExtensionHostError::Disabled)
    ));
    assert!(pids(directory.path()).is_empty());
    assert!(matches!(
        session
            .call_tool("mcp__fake__echo", &json!({}), &cancellation, || true)
            .await,
        Err(ExtensionHostError::NotAdvertised(_))
    ));
    cancellation.cancel();
    assert!(matches!(
        session
            .call_tool("ext__fake__echo", &json!({}), &cancellation, || true)
            .await,
        Err(ExtensionHostError::NotDispatched)
    ));
    assert!(calls(directory.path()).is_empty());
}

#[tokio::test]
async fn lost_results_are_uncertain_and_replace_the_process() {
    for mode in ["crash", "malformed", "wrong-id"] {
        let directory = tempfile::tempdir().unwrap();
        let cancellation = Cancellation::new();
        let mut session = session(directory.path(), mode, Duration::from_secs(5));
        let error = session
            .call_tool("ext__fake__echo", &json!({}), &cancellation, || true)
            .await
            .unwrap_err();
        assert!(error.effect_uncertain(), "{mode}: {error}");
        assert!(!session.is_running(), "{mode}");
        assert!(!alive(pids(directory.path())[0]), "{mode}");
        assert_eq!(calls(directory.path()), ["echo"], "{mode}");
        session.start(&cancellation).await.unwrap();
        assert_eq!(pids(directory.path()).len(), 2, "{mode}");
        session.shutdown().await;
    }
}

#[tokio::test]
async fn timeouts_kill_the_process_group() {
    let directory = tempfile::tempdir().unwrap();
    let cancellation = Cancellation::new();
    let mut session = session(directory.path(), "hang", Duration::from_millis(300));
    let started = std::time::Instant::now();
    let error = session
        .call_tool("ext__fake__echo", &json!({}), &cancellation, || true)
        .await
        .unwrap_err();
    assert!(error.effect_uncertain());
    assert!(error.to_string().contains("timed out"), "{error}");
    assert!(started.elapsed() < Duration::from_secs(10));
    assert!(!alive(pids(directory.path())[0]));
}

#[tokio::test]
async fn cancellation_is_forwarded_and_acknowledged() {
    let directory = tempfile::tempdir().unwrap();
    let cancellation = Cancellation::new();
    let mut session = session(directory.path(), "wait", Duration::from_secs(20));
    session.start(&cancellation).await.unwrap();
    let cancel = cancellation.clone();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(100)).await;
        cancel.cancel();
    });
    let error = session
        .call_tool("ext__fake__echo", &json!({}), &cancellation, || true)
        .await
        .unwrap_err();
    assert!(matches!(
        &error,
        ExtensionHostError::Remote {
            code: ErrorCode::Cancelled,
            ..
        }
    ));
    assert!(error.effect_uncertain());
    // A well-behaved extension keeps its process after acknowledging.
    assert!(session.is_running());
    session.shutdown().await;
}

#[tokio::test]
async fn cancelling_a_partial_write_retires_the_process() {
    let directory = tempfile::tempdir().unwrap();
    let cancellation = Cancellation::new();
    let mut session = session(directory.path(), "stall", Duration::from_secs(20));
    session.start(&cancellation).await.unwrap();
    let cancel = cancellation.clone();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(200)).await;
        cancel.cancel();
    });
    // Far larger than a pipe buffer, so the write is still pending.
    let started = std::time::Instant::now();
    let error = session
        .call_tool(
            "ext__fake__echo",
            &json!({"text": "x".repeat(200_000)}),
            &cancellation,
            || true,
        )
        .await
        .unwrap_err();
    assert!(
        matches!(error, ExtensionHostError::NotDispatched),
        "{error}"
    );
    assert!(!error.effect_uncertain());
    assert!(started.elapsed() < Duration::from_secs(10));
    // The next request must not be appended to the partial line.
    assert!(!session.is_running());
    assert!(!alive(pids(directory.path())[0]));
    assert!(calls(directory.path()).is_empty());
}

#[tokio::test]
async fn undeclared_panels_and_bad_handshakes_are_rejected() {
    let directory = tempfile::tempdir().unwrap();
    let cancellation = Cancellation::new();
    let mut session = session(directory.path(), "undeclared", Duration::from_secs(5));
    let error = session
        .run_command("show", "", &cancellation)
        .await
        .unwrap_err();
    assert!(
        error.to_string().contains("undeclared panel secret"),
        "{error}"
    );
    assert!(!session.is_running());

    let mut session = session_with(directory.path(), "old-protocol");
    let error = session.start(&cancellation).await.unwrap_err();
    assert!(matches!(error, ExtensionHostError::Handshake(_)));
    assert!(error.to_string().contains("protocol 7"), "{error}");

    let mut exits = ExtensionSession::new(
        "fake",
        ExtensionLaunch {
            executable: "/bin/sh".into(),
            args: vec!["-c".into(), "exit 0".into()],
            cwd: directory.path().to_path_buf(),
            environment: Vec::new(),
            call_timeout: Duration::from_secs(5),
        },
    )
    .unwrap();
    assert!(matches!(
        exits.start(&cancellation).await,
        Err(ExtensionHostError::Handshake(_) | ExtensionHostError::Exited)
    ));
    assert!(matches!(
        ExtensionSession::new(
            "Bad_Name",
            ExtensionLaunch {
                executable: "/bin/sh".into(),
                args: Vec::new(),
                cwd: directory.path().to_path_buf(),
                environment: Vec::new(),
                call_timeout: Duration::from_secs(1),
            },
        ),
        Err(ExtensionHostError::Configuration(_))
    ));
}

fn session_with(directory: &Path, mode: &str) -> ExtensionSession {
    session(directory, mode, Duration::from_secs(5))
}
