//! Agent mail from the CLI: inbox states, waiting with a timeout, waking a
//! child whose mail turn failed, and the badges `quip resume` shows.

use quip_store::{AgentActor, AgentPolicy, BlobStore, Store};
use quip_types::*;
use serde_json::{Value, json};
use std::{
    os::unix::{fs::PermissionsExt, net::UnixStream},
    path::PathBuf,
    process::{Child, Command as Process, Output, Stdio},
    thread,
    time::{Duration, Instant},
};

const MODEL: &str = "fixture-qwen";

struct Fixture {
    root: tempfile::TempDir,
}

struct Daemon(Child);

impl Drop for Daemon {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

impl Fixture {
    fn new() -> Self {
        let root = tempfile::Builder::new()
            .prefix("quip-cli-agents-")
            .tempdir_in("/tmp")
            .unwrap();
        std::fs::set_permissions(root.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
        std::fs::create_dir(root.path().join("work")).unwrap();
        std::fs::create_dir(root.path().join("home")).unwrap();
        Self { root }
    }

    fn work(&self) -> PathBuf {
        std::fs::canonicalize(self.root.path().join("work")).unwrap()
    }

    fn state(&self) -> PathBuf {
        self.root.path().join("state")
    }

    fn config(&self) -> PathBuf {
        self.root.path().join("config")
    }

    fn command(&self) -> Process {
        let mut command = Process::new(env!("CARGO_BIN_EXE_quip"));
        command
            .arg("--state-dir")
            .arg(self.state())
            .arg("--config-dir")
            .arg(self.config())
            .current_dir(self.work())
            // Skills and settings come from this fixture, not the user's home.
            .env("HOME", self.root.path().join("home"))
            .env_remove("SHELL");
        command
    }

    fn run(&self, arguments: &[&str]) -> Output {
        self.command().args(arguments).output().unwrap()
    }

    fn json(&self, arguments: &[&str]) -> Value {
        let output = self.run(arguments);
        assert!(output.status.success(), "{arguments:?}: {output:?}");
        serde_json::from_slice(&output.stdout).unwrap()
    }

    /// A daemon that only keeps the journal: it runs no turns, so idle
    /// mail waits for the engine.
    fn journal_daemon(&self) -> Daemon {
        self.daemon(&[])
    }

    /// A daemon whose model endpoint refuses every connection.
    fn engine_daemon(&self) -> Daemon {
        self.daemon(&[
            "--endpoint",
            "http://127.0.0.1:1/v1/chat/completions",
            "--model",
            MODEL,
        ])
    }

    fn daemon(&self, options: &[&str]) -> Daemon {
        let daemon = Daemon(
            self.command()
                .args(["daemon", "run"])
                .args(options)
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
                .unwrap(),
        );
        let socket = self.state().join("daemon.sock");
        let deadline = Instant::now() + Duration::from_secs(10);
        while UnixStream::connect(&socket).is_err() {
            assert!(Instant::now() < deadline, "the daemon did not start");
            thread::sleep(Duration::from_millis(20));
        }
        daemon
    }

    /// The journal, written while no daemon runs, with a root chat created
    /// from this directory so that its turns can run.
    fn journal(&self) -> Journal {
        let daemon = self.journal_daemon();
        let created = self.json(&["session", "new", "--name", "Parent chat"]);
        drop(daemon);
        let root: SessionId =
            serde_json::from_value(created["data"]["result"]["data"]["id"].clone()).unwrap();
        let state = self.state();
        let store = Store::open(state.join("journal.sqlite3")).unwrap();
        let blobs = BlobStore::open(state.join("blobs")).unwrap();
        Journal {
            store,
            blobs,
            policy: AgentPolicy::new(MODEL.into()),
            root,
        }
    }
}

struct Journal {
    store: Store,
    blobs: BlobStore,
    policy: AgentPolicy,
    root: SessionId,
}

impl Journal {
    fn agent(&mut self, actor: AgentActor, command: AgentCommand) -> AgentCommandResult {
        self.store
            .execute_agent(
                &AgentRequest {
                    id: CommandId::new(),
                    command,
                },
                actor,
                &self.policy,
                &self.blobs,
                2,
            )
            .unwrap()
            .outcome
            .result
    }

