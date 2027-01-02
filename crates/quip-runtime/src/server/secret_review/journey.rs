//! Two real processes, a private socket, a scripted model, and a
//! synthetic HTTPS endpoint in the terminal test process.

use super::super::{ServeOptions, serve_with_options};
use crate::{Client, EnvironmentStore, ExecutionConfig, RuntimePaths};
use quip_types::*;
use serde_json::{Value, json};
use std::sync::{
    Arc,
    atomic::{AtomicUsize, Ordering},
};
use std::{fs, os::unix::fs::DirBuilderExt, path::Path, process::Stdio, time::Duration};
use tokio::{
    io::AsyncWriteExt,
    net::{TcpListener, TcpStream},
    process::Command as Process,
    sync::{Notify, oneshot},
    time::{sleep, timeout},
};

const CHILD: &str = "terminal::input::edit::slots::access::tests::journey::review_client";

mod family;
mod live;
#[cfg(all(
    feature = "review-fixtures",
    any(target_os = "linux", target_os = "macos")
))]
mod mounted;

#[derive(Default)]
pub(crate) struct Audit {
    pub(super) manager: Option<std::sync::OnceLock<Arc<dyn crate::service::CommandRunner>>>,
    pub(super) pairings: super::installed::Pairings,
    pub(in crate::server) pid: std::sync::atomic::AtomicU32,
    registration: std::sync::OnceLock<CommandId>,
    attachment: std::sync::OnceLock<CommandId>,
    live: Option<live::Traffic>,
    editor: Option<family::generated::EditorTraffic>,
    loan: Option<family::loan::Traffic>,
    claims: AtomicUsize,
    finishes: AtomicUsize,
    responses: AtomicUsize,
    published: Notify,
    retained_offer: Notify,
    empty_after_offer: Notify,
    terminal_checked_child: Notify,
}

impl Audit {
    pub(in crate::server) fn pid(&self) -> u32 {
        self.pid.load(Ordering::Acquire)
    }

    pub(crate) fn incoming(&self, frame: &[u8]) {
        use quip_types::secret_use::Exchange;
        public_only(frame);
        let action = serde_json::from_slice::<ClientRequest>(frame)
            .unwrap()
            .action;
        if let Some(traffic) = &self.live {
            traffic.observe(&action);
        }
        if let Some(loan) = &self.loan {
            loan.observe(&action);
        }
        if let ClientAction::SecretReview(action) = action {
            if let Some(editor) = &self.editor {
                editor.observe(&action);
            }
            match *action {
                Exchange::Claim { .. } => {
                    self.claims.fetch_add(1, Ordering::Relaxed);
                }
                Exchange::Finish { .. } => {
                    self.finishes.fetch_add(1, Ordering::Relaxed);
                }
                _ => {}
            }
        }
    }

    pub(crate) fn outgoing(&self, frame: &[u8]) {
        use secret_use::Reply;
        public_only(frame);
        if let Ok(ServerResponse {
            result: Ok(result), ..
        }) = serde_json::from_slice(frame)
        {
            match result {
                ServerResult::SecretReview(reply) => match *reply {
                    Reply::Registered { registration, .. } => {
                        self.registration.get_or_init(|| registration);
                    }
                    Reply::Attached { attachment, .. } => {
                        self.attachment.get_or_init(|| attachment);
                    }
                    Reply::Published => self.published.notify_one(),
                    Reply::Pending {
                        review: None,
                        retained,
                    } if self.finishes.load(Ordering::Relaxed) == 1 => match retained.as_slice() {
                        [entry] if entry.offer.is_some() => self.retained_offer.notify_one(),
                        [] => self.empty_after_offer.notify_one(),
                        _ => {}
                    },
                    _ => {}
                },
                ServerResult::Command(receipt) => {
                    if let Some(editor) = &self.editor {
                        editor.receipt(&receipt);
                    }
                }
                ServerResult::Agent(agent) if agent.state == AgentState::Complete => {
                    self.terminal_checked_child.notify_one();
                }
                _ => {}
            }
        }
        self.responses.fetch_add(1, Ordering::Relaxed);
    }
}

