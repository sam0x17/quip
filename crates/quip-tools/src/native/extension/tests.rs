use super::*;
use std::{fs, os::unix::fs::PermissionsExt, path::Path};

const HELLO: &str = r#"{"type":"hello","protocol":1,"extension":{"name":"fake","version":"1"},"capabilities":["tools","commands","panels","cancellation"]}"#;
const MANIFEST: &str = r#"{"tools":[{"name":"echo","description":"Echo","parameters":{"type":"object"}}],"commands":[{"name":"show","description":"Show"}],"panels":[{"name":"summary","title":"Summary"}]}"#;

/// A deterministic extension written against the wire format. `MODE` selects a
/// fault for the tool call; the script records its PID and environment.
fn script(mode: &str) -> String {
    format!(
        r#"
printf '%s\n' "$$" >> pids
printf '%s|%s|%s\n' "$PWD" "$CHAT_VALUE" "${{HOME-unset}}" > environment
mode={mode}
while IFS= read -r line; do
    field=${{line#*\"id\":}}
    id=${{field%%[!0-9]*}}
    case "$line" in
      *'"type":"hello"'*)
        test "$mode" = old-protocol && {{ printf '%s\n' '{{"type":"hello","protocol":7,"extension":{{"name":"fake","version":"1"}},"capabilities":[]}}'; continue; }}
        printf '%s\n' '{HELLO}';;
      *'"type":"describe"'*)
        printf '{{"type":"manifest","id":%s,"manifest":%s}}\n' "$id" '{MANIFEST}'
        # Stop reading so a large request fills the pipe.
        test "$mode" = stall && sleep 30;;
      *'"type":"invoke_tool"'*)
        printf '%s\n' "$line" >> calls
        case "$mode" in
          crash) exit 3;;
          malformed) printf 'this is not json\n';;
          hang) sleep 30;;
          wait) ;;
          wrong-id) printf '{{"type":"tool_result","id":999,"output":"x"}}\n';;
          *) printf '{{"type":"tool_result","id":%s,"output":"first line\\n\\tsecond line"}}\n' "$id";;
        esac;;
      *'"type":"cancel"'*)
        printf '{{"type":"error","id":%s,"code":"cancelled","message":"stopped"}}\n' "$id";;
      *'"type":"run_command"'*)
        case "$mode" in
          undeclared) printf '{{"type":"command_result","id":%s,"output":"","panel":{{"panel":"secret","lines":["x"]}}}}\n' "$id";;
          *) printf '{{"type":"command_result","id":%s,"output":"shown","panel":{{"panel":"summary","lines":["one","two"]}}}}\n' "$id";;
        esac;;
      *'"type":"shutdown"'*)
        printf 'shutdown\n' >> calls
        exit 0;;
    esac
done
"#
    )
}

fn session(directory: &Path, mode: &str, timeout: Duration) -> ExtensionSession {
    ExtensionSession::new(
        "fake",
        ExtensionLaunch {
            executable: "/bin/sh".into(),
            args: vec!["-c".into(), script(mode).into()],
            cwd: directory.to_path_buf(),
            environment: vec![
                ("PATH".into(), "/usr/bin:/bin".into()),
                ("PWD".into(), directory.into()),
                ("CHAT_VALUE".into(), "from-chat".into()),
            ],
            call_timeout: timeout,
            verify: Vec::new(),
        },
    )
    .unwrap()
}

fn pids(directory: &Path) -> Vec<i32> {
    fs::read_to_string(directory.join("pids"))
        .unwrap_or_default()
        .lines()
        .map(|line| line.parse().unwrap())
        .collect()
}

fn alive(pid: i32) -> bool {
    rustix::process::test_kill_process(rustix::process::Pid::from_raw(pid).unwrap()).is_ok()
}

fn calls(directory: &Path) -> usize {
    fs::read_to_string(directory.join("calls"))
        .unwrap_or_default()
        .lines()
        .count()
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
    assert_eq!(
        fs::read_to_string(directory.path().join("environment")).unwrap(),
        format!("{}|from-chat|unset\n", directory.path().display())
    );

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
    assert!(
        fs::read_to_string(directory.path().join("calls"))
            .unwrap()
            .ends_with("shutdown\n")
    );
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
    assert_eq!(calls(directory.path()), 0);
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
        assert_eq!(calls(directory.path()), 1, "{mode}");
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
    assert_eq!(calls(directory.path()), 0);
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
            verify: Vec::new(),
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
                verify: Vec::new(),
            },
        ),
        Err(ExtensionHostError::Configuration(_))
    ));
}

fn session_with(directory: &Path, mode: &str) -> ExtensionSession {
    session(directory, mode, Duration::from_secs(5))
}

#[tokio::test]
async fn a_changed_executable_is_refused_before_it_starts() {
    let temporary = tempfile::tempdir().unwrap();
    let directory = temporary.path().canonicalize().unwrap();
    let executable = directory.join("fake-extension");
    let write = |mode: &str| {
        fs::write(&executable, format!("#!/bin/sh\n{}", script(mode))).unwrap();
        fs::set_permissions(&executable, fs::Permissions::from_mode(0o755)).unwrap();
    };
    let launch = |verify: Vec<FileIdentity>| ExtensionLaunch {
        executable: executable.clone(),
        args: Vec::new(),
        cwd: directory.clone(),
        environment: vec![
            ("PATH".into(), "/usr/bin:/bin".into()),
            ("PWD".into(), directory.clone().into()),
            ("CHAT_VALUE".into(), "from-chat".into()),
        ],
        call_timeout: Duration::from_secs(5),
        verify,
    };
    write("ok");
    let trusted = launch_check::digest_file(&executable, 1 << 20).unwrap();
    write("crash");
    let cancellation = Cancellation::new();

    let mut session = ExtensionSession::new("fake", launch(vec![trusted.clone()])).unwrap();
    let error = session.start(&cancellation).await.unwrap_err();
    assert!(
        matches!(
            error,
            ExtensionHostError::LaunchCheck(LaunchCheckError::ExecutableChanged)
        ),
        "{error}"
    );
    assert_eq!(
        error.to_string(),
        "extension was not started: executable changed since it was trusted"
    );
    assert!(!error.effect_uncertain());
    assert!(matches!(
        session
            .call_tool("ext__fake__echo", &json!({}), &cancellation, || true)
            .await,
        Err(ExtensionHostError::LaunchCheck(_))
    ));
    assert!(pids(&directory).is_empty());
    assert_eq!(calls(&directory), 0);

    // The file's current identity lets it start, and each later start checks
    // the file again.
    let current = launch_check::digest_file(&executable, 1 << 20).unwrap();
    let mut session = ExtensionSession::new("fake", launch(vec![current])).unwrap();
    assert_eq!(
        session.start(&cancellation).await.unwrap().definitions[0].name,
        "ext__fake__echo"
    );
    assert_eq!(pids(&directory).len(), 1);
    session.shutdown().await;
    write("ok");
    assert!(matches!(
        session.start(&cancellation).await,
        Err(ExtensionHostError::LaunchCheck(
            LaunchCheckError::ExecutableChanged
        ))
    ));
    assert_eq!(pids(&directory).len(), 1);

    let relative = FileIdentity {
        path: "fake-extension".into(),
        ..trusted
    };
    assert!(matches!(
        ExtensionSession::new("fake", launch(vec![relative])),
        Err(ExtensionHostError::Configuration(_))
    ));
}
