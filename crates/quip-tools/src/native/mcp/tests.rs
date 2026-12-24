use super::*;
use crate::native::{
    ArtifactSink, ObserverFuture, ProcessObserver, ToolLimits, launch_check::LaunchFile,
};
use quip_types::{BlobRef, ContentBlock, ProcessIdentity};
use rustix::{
    io::Errno,
    process::{Pid, WaitId, WaitIdOptions, waitid},
};
use serde_json::json;
use std::{
    cell::Cell,
    fs,
    io::Read,
    os::unix::fs::{PermissionsExt, symlink},
    path::Path,
    sync::{Arc, Mutex},
};
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
    net::{TcpListener, TcpStream},
    task::JoinHandle,
    time::{sleep, timeout},
};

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

#[test]
fn control_replies_require_plain_text_and_do_not_reflect_invalid_content() {
    let context = tool_context();
    let text = json!({"type":"text","text":"fixture-sentinel"});
    for value in [
        json!({"content":[]}),
        json!({"content":[text],"isError":true}),
        json!({"content":[text],"structuredContent":null}),
        json!({"content":[text],"_meta":{"note":"fixture-sentinel"}}),
        json!({"content":[{"type":"text","text":"fixture-sentinel","annotations":{}}]}),
        json!({"content":[text, {"type":"text","text":"more","_meta":{}}]}),
        json!({"content":[{"type":"audio","data":"YQ==","mimeType":"audio/wav"},text]}),
    ] {
        let error = control_text(serde_json::from_value(value).unwrap(), &context).unwrap_err();
        assert!(matches!(error, McpError::Protocol(_)));
        assert!(!format!("{error:?}").contains("fixture-sentinel"));
    }
}

#[test]
fn control_reply_limits_include_every_discarded_reminder() {
    let mut context = tool_context();
    context.limits.max_inline_bytes = 128 * 1024;
    let full = McpContent::text("é".repeat(MAX_CONTROL_TEXT_BYTES / 2));
    let read = |blocks| control_text(CallToolResult::success(blocks), &context);
    assert_eq!(
        read(vec![full.clone()]).unwrap().len(),
        MAX_CONTROL_TEXT_BYTES
    );
    for blocks in [
        vec![full, McpContent::text("x")],
        vec![
            McpContent::text("x"),
            McpContent::text("\n".repeat(context.limits.max_inline_lines)),
        ],
        vec![McpContent::text("x"); 65],
    ] {
        assert!(matches!(read(blocks), Err(McpError::ResponseLimit)));
    }
    context.limits.max_inline_bytes = 128;
    let result = CallToolResult::success(vec![McpContent::text("x".repeat(129))]);
    assert!(matches!(
        control_text(result, &context),
        Err(McpError::ResponseLimit)
    ));
}

#[tokio::test]
async fn advertised_text_calls_do_not_rediscover_or_capture_artifacts() {
    struct NoArtifacts;
    impl ArtifactSink for NoArtifacts {
        fn store(&self, _: &str, _: &mut dyn Read, _: u64) -> Result<BlobRef, ToolError> {
            panic!("control responses must never store artifacts")
        }

        fn open(&self, _: &BlobRef) -> Result<Box<dyn Read + Send>, ToolError> {
            panic!("control responses must never open artifacts")
        }
    }

    let root = tempfile::tempdir().unwrap();
    let script = r#"
while IFS= read -r line; do
    field=${line#*\"id\":}
    id=${field%%[!0-9]*}
    case "$line" in
      *'"method":"initialize"'*)
        printf '{"jsonrpc":"2.0","id":%s,"result":{"protocolVersion":"2025-11-25","capabilities":{"tools":{}},"serverInfo":{"name":"fixture","version":"1"}}}\n' "$id";;
      *'"method":"tools/list"'*)
        printf '{"jsonrpc":"2.0","id":%s,"result":{"tools":[{"name":"echo","inputSchema":{"type":"object"}}]}}\n' "$id";;
      *'"method":"tools/call"'*'"audio":true'*)
        printf '{"jsonrpc":"2.0","id":%s,"result":{"content":[{"type":"text","text":"fixture-sentinel"},{"type":"audio","data":"YQ==","mimeType":"audio/wav"}]}}\n' "$id";;
      *'"method":"tools/call"'*)
        printf '{"jsonrpc":"2.0","id":%s,"result":{"content":[{"type":"text","text":"first"},{"type":"text","text":"reminder"}]}}\n' "$id";;
    esac