#[tokio::test]
#[ignore = "scripts/test-secret-review.sh supplies the isolated terminal test binary"]
async fn terminal_journey() {
    let bin =
        std::env::var_os("QUIP_TEST_REVIEW_CLIENT").expect("use scripts/test-secret-review.sh");
    for case in [
        "interactive",
        "other-client",
        "steered",
        "native-generated",
        "native-typed",
        "native-editor",
        "native-generated-reuse",
        "native-ask-reuse",
        family::loan::DOWN,
        family::loan::UP,
        family::loan::SEND_DOWN,
        family::loan::SEND_UP,
        "native-capture-error",
        "native-run-error",
        "approved",
        "declined",
        "untrusted",
        "disconnected",
        "paused",
        "down",
        "up",
        "withdrawn",
        "live-allow",
        "live-decline",
        "live-paste",
        "live-resize",
        "live-mixed",
        "live-format",
        "family-down",
        "family-up",
        "family-withdrawn",
        "serial-down",
        "serial-up",
    ] {
        eprintln!("Isolated secret review case {case}");
        timeout(
            Duration::from_secs(35),
            Box::pin(run_case(Path::new(&bin), case)),
        )
        .await
        .unwrap_or_else(|_| panic!("review timed out in {case}"));
    }
}

// The provider and journal must not contain either the private field or
// the reflected data from the service, including ordinary encoded forms.
fn public_only(bytes: &[u8]) {
    use base64::Engine;
    let marker = b"synthetic-value";
    let encoding = base64::engine::general_purpose::STANDARD;
    let encoded = encoding.encode(marker);
    let replacement = encoding.encode(b"replacement-value");
    let multiline = encoding.encode(b"fenced-row-a\nfenced-row-b\n");
    for needle in [
        marker.as_slice(),
        replacement.as_bytes(),
        b"replacement-value",
        b"replacement\\u002dvalue",
        b"synthetic\\u002dvalue",
        encoded.as_bytes(),
        multiline.as_bytes(),
        b"fenced-row-a",
        b"fenced-row-b",
        b"X-Reflected",
        b"Authorization: Bearer",
    ] {
        assert!(
            !bytes.windows(needle.len()).any(|window| window == needle),
            "non-public service data escaped"
        );
    }
}

fn inspect(directory: &Path) {
    for entry in fs::read_dir(directory).unwrap() {
        let entry = entry.unwrap();
        let kind = entry.file_type().unwrap();
        if kind.is_dir() {
            inspect(&entry.path());
        } else if kind.is_file() {
            public_only(&fs::read(entry.path()).unwrap());
        }
    }
}

async fn model(listener: &TcpListener, response: Value, finish: &str) -> Value {
    let (stream, request) = receive(listener).await;
    respond(stream, response, finish).await;
    request
}

async fn receive(listener: &TcpListener) -> (TcpStream, Value) {
    read_request(listener.accept().await.unwrap().0).await
}

// This loopback provider only accepts the fixed-length JSON POST made by
// the local model client. Check the wire bytes and the decoded JSON so
// escaping a value cannot hide it from the privacy assertions.
async fn read_request(stream: TcpStream) -> (TcpStream, Value) {
    use tokio::io::{AsyncBufReadExt, AsyncReadExt, BufReader};

    timeout(Duration::from_secs(10), async {
        let mut headers = BufReader::new(stream).take(32 * 1024);
        let mut line = String::new();
        headers.read_line(&mut line).await.unwrap();
        public_only(line.as_bytes());
        assert!(line.starts_with("POST /v1/chat/completions "));
        let mut length = None;
        loop {
            line.clear();
            assert_ne!(headers.read_line(&mut line).await.unwrap(), 0);
            public_only(line.as_bytes());
            if line == "\r\n" {
                break;
            }
            let (name, value) = line.split_once(':').unwrap();
            assert!(!name.eq_ignore_ascii_case("transfer-encoding"));
            if name.eq_ignore_ascii_case("content-length") {
                assert!(length.is_none());
                length = Some(value.trim().parse::<usize>().unwrap());
            }
        }
        let mut reader = headers.into_inner();
        let size = length.expect("missing request length");
        assert!(size <= 16 * 1024 * 1024);
        let mut body = vec![0; size];
        reader.read_exact(&mut body).await.unwrap();
        public_only(&body);
        let request: Value = serde_json::from_slice(&body).unwrap();
        let decoded = request.to_string();
        public_only(decoded.as_bytes());
        assert!(decoded.contains("[Quip current time "));
        (reader.into_inner(), request)
    })
    .await
    .expect("incomplete provider request")
}

