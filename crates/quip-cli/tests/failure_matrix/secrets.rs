//! Complement environment_privacy's resource, socket and transfer checks with
//! a snapshot-backed HTTP credential, crash recovery and explicit disclosure.
use super::{
    environment::{boot, capture, stop, turn},
    journal::client,
    tools::tools,
    *,
};
use quip_runtime::{AuthReference, Settings, SettingsStore, settings::McpServerSettings};
use quip_test_support::{
    canary::{Canary, SecretScan},
    mcp::{FakeMcpHttp, HttpScript},
    provider::FakeProvider,
    sse,
    store_oracle::consistent,
};
use quip_types::{
    ClientAction, ClientRequest, CommandId, PROTOCOL_VERSION, ServerResponse, ServerResult,
};
use serde_json::json;

fn output(scan: SecretScan, label: &str, result: Output) -> SecretScan {
    assert!(result.status.success(), "{label} failed");
    scan.bytes(format!("{label} stdout"), result.stdout)
        .bytes(format!("{label} stderr"), result.stderr)
}

// In addition to the raw pages, read complete values through SQLite. A byte
// scan alone cannot see a credential spanning an overflow page.
fn journal_values(dirs: &RuntimeDirs) -> Vec<u8> {
    use rusqlite::{Connection, OpenFlags, types::ValueRef};
    let db = Connection::open_with_flags(
        dirs.state.join("journal.sqlite3"),
        OpenFlags::SQLITE_OPEN_READ_ONLY,
    )
    .unwrap();
    let mut tables = db
        .prepare("SELECT name FROM sqlite_schema WHERE type='table'")
        .unwrap();
    let mut values = Vec::new();
    for row in tables.query_map([], |row| row.get::<_, String>(0)).unwrap() {
        let name = row.unwrap().replace('"', "\"\"");
        let mut query = db.prepare(&format!("SELECT * FROM \"{name}\"")).unwrap();
        let count = query.column_count();
        let mut rows = query.query([]).unwrap();
        while let Some(row) = rows.next().unwrap() {
            for column in 0..count {
                if let ValueRef::Text(value) | ValueRef::Blob(value) = row.get_ref(column).unwrap()
                {
                    values.extend_from_slice(value);
                    values.push(0);
                }
            }
        }
    }
    assert!(!values.is_empty());
    values
}