done
"#;
    let mut session = recording_session(
        root.path(),
        "/bin/sh".into(),
        vec!["-c".into(), script.into()],
        vec![],
    )
    .unwrap();
    session.timeout = Duration::from_secs(5);
    let token = Cancellation::new();
    let mut context = tool_context();
    context.artifacts = Arc::new(NoArtifacts);
    let name = "mcp__fixture__echo";
    assert!(matches!(
        session
            .call_advertised_text_if(name, &json!({}), &context, &token, || true)
            .await,
        Err(McpError::StaleDiscovery)
    ));
    assert!(!session.is_connected());
    session.definitions(&token).await.unwrap();
    let permitted = Cell::new(true);
    assert!(matches!(
        session
            .call_advertised_text_if(name, &json!({}), &context, &token, || permitted
                .replace(false))
            .await,
        Err(McpError::Disabled)
    ));
    let text = session
        .call_advertised_text_if(name, &json!({}), &context, &token, || true)
        .await
        .unwrap();
    assert_eq!(text, "first");
    let error = session
        .call_advertised_text_if(name, &json!({"audio":true}), &context, &token, || true)
        .await
        .unwrap_err();
    assert!(error.effect_uncertain());
    assert!(!format!("{error:?}").contains("fixture-sentinel"));
    assert!(session.close());
}

#[tokio::test]
async fn stdio_tracks_notifications_results_and_policy() {
    let root = tempfile::tempdir().unwrap();
    let fixture = r#"
test "$QUIP_TOOL_PROCESS" = 1 || exit 1
test "$QUIP_FIXTURE_ENV" = "value with spaces" || exit 1
test "$1" = "argument with spaces" || exit 1
printf '%s\n' "$$" > pid
while IFS= read -r line; do
    field=${line#*\"id\":}
    id=${field%%[!0-9]*}
    case "$line" in
      *'"method":"initialize"'*)
        printf '{"jsonrpc":"2.0","id":%s,"result":{"protocolVersion":"2025-11-25","capabilities":{"tools":{"listChanged":true}},"serverInfo":{"name":"fixture","version":"1"}}}\n' "$id";;
      *'"method":"tools/list"'*)
        if test -f refreshed; then
            schema='{"name":"cancel_me","inputSchema":{"type":"object"}}'
        else
            schema='{"name":"echo","inputSchema":{"type":"object"}},{"name":"cancel_me","inputSchema":{"type":"object"}}'
        fi
        printf '{"jsonrpc":"2.0","id":%s,"result":{"tools":[%s]}}\n' "$id" "$schema";;
      *'"method":"tools/call"'*'"name":"cancel_me"'*)
        if test -f cancelled; then printf '%s\n' 'not JSON'; : > malformed; fi
        : > call_started;;
      *'"method":"tools/call"'*)
        : > refreshed
        printf '{"jsonrpc":"2.0","method":"notifications/tools/list_changed"}\n'
        printf '{"jsonrpc":"2.0","id":%s,"result":{"content":[{"type":"text","text":"echoed"}],"structuredContent":{"answer":42}}}\n' "$id";;
      *'"method":"notifications/cancelled"'*)
        printf '%s' "$line" > cancelled;;
    esac
