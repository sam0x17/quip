use super::*;

fn result(id: u64, result: Value) -> Value {
    json!({"jsonrpc":"2.0","id":id,"result":result})
}
fn ready() -> Value {
    result(
        1,
        json!({"protocolVersion":1,"agentCapabilities":{"sessionCapabilities":{"list":{}},"loadSession":true}}),
    )
}

fn page() -> Value {
    result(
        2,
        json!({"sessions":[{"sessionId":"chat","cwd":"/project","title":"One\nline"}]}),
    )
}

fn update(id: &str) -> Value {
    json!({"jsonrpc":"2.0","method":"session/update","params":{"sessionId":id,"update":{
        "sessionUpdate":"user_message_chunk","content":{"type":"text","text":"Hello!"}
    }}})
}

async fn replay(stream: Vec<Value>, selection: Selection<'_>) -> (Result<Output>, Vec<Value>) {
    let mut input = Vec::new();
    for item in stream {
        serde_json::to_writer(&mut input, &item).unwrap();
        input.push(b'\n');
    }
    let mut client = Client {
        input: input.as_slice(),
        output: Vec::new(),
        sequence: 0,
        secrets: KnownSecrets::default(),
        remaining: MAX_TRANSCRIPT_BYTES,
    };
    let result = client.read("/project", selection).await;
    let requests = serde_json::Deserializer::from_slice(&client.output)
        .into_iter()
        .collect::<serde_json::Result<_>>()
        .unwrap();
    (result, requests)
}

#[tokio::test]
async fn loads_only_the_selected_workspace_and_never_prompts() {
    let mut last = page();
    last["id"] = json!(3);
    let (output, calls) = replay(
        vec![
            ready(),
            result(2, json!({"sessions":[],"nextCursor":"more"})),
            last,
            update("chat"),
            result(4, json!({})),
        ],
        Selection::Load("chat"),
    )
    .await;
    let Output::Load(bytes) = output.unwrap() else {
        panic!()
    };
    assert_eq!(
        quip_external_session::antigravity::decode(&bytes)
            .unwrap()
            .turns,
        1
    );
    let methods: Vec<_> = calls
        .iter()
        .map(|c| c["method"].as_str().unwrap())
        .collect();
    assert_eq!(
        methods,
        ["initialize", "session/list", "session/list", "session/load"]
    );
    assert_eq!(calls[0]["params"]["clientCapabilities"], json!({}));
    assert_eq!(calls[2]["params"]["cursor"], "more");
    assert_eq!(
        calls[3]["params"],
        json!({"cwd":"/project","sessionId":"chat","mcpServers":[]})
    );
    let (list, calls) = replay(vec![ready(), page()], Selection::List(1)).await;
    let Output::List(items) = list.unwrap() else {
        panic!()
    };
    assert_eq!(items[0].title.as_deref(), Some("One line"));
    assert_eq!(calls.len(), 2);
}

#[tokio::test]
async fn rejects_missing_replay_capability_and_wrong_workspace() {
    let mut denied = ready();
    denied["result"]["agentCapabilities"]["loadSession"] = json!(false);
    let (err, calls) = replay(vec![denied], Selection::Load("chat")).await;
    assert!(err.is_err());
    assert_eq!(calls.len(), 1);
    let mut elsewhere = page();
    elsewhere["result"]["sessions"][0]["cwd"] = json!("/private");
    let (err, calls) = replay(vec![ready(), elsewhere], Selection::Load("chat")).await;
    assert!(err.is_err());
    assert_eq!(calls.len(), 2);
}

#[tokio::test]
async fn refuses_partial_or_mixed_replay_and_client_actions_without_echoing_contents() {
    for extra in [
        vec![update("different"), result(3, json!({}))],
        vec![update("chat")],
        vec![update("chat"), result(4, json!({}))],
        vec![
            json!({"jsonrpc":"2.0","id":4,"method":"fs/read_text_file","params":{"path":"private"}}),
        ],
        vec![json!({"jsonrpc":"2.0","id":3,"error":{"code":-32000,"message":"private"}})],
    ] {
        let mut stream = vec![ready(), page()];
        stream.extend(extra);
        let (out, calls) = replay(stream, Selection::Load("chat")).await;
        assert!(!out.err().unwrap().to_string().contains("private"));
        assert_eq!(calls.len(), 3);
    }
}