    fn spawn(&mut self, name: &str) -> AgentRecord {
        let AgentCommandResult::Agent(agent) = self.agent(
            AgentActor::User,
            AgentCommand::Spawn(Box::new(SpawnAgent {
                context: None,
                effort: None,
                reason: None,
                id: SessionId::new(),
                parent_id: self.root,
                branch_id: BranchId::new(),
                parent_goal: None,
                name: name.into(),
                objective: "Read the fixture and report.".into(),
                model: None,
                permissions: AgentPermissions {
                    files: AgentFileAccess::Read,
                    shell: false,
                    browser: false,
                    spawn: false,
                },
                workspace: AgentWorkspace::Research,
            })),
        ) else {
            panic!("expected an agent");
        };
        *agent
    }

    /// Start `agent`'s first turn and return its executor's actor.
    fn start(&mut self, agent: &AgentRecord) -> (RunLease, AgentActor) {
        let lease = self
            .store
            .claim_agent_turn(agent.id, MODEL, 3)
            .unwrap()
            .expect("the agent's first turn")
            .run
            .lease();
        (
            lease,
            AgentActor::Session {
                id: agent.id,
                lease,
            },
        )
    }

    fn send(
        &mut self,
        actor: AgentActor,
        (from, to): (SessionId, SessionId),
        kind: MailKind,
        body: &str,
    ) -> AgentMailEnvelope {
        let AgentCommandResult::Mail(mail) = self.agent(
            actor,
            AgentCommand::SendMail(Box::new(AgentMail {
                id: MailId::new(),
                from,
                to,
                reply_to: None,
                kind,
                body: body.into(),
                attachments: Vec::new(),
            })),
        ) else {
            panic!("expected mail");
        };
        *mail
    }

    fn run_state(&mut self, lease: RunLease, state: RunState, reason: Option<&str>) {
        self.store
            .execute(
                &CommandRequest::new(Command::SetRunState {
                    lease,
                    state,
                    reason: reason.map(Into::into),
                }),
                9,
            )
            .unwrap();
    }