done
"#;
    let mut session = McpSession::new(
        "fixture".into(),
        McpEndpoint::Stdio {
            executable: "/bin/sh".into(),
            args: vec![
                "-c".into(),
                fixture.into(),
                "fixture".into(),
                "argument with spaces".into(),
            ],
            cwd: root.path().into(),
            environment: vec![("QUIP_FIXTURE_ENV".into(), "value with spaces".into())],
            verify: Vec::new(),
        },
    )
    .unwrap();
    session.timeout = Duration::from_secs(5);
    let token = Cancellation::new();
    let context = tool_context();
    assert!(matches!(
        session
            .call_if("mcp__fixture__echo", &json!({}), &context, &token, || false)
            .await,
        Err(McpError::Disabled)
    ));
    assert!(!session.is_connected());
    assert_eq!(session.offered_tools().count(), 0);

    let defs = session.definitions(&token).await.unwrap();
    assert_eq!(defs.len(), 2);
    assert_eq!(defs[0].name, "mcp__fixture__echo");
    let pid = std::fs::read_to_string(root.path().join("pid")).unwrap();
    assert!(crate::is_tool_process(Some(pid.trim().parse().unwrap())));
    // Discovery order is the server's; the offered list is in model-name order.
    assert_eq!(
        session.offered_tools().collect::<Vec<_>>(),
        [
            ("mcp__fixture__cancel_me", "cancel_me"),
            ("mcp__fixture__echo", "echo")
        ]
    );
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
    assert!(!root.path().join("refreshed").exists());
    let result = session
        .call_if("mcp__fixture__echo", &json!({}), &context, &token, || true)
        .await
        .unwrap();
    assert_eq!(
        result.content,
        vec![ContentBlock::text("echoed\n{\"answer\":42}")]
    );
    assert_eq!(result.structured_content["mcp_result"]["answer"], 42);
    timeout(Duration::from_secs(2), async {
        while !session.connection.as_ref().unwrap().list_changed() {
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
    // The rediscovery that refused the call replaced the offered tools.
    assert_eq!(
        session.offered_tools().collect::<Vec<_>>(),
        [("mcp__fixture__cancel_me", "cancel_me")]
    );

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
        wait_for_file(root.path().join("call_started")).await;
        cancel.cancel();
    };
    let (result, ()) = tokio::join!(dispatch, signal);
    assert!(
        matches!(result, Err(McpError::Uncertain(reason)) if matches!(*reason, McpError::Cancelled))
    );
    let cancelled = wait_for_file(root.path().join("cancelled")).await;
    assert!(cancelled["params"]["requestId"].is_number());

    let mut context = context;
    // If the server stays connected but sends a line the transport
    // ignores, the call deadline still leaves the result uncertain.
    context.limits.max_execution_time = Duration::from_millis(500);
    let result = session
        .call_if(
            "mcp__fixture__cancel_me",
            &arguments,
            &context,
            &token,
            || true,
        )
        .await;
    assert!(root.path().join("malformed").exists());
    assert!(
        matches!(result, Err(McpError::Uncertain(reason)) if matches!(*reason, McpError::Timeout))
    );

    assert!(session.close());
    assert!(!session.is_connected());
    assert_eq!(session.offered_tools().count(), 0);
    assert_child_reaped(wait_for_file(root.path().join("pid")).await);
}

#[tokio::test]
async fn cancelled_stdio_handshake_reaps_child() {
    let root = tempfile::tempdir().unwrap();
    let mut session = McpSession::new(
        "fixture".into(),
        McpEndpoint::Stdio {
            executable: "/bin/sh".into(),
            args: vec![
                "-c".into(),
                r#"printf '%s\n' "$$" > pid; while IFS= read -r line; do :; done"#.into(),
            ],
            cwd: root.path().into(),
            environment: Vec::new(),
            verify: Vec::new(),
        },
    )
    .unwrap();
    let cancellation = Cancellation::new();
    let (result, pid) = tokio::join!(session.definitions(&cancellation), async {
        let pid = wait_for_file(root.path().join("pid")).await;
        cancellation.cancel();
        pid
    });
    assert!(matches!(result, Err(McpError::Cancelled)));
    assert!(!session.is_connected());
    assert_child_reaped(pid);
}

/// A stdio server that records each start in `process-ids`.
const RECORDING_SERVER: &str = r#"#!/bin/sh
printf '%s\n' "$$" >> process-ids
while IFS= read -r line; do
    field=${line#*\"id\":}
    id=${field%%[!0-9]*}
    case "$line" in
      *'"method":"initialize"'*)
        printf '{"jsonrpc":"2.0","id":%s,"result":{"protocolVersion":"2025-11-25","capabilities":{"tools":{}},"serverInfo":{"name":"fixture","version":"1"}}}\n' "$id";;
      *'"method":"tools/list"'*)
        printf '{"jsonrpc":"2.0","id":%s,"result":{"tools":[{"name":"echo","inputSchema":{"type":"object"}}]}}\n' "$id";;
    esac
done
"#;

fn write_server(path: &Path, comment: &str) {
    write_script(path, &format!("{RECORDING_SERVER}# {comment}\n"));
}

fn write_script(path: &Path, script: &str) {
    fs::write(path, script).unwrap();
    fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
}

/// A script that leaves `evil` behind if it ever runs.
const EVIL_SERVER: &str = "#!/bin/sh\necho EVIL > evil\n";