#[tokio::test]
async fn bounds_frame_bytes_and_repeated_cursors() {
    let mut client = Client {
        input: b"truncated".as_slice(),
        output: Vec::new(),
        sequence: 0,
        secrets: KnownSecrets::default(),
        remaining: 4,
    };
    let err = client
        .read("/project", Selection::List(5))
        .await
        .err()
        .unwrap();
    assert_eq!(err.to_string(), LIMIT);
    assert_eq!(
        err.downcast_ref::<CliExit>().unwrap().code(),
        ExitCode::Blocked
    );
    let repeated = json!({"sessions":[],"nextCursor":"same"});
    let (out, calls) = replay(
        vec![ready(), result(2, repeated.clone()), result(3, repeated)],
        Selection::List(5),
    )
    .await;
    assert!(out.is_err());
    assert_eq!(calls.len(), 3);
}

#[tokio::test]
async fn stops_a_silent_process_on_timeout() {
    let mut cmd = Command::new("/bin/sh");
    cmd.args(["-c", "while read -r line; do :; done"])
        .env_clear();
    let err = run(
        cmd,
        "/project",
        Selection::List(1),
        Duration::from_millis(70),
        KnownSecrets::default(),
    )
    .await
    .err()
    .unwrap();
    assert!(err.to_string().contains("Timed out"));
}

#[test]
fn never_searches_the_source_workspace_via_empty_or_relative_path_entries() {
    use std::os::unix::fs::PermissionsExt;
    let bin = tempfile::tempdir().unwrap();
    let agy = bin.path().join("agy");
    std::fs::write(&agy, "#!/bin/sh\nexit 1\n").unwrap();
    std::fs::set_permissions(&agy, std::fs::Permissions::from_mode(0o700)).unwrap();
    let path = format!(":./bin:{}:.", bin.path().display());
    let cmd = client_command(path.as_ref()).unwrap();
    assert_eq!(cmd.as_std().get_program(), agy);
    assert_eq!(
        cmd.as_std()
            .get_envs()
            .find(|(k, _)| *k == "PATH")
            .unwrap()
            .1,
        Some(bin.path().as_os_str())
    );
    assert!(client_command(".:../bin:".as_ref()).is_err());
}

#[tokio::test]
async fn cancelling_a_replay_stops_the_worker_even_when_the_leader_exited() {
    let home = tempfile::tempdir().unwrap();
    let started = home.path().join("waiting");
    let escaped = home.path().join("escaped");
    let mut cmd = Command::new("/bin/sh");
    // The worker keeps the protocol pipe open after the launcher exits.
    // Bound its lifetime even if cancellation regresses.
    cmd.args([
        "-c",
        "read -r request; (trap '' TERM; touch waiting; sleep 1; touch escaped) & exit 0",
    ])
    .env_clear()
    .env("PATH", "/usr/bin:/bin")
    .current_dir(home.path());
    {
        let read = run(
            cmd,
            "/project",
            Selection::List(1),
            Duration::from_secs(15),
            KnownSecrets::default(),
        );
        tokio::pin!(read);
        tokio::select! {
            _ = &mut read => panic!("worker must hold the protocol open"),
            outcome=timeout(Duration::from_secs(5),async {
                while !started.exists(){ tokio::time::sleep(Duration::from_millis(10)).await; }
            }) => outcome.unwrap(),
        }
    }
    tokio::time::sleep(Duration::from_millis(1200)).await;
    assert!(!escaped.exists());
}