async fn respond(mut stream: TcpStream, response: Value, finish: &str) {
    let event = json!({"choices":[{"index":0,"delta":response,"finish_reason":finish}]});
    let body = format!("data: {event}\n\ndata: [DONE]\n\n");
    let header = format!(
        "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    );
    stream.write_all(header.as_bytes()).await.unwrap();
    stream.write_all(body.as_bytes()).await.unwrap();
    stream.shutdown().await.unwrap();
}

async fn steer(
    listener: &TcpListener,
    client: &mut Client,
    id: SessionId,
    branch: BranchId,
    run_id: RunId,
) {
    // A second client queues steering during the first model step.
    // Delivery follows an ordinary tool and retains the same lease.
    let (stream, request) = receive(listener).await;
    let tools = request["tools"].as_array().unwrap();
    for name in [
        "secret_request",
        "secret_share",
        "secret_wait",
        "agent_list",
    ] {
        assert!(tools.iter().any(|tool| tool["function"]["name"] == name));
    }
    let queue = CommandRequest::new(Command::QueueInput {
        session_id: id,
        branch_id: branch,
        lease: RunLease { run_id, epoch: 1 },
        input: QueuedInput {
            id: NodeId::new(),
            kind: QueuedInputKind::Steering,
            text: QueuedBody::Inline("Report the agents instead.".into()),
            expanded: None,
            attachments: Vec::new(),
        },
    });
    assert!(
        matches!(client.request(ClientAction::Execute(Box::new(queue))).await.unwrap(),
                ServerResult::Command(result) if matches!(result.result, CommandResult::QueuedInput(_)))
    );
    respond(
        stream,
        json!({"content":"I'll check the agents.", "tool_calls":[{"index":0,"type":"function","id":"agents",
                "function":{"name":"agent_list","arguments":"{}"}}]}),
        "tool_calls",
    )
    .await;
    let next = model(listener, json!({"content":"Steering received."}), "stop").await;
    assert!(
        next["messages"]
            .to_string()
            .contains("Report the agents instead.")
    );
    for name in ["secret_request", "secret_share", "secret_wait"] {
        assert!(!next["tools"].to_string().contains(name));
    }
}

async fn run_case(binary: &Path, case: &str) {
    let directory = tempfile::Builder::new()
        .prefix("review-")
        .tempdir_in("/tmp")
        .unwrap();
    let root = fs::canonicalize(directory.path()).unwrap();
    let paths = RuntimePaths::new(root.join("state"), root.join("config")).unwrap();
    let project = root.join("project");
    for dir in [&paths.state, &paths.config, &project] {
        fs::DirBuilder::new().mode(0o700).create(dir).unwrap();
    }
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = format!(
        "http://{}/v1/chat/completions",
        listener.local_addr().unwrap()
    );
    let mut config = ExecutionConfig::qwen(
        &address,
        "fixture-qwen",
        std::env::current_exe().unwrap(),
        65_536,
        4096,
    )
    .unwrap();
    config.skill_settings.enabled = false;
    // Drive the same foreground terminal for either scheduling policy.
    let terminal_case = match case {
        "serial-down" => "family-down",
        "serial-up" => "family-up",
        _ => case,
    };
    let serial = terminal_case != case;
    let family_ui = terminal_case.starts_with("family-");
    let sharing = family_ui || matches!(case, "up" | "down" | "withdrawn");
    let native = case.starts_with("native-");
    if native || sharing {
        config.exec_helper = std::env::var_os("QUIP_TEST_REVIEW_GIT_HELPER")
            .unwrap()
            .into();
    }
    let handoff = matches!(case, family::loan::SEND_DOWN | family::loan::SEND_UP);
    let loan = handoff || matches!(case, family::loan::DOWN | family::loan::UP);
    if sharing || loan || case == "native-generated" {
        config.inference_slots = if serial || handoff { 1 } else { 2 };
        config.mail_limits.spacing_ms = 0;
        family::project(&project).await;
    }
    let id = SessionId::new();
    let branch = BranchId::new();
    let run_id = RunId::new();
    // The child cannot initiate a connection until the parent writes its
    // ready byte. The client receives no inherited paths or credentials.
    let mut child = Process::new(binary)
        .env_clear()
        .env("HOME", &root)
        .env("TMPDIR", &root)
        .env("QUIP_TEST_REVIEW_CASE", terminal_case)
        .env("QUIP_TEST_REVIEW_SESSION", id.to_string())
        .env("QUIP_TEST_REVIEW_BRANCH", branch.to_string())
        .env("QUIP_TEST_REVIEW_RUN", run_id.to_string())
        .current_dir(&project)
        .args(["--exact", CHILD, "--ignored"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    let (stop, stopped) = oneshot::channel::<()>();
    let (ready, started) = oneshot::channel();
    let audit = Arc::new(Audit {
        pid: child.id().unwrap().into(),
        live: (case.starts_with("live-") || family_ui).then(live::Traffic::default),
        editor: family::generated::EditorTraffic::new(case),
        loan: loan.then(family::loan::Traffic::default),
        ..Audit::default()
    });
    let options = ServeOptions {
        review_peer: Some(audit.clone()),
        execution: Some(config),
        on_ready: Some(Box::new(move |_| {
            let _ = ready.send(());
            Ok(())
        })),
        ..Default::default()
    };
    let daemon = tokio::spawn(serve_with_options(paths.clone(), options, async {
        let _ = stopped.await;
    }));
    started.await.unwrap();
    let mut client = Client::connect(&paths).await.unwrap();
    let environment = EnvironmentStore::open(&paths.state)
        .unwrap()
        .save([
            ("HOME".into(), root.as_os_str().to_owned()),
            ("PATH".into(), "/usr/bin:/bin".into()),
            ("GIT_CONFIG_NOSYSTEM".into(), "1".into()),
        ])
        .unwrap();
    let create = Command::CreateSession {
        id,
        branch_id: branch,
        parent_id: None,
        cwd: project.to_str().unwrap().into(),
        name: "Review fixture".into(),
        environment: Some(environment),
        tools: None,
    };
    let response = client
        .request(ClientAction::Execute(Box::new(CommandRequest::new(create))))
        .await
        .unwrap();
    assert!(
        matches!(response,ServerResult::Command(r) if matches!(r.result,CommandResult::Session(_)))
    );
    let mut signal = child.stdin.take().unwrap();
    signal.write_all(b"!").await.unwrap();

    let mut actors = None;
    let provider = async {
        // These scenarios both drive several provider steps. Keep their
        // debug poll frames beside each other on the normal test stack.
        if case == "native-typed" {
            Box::pin(family::generated::typed(&listener, &mut client, id, run_id)).await;
            return;
        }
        if let Some(editor) = &audit.editor {
            Box::pin(editor.answer(&listener, &mut client, id, branch)).await;
            return;
        }
        if let Some(loan) = &audit.loan {
            actors = Some(Box::pin(loan.share(&listener, &mut client, id, case)).await);
            return;
        }
        if native {
            Box::pin(family::generated::run(
                &listener,
                &mut client,
                id,
                run_id,
                case,
            ))
            .await;
            return;
        }
        if case == "steered" {
            Box::pin(steer(&listener, &mut client, id, branch, run_id)).await;
            return;
        }
        if matches!(case, "interactive" | "other-client") {
            let request = model(&listener, json!({"content":"Loop ready."}), "stop").await;
            let messages = request["messages"].as_array().unwrap();
            let mut users = messages.iter().filter(|m| m["role"] == "user");
            assert!(users.next().unwrap()["content"].to_string().contains(
                if case == "interactive" {
                    "Ordinary request."
                } else {
                    "Check the latest workflow run."
                }
            ));
            assert!(users.next().is_none());
            for name in ["secret_request", "secret_share", "secret_wait"] {
                assert!(!request["tools"].to_string().contains(name));
            }
            return;
        }
        if serial {
            actors = Some(
                Box::pin(family::serial::share(
                    &listener,
                    &mut client,
                    id,
                    case == "serial-down",
                ))
                .await,
            );
        } else if sharing {
            actors = Box::pin(family::share(
                &listener,
                &mut client,
                id,
                case,
                &mut signal,
                &audit,
            ))
            .await;
        }
        if sharing {
            // The first visible reply can precede a second turn for
            // completion mail. Keep the review connected through both.
            if family_ui {
                signal.write_all(b".").await.unwrap();
            }
            return;
        }
        let arguments = json!({"action":{"operation":"latest_workflow_run","repository":{"owner":"fixture","name":"checks"}}});
        let request = model(
            &listener,
            json!({"content":"I'll check the workflow.", "tool_calls":[{"index":0,"type":"function","id":"fixture-1",
            "function":{"name":"secret_request","arguments":arguments.to_string()}}]}),
            "tool_calls",
        )
        .await;
        let tools = request["tools"].as_array().unwrap();
        for name in ["secret_request", "secret_share", "secret_wait"] {
            assert!(
                tools.iter().any(|tool| tool["function"]["name"] == name),
                "missing {name}"
            );
        }
        if audit.live.is_some() {
            live::answer(&listener, &request, case).await;
        } else if !matches!(case, "disconnected" | "paused") {
            let next = model(&listener, json!({"content":"Done."}), "stop").await;
            let messages = next["messages"].to_string();
            let expected = match case {
                "approved" => "Latest GitHub Actions run passed.",
                "declined" => "Secret use declined.",
                "untrusted" => "Secret operation unavailable.",
                _ => unreachable!(),
            };
            assert!(messages.contains(expected), "unexpected status for {case}");
        }
    };
    let terminal = async {
        let result = child.wait_with_output().await.unwrap();
        public_only(&result.stdout);
        public_only(&result.stderr);
        if !result.status.success() {
            panic!(
                "review client failed in {case}: {} {}",
                String::from_utf8_lossy(&result.stdout),
                String::from_utf8_lossy(&result.stderr)
            );
        }
    };
    tokio::join!(Box::pin(provider), Box::pin(terminal));
    assert!(audit.responses.load(Ordering::Relaxed) > 0);
    let finished = match terminal_case.strip_prefix("family-").unwrap_or(case) {
        "up" | "down" => 2,
        "approved" | "withdrawn" => 1,
        _ if live::allowed(case) => 1,
        _ => 0,
    };
    assert_eq!(
        audit.claims.load(Ordering::Relaxed),
        finished + usize::from(case == "disconnected")
    );
    assert_eq!(audit.finishes.load(Ordering::Relaxed), finished);
    // A real UI submission has a runtime-generated turn ID. Ensure no
    // protected keystroke or paste produced another turn or queued input.
    let run_id = if matches!(case, "interactive" | "other-client" | "steered")
        || audit.live.is_some()
        || audit.editor.is_some()
        || loan
    {
        let submitted = if let Some(loan) = &audit.loan {
            let actors = actors.expect("missing native family");
            assert_eq!((actors.parent.session, actors.parent.branch), (id, branch));
            let submitted = loan.verify(&actors, case);
            assert_ne!(submitted, run_id, "the editor must create its own run");
            submitted
        } else if family_ui {
            // Completion mail may start a separate automatic turn. Match
            // the one user submission against the original parent lease.
            let actors = actors.expect("missing family");
            assert_eq!((actors.parent.session, actors.parent.branch), (id, branch));
            audit.live.as_ref().unwrap().verify_family(actors, case)
        } else {
            let ServerResult::Runs(runs) = client
                .request(ClientAction::ListRuns {
                    session_id: Some(id),
                    after: None,
                    limit: if audit.editor.is_some() { 3 } else { 2 },
                })
                .await
                .unwrap()
            else {
                panic!("expected runs")
            };
            if let Some(editor) = &audit.editor {
                editor.verify(&runs, run_id)
            } else {
                assert_eq!(runs.len(), 1);
                runs[0].id
            }
        };
        assert!(matches!(client.request(ClientAction::GetQueuedInputs {
            session_id:id, branch_id:branch,
        }).await.unwrap(), ServerResult::QueuedInputs(rows) if rows.is_empty()));
        if matches!(case, "other-client" | "steered") {
            assert_eq!(submitted, run_id);
        }
        if let Some(traffic) = &audit.live {
            assert_ne!(submitted, run_id, "the UI must create its own run");
            if !family_ui {
                traffic
                    .verify(&mut client, submitted, id, branch, case)
                    .await;
            }
        } else if let Some(editor) = &audit.editor {
            Box::pin(editor.verify_tools(&mut client, id)).await;
        } else if case == "steered" {
            assert!(matches!(client.request(ClientAction::ListRunTools {
                run_id:submitted, after:None, limit:2,
            }).await.unwrap(), ServerResult::Tools(rows) if rows.len() == 1 && rows[0].name == "agent_list" && rows[0].state == ToolState::Settled));
        } else if !loan {
            // The loan provider checked both journals against the observed
            // decisions before releasing either participant.
            assert!(matches!(client.request(ClientAction::ListRunTools {
                run_id:submitted, after:None, limit:1,
            }).await.unwrap(), ServerResult::Tools(rows) if rows.is_empty()));
        }
        assert!(
            timeout(Duration::from_millis(50), listener.accept())
                .await
                .is_err()
        );
        submitted
    } else {
        run_id
    };
    let run = loop {
        let ServerResult::Run(run) = client
            .request(ClientAction::GetRun { run_id })
            .await
            .unwrap()
        else {
            panic!("expected run")
        };
        if !matches!(run.state, RunState::Running | RunState::Waiting) {
            break run;
        }
        sleep(Duration::from_millis(10)).await;
    };
    let uncertain = client.unknown_tools(id).await.unwrap();
    if matches!(case, "native-capture-error" | "native-run-error") {
        assert_eq!(run.state, RunState::Blocked);
        let [tool] = uncertain.as_slice() else {
            panic!("expected one uncertain command");
        };
        assert_eq!(tool.run_id, run_id);
        assert_eq!(
            tool.name,
            if case == "native-capture-error" {
                "secret_capture"
            } else {
                "secret_run"
            }
        );
        assert_eq!(tool.state, ToolState::OutcomeUnknown);
        assert!(tool.process.is_some());
        assert!(tool.outcome.is_none() && tool.result_node_id.is_none());
        assert!(
            timeout(Duration::from_millis(100), listener.accept())
                .await
                .is_err()
        );
    } else if case == "disconnected" {
        assert_eq!(uncertain.len(), 1);
        assert_eq!(uncertain[0].name, "secret_request");
        assert_eq!(uncertain[0].state, ToolState::OutcomeUnknown);
    } else if case == "paused" {
        assert_eq!(run.state, RunState::Paused);
        assert!(uncertain.is_empty());
    } else {
        assert_eq!(run.state, RunState::Completed);
        assert!(uncertain.is_empty());
    }
    // Cover the live database and its log before any checkpoint.
    inspect(&root);
    drop(client);
    stop.send(()).unwrap();
    daemon.await.unwrap().unwrap();
    inspect(&root);
}