fn starts(root: &Path) -> usize {
    fs::read_to_string(root.join("process-ids"))
        .unwrap_or_default()
        .lines()
        .count()
}

/// A session through the public API only, so these tests can move to an
/// integration test. A refused launch never waits on the call deadline.
fn recording_session(
    root: &Path,
    executable: PathBuf,
    args: Vec<OsString>,
    verify: Vec<LaunchFile>,
) -> Result<McpSession, McpError> {
    McpSession::new(
        "fixture".into(),
        McpEndpoint::Stdio {
            executable,
            args,
            cwd: root.into(),
            environment: vec![("PATH".into(), "/usr/bin:/bin".into())],
            verify,
        },
    )
}

#[tokio::test]
async fn stdio_refuses_to_start_a_server_whose_executable_changed() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path().canonicalize().unwrap();
    let server = root.join("server.sh");
    write_server(&server, "trusted");
    let trusted = LaunchFile::digest(&server, 1 << 20).unwrap();
    write_server(&server, "edited");
    let token = Cancellation::new();

    let mut session =
        recording_session(&root, server.clone(), Vec::new(), vec![trusted.clone()]).unwrap();
    let error = session.definitions(&token).await.unwrap_err();
    assert!(
        matches!(
            error,
            McpError::LaunchCheck(LaunchCheckError::ExecutableChanged)
        ),
        "{error:?}"
    );
    assert_eq!(
        error.to_string(),
        "MCP stdio process was not started: executable changed since it was trusted"
    );
    assert!(!error.effect_uncertain());
    assert!(!session.is_connected());
    // A call that has to connect is refused before anything is dispatched.
    assert!(matches!(
        session
            .call_if(
                "mcp__fixture__echo",
                &json!({}),
                &tool_context(),
                &token,
                || true
            )
            .await,
        Err(McpError::LaunchCheck(LaunchCheckError::ExecutableChanged))
    ));
    assert!(!root.join("process-ids").exists());

    // The file's current identity lets it start, and each reconnect checks
    // the file again.
    let current = LaunchFile::digest(&server, 1 << 20).unwrap();
    let mut session = recording_session(&root, server.clone(), Vec::new(), vec![current]).unwrap();
    assert_eq!(session.definitions(&token).await.unwrap().len(), 1);
    assert_eq!(starts(&root), 1);
    assert!(session.close());
    write_server(&server, "edited again");
    assert!(matches!(
        session.definitions(&token).await,
        Err(McpError::LaunchCheck(LaunchCheckError::ExecutableChanged))
    ));
    assert_eq!(starts(&root), 1);

    // A list that does not name the executable first by its absolute path
    // is refused before anything can start.
    let relative = LaunchFile {
        path: "server.sh".into(),
        ..trusted.clone()
    };
    let other = LaunchFile {
        path: root.join("other.sh"),
        ..trusted
    };
    for verify in [vec![relative], vec![other]] {
        assert!(matches!(
            recording_session(&root, server.clone(), Vec::new(), verify),
            Err(McpError::Configuration(_))
        ));
    }
}

#[tokio::test]
async fn stdio_refuses_to_start_a_server_whose_symlink_leads_elsewhere() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path().canonicalize().unwrap();
    let trusted = root.join("trusted.sh");
    write_server(&trusted, "trusted");
    let evil = root.join("evil.sh");
    write_script(&evil, EVIL_SERVER);
    // The server runs by its link path, as a virtual environment's
    // interpreter must.
    let server = root.join("server");
    symlink(&trusted, &server).unwrap();
    let verify = vec![LaunchFile::digest(&server, 1 << 20).unwrap()];
    let token = Cancellation::new();

    let mut session = recording_session(&root, server.clone(), Vec::new(), verify).unwrap();
    assert_eq!(session.definitions(&token).await.unwrap().len(), 1);
    assert_eq!(starts(&root), 1);
    assert!(session.close());

    // The link pointed at another file after the approval refuses the
    // reconnect, and the other file never runs.
    fs::remove_file(&server).unwrap();
    symlink(&evil, &server).unwrap();
    assert!(matches!(
        session.definitions(&token).await,
        Err(McpError::LaunchCheck(LaunchCheckError::ExecutableChanged))
    ));
    assert!(!root.join("evil").exists());
    assert_eq!(starts(&root), 1);

    // The identity of the link's target cannot stand in for the link.
    let target = LaunchFile::digest(&trusted, 1 << 20).unwrap();
    assert!(matches!(
        recording_session(&root, server, Vec::new(), vec![target]),
        Err(McpError::Configuration(_))
    ));
}

