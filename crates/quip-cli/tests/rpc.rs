//! Exercise the real session CLI with private directories and a loopback daemon.
use rustix::process::{Pid, Signal, kill_process};
#[path = "../../quip-models/tests/support/fake_providers.rs"]
#[allow(dead_code)]
mod fake_providers;
use fake_providers::{FakeServer, Scripted, SseFrame};
use serde_json::{Value, json};
use std::{
    path::Path,
    process::{Output, Stdio},
    time::Duration,
};
use tokio::{
    io::{AsyncBufReadExt, AsyncWriteExt, BufReader},
    net::UnixStream,
    process::{Child, Command},
    time::{sleep, timeout},
};

const LIMIT: Duration = Duration::from_secs(15);

fn command(root: &Path) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_quip"));
    command
        .env_clear()
        .current_dir(root)
        .env("PATH", "/usr/bin:/bin")
        .env("HOME", root)
        .env("SHELL", "/bin/sh")
        .arg("--state-dir")
        .arg(root.join("state"))
        .arg("--config-dir")
        .arg(root.join("config"))
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    command
}

async fn daemon(root: &Path) -> Child {
    daemon_at(root, "http://127.0.0.1:9/v1/chat/completions").await
}

async fn daemon_at(root: &Path, endpoint: &str) -> Child {
    let mut child = command(root)
        .args(["daemon", "run", "--endpoint", endpoint])
        .stdin(Stdio::null())
        .spawn()
        .unwrap();
    timeout(LIMIT, async {
        while UnixStream::connect(root.join("state/daemon.sock"))
            .await
            .is_err()
        {
            assert!(
                child.try_wait().unwrap().is_none(),
                "private daemon stopped"
            );
            sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("private daemon did not start");
    child
}

async fn invoke(root: &Path, args: &[&str], input: &[u8]) -> Output {
    timeout(LIMIT, async {
        let mut child = command(root).args(args).spawn().unwrap();
        if !input.is_empty() {
            child.stdin.take().unwrap().write_all(input).await.unwrap();
        }
        child.wait_with_output().await.unwrap()
    })
    .await
    .expect("RPC did not finish on EOF")
}

fn lines(output: &Output) -> Vec<Value> {
    assert!(output.status.success(), "{output:?}");
    String::from_utf8_lossy(&output.stdout)
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect()
}

#[tokio::test]
async fn both_spellings_bind_before_reading_commands_and_keep_stdout_for_records() {
    let root = tempfile::tempdir_in("/tmp").unwrap();
    let root = root.path();
    let _daemon = daemon(root).await;
    let input = b"{\"id\":\"one\",\"type\":\"get_state\"}\n";
    let first = lines(&invoke(root, &["--mode", "rpc", "--name", "named"], input).await);
    assert_eq!(first[0]["type"], "rpc_ready");
    assert_eq!(first[0]["session"]["name"], "named");
    assert_eq!(first[1]["id"], "one");
    assert_eq!(first[1]["success"], true);
    let id = first[0]["session"]["id"].as_str().unwrap();
    for args in [
        vec!["rpc", "--session", id, "-nt", "--no-themes"],
        vec!["--session", id, "rpc", "--no-approve"],
        vec!["rpc", "--continue"],
    ] {
        let records = lines(&invoke(root, &args, input).await);
        assert_eq!(records[0]["session"]["id"], id);
        assert_eq!(records[1]["id"], "one");
        assert_eq!(records[1]["success"], true);
    }
    let fresh = lines(&invoke(root, &["rpc", "--no-session"], b"").await);
    assert_eq!(fresh[0]["session"]["ephemeral"], true);
    assert_ne!(fresh[0]["session"]["id"], id);
    let missing = invoke(
        root,
        &[
            "rpc",
            "--session",
            &quip_types::SessionId::new().to_string(),
        ],
        b"",
    )
    .await;
    assert_eq!(missing.status.code(), Some(7), "{missing:?}");
    assert!(missing.stdout.is_empty());
}

#[tokio::test]
async fn print_and_rpc_discard_private_markers_before_the_provider() {
    let root = tempfile::tempdir_in("/tmp").unwrap();
    let root = root.path();
    let server = FakeServer::start(json!({})).await;
    server.push(reply());
    let _daemon = daemon_at(root, &format!("{}/v1/chat/completions", server.origin())).await;
    let blocked = quip_runtime::prompt::markers::BLOCKED;

    for (args, input) in [
        (vec!["-p", "/secret synthetic-value"], ""),
        (vec!["--json", "/review secret`synthetic-value`"], ""),
        (vec![], "secret```synthetic-value\n```"),
        (vec!["-p", "ret`synthetic-value`"], "sec"),
    ] {
        let output = invoke(root, &args, input.as_bytes()).await;
        assert!(!output.status.success());
        assert!(output.stdout.is_empty());
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(stderr.contains(blocked));
        assert!(!stderr.contains("synthetic-value"));
    }

    for command in ["prompt", "steer", "follow_up"] {
        let row = json!({
            "type": command,
            "id": "marked",
            "message": "/review secret`synthetic-value`"
        });
        let output = invoke(root, &["rpc"], format!("{row}\n").as_bytes()).await;
        assert!(!String::from_utf8_lossy(&output.stdout).contains("synthetic-value"));
        assert!(!String::from_utf8_lossy(&output.stderr).contains("synthetic-value"));
        let records = lines(&output);
        let refusal = records.iter().find(|row| row["id"] == "marked").unwrap();
        assert_eq!(refusal["code"], "invalid_request");
        assert_eq!(refusal["error"], blocked);
    }
    assert!(server.requests().is_empty());

    // A file describing private syntax is still readable as ordinary data.
    std::fs::write(root.join("example.rs"), "// secret`demo`").unwrap();
    let output = invoke(root, &["-p", "@example.rs", "Explain this"], b"").await;
    assert!(output.status.success());
    assert_eq!(server.requests().len(), 1);
}

#[tokio::test]
async fn bad_arguments_and_startup_failures_emit_no_protocol_bytes() {
    let root = tempfile::tempdir_in("/tmp").unwrap();
    for (args, code, expected) in [
        (
            vec!["rpc", "@missing"],
            1,
            "Error: @file arguments are not supported in RPC mode",
        ),
        (vec!["--mode", "rpc", "hello"], 1, "send a prompt command"),
        (vec!["--mode=rpc", "--print"], 1, "cannot be combined"),
        (vec!["--json", "rpc"], 1, "cannot be combined"),
        (
            vec!["--json", "--mode=json", "hello"],
            1,
            "choose --json or --mode",
        ),
        (
            vec!["rpc", "--raw-ipc", "--session", "abc"],
            1,
            "chat alias",
        ),
        (vec!["--mode"], 1, "--mode requires text, json, or rpc"),
        (
            vec!["--mode", "bad"],
            1,
            "Invalid mode \"bad\". Valid values: text, json, rpc",
        ),
        (vec!["rpc", "--resume"], 1, "needs a terminal"),
        (vec!["--mode=rpc"], 8, "daemon is unavailable"),
    ] {
        let output = invoke(root.path(), &args, b"").await;
        assert_eq!(output.status.code(), Some(code), "{args:?}: {output:?}");
        assert!(output.stdout.is_empty());
        assert!(
            String::from_utf8_lossy(&output.stderr).contains(expected),
            "{args:?}: {output:?}"
        );
    }
    for flag in ["--approve", "--no-approve"] {
        let output = command(root.path())
            .args(["rpc", flag])
            .env(quip_runtime::TOOL_PROCESS_VARIABLE, "1")
            .stdin(Stdio::null())
            .output()
            .await
            .unwrap();
        assert_eq!(output.status.code(), Some(3), "{output:?}");
        assert!(output.stdout.is_empty());
        assert!(
            String::from_utf8_lossy(&output.stderr)
                .contains(quip_runtime::TOOL_PROCESS_TRUST_REFUSAL)
        );
    }
}

#[tokio::test]
async fn signals_end_idle_rpc_even_with_stdin_open() {
    let root = tempfile::tempdir_in("/tmp").unwrap();
    let _daemon = daemon(root.path()).await;
    for (signal, code) in [(Signal::INT, 130), (Signal::HUP, 129), (Signal::TERM, 143)] {
        let mut child = command(root.path()).arg("rpc").spawn().unwrap();
        let _input = child.stdin.take().unwrap();
        let mut stdout = BufReader::new(child.stdout.take().unwrap()).lines();
        let first = timeout(LIMIT, stdout.next_line())
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        assert_eq!(
            serde_json::from_str::<Value>(&first).unwrap()["type"],
            "rpc_ready"
        );
        kill_process(Pid::from_raw(child.id().unwrap() as i32).unwrap(), signal).unwrap();
        let status = timeout(LIMIT, child.wait())
            .await
            .expect("RPC hung with stdin open")
            .unwrap();
        assert_eq!(status.code(), Some(code));
    }
}

fn reply() -> Scripted {
    let response =
        json!({"choices":[{"index":0,"delta":{"content":"Hello there"},"finish_reason":"stop"}]});
    Scripted::sse(vec![SseFrame {
        bytes: format!("data: {response}\n\ndata: [DONE]\n\n").into_bytes(),
        delay: Duration::ZERO,
    }])
}

#[tokio::test]
async fn session_json_and_native_json_share_print_execution_but_have_distinct_records() {
    let root = tempfile::tempdir_in("/tmp").unwrap();
    let server = FakeServer::start(json!({})).await;
    server.push(reply()).push(reply());
    let _daemon = daemon_at(
        root.path(),
        &format!("{}/v1/chat/completions", server.origin()),
    )
    .await;
    let output = invoke(root.path(), &["--mode", "json", "--no-session"], b"hello\n").await;
    let session = lines(&output);
    quip_test_support::rpc_fixture::compare("json", &session);
    let header = &session[0];
    assert_eq!(header["type"], "session");
    assert_eq!(header["version"], 3);
    assert_eq!(
        header["cwd"],
        root.path().canonicalize().unwrap().to_str().unwrap()
    );
    assert!(header["timestamp"].as_str().unwrap().ends_with('Z'));
    assert!(
        header["id"]
            .as_str()
            .unwrap()
            .parse::<quip_types::SessionId>()
            .is_ok()
    );
    let kinds: Vec<_> = session
        .iter()
        .map(|record| record["type"].as_str().unwrap())
        .collect();
    assert_eq!(&kinds[..3], &["session", "agent_start", "turn_start"]);
    assert!(
        kinds.ends_with(&["turn_end", "agent_end", "agent_settled"]),
        "{kinds:?}"
    );
    assert_eq!(session.last().unwrap()["aborted"], false);
    assert!(session.iter().all(|record| record.get("seq").is_none()));
    let roles: Vec<_> = session
        .iter()
        .filter(|record| record["type"] == "message_end")
        .map(|record| record["message"]["role"].as_str().unwrap())
        .collect();
    assert_eq!(roles, ["user", "assistant"], "{session:?}");
    let native = lines(&invoke(root.path(), &["--json", "hello"], b"").await);
    assert_eq!(native[0]["type"], "session_start");
    assert_eq!(native.last().unwrap()["type"], "run_end");
    assert_eq!(server.requests().len(), 2);
}

#[tokio::test]
async fn settings_commands_change_the_live_daemon_and_survive_a_new_client() {
    let root = tempfile::tempdir_in("/tmp").unwrap();
    let _daemon = daemon(root.path()).await;
    let records = lines(
        &invoke(
            root.path(),
            &["rpc"],
            br#"{"id":"s","type":"set_steering_mode","mode":"one-at-a-time"}
{"id":"f","type":"set_follow_up_mode","mode":"one-at-a-time"}
{"id":"c","type":"set_auto_compaction","enabled":false}
{"id":"r","type":"set_auto_retry","enabled":false}
{"id":"a","type":"abort_retry"}
{"id":"state","type":"get_state"}
"#,
        )
        .await,
    );
    for id in ["s", "f", "c", "r", "a", "state"] {
        let record = records.iter().find(|record| record["id"] == id).unwrap();
        assert_eq!(record["success"], true, "{record}");
    }
    let again = lines(
        &invoke(
            root.path(),
            &["rpc", "--continue"],
            b"{\"id\":\"state\",\"type\":\"get_state\"}\n",
        )
        .await,
    );
    for result in [records, again] {
        let state = &result
            .iter()
            .find(|record| record["id"] == "state")
            .unwrap()["data"];
        assert_eq!(state["steeringMode"], "one-at-a-time", "{state}");
        assert_eq!(state["followUpMode"], "one-at-a-time");
        assert_eq!(state["autoCompactionEnabled"], false);
        assert_eq!(state["autoRetryEnabled"], false);
    }
    let settings = quip_runtime::settings::SettingsStore::open(root.path().join("config"))
        .unwrap()
        .load()
        .unwrap()
        .settings;
    assert_eq!(settings.steering_mode, quip_types::QueueMode::OneAtATime);
    assert_eq!(settings.follow_up_mode, quip_types::QueueMode::OneAtATime);
    assert!(!settings.retry.enabled && !settings.context.auto_compaction);
}

#[tokio::test]
async fn an_idle_rpc_in_a_terminal_answers_ping_and_restores_the_terminal_on_interrupt() {
    use quip_test_support::{
        fixture_bin::fixture_bin,
        pty::{Predicate, Size, Spawn, Terminal},
    };
    let root = tempfile::tempdir_in("/tmp").unwrap();
    let _daemon = daemon(root.path()).await;
    let spawn = Spawn::new(
        fixture_bin("quip-test-support", "quip-pty-exec"),
        env!("CARGO_BIN_EXE_quip"),
    )
    .cwd(root.path())
    .size(Size::new(80, 24))
    .env("PATH", "/usr/bin:/bin")
    .env("HOME", root.path())
    .env("SHELL", "/bin/sh")
    .arg("--state-dir")
    .arg(root.path().join("state"))
    .arg("--config-dir")
    .arg(root.path().join("config"))
    .args(["--mode", "rpc"]);
    let mut terminal = Terminal::spawn(spawn).unwrap();
    terminal
        .wait_for(Predicate::contains("rpc_ready"), LIMIT)
        .unwrap();
    terminal
        .write(b"{\"id\":\"1\",\"type\":\"ping\"}\r")
        .unwrap();
    terminal
        .wait_for(Predicate::contains("\"success\":true"), LIMIT)
        .unwrap();
    let screen = terminal.contents().replace('\n', "");
    assert!(screen.contains("\"command\":\"ping\""), "{screen}");
    terminal.write(&[3]).unwrap();
    let finish = terminal.finish(LIMIT).unwrap();
    assert_eq!(
        finish.status.and_then(|exit| exit.code()),
        Some(130),
        "{finish:?}"
    );
    assert!(finish.terminal_restored(), "{finish:?}");
    assert!(
        !terminal.activity().saw_escape,
        "RPC wrote terminal control sequences"
    );
}

#[tokio::test]
async fn preference_edits_follow_a_saved_chat_across_a_daemon_restart() {
    let root = tempfile::tempdir_in("/tmp").unwrap();
    let root = root.path();
    let mut first = daemon(root).await;
    let mut rpc = command(root).arg("rpc").spawn().unwrap();
    let mut records = BufReader::new(rpc.stdout.take().unwrap()).lines();
    timeout(LIMIT, async {
        let ready: Value =
            serde_json::from_str(&records.next_line().await.unwrap().unwrap()).unwrap();
        assert_eq!(ready["type"], "rpc_ready");
        let original = first.id().unwrap();
        first.kill().await.unwrap();
        let second = daemon(root).await;
        assert_ne!(second.id().unwrap(), original);
        loop {
            let event: Value =
                serde_json::from_str(&records.next_line().await.unwrap().unwrap()).unwrap();
            if event["type"] == "connection_state" && event["state"] == "restored" {
                assert_eq!(event["daemonPid"], second.id().unwrap());
                break;
            }
        }
        rpc.stdin
            .take()
            .unwrap()
            .write_all(b"{\"id\":\"edit\",\"type\":\"set_auto_retry\",\"enabled\":false}\n")
            .await
            .unwrap();
        let mut edited = false;
        while let Some(line) = records.next_line().await.unwrap() {
            let record: Value = serde_json::from_str(&line).unwrap();
            if record["id"] == "edit" {
                assert_eq!(record["success"], true, "{record}");
                edited = true;
            }
        }
        assert!(edited);
        assert!(rpc.wait().await.unwrap().success());
    })
    .await
    .expect("saved RPC chat failed to reconnect");
}

#[tokio::test]
async fn preference_edits_refuse_a_different_config_on_the_same_socket() {
    let root = tempfile::tempdir_in("/tmp").unwrap();
    let root = root.path();
    let _daemon = daemon(root).await;
    let other = tempfile::tempdir_in("/tmp").unwrap();
    std::os::unix::fs::symlink(root.join("state"), other.path().join("state")).unwrap();
    let active = root.join("config/settings.toml");
    let before = std::fs::read(&active).ok();
    let wrong = other.path().join("config/settings.toml");
    for args in [vec!["rpc"], vec!["rpc", "--no-session"]] {
        let records = lines(
            &invoke(
                other.path(),
                &args,
                b"{\"id\":\"edit\",\"type\":\"set_auto_retry\",\"enabled\":false}\n",
            )
            .await,
        );
        let record = records
            .iter()
            .find(|record| record["id"] == "edit")
            .unwrap();
        assert_eq!(record["success"], false, "{record}");
        assert_eq!(record["code"], "conflict", "{record}");
        assert_eq!(std::fs::read(&active).ok(), before);
        assert!(!wrong.exists());
    }
}

#[tokio::test]
async fn export_and_rpc_mode_conflict_before_opening_files() {
    let root = tempfile::tempdir_in("/tmp").unwrap();
    let output = invoke(
        root.path(),
        &["--mode", "rpc", "--export", "in.jsonl", "out.html"],
        b"",
    )
    .await;
    assert!(!output.status.success());
    assert!(output.stdout.is_empty());
    assert!(!root.path().join("out.html").exists());
    let error = String::from_utf8_lossy(&output.stderr);
    assert!(
        error.contains("--mode") && error.contains("--export"),
        "{error}"
    );
}

#[tokio::test]
async fn delayed_session_reader_keeps_the_next_answer_after_the_tool() {
    let root = tempfile::tempdir_in("/tmp").unwrap();
    std::fs::write(root.path().join("sample.txt"), "fixture contents").unwrap();
    let server = FakeServer::start(json!({})).await;
    let preamble = "I will read the file.";
    let tool = json!({"choices":[{"index":0,"delta":{"content":preamble,"tool_calls":[{
        "index":0,"id":"read_1","type":"function","function":{
        "name":"read","arguments":json!({"path":"sample.txt"}).to_string()
    }}]},"finish_reason":"tool_calls"}]});
    server
        .push(Scripted::sse(vec![SseFrame {
            bytes: format!("data: {tool}\n\ndata: [DONE]\n\n").into_bytes(),
            delay: Duration::ZERO,
        }]))
        .push(reply());
    let _daemon = daemon_at(
        root.path(),
        &format!("{}/v1/chat/completions", server.origin()),
    )
    .await;
    let mut child = command(root.path())
        .args(["--mode", "json"])
        .spawn()
        .unwrap();
    // Hold the pipe at the user message while the tool and both model
    // requests finish, then let the client catch up.
    let prompt = "read the file ".repeat(16_384);
    child
        .stdin
        .take()
        .unwrap()
        .write_all(prompt.as_bytes())
        .await
        .unwrap();
    timeout(LIMIT, async {
        while server.requests().len() < 2 {
            assert!(
                child.try_wait().unwrap().is_none(),
                "session closed before the tool reply"
            );
            sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("missing request after tool");
    let output = timeout(LIMIT, child.wait_with_output())
        .await
        .unwrap()
        .unwrap();
    let records = lines(&output);
    let tool_end = records
        .iter()
        .position(|row| row["type"] == "tool_execution_end")
        .unwrap();
    assert!(
        records[..tool_end]
            .iter()
            .any(|row| row["type"] == "message_end" && row.to_string().contains(preamble))
    );
    assert!(
        records[..tool_end]
            .iter()
            .all(|row| !row.to_string().contains("Hello there"))
    );
    assert!(
        records[tool_end + 1..]
            .iter()
            .any(|row| row["type"] == "message_end" && row.to_string().contains("Hello there"))
    );
    assert_eq!(records.last().unwrap()["type"], "agent_settled");
}

#[tokio::test]
async fn a_session_id_only_selects_the_initial_rpc_chat() {
    let root = tempfile::tempdir_in("/tmp").unwrap();
    let root = root.path();
    let _daemon = daemon(root).await;
    let id = quip_types::SessionId::new().to_string();
    let started = lines(
        &invoke(
            root,
            &["rpc", "--session-id", &id],
            b"{\"id\":\"next\",\"type\":\"new_session\"}\n",
        )
        .await,
    );
    let next = started.iter().find(|row| row["id"] == "next").unwrap();
    assert_eq!(next["success"], true, "{next}");
    let fresh = next["data"]["sessionId"].as_str().unwrap();
    assert_ne!(fresh, id);
    assert_eq!(started[0]["session"]["id"], id);
    let ready = lines(&invoke(root, &["--session-id", &id, "--mode=rpc"], b"").await);
    assert_eq!(ready[0]["session"]["id"], id);
    let copy = lines(
        &invoke(
            root,
            &["rpc", "--session-id", "empty-copy", "--fork", &id],
            b"",
        )
        .await,
    );
    assert_ne!(copy[0]["session"]["id"], id);
    let repeat = lines(&invoke(root, &["rpc", "--session-id", "empty-copy"], b"").await);
    assert_eq!(repeat[0]["session"]["id"], copy[0]["session"]["id"]);
}

#[tokio::test]
async fn a_live_private_rpc_id_rejects_a_second_open_and_a_saved_fork() {
    let root = tempfile::tempdir_in("/tmp").unwrap();
    let root = root.path();
    let _daemon = daemon(root).await;
    let source = lines(&invoke(root, &["rpc"], b"").await);
    let source = source[0]["session"]["id"].as_str().unwrap();
    let id = quip_types::SessionId::new().to_string();
    let mut first = command(root)
        .args(["rpc", "--no-session", "--session-id", &id])
        .spawn()
        .unwrap();
    let mut output = BufReader::new(first.stdout.take().unwrap()).lines();
    let ready = timeout(LIMIT, output.next_line())
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    let ready: Value = serde_json::from_str(&ready).unwrap();
    assert_eq!(ready["session"]["id"], id);
    assert_eq!(ready["session"]["ephemeral"], true);
    let count = || {
        std::fs::read_dir(root.join("state/environments"))
            .unwrap()
            .count()
    };
    let before = count();
    for args in [
        &["rpc", "--session-id", &id][..],
        &["rpc", "--session-id", &id, "--no-session"],
        &["rpc", "--session-id", &id, "--fork", source],
    ] {
        let rejected = invoke(root, args, b"").await;
        assert!(!rejected.status.success(), "{args:?}");
        assert!(rejected.stdout.is_empty(), "{args:?}");
        assert!(!rejected.stderr.is_empty(), "{args:?}");
        assert_eq!(count(), before, "unbound environment after {args:?}");
    }
    drop(first.stdin.take());
    assert!(
        timeout(LIMIT, first.wait())
            .await
            .unwrap()
            .unwrap()
            .success()
    );
    let missing = invoke(root, &["rpc", "--session", &id], b"").await;
    assert_eq!(missing.status.code(), Some(7), "{missing:?}");
}

#[tokio::test]
async fn pooled_rpc_reads_use_the_launch_selection_even_on_the_same_chat() {
    let root = tempfile::tempdir_in("/tmp").unwrap();
    let root = root.path();
    let _daemon = daemon(root).await;
    let first = lines(&invoke(root, &["rpc"], b"").await);
    let id = first[0]["session"]["id"].as_str().unwrap();
    for name in ["alpha", "beta"] {
        std::fs::write(root.join(format!("{name}.md")), "Review $1").unwrap();
    }
    let reads = (0..8)
        .map(|n| format!("{{\"id\":\"{n}\",\"type\":\"get_commands\"}}\n"))
        .collect::<String>();
    let reads = reads.as_bytes();
    let selected = |file| async move {
        let args = [
            "--session",
            id,
            "-ns",
            "-ne",
            "rpc",
            "-np",
            "--prompt-template",
            file,
        ];
        lines(&invoke(root, &args, reads).await)
    };
    let (alpha, beta) = tokio::join!(selected("alpha.md"), selected("beta.md"));
    for (records, name) in [(alpha, "alpha"), (beta, "beta")] {
        assert_eq!(records.len(), 9);
        for record in &records[1..] {
            assert_eq!(record["success"], true, "{record}");
            let commands = record["data"]["commands"].as_array().unwrap();
            assert_eq!(commands.len(), 1);
            assert_eq!(commands[0]["name"], name);
            assert_eq!(commands[0]["sourceInfo"]["scope"], "temporary");
        }
    }
}

#[tokio::test]
async fn print_launch_prompt_files_and_literals_reach_only_the_selected_turn() {
    let root = tempfile::tempdir_in("/tmp").unwrap();
    let root = root.path();
    std::fs::write(root.join("AGENTS.md"), "automatic-instructions").unwrap();
    std::fs::write(root.join("private-base.md"), "selected-base").unwrap();
    std::fs::write(root.join("private-end.md"), "selected-last").unwrap();
    let server = FakeServer::start(json!({})).await;
    server.push(reply()).push(reply());
    let _daemon = daemon_at(root, &format!("{}/v1/chat/completions", server.origin())).await;
    let args = [
        "-p",
        "--session-id",
        "launch-test",
        "-nc",
        "--system-prompt",
        "private-base.md",
        "--append-system-prompt",
        "selected-first",
        "--append-system-prompt",
        "private-end.md",
        "first turn",
    ];
    for args in [&args[..], &["-p", "--session-id", "launch-test", "again"]] {
        let output = invoke(root, args, b"").await;
        assert!(output.status.success(), "{output:?}");
        assert!(!String::from_utf8_lossy(&output.stderr).contains("private-"));
    }
    let requests = server.requests();
    assert_eq!(requests.len(), 2);
    let system = |index: usize| {
        let body = requests[index].json();
        body["messages"][0]["content"].as_str().unwrap().to_owned()
    };
    let first = system(0);
    let mut rest = first.as_str();
    for marker in ["selected-base", "selected-first", "selected-last"] {
        rest = rest.split_once(marker).expect("ordered launch prompt").1;
    }
    assert!(!first.contains("automatic-instructions"));
    assert!(!first.contains("private-"));
    let resumed = system(1);
    assert!(resumed.contains("automatic-instructions"));
    assert!(!resumed.contains("selected-"));
}