    /// The root reads all its mail in a mail-started turn and answers.
    fn root_reads(&mut self) {
        let root = self.root;
        let claim = self
            .store
            .claim_agent_turn(root, MODEL, 500)
            .unwrap()
            .expect("the mail starts a root turn");
        let cursor = self.store.mailbox_cursor(root).unwrap();
        self.store
            .execute(
                &CommandRequest::new(Command::MarkMailDelivered {
                    session_id: root,
                    through: cursor.accepted,
                }),
                501,
            )
            .unwrap();
        let session = self.store.get_session(root).unwrap();
        let revision = self
            .store
            .get_branch(session.active_branch)
            .unwrap()
            .context_revision;
        self.store
            .execute(
                &CommandRequest::new(Command::AppendNode {
                    session_id: root,
                    branch_id: session.active_branch,
                    expected_revision: revision,
                    id: NodeId::new(),
                    payload: NodePayload::Message(Message::text(Role::Assistant, "Noted.")),
                    lease: Some(claim.run.lease()),
                    consume_mail: Some(MailConsumption {
                        expected_consumed: cursor.consumed,
                        through: cursor.accepted,
                    }),
                }),
                501,
            )
            .unwrap();
        self.run_state(claim.run.lease(), RunState::Completed, None);
        self.store.settle_agent_turn(claim.run.id, 502).unwrap();
    }
}

fn bodies_and_states(inbox: &Value) -> Vec<(String, Value)> {
    inbox
        .as_array()
        .unwrap()
        .iter()
        .map(|item| {
            assert!(item["accepted_at"].is_u64(), "{item}");
            (
                item["item"]["mail"]["body"].as_str().unwrap().to_owned(),
                item["state"].clone(),
            )
        })
        .collect()
}

#[test]
fn agents_inbox_unread_newest_with_state() {
    let fixture = Fixture::new();
    let mut journal = fixture.journal();
    let root = journal.root;
    let child = journal.spawn("Builder");
    let (_, actor) = journal.start(&child);
    journal.send(actor, (child.id, root), MailKind::Update, "Started.");
    journal.root_reads();
    journal.send(
        actor,
        (child.id, root),
        MailKind::Question,
        "Keep the old API?",
    );
    journal.send(actor, (child.id, root), MailKind::Update, "Tests pass.");
    drop(journal);
    let _daemon = fixture.journal_daemon();
    let root = root.to_string();

    // Unread only, newest first. This daemon runs no turns, so the root's
    // unread mail waits for the engine.
    let held = json!({"kind": "held", "reason": {"kind": "engine_stopped"}});
    let unread = fixture.json(&["agents", &root, "inbox", "--unread", "--newest"]);
    assert_eq!(
        bodies_and_states(&unread),
        [
            ("Tests pass.".to_owned(), held.clone()),
            ("Keep the old API?".to_owned(), held.clone()),
        ]
    );
    // Paging back from the newest.
    let sequence = unread[0]["item"]["sequence"].as_u64().unwrap().to_string();
    let older = fixture.json(&[
        "agents", &root, "inbox", "--unread", "--newest", "--before", &sequence, "--limit", "1",
    ]);
    assert_eq!(
        bodies_and_states(&older),
        [("Keep the old API?".to_owned(), held.clone())]
    );
    // Everything, oldest first, shows what the root already read.
    let all = fixture.json(&["agents", &root, "inbox"]);
    assert_eq!(
        bodies_and_states(&all)[0],
        ("Started.".to_owned(), json!({"kind": "read"}))
    );
}

/// Agent commands follow the CLI's exit-code table: with no daemon
/// listening, reads and changes alike exit 8 and say how to start one.
#[test]
fn agent_commands_exit_8_without_a_daemon() {
    let fixture = Fixture::new();
    let mut journal = fixture.journal();
    let root = journal.root;
    let child = journal.spawn("Builder");
    drop(journal);
    let (root, child) = (root.to_string(), child.id.to_string());
    for arguments in [
        &["agents", &root, "list"][..],
        &["agents", &root, "status", &child],
        &["agents", &root, "inbox", "--unread", "--newest"],
        &[
            "agents",
            &root,
            "send",
            &child,
            "Are you there?",
            "--kind",
            "question",
        ],
        &["agents", &root, "wake", &child],
        &["agents", &root, "wait", &child, "--timeout", "1"],
        &["agents", &root, "pause", &child],
        &["agents", &root, "reconcile", &child, "succeeded"],
        &["run", "jobs"],
    ] {
        let output = fixture.run(arguments);
        assert_eq!(output.status.code(), Some(8), "{arguments:?}: {output:?}");
        assert!(
            String::from_utf8_lossy(&output.stderr).contains("quip daemon is unavailable"),
            "{arguments:?}: {output:?}"
        );
    }
}

#[test]
fn agents_wait_timeout() {
    let fixture = Fixture::new();
    let mut journal = fixture.journal();
    let root = journal.root;
    let child = journal.spawn("Builder");
    drop(journal);
    let _daemon = fixture.journal_daemon();
    let (root, child) = (root.to_string(), child.id.to_string());

    let started = Instant::now();
    let output = fixture.run(&["agents", &root, "wait", &child, "--timeout", "1"]);
    assert!(!output.status.success(), "{output:?}");
    assert!(started.elapsed() < Duration::from_secs(10));
    let error = String::from_utf8_lossy(&output.stderr);
    assert!(
        error.contains(&format!(
            "Timed out after 1 s; agent {child} is still pending."
        )),
        "{error}"
    );
    // Giving up the wait leaves the agent as it was.
    let status = fixture.json(&["agents", &root, "status", &child]);
    assert_eq!(status["state"], "pending", "{status}");
}

#[test]
fn agents_follow_up_reopens_a_finished_child() {
    let fixture = Fixture::new();
    let mut journal = fixture.journal();
    let root = journal.root;
    let child = journal.spawn("Builder");
    let (lease, _) = journal.start(&child);
    // The child's run completes and the controller records its result, as
    // the scheduler does when a child reports.
    journal.run_state(lease, RunState::Completed, None);
    let child = journal.store.get_agent(child.id).unwrap();
    journal.agent(
        AgentActor::Controller,
        AgentCommand::Update {
            id: child.id,
            expected_revision: child.revision,
            state: AgentState::Complete,
            reason: None,
            result: Some(Box::new(AgentResult {
                summary: "Read the fixture.".into(),
                commit: None,
                diff: None,
                checks: Vec::new(),
                changed_paths: Vec::new(),
                unresolved: Vec::new(),
            })),
        },
    );
    journal.store.settle_agent_turn(lease.run_id, 9).unwrap();
    drop(journal);
    let (root, child) = (root.to_string(), child.id.to_string());
    // The child's turns read mail to it; the parent's turns, which may read
    // Quip's copy of the follow-up, end at once.
    let (endpoint, requests) = model_holding(format!(r#"\"to\":\"{child}\""#));
    let _daemon = fixture.daemon(&["--endpoint", &endpoint, "--model", MODEL]);
    let finished = fixture.json(&["agents", &root, "status", &child]);
    assert_eq!(finished["state"], "complete", "{finished}");

    let sent = fixture.json(&["agents", &root, "follow-up", &child, "Also write the docs."]);
    let delivery = &sent["result"]["data"]["delivery"];
    assert_eq!(
        delivery,
        &json!({"decision": {"kind": "wake"}, "text": "Sent."}),
        "{sent}"
    );
    // The reopened child's next turn reads the follow-up as its objective.
    let request = requests
        .recv_timeout(Duration::from_secs(20))
        .expect("the reopened child asks the model");
    assert!(request.contains("Also write the docs."), "{request}");
    // Its turn runs, and the result of the finished assignment is gone.
    let status = fixture.json(&["agents", &root, "status", &child]);
    assert_eq!(status["state"], "running", "{status}");
    assert_eq!(status["result"], Value::Null, "{status}");
}

/// A model endpoint that never answers a request containing `held`, so
/// that turn stays in flight, and answers every other request with a final
/// "Noted.". Returns its URL and the held request bodies.
fn model_holding(held: String) -> (String, std::sync::mpsc::Receiver<String>) {
    use std::io::{BufRead, BufReader, Read, Write};
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!(
        "http://{}/v1/chat/completions",
        listener.local_addr().unwrap()
    );
    let (sender, receiver) = std::sync::mpsc::channel();
    thread::spawn(move || {
        let mut open = Vec::new();
        for stream in listener.incoming() {
            let Ok(stream) = stream else { return };
            let mut reader = BufReader::new(stream);
            let mut length = 0;
            loop {
                let mut line = String::new();
                if reader.read_line(&mut line).unwrap_or(0) == 0 {
                    break;
                }
                let line = line.trim_end();
                if line.is_empty() {
                    break;
                }
                if let Some((name, value)) = line.split_once(':')
                    && name.eq_ignore_ascii_case("content-length")
                {
                    length = value.trim().parse().unwrap_or(0);
                }
            }
            let mut body = vec![0; length];
            if reader.read_exact(&mut body).is_err() {
                continue;
            }
            let body = String::from_utf8_lossy(&body).into_owned();
            if body.contains(&held) {
                open.push(reader);
                if sender.send(body).is_err() {
                    return;
                }
                continue;
            }
            let events = format!(
                "data: {}\n\ndata: [DONE]\n\n",
                json!({"choices": [{"index": 0, "delta": {"content": "Noted."}, "finish_reason": "stop"}]})
            );
            let _ = write!(
                reader.get_mut(),
                "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{events}",
                events.len()
            );
        }
    });
    (url, receiver)
}

/// The update-only exchanges counted between `parent` and `child`.
fn chatter(fixture: &Fixture, parent: SessionId, child: SessionId) -> u32 {
    rusqlite::Connection::open(fixture.state().join("journal.sqlite3"))
        .unwrap()
        .query_row(
            "SELECT coalesce((SELECT chatter FROM agent_edges
                              WHERE parent_id = ?1 AND child_id = ?2), 0)",
            [parent.to_string(), child.to_string()],
            |row| row.get(0),
        )
        .unwrap()
}

/// When the child's latest mail-started turn started, in milliseconds.
fn latest_mail_turn(fixture: &Fixture, child: SessionId) -> i64 {
    rusqlite::Connection::open(fixture.state().join("journal.sqlite3"))
        .unwrap()
        .query_row(
            "SELECT coalesce(max(started_at), 0) FROM agent_turns
             WHERE session_id = ?1 AND mail_started = 1",
            [child.to_string()],
            |row| row.get(0),
        )
        .unwrap()
}

#[test]
fn agents_wake_resets_chatter_and_retries_a_broken_recipient() {
    let fixture = Fixture::new();
    let mut journal = fixture.journal();
    let root = journal.root;
    let child = journal.spawn("Builder");
    let (lease, _) = journal.start(&child);
    // The user pauses the child, which stops at its boundary.
    let child = journal.store.get_agent(child.id).unwrap();
    journal.agent(
        AgentActor::User,
        AgentCommand::Update {
            id: child.id,
            expected_revision: child.revision,
            state: AgentState::Paused,
            reason: None,
            result: None,
        },
    );
    journal.run_state(lease, RunState::Paused, None);
    journal.store.settle_agent_turn(lease.run_id, 9).unwrap();
    // The user's question starts a one-turn answer run, which fails before
    // the child reads it.
    journal.send(
        AgentActor::User,
        (root, child.id),
        MailKind::Question,
        "Which file?",
    );
    let answer = journal
        .store
        .claim_agent_turn(child.id, MODEL, 10)
        .unwrap()
        .expect("the question starts an answer run");
    journal.run_state(
        answer.run.lease(),
        RunState::Blocked,
        Some("provider error"),
    );
    journal.store.settle_agent_turn(answer.run.id, 11).unwrap();
    drop(journal);
    rusqlite::Connection::open(fixture.state().join("journal.sqlite3"))
        .unwrap()
        .execute(
            "INSERT INTO agent_edges(parent_id, child_id, chatter) VALUES (?1, ?2, 4)
             ON CONFLICT(parent_id, child_id) DO UPDATE SET chatter = 4",
            [root.to_string(), child.id.to_string()],
        )
        .unwrap();

    let _daemon = fixture.engine_daemon();
    let (root_id, child_id) = (root.to_string(), child.id.to_string());
    // The question is held: mail starts no turn for the child until the user
    // wakes it.
    let inbox = fixture.json(&["agents", &child_id, "inbox", "--unread"]);
    assert_eq!(
        inbox[0]["state"],
        json!({"kind": "held", "reason": {"kind": "recipient_broken", "reason": "provider error"}}),
        "{inbox}"
    );
    thread::sleep(Duration::from_millis(300));
    assert_eq!(
        latest_mail_turn(&fixture, child.id),
        10,
        "nothing retried yet"
    );

    let woken = fixture.json(&["agents", &root_id, "wake", &child_id]);
    assert_eq!(woken["result"]["data"]["id"], json!(child.id), "{woken}");
    assert_eq!(chatter(&fixture, root, child.id), 0);
    // The scheduler tries the child's answer run again.
    let deadline = Instant::now() + Duration::from_secs(20);
    while latest_mail_turn(&fixture, child.id) == 10 {
        assert!(
            Instant::now() < deadline,
            "the child's mail turn was not retried"
        );
        thread::sleep(Duration::from_millis(50));
    }
}

/// The card `quip resume` reads for each of its rows, which it reads with
/// up to 100 others in one request, and the same card read alone.
fn session_card(fixture: &Fixture, id: SessionId) -> SessionCard {
    let paths = quip_runtime::RuntimePaths::new(fixture.state(), fixture.config()).unwrap();
    let (listed, alone) = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
        .block_on(async {
            let mut client = quip_runtime::Client::connect(&paths).await.unwrap();
            let listed = client
                .request(ClientAction::ListSessionCards { ids: vec![id] })
                .await
                .unwrap();
            let alone = client
                .request(ClientAction::GetSessionCard { session_id: id })
                .await
                .unwrap();
            (listed, alone)
        });
    let ServerResult::SessionCards { mut cards, more } = listed else {
        panic!("expected session cards");
    };
    let ServerResult::SessionCard(card) = alone else {
        panic!("expected a session card");
    };
    assert!(more.is_empty());
    assert_eq!(cards.len(), 1);
    let entry = cards.remove(0);
    assert_eq!(entry.session_id, id);
    assert_eq!(entry.card, card);
    card
}

#[test]
fn resume_rows_show_mail_badges() {
    let fixture = Fixture::new();
    let mut journal = fixture.journal();
    let root = journal.root;
    let child = journal.spawn("Builder");
    let (_, actor) = journal.start(&child);
    journal.send(actor, (child.id, root), MailKind::Update, "Started.");
    journal.root_reads();
    journal.send(
        actor,
        (child.id, root),
        MailKind::Question,
        "Keep the old API?",
    );
    journal.send(actor, (child.id, root), MailKind::Update, "Tests pass.");
    drop(journal);
    let _daemon = fixture.journal_daemon();

    // This daemon runs no turns, so both unread messages are held for the
    // engine. The root read its first message in a mail-started turn.
    let badges = session_card(&fixture, root)
        .mail
        .expect("the root has mail badges");
    assert_eq!(
        badges,
        MailBadges {
            held: 2,
            open_questions: 1,
            deferred: 0,
            mail_turns: 1,
        }
    );
    assert_eq!(
        quip_tui::resume_badges(&badges),
        "2 held messages · 1 open question · 1 turn started by agent mail"
    );
    // The child has none.
    assert_eq!(session_card(&fixture, child.id).mail, None);
}