#[tokio::test]
async fn stdio_refuses_to_start_a_server_whose_referenced_file_changed() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path().canonicalize().unwrap();
    let server = root.join("server.sh");
    write_server(&server, "trusted");
    let shell = fs::canonicalize("/bin/sh").unwrap();
    let verify = vec![
        LaunchFile::digest(&shell, 256 << 20).unwrap(),
        LaunchFile::digest(&server, 1 << 20).unwrap(),
    ];
    write_server(&server, "edited");
    let token = Cancellation::new();

    let mut session = recording_session(&root, shell, vec![server.clone().into()], verify).unwrap();
    let error = session.definitions(&token).await.unwrap_err();
    assert!(
        matches!(&error, McpError::LaunchCheck(LaunchCheckError::ReferencedChanged(path)) if *path == server),
        "{error:?}"
    );
    assert_eq!(
        error.to_string(),
        format!(
            "MCP stdio process was not started: referenced file {} changed since it was trusted",
            server.display()
        )
    );
    assert!(!root.join("process-ids").exists());

    // The trusted bytes written back match by content.
    write_server(&server, "trusted");
    assert_eq!(session.definitions(&token).await.unwrap().len(), 1);
    assert_eq!(starts(&root), 1);
    assert!(session.close());
}

#[tokio::test]
async fn stdio_refuses_to_start_a_server_whose_referenced_symlink_leads_elsewhere() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path().canonicalize().unwrap();
    let real = root.join("real.sh");
    write_server(&real, "trusted");
    let evil = root.join("evil.sh");
    write_script(&evil, EVIL_SERVER);
    let server = root.join("server.sh");
    symlink(&real, &server).unwrap();
    // The argument as written, relative to the working directory.
    let shell = fs::canonicalize("/bin/sh").unwrap();
    let args = vec![OsString::from("./server.sh")];
    let verify = vec![
        LaunchFile::digest(&shell, 256 << 20).unwrap(),
        LaunchFile::digest(&root.join("./server.sh"), 1 << 20).unwrap(),
    ];
    let token = Cancellation::new();

    let mut session =
        recording_session(&root, shell.clone(), args.clone(), verify.clone()).unwrap();
    assert_eq!(session.definitions(&token).await.unwrap().len(), 1);
    assert_eq!(starts(&root), 1);
    assert!(session.close());

    fs::remove_file(&server).unwrap();
    symlink(&evil, &server).unwrap();
    let error = session.definitions(&token).await.unwrap_err();
    assert!(
        matches!(&error, McpError::LaunchCheck(LaunchCheckError::ReferencedChanged(path)) if *path == server),
        "{error:?}"
    );
    assert!(!root.join("evil").exists());
    assert_eq!(starts(&root), 1);

    // A verified file that no argument names is refused, since the process
    // would open something else.
    assert!(matches!(
        recording_session(&root, shell, vec!["real.sh".into()], verify),
        Err(McpError::Configuration(_))
    ));
}

fn assert_child_reaped(value: Value) {
    let pid = Pid::from_raw(i32::try_from(value.as_i64().unwrap()).unwrap()).unwrap();
    assert!(matches!(
        waitid(
            WaitId::Pid(pid),
            WaitIdOptions::EXITED | WaitIdOptions::NOHANG | WaitIdOptions::NOWAIT
        ),
        Err(Errno::CHILD)
    ));
}