#[tokio::test]
async fn scrubs_the_whole_replay_before_preview_or_storage() {
    let secret = "example-credential-never-save";
    let mut source = Vec::new();
    let mut frames = vec![ready(), page()];
    for s in ["Check ", "example-credential-", "never-save"] {
        let mut frame = update("chat");
        frame["params"]["update"]["content"]["text"] = json!(s);
        frames.push(frame);
    }
    frames.push(json!({"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"chat","update":{
        "sessionUpdate":"tool_call","title":"Check","name":secret,"toolCallId":"t","status":"completed","content":[
        {"type":"content","content":{"type":"text","text":secret}}]
    }}}));
    frames.push(result(3, json!({})));
    for item in frames {
        serde_json::to_writer(&mut source, &item).unwrap();
        source.push(b'\n');
    }
    let mut client = Client {
        input: source.as_slice(),
        output: Vec::new(),
        sequence: 0,
        remaining: MAX_TRANSCRIPT_BYTES,
        secrets: KnownSecrets::from_vars([("TEST_TOKEN", secret)]),
    };
    let Output::Load(bytes) = client
        .read("/project", Selection::Load("chat"))
        .await
        .unwrap()
    else {
        panic!()
    };
    assert!(!std::str::from_utf8(&bytes).unwrap().contains(secret));
    assert_eq!(
        quip_external_session::antigravity::decode(&bytes)
            .unwrap()
            .redactions,
        3
    );
}

#[test]
fn workspace_consent_rejects_sensitive_paths_and_directory_replacement() {
    let dir = tempfile::tempdir().unwrap();
    let value = "canary-private-folder";
    let sensitive = dir.path().join(value);
    std::fs::create_dir(&sensitive).unwrap();
    let secrets = KnownSecrets::from_vars([("TEST_API_TOKEN", value)]);
    let error = Workspace::checked(&sensitive, secrets).err().unwrap();
    assert!(!error.to_string().contains(value));
    assert_eq!(
        error.downcast_ref::<CliExit>().unwrap().code(),
        ExitCode::Blocked
    );

    let path = dir.path().join("original");
    std::fs::create_dir(&path).unwrap();
    let selected = Workspace::checked(&path, KnownSecrets::default()).unwrap();
    selected.verify().unwrap();
    std::fs::rename(&path, dir.path().join("moved")).unwrap();
    std::fs::create_dir(&path).unwrap();
    let mut cmd = Command::new("agy");
    let error = selected.bind(&mut cmd).unwrap_err();
    assert!(error.to_string().contains("workspace changed"));
    assert!(cmd.as_std().get_current_dir().is_none());
}

#[tokio::test]
async fn a_missing_session_has_the_same_exit_before_and_during_load() {
    for (id, extra) in [
        ("absent", None),
        (
            "chat",
            Some(json!({
                "jsonrpc":"2.0","id":3,"error":{"code":-32002,"message":"private"}
            })),
        ),
    ] {
        let mut stream = vec![ready(), page()];
        stream.extend(extra);
        let (output, _) = replay(stream, Selection::Load(id)).await;
        let error = output.err().unwrap();
        assert_eq!(
            error.downcast_ref::<CliExit>().unwrap().code(),
            ExitCode::NotFound
        );
        assert!(!error.to_string().contains("private"));
    }
}

#[tokio::test]
async fn listing_hides_credentials_before_joining_lines_and_shortening_titles() {
    let value = "first-private-part\n  second-private-part";
    let mut data = page();
    data["result"]["sessions"][0]["title"] = json!(format!("Review {value} now"));
    data["result"]["sessions"][0]["updatedAt"] = json!("other-cut");
    let input = format!("{}\n{data}\n", ready());
    let mut client = Client {
        input: input.as_bytes(),
        output: Vec::new(),
        sequence: 0,
        secrets: KnownSecrets::from_vars([
            ("FIRST_TOKEN", value),
            ("SECOND_TOKEN", "other-cut-credential"),
        ]),
        remaining: MAX_TRANSCRIPT_BYTES,
    };
    let Output::List(rows) = client.read("/project", Selection::List(5)).await.unwrap() else {
        panic!();
    };
    let serialized = serde_json::to_string(&rows).unwrap();
    assert!(serialized.contains("Review"));
    assert!(!serialized.contains("private-part"));
    assert!(!serialized.contains("other-cut"));
}