fn scan_home(dirs: &RuntimeDirs, secrets: &[Canary]) {
    let raw = SecretScan::new()
        .dir(dirs.path())
        .exclude(dirs.state.join("environments"));
    let hits = raw.hits(secrets);
    assert!(hits.is_empty(), "credential found on disk: {hits:?}");
    SecretScan::new()
        .bytes("journal rows", journal_values(dirs))
        .assert_absent(secrets);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn environment_canaries_never_reach_logs_ipc_model_context_or_exports() {
    let dirs = RuntimeDirs::new("bearer");
    let secrets = [
        Canary::new("plain"),
        Canary::with_suffix("encoded", "+/= &\"\\"),
        Canary::new("token"),
    ];
    let token = &secrets[2];
    let server = FakeMcpHttp::start(
        HttpScript::new("catalog")
            .tool("list", json!({"type":"object"}))
            .require_bearer(&token.value),
    )
    .await;
    let mut settings = Settings::default();
    settings.mcp.servers.insert(
        "catalog".into(),
        McpServerSettings::StreamableHttp {
            enabled: true,
            url: server.url(),
            auth: Some(AuthReference::Environment {
                name: token.name.clone(),
            }),
            connection_scope: Default::default(),
        },
    );
    SettingsStore::open(&dirs.config)
        .unwrap()
        .initialize(settings)
        .unwrap();
    let provider = FakeProvider::start(vec![
        sse::reply_then_tool("before", "mcp__catalog__list", json!({})),
        sse::answer("First response."),
        sse::reply_then_tool("after", "mcp__catalog__list", json!({})),
        sse::answer("Second response."),
    ])
    .await;
    let mut first = boot(&dirs, &provider, "A").await;
    let (chat, created) = capture(&dirs, &secrets);
    let mut scan = output(SecretScan::new(), "new chat", created);
    let mut rpc = client(&dirs).await;
    let run_id = turn(&mut rpc, &chat).await;
    let calls = tools(&mut rpc, run_id).await;
    assert_eq!(calls.len(), 1);
    assert!(!calls[0].outcome.as_ref().unwrap().is_error);
    assert_eq!(server.calls().len(), 1);
    drop(rpc);
    first.sigkill();
    scan_home(&dirs, &secrets);

    let mut second = boot(&dirs, &provider, "B").await;
    let id = chat.id.to_string();
    let printed = run(
        cli(&dirs).args(["--json", "--session", &id, "Check again."]),
        &[],
    );
    assert!(String::from_utf8_lossy(&printed.stdout).contains("Second response."));
    scan = output(scan, "JSON turn after restart", printed);
    assert_eq!(server.calls().len(), 2);

    let completed = run_id.to_string();
    for args in [
        &["session", "history", id.as_str()][..],
        &["run", "show", &completed],
        &["run", "uncertain-effects", "--session", &id],
        &["session", "export", &id, "chat.jsonl"],
        &["session", "export", &id, "chat.html"],
    ] {
        scan = output(scan, &args.join(" "), run(cli(&dirs).args(args), &[]));
    }
    for export in ["chat.jsonl", "chat.html"] {
        assert!(std::fs::metadata(dirs.cwd.join(export)).unwrap().len() > 0);
    }
    let mut input = serde_json::to_vec(&ClientRequest {
        version: PROTOCOL_VERSION,
        request_id: CommandId::new(),
        action: ClientAction::GetSession {
            session_id: chat.id,
        },
    })
    .unwrap();
    input.push(b'\n');
    let raw = run(cli(&dirs).args(["rpc", "--raw-ipc"]), &input);
    let response: ServerResponse = serde_json::from_slice(&raw.stdout).unwrap();
    assert!(matches!(response.result, Ok(ServerResult::Session(session)) if session.id == chat.id));
    scan = output(scan, "session RPC", raw);
    stop(&mut second).await;

    let expected = format!("Bearer {}", token.value);
    let requests = server.finish().await;
    assert!(!requests.is_empty());
    for mut req in requests {
        let mut auth = 0;
        req.headers.retain(|(name, value)| {
            if !name.eq_ignore_ascii_case("authorization") {
                return true;
            }
            assert!(value == &expected);
            auth += 1;
            false
        });
        assert_eq!(auth, 1);
        scan = scan
            .bytes("MCP target", req.target.into_bytes())
            .bytes("MCP headers", serde_json::to_vec(&req.headers).unwrap())
            .bytes("MCP body", req.body);
    }
    for req in provider.http().requests() {
        scan = scan
            .bytes("model target", req.target.into_bytes())
            .bytes("model headers", serde_json::to_vec(&req.headers).unwrap())
            .bytes("model body", req.body);
    }
    assert_eq!(provider.finish().await.len(), 4);
    scan.assert_absent(&secrets);
    scan_home(&dirs, &secrets);
    consistent(&dirs.state.join("journal.sqlite3"));
}

#[tokio::test]
async fn an_explicit_shell_echo_preserves_ordinary_text_and_redacts_a_token() {
    let dirs = RuntimeDirs::new("echo");
    let visible = Canary::new("visible");
    let token = Canary::new("token");
    let command = format!("printf '%s\\n' \"${}\" \"${}\"", visible.name, token.name);
    let provider = FakeProvider::start(vec![
        sse::reply_then_tool("echo", "bash", json!({"command": command})),
        sse::answer("Complete."),
    ])
    .await;
    let mut owner = boot(&dirs, &provider, "A").await;
    let (chat, _) = capture(&dirs, &[visible.clone(), token.clone()]);
    let mut rpc = client(&dirs).await;
    turn(&mut rpc, &chat).await;
    let transcript = history(&mut rpc, chat.active_branch).await;
    drop(rpc);
    success(
        cli(&dirs).args(["session", "export", &chat.id.to_string(), "echo.jsonl"]),
        &[],
    );
    stop(&mut owner).await;
    let requests = provider.finish().await;
    assert_eq!(requests.len(), 2);
    let scan = SecretScan::new()
        .bytes("transcript", serde_json::to_vec(&transcript).unwrap())
        .bytes("model", serde_json::to_vec(&requests[1]).unwrap())
        .bytes(
            "native export",
            std::fs::read(dirs.cwd.join("echo.jsonl")).unwrap(),
        );
    for label in ["transcript", "model", "native export"] {
        scan.assert_present(std::slice::from_ref(&visible), label);
    }
    scan.assert_absent(std::slice::from_ref(&token));
    assert!(
        requests[1]
            .to_string()
            .contains(&format!("<redacted:{}>", token.name))
    );
    scan_home(&dirs, &[token]);
    consistent(&dirs.state.join("journal.sqlite3"));
}