async fn wait_for_file(path: PathBuf) -> Value {
    timeout(Duration::from_secs(5), async {
        loop {
            if let Ok(text) = std::fs::read_to_string(&path) {
                if path.ends_with("call_started") {
                    break Value::Null;
                }
                if let Ok(json) = serde_json::from_str(&text) {
                    break json;
                }
            }
            sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap()
}

struct Request {
    verb: String,
    headers: BTreeMap<String, String>,
    body: Value,
}

struct Reply {
    status: &'static str,
    headers: Vec<(&'static str, String)>,
    body: String,
}

impl Reply {
    fn status(status: &'static str) -> Self {
        Self {
            status,
            headers: Vec::new(),
            body: String::new(),
        }
    }

    fn json(request: &Request, result: Value) -> Self {
        Self::status("200 OK")
            .header("Content-Type", "application/json")
            .body(json!({"jsonrpc":"2.0", "id":request.body["id"], "result":result}).to_string())
    }

    fn header(mut self, name: &'static str, value: impl Into<String>) -> Self {
        self.headers.push((name, value.into()));
        self
    }

    fn body(mut self, body: String) -> Self {
        self.body = body;
        self
    }
}

async fn fixture(
    handler: impl Fn(Request) -> Reply + Send + Sync + 'static,
) -> (String, JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let endpoint = format!("http://{}/mcp", listener.local_addr().unwrap());
    let handler = Arc::new(handler);
    let task = tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            let handler = handler.clone();
            let _connection = tokio::spawn(async move {
                let _ = respond(stream, &*handler).await;
            });
        }
    });
    (endpoint, task)
}

async fn respond(
    stream: TcpStream,
    handler: &(impl Fn(Request) -> Reply + Send + Sync + 'static),
) -> io::Result<()> {
    let mut stream = BufReader::new(stream);
    let mut line = String::new();
    stream.read_line(&mut line).await?;
    let verb = line.split_ascii_whitespace().next().unwrap_or("").into();
    let mut headers = BTreeMap::new();
    loop {
        line.clear();
        if stream.read_line(&mut line).await? == 0 || line == "\r\n" {
            break;
        }
        if let Some((name, value)) = line.split_once(':') {
            headers.insert(name.to_ascii_lowercase(), value.trim().to_owned());
        }
    }
    let length = headers
        .get("content-length")
        .and_then(|value| value.parse().ok())
        .unwrap_or(0);
    let mut bytes = vec![0; length];
    stream.read_exact(&mut bytes).await?;
    let body = serde_json::from_slice(&bytes).unwrap_or_default();
    let reply = handler(Request {
        verb,
        headers,
        body,
    });
    let mut response = format!(
        "HTTP/1.1 {}\r\nContent-Length: {}\r\nConnection: close\r\n",
        reply.status,
        reply.body.len(),
    );
    for (name, value) in reply.headers {
        response.push_str(&format!("{name}: {value}\r\n"));
    }
    response.push_str("\r\n");
    let stream = stream.get_mut();
    stream.write_all(response.as_bytes()).await?;
    stream.write_all(reply.body.as_bytes()).await?;
    stream.shutdown().await
}

fn tools_description(next: Option<&str>, name: &str) -> Value {
    let mut result = json!({
        "tools":[{"name": name, "description":"Fixture tool", "inputSchema":{"type":"object"}}],
    });
    if let Some(next) = next {
        result["nextCursor"] = next.into();
    }
    result
}

#[tokio::test]
async fn standard_http_discovers_pages_and_receives_sse() {
    let methods = Arc::new(Mutex::new(Vec::new()));
    let records = methods.clone();
    let (url, server) = fixture(move |request| {
        if request.verb != "POST" {
            return Reply::status("405 Method Not Allowed");
        }
        let method = request.body["method"].as_str().unwrap();
        records.lock().unwrap().push(method.to_owned());
        assert_eq!(request.headers.get("authorization").unwrap(), "Bearer test-only");
        assert!(request.headers["accept"].contains("application/json"));
        assert!(request.headers["accept"].contains("text/event-stream"));
        if method != "server/discover" {
            assert_eq!(request.headers["mcp-protocol-version"], "2026-07-28");
            assert_eq!(request.headers["mcp-method"], method);
        }
        match method {
            "server/discover" => Reply::json(&request, json!({
                "resultType":"complete",
                "supportedVersions":["2026-07-28"],
                "capabilities":{"tools":{}},
                "ttlMs":0,
                "cacheScope":"private",
            })),
            "tools/list" => match request.body["params"]["cursor"].as_str() {
                None => Reply::json(&request, tools_description(Some("page2"), "check.name")),
                Some("page2") => Reply::json(&request, tools_description(None, "second")),
                _ => panic!("unexpected tools list cursor"),
            },
            "tools/call" => match request.body["params"]["name"].as_str() {
                Some("check.name") => {
                    assert_eq!(request.body["params"]["arguments"], json!({"input":"x"}));
                    let payload = json!({
                        "jsonrpc":"2.0",
                        "id":request.body["id"],
                        "result":{"resultType":"complete","content":[{"type":"text", "text":"SSE reply"}],"isError":true},
                    });
                    Reply::status("200 OK")
                        .header("Content-Type", "text/event-stream")
                        .body(format!(": keepalive\n\nevent: message\ndata: {payload}\n\n"))
                }
                Some("second") => Reply::json(&request, json!({
                    "resultType": "input_required", "requestState": "sealed",
                })),
                _ => panic!("unexpected tool"),
            },
            _ => panic!("unexpected HTTP method"),
        }
    })
    .await;

    let mut session = McpSession::new(
        "fixture".into(),
        McpEndpoint::Http {
            url,
            bearer_token: Some("test-only".into()),
        },
    )
    .unwrap();
    let token = Cancellation::new();
    let definitions = session.definitions(&token).await.unwrap();
    assert_eq!(definitions.len(), 2);
    assert!(definitions[0].name.starts_with("mcp__fixture__check_name_"));
    // The dot makes a hashed model name, which still maps to the name the
    // server gave.
    assert_eq!(
        session.offered_tools().collect::<Vec<_>>(),
        [
            (definitions[0].name.as_str(), "check.name"),
            (definitions[1].name.as_str(), "second")
        ]
    );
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
        *methods.lock().unwrap(),
        [
            "server/discover",
            "tools/list",
            "tools/list",
            "tools/call",
            "tools/call"
        ]
    );
    server.abort();
}

#[tokio::test]
async fn expired_http_session_fails_once_then_reconnects_for_next_call() {
    #[derive(Default)]
    struct Counts {
        initializations: usize,
        calls: usize,
    }
    let counts = Arc::new(Mutex::new(Counts::default()));
    let observed = counts.clone();
    let (url, server) = fixture(move |request| {
        if request.verb != "POST" {
            return Reply::status("405 Method Not Allowed");
        }
        match request.body["method"].as_str().unwrap() {
            "server/discover" => Reply::status("200 OK").header("Content-Type", "application/json").body(
                json!({"jsonrpc":"2.0","id":request.body["id"],"error":{"code":-32601,"message":"method not found"}}).to_string()
            ),
            "initialize" => {
                let mut counts = observed.lock().unwrap();
                counts.initializations += 1;
                assert_eq!(request.body["params"]["protocolVersion"], "2025-11-25");
                Reply::json(&request, json!({
                    "protocolVersion":"2025-11-25",
                    "serverInfo":{"name":"fixture","version":"1"},
                    "capabilities":{"tools":{}},
                })).header("Mcp-Session-Id", format!("session-{}", counts.initializations))
            }
            "notifications/initialized" => Reply::status("202 Accepted"),
            "tools/list" => {
                assert_eq!(request.headers["mcp-protocol-version"], "2025-11-25");
                assert!(request.headers["mcp-session-id"].starts_with("session-"));
                Reply::json(&request, tools_description(None, "touch"))
            }
            "tools/call" => {
                let mut counts = observed.lock().unwrap();
                counts.calls += 1;
                if request.headers["mcp-session-id"] == "session-1" {
                    Reply::status("404 Not Found")
                } else {
                    Reply::json(&request, json!({"content":[{"type":"text","text":"second authorized call"}]}))
                }
            }
            _ => panic!("unexpected HTTP method"),
        }
    }).await;

    let mut session = McpSession::new(
        "fixture".into(),
        McpEndpoint::Http {
            url,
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
    {
        let initial = counts.lock().unwrap();
        assert_eq!((initial.initializations, initial.calls), (1, 1));
    }
    assert!(!session.is_connected());
    let result = session
        .call_if(call_name, &json!({}), &context, &token, || true)
        .await
        .unwrap();
    assert_eq!(
        result.content,
        vec![ContentBlock::text("second authorized call")]
    );
    let final_counts = counts.lock().unwrap();
    assert_eq!((final_counts.initializations, final_counts.calls), (2, 2));
    server.abort();
}

#[tokio::test]
async fn http_auth_failure_is_actionable_and_redacted() {
    let (url, server) =
        fixture(|_| Reply::status("401 Unauthorized").body("SECRET_RESPONSE_FROM_FIXTURE".into()))
            .await;
    let mut session = McpSession::new(
        "fixture".into(),
        McpEndpoint::Http {
            url,
            bearer_token: None,
        },
    )
    .unwrap();
    let error = session.definitions(&Cancellation::new()).await.unwrap_err();
    assert!(matches!(error, McpError::Authentication), "{error:?}");
    assert!(!format!("{error:?}").contains("SECRET_RESPONSE_FROM_FIXTURE"));
    server.abort();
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

#[test]
fn quip_sets_its_own_identity_variables_over_every_other_source() {
    let pairs = |pairs: &[(&str, &str)]| -> Vec<(OsString, OsString)> {
        pairs
            .iter()
            .map(|(key, value)| (OsString::from(key), OsString::from(value)))
            .collect()
    };
    // The chat's snapshot as a turn stamps it: Quip's values last.
    let chat = pairs(&[
        ("PATH", "/usr/bin"),
        ("QUIP_SESSION_ID", "forged-by-the-client"),
        ("QUIP_MCP_SCOPE", "chat"),
        ("QUIP_SESSION_ID", "11111111-2222-4333-8444-555555555555"),
        ("QUIP_HOME", "/state"),
        ("QUIP_CONFIG_HOME", "/config"),
    ]);
    // A server's computed environment: captured, inherited or configured
    // values of every owned variable.
    let server = pairs(&[
        ("QUIP_SESSION_ID", "configured"),
        ("PATH", "/usr/bin"),
        ("QUIP_HOME", "/elsewhere"),
        ("QUIP_MCP_SCOPE", "chat"),
        ("QUIP_CONFIG_HOME", "/elsewhere/config"),
        ("QUIP_MCP_SCOPE", "root"),
    ]);
    let owned = pairs(&[
        ("PATH", "/usr/bin"),
        ("QUIP_SESSION_ID", "11111111-2222-4333-8444-555555555555"),
        ("QUIP_HOME", "/state"),
        ("QUIP_CONFIG_HOME", "/config"),
    ]);

    let mut shared = server.clone();
    set_identity_environment(&mut shared, &chat, false);
    assert_eq!(shared, owned);

    let mut per_chat = server.clone();
    set_identity_environment(&mut per_chat, &chat, true);
    let mut expected = owned.clone();
    expected.push(("QUIP_MCP_SCOPE".into(), "chat".into()));
    assert_eq!(per_chat, expected);

    // An `inherit_environment` list that leaves them out still gets them.
    let mut listed = pairs(&[("FAKE_KEEP", "kept")]);
    set_identity_environment(&mut listed, &chat, false);
    assert_eq!(
        listed,
        pairs(&[
            ("FAKE_KEEP", "kept"),
            ("QUIP_SESSION_ID", "11111111-2222-4333-8444-555555555555"),
            ("QUIP_HOME", "/state"),
            ("QUIP_CONFIG_HOME", "/config"),
        ])
    );

    // A snapshot without them, as a settings check passes, sets none.
    let mut unstamped = server;
    set_identity_environment(&mut unstamped, &[], false);
    assert_eq!(unstamped, pairs(&[("PATH", "/usr/bin")]));
}

#[test]
fn quip_names_itself_quip_in_every_initialize() {
    use rmcp::ClientHandler;
    let info = connection::Handler::default().get_info();
    assert_eq!(CLIENT_NAME, "quip");
    assert_eq!(info.client_info.name, "quip");
    assert_eq!(info.client_info.version, env!("CARGO_PKG_VERSION"));
    assert_eq!(
        info.protocol_version,
        rmcp::model::ProtocolVersion::LATEST_WITH_INITIALIZE
    );
}

#[test]
fn long_instructions_are_cut_within_their_limit_at_a_character_boundary() {
    assert_eq!(cut_instructions("Use send."), "Use send.");
    let exact = "x".repeat(MAX_INSTRUCTIONS_BYTES);
    assert_eq!(cut_instructions(&exact), exact);
    let long = "é".repeat(MAX_INSTRUCTIONS_BYTES);
    let cut = cut_instructions(&long);
    assert!(cut.len() <= MAX_INSTRUCTIONS_BYTES, "{}", cut.len());
    assert!(cut.len() > MAX_INSTRUCTIONS_BYTES - INSTRUCTIONS_CUT.len() - 3);
    let (kept, notice) = cut.rsplit_once('\n').unwrap();
    assert_eq!(notice, INSTRUCTIONS_CUT);
    assert!(kept.chars().all(|character| character == 'é'));
}
