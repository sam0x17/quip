use base64::Engine as _;
use quip_types::*;
use std::{
    io::{BufRead, BufReader, Read, Write},
    net::Shutdown,
    os::fd::OwnedFd,
    os::unix::{
        fs::PermissionsExt,
        net::{UnixListener, UnixStream},
    },
    process::{Child, Command as ProcessCommand, Stdio},
    sync::mpsc,
    time::{Duration, Instant},
};

struct Fixture {
    directory: tempfile::TempDir,
    listener: UnixListener,
    session: Session,
    branch: Branch,
}

impl Fixture {
    fn new() -> Self {
        let directory = tempfile::Builder::new()
            .prefix("quip-print-")
            .tempdir_in("/tmp")
            .unwrap();
        std::fs::set_permissions(directory.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
        let listener = UnixListener::bind(directory.path().join("daemon.sock")).unwrap();
        listener.set_nonblocking(true).unwrap();
        let id = SessionId::new();
        let branch = Branch {
            id: BranchId::new(),
            session_id: id,
            head: None,
            context_revision: 7,
        };
        let session = Session {
            id,
            root_id: id,
            parent_id: None,
            copied_from: None,
            cwd: "/tmp".into(),
            name: "print".into(),
            environment: None,
            active_branch: branch.id,
            metadata_revision: 0,
            created_at: 0,
            updated_at: 0,
            archived: false,
            binding: None,
        };
        Self {
            directory,
            listener,
            session,
            branch,
        }
    }

    fn base_command(&self) -> ProcessCommand {
        let mut command = ProcessCommand::new(env!("CARGO_BIN_EXE_quip"));
        // A terminal launch reads the compatible agent directory and the overrides of what the
        // terminal can show from the environment, so the caller's must not reach it.
        command
            .env_remove("HOME")
            .env_remove(quip_types::compat::AGENT_DIR_VAR)
            .env_remove("QUIP_CONFIG_HOME")
            .env_remove("QUIP_TRUE_COLOR")
            .env_remove("QUIP_HYPERLINKS")
            .env_remove("QUIP_IMAGE_PROTOCOL")
            .stdin(Stdio::null())
            .env(
                "STRAPON_PRIVATE_PRINT_TEST",
                "never-echo-this-environment-value",
            )
            .arg("--state-dir")
            .arg(self.directory.path())
            .arg("--config-dir")
            .arg(self.directory.path().join("config"));
        command
    }

    fn command(&self, json: bool) -> ProcessCommand {
        let mut command = self.base_command();
        command
            .arg(if json { "--json" } else { "--print" })
            .arg("--session")
            .arg(self.session.id.to_string())
            .arg("test input");
        command
    }

    fn handshake(&self) -> (BufReader<UnixStream>, Run, CommandId) {
        let (mut stream, run, request) =
            self.prepare(self.open(), Message::text(Role::User, "test input"), true);
        let ClientAction::StartTurn(command) = &request.action else {
            unreachable!()
        };
        let command_id = command.id;
        reply(&mut stream, &request, receipt(command_id, &run));
        (stream, run, command_id)
    }

    /// Answers the connection on which the client finds the chat
    /// `--session` names with this fixture's chat, then accepts the next.
    fn open(&self) -> BufReader<UnixStream> {
        self.resolve();
        accept(&self.listener)
    }

    /// Answers the connection on which the client finds the chat
    /// `--session` names, before it reads any model catalog, with this
    /// fixture's chat.
    fn resolve(&self) {
        let mut stream = accept(&self.listener);
        let request = read(&mut stream);
        assert!(
            matches!(
                &request.action,
                ClientAction::ResolveSession { reference, .. }
                    if *reference == self.session.id.to_string()
            ),
            "{:?}",
            request.action
        );
        reply(
            &mut stream,
            &request,
            ServerResult::SessionMatch(Some(self.session.clone())),
        );
    }

    fn bind(&self, stream: &mut BufReader<UnixStream>) {
        let request = read(stream);
        assert!(
            matches!(request.action, ClientAction::BindSession { session_id } if session_id == self.session.id)
        );
        reply(
            stream,
            &request,
            ServerResult::BoundSession {
                session: self.session.clone(),
                ephemeral: false,
            },
        );
    }

    /// Answers the read of the chat's tool selection, which print mode makes
    /// for an existing chat, with no saved selection.
    fn tools(&self, stream: &mut BufReader<UnixStream>) {
        self.saved_tools(stream, ToolFlags::default());
    }

    /// Answers the read of the chat's tool selection with `flags` saved.
    fn saved_tools(&self, stream: &mut BufReader<UnixStream>, flags: ToolFlags) {
        let request = read(stream);
        assert!(
            matches!(request.action, ClientAction::GetChatTools { session_id } if session_id == self.session.id),
            "{:?}",
            request.action
        );
        reply(
            stream,
            &request,
            ServerResult::ChatTools(ChatToolsState {
                session_id: self.session.id,
                record: ToolFlagRecord {
                    revision: u64::from(!flags.is_default()),
                    flags,
                },
                ancestors: Vec::new(),
            }),
        );
    }

    fn prepare(
        &self,
        mut stream: BufReader<UnixStream>,
        expected: Message,
        get_session: bool,
    ) -> (BufReader<UnixStream>, Run, ClientRequest) {
        if get_session {
            self.bind(&mut stream);
        }
        self.tools(&mut stream);
        self.branch(&mut stream);
        self.turn(stream, expected)
    }

    fn branch(&self, stream: &mut BufReader<UnixStream>) {
        let request = read(stream);
        assert!(
            matches!(request.action, ClientAction::GetBranch { branch_id } if branch_id == self.branch.id)
        );
        reply(stream, &request, ServerResult::Branch(self.branch.clone()));
    }

    fn turn(
        &self,
        mut stream: BufReader<UnixStream>,
        expected: Message,
    ) -> (BufReader<UnixStream>, Run, ClientRequest) {
        let request = read(&mut stream);
        let ClientAction::StartTurn(command) = &request.action else {
            panic!("expected supervised turn");
        };
        let Command::BeginTurn {
            id,
            session_id,
            branch_id,
            expected_revision,
            message,
            ..
        } = &command.command
        else {
            panic!("expected BeginTurn");
        };
        assert_eq!(*session_id, self.session.id);
        assert_eq!(*branch_id, self.branch.id);
        assert_eq!(*expected_revision, 7);
        assert_eq!(*message, expected);
        let run = Run {
            id: *id,
            session_id: *session_id,
            branch_id: *branch_id,
            epoch: 1,
            state: RunState::Running,
            reason: None,
            pause_requested: false,
            pause_reason: None,
            final_response: None,
            model_retry: None,
        };
        (stream, run, request)
    }
}

fn receipt(command_id: CommandId, run: &Run) -> ServerResult {
    ServerResult::Command(Box::new(CommandOutcome {
        command_id,
        first_event: 10,
        last_event: 11,
        result: CommandResult::Run(run.clone()),
    }))
}

fn accept(listener: &UnixListener) -> BufReader<UnixStream> {
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        match listener.accept() {
            Ok((stream, _)) => {
                stream.set_nonblocking(false).unwrap();
                stream
                    .set_read_timeout(Some(Duration::from_secs(10)))
                    .unwrap();
                stream
                    .set_write_timeout(Some(Duration::from_secs(10)))
                    .unwrap();
                return BufReader::new(stream);
            }
            Err(error)
                if error.kind() == std::io::ErrorKind::WouldBlock && Instant::now() < deadline =>
            {
                std::thread::sleep(Duration::from_millis(10))
            }
            result => panic!("expected client connection: {result:?}"),
        }
    }
}

/// The next request. A project trust read is refused first, as a daemon
/// from before project trust refuses it, so print mode says nothing about
/// project resources.
fn read(stream: &mut BufReader<UnixStream>) -> ClientRequest {
    loop {
        let request = read_any(stream);
        if !matches!(request.action, ClientAction::GetProjectTrust { .. }) {
            return request;
        }
        refuse(
            stream,
            &request,
            ProtocolError::new(
                ErrorCode::InvalidRequest,
                "the daemon cannot read this request",
            ),
        );
    }
}

fn read_any(stream: &mut BufReader<UnixStream>) -> ClientRequest {
    let mut line = String::new();
    assert!(stream.read_line(&mut line).unwrap() > 0);
    serde_json::from_str(&line).unwrap()
}

fn reply(stream: &mut BufReader<UnixStream>, request: &ClientRequest, result: ServerResult) {
    serde_json::to_writer(
        stream.get_mut(),
        &ServerResponse {
            version: PROTOCOL_VERSION,
            request_id: request.request_id,
            result: Ok(result),
        },
    )
    .unwrap();
    stream.get_mut().write_all(b"\n").unwrap();
    stream.get_mut().flush().unwrap();
}

fn refuse(stream: &mut BufReader<UnixStream>, request: &ClientRequest, error: ProtocolError) {
    serde_json::to_writer(
        stream.get_mut(),
        &ServerResponse {
            version: PROTOCOL_VERSION,
            request_id: request.request_id,
            result: Err(error),
        },
    )
    .unwrap();
    stream.get_mut().write_all(b"\n").unwrap();
    stream.get_mut().flush().unwrap();
}

fn node(run: &Run, sequence: u64, payload: NodePayload) -> JournalEvent {
    JournalEvent {
        version: JOURNAL_VERSION,
        sequence,
        recorded_at: 0,
        session_id: run.session_id,
        event: Event::NodeAppended {
            node: ConversationNode {
                id: NodeId::new(),
                session_id: run.session_id,
                branch_id: run.branch_id,
                parent: None,
                payload,
                created_at: 0,
            },
            context_revision: sequence,
        },
    }
}

fn ended(run: &Run, sequence: u64, state: RunState) -> JournalEvent {
    let mut run = run.clone();
    run.epoch += 1;
    run.state = state;
    run.reason = (state != RunState::Completed).then(|| "test outcome".into());
    JournalEvent {
        version: JOURNAL_VERSION,
        sequence,
        recorded_at: 0,
        session_id: run.session_id,
        event: Event::RunChanged(run),
    }
}

fn assert_events(request: &ClientRequest) {
    assert!(matches!(request.action, ClientAction::ReadEvents { .. }));
}

#[test]
fn plain_print_emits_only_the_final_text_and_fetches_full_blob_bytes() {
    let fixture = Fixture::new();
    let mut command = fixture.command(false);
    let full_text = "café✓".repeat(24_000);
    let expected = format!("{full_text}\n");
    let server = std::thread::spawn(move || {
        let (mut stream, run, _) = fixture.handshake();
        let request = read(&mut stream);
        assert_events(&request);
        let source = BlobRef {
            sha256: "a".repeat(64),
            byte_length: full_text.len() as u64,
            media_type: "text/plain".into(),
        };
        let mut commentary = Message::text(Role::Assistant, "intermediate tool commentary");
        commentary.content.push(ContentBlock::ToolCall {
            call_id: "call".into(),
            name: "ls".into(),
            arguments: serde_json::json!({}),
            item: None,
        });
        let mut answer = Message::text(Role::Assistant, "");
        answer.content = vec![
            ContentBlock::thinking("private reasoning"),
            ContentBlock::TextBlob {
                source: BlobRef {
                    sha256: "b".repeat(64),
                    byte_length: 10,
                    media_type: "text/plain".into(),
                },
                preview: "thoughts".into(),
                kind: TextBlobKind::Thinking,
                seal: None,
                item: None,
            },
            ContentBlock::TextBlob {
                source: source.clone(),
                preview: "truncated preview".into(),
                kind: TextBlobKind::Text,
                seal: None,
                item: None,
            },
        ];
        reply(
            &mut stream,
            &request,
            ServerResult::Events(vec![
                node(&run, 12, NodePayload::Message(commentary)),
                node(&run, 13, NodePayload::Message(answer)),
                ended(&run, 14, RunState::Completed),
            ]),
        );
        let mut expected_offset = 0;
        while expected_offset < full_text.len() {
            let request = read(&mut stream);
            let ClientAction::ReadBlob {
                reference,
                offset,
                length,
            } = &request.action
            else {
                panic!("expected full text blob read");
            };
            assert_eq!(reference, &source);
            assert_eq!(*offset, expected_offset as u64);
            assert!(*length <= MAX_BLOB_CHUNK_BYTES);
            let end = (expected_offset + *length as usize).min(full_text.len());
            reply(
                &mut stream,
                &request,
                ServerResult::BlobChunk {
                    reference: source.clone(),
                    offset: *offset,
                    bytes: full_text.as_bytes()[expected_offset..end].to_vec(),
                },
            );
            expected_offset = end;
        }
    });
    let output = command.output().unwrap();
    server.join().unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(String::from_utf8(output.stdout).unwrap(), expected);
    assert!(output.stderr.is_empty());
}

/// While a capacity probe holds new turns, print mode sends the same turn
/// again, saying what the probe does whenever that changes, and prints the
/// answer once the turn is accepted after the probe.
#[test]
fn print_mode_sends_the_same_turn_again_while_a_capacity_probe_holds_new_turns() {
    let fixture = Fixture::new();
    let mut command = fixture.command(false);
    let server = std::thread::spawn(move || {
        let (mut stream, run, first) = fixture.prepare(
            fixture.open(),
            Message::text(Role::User, "test input"),
            true,
        );
        let ClientAction::StartTurn(turn) = first.action.clone() else {
            unreachable!()
        };
        let hold = |doing: &str| ProtocolError {
            code: ErrorCode::Busy,
            message: format!("a hardware probe {doing}; retry the same command ID"),
            detail: None,
        };
        let mut request = first;
        for doing in [
            "is measuring the engine (step 2 of 5)",
            "is measuring the engine (step 2 of 5)",
            "is starting the engine again",
        ] {
            refuse(&mut stream, &request, hold(doing));
            request = read(&mut stream);
            let ClientAction::StartTurn(again) = &request.action else {
                panic!("expected the same turn again");
            };
            assert_eq!(**again, *turn);
        }
        reply(&mut stream, &request, receipt(turn.id, &run));
        let request = read(&mut stream);
        assert_events(&request);
        reply(
            &mut stream,
            &request,
            ServerResult::Events(vec![
                node(
                    &run,
                    12,
                    NodePayload::Message(Message::text(Role::Assistant, "after the probe")),
                ),
                ended(&run, 13, RunState::Completed),
            ]),
        );
    });
    let output = command.output().unwrap();
    server.join().unwrap();
    let stderr = String::from_utf8(output.stderr).unwrap();
    assert!(output.status.success(), "{stderr}");
    assert_eq!(
        String::from_utf8(output.stdout).unwrap(),
        "after the probe\n"
    );
    assert_eq!(
        stderr,
        "quip: a hardware probe is measuring the engine (step 2 of 5); the prompt is sent when \
         it ends.\nquip: a hardware probe is starting the engine again; the prompt is sent when \
         it ends.\n"
    );
}

#[test]
fn json_stream_separates_preview_snapshots_and_durable_events() {
    let fixture = Fixture::new();
    let mut command = fixture.command(true);
    let server = std::thread::spawn(move || {
        let (mut stream, run, _) = fixture.handshake();
        let request = read(&mut stream);
        assert_events(&request);
        reply(&mut stream, &request, ServerResult::Events(Vec::new()));
        let request = read(&mut stream);
        assert!(matches!(request.action, ClientAction::GetRun { .. }));
        reply(&mut stream, &request, ServerResult::Run(run.clone()));
        let request = read(&mut stream);
        assert!(matches!(
            request.action,
            ClientAction::GetTurnPreview { after: None, .. }
        ));
        reply(
            &mut stream,
            &request,
            ServerResult::TurnPreview(Some(TurnPreview {
                lease: run.lease(),
                stream_id: "stream".into(),
                revision: 3,
                phase: TurnPhase::Generating,
                text: "draft".into(),
                thinking: "thinking".into(),
                tools: Vec::new(),
                usage: TokenUsage::default(),
                truncated: false,
                notices: Vec::new(),
                text_offset: 0,
                thinking_offset: 0,
                settings_keys: None,
                wait: None,
            })),
        );
        let request = read(&mut stream);
        assert_events(&request);
        reply(
            &mut stream,
            &request,
            ServerResult::Events(vec![
                node(
                    &run,
                    12,
                    NodePayload::Message(Message::text(Role::Assistant, "final")),
                ),
                ended(&run, 13, RunState::Completed),
            ]),
        );
    });
    let output = command.output().unwrap();
    server.join().unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let text = String::from_utf8(output.stdout).unwrap();
    let records: Vec<serde_json::Value> = text
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    assert_eq!(
        records
            .iter()
            .map(|record| record["type"].as_str().unwrap())
            .collect::<Vec<_>>(),
        ["session_start", "preview", "event", "event", "run_end"]
    );
    assert!(records.iter().all(|record| record["version"] == 1));
    assert_eq!(records.last().unwrap()["run"]["state"], "completed");
    assert!(!text.contains("never-echo-this-environment-value"));
    assert!(output.stderr.is_empty());
}

/// Plays a running run whose two previews both carry `notice`, then its
/// end.
fn serve_notice(fixture: Fixture, notice: &'static str) {
    let (mut stream, run, _) = fixture.handshake();
    for revision in [1, 2] {
        let request = read(&mut stream);
        assert_events(&request);
        reply(&mut stream, &request, ServerResult::Events(Vec::new()));
        let request = read(&mut stream);
        assert!(matches!(request.action, ClientAction::GetRun { .. }));
        reply(&mut stream, &request, ServerResult::Run(run.clone()));
        let request = read(&mut stream);
        assert!(matches!(
            request.action,
            ClientAction::GetTurnPreview { .. }
        ));
        reply(
            &mut stream,
            &request,
            ServerResult::TurnPreview(Some(TurnPreview {
                lease: run.lease(),
                stream_id: "stream".into(),
                revision,
                phase: TurnPhase::Generating,
                text: "draft".into(),
                thinking: String::new(),
                tools: Vec::new(),
                usage: TokenUsage::default(),
                truncated: false,
                notices: vec![notice.into()],
                text_offset: 0,
                thinking_offset: 0,
                settings_keys: None,
                wait: None,
            })),
        );
    }
    let request = read(&mut stream);
    assert_events(&request);
    reply(
        &mut stream,
        &request,
        ServerResult::Events(vec![
            node(
                &run,
                12,
                NodePayload::Message(Message::text(Role::Assistant, "final")),
            ),
            ended(&run, 13, RunState::Completed),
        ]),
    );
    // The last look after the run ends finds nothing new.
    let request = read(&mut stream);
    assert!(matches!(
        request.action,
        ClientAction::GetTurnPreview { .. }
    ));
    reply(&mut stream, &request, ServerResult::TurnPreview(None));
}

/// A provider's one-time notice, the Codex pipe's or the Claude-session
/// transport's (CP §3.4, CT §3.3), is one `Warning:` line on stderr in
/// print mode and one `notice` record in JSON mode, however many previews
/// carry it, and the run goes on: it never waits for an answer.
#[test]
fn a_provider_notice_is_a_warning_on_stderr_once_in_print_mode_and_a_record_in_json() {
    for notice in [
        "Quip is using your Codex login through the Codex pipe",
        "Quip is using your Claude Code login (Claude subscription, ~/.claude) through the \
         Claude-session transport",
    ] {
        let fixture = Fixture::new();
        let mut command = fixture.command(false);
        let server = std::thread::spawn(move || serve_notice(fixture, notice));
        let output = command.output().unwrap();
        server.join().unwrap();
        assert!(output.status.success());
        assert_eq!(output.stdout, b"final\n");
        assert_eq!(
            String::from_utf8(output.stderr).unwrap(),
            format!("Warning: {notice}\n")
        );

        let fixture = Fixture::new();
        let mut command = fixture.command(true);
        let server = std::thread::spawn(move || serve_notice(fixture, notice));
        let output = command.output().unwrap();
        server.join().unwrap();
        assert!(output.status.success());
        assert!(output.stderr.is_empty());
        let records: Vec<serde_json::Value> = String::from_utf8(output.stdout)
            .unwrap()
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        let notices: Vec<_> = records
            .iter()
            .filter(|record| record["type"] == "notice")
            .collect();
        assert_eq!(notices.len(), 1);
        assert_eq!(notices[0]["text"], notice);
        assert_eq!(records.last().unwrap()["type"], "run_end");
    }
}

/// A turn an unusable provider blocked ends with exit 3 and, in JSON mode,
/// a typed `provider_unavailable` error before `run_end` (EP §6.11).
#[test]
fn an_unusable_provider_is_a_typed_error_with_exit_3() {
    const REASON: &str = "provider_unavailable: claude.no_usable_credential. Quip found no \
        Claude credential it can use in this chat's environment or your Claude settings.";
    for json in [false, true] {
        let fixture = Fixture::new();
        let mut command = fixture.command(json);
        let server = std::thread::spawn(move || {
            let (mut stream, run, _) = fixture.handshake();
            let request = read(&mut stream);
            assert_events(&request);
            let JournalEvent {
                event: Event::RunChanged(mut blocked),
                ..
            } = ended(&run, 12, RunState::Blocked)
            else {
                unreachable!()
            };
            blocked.reason = Some(REASON.into());
            reply(
                &mut stream,
                &request,
                ServerResult::Events(vec![JournalEvent {
                    version: JOURNAL_VERSION,
                    sequence: 12,
                    recorded_at: 0,
                    session_id: run.session_id,
                    event: Event::RunChanged(blocked),
                }]),
            );
        });
        let output = command.output().unwrap();
        server.join().unwrap();
        assert_eq!(output.status.code(), Some(3), "{output:?}");
        let stderr = String::from_utf8(output.stderr).unwrap();
        if json {
            let records: Vec<serde_json::Value> = String::from_utf8(output.stdout)
                .unwrap()
                .lines()
                .map(|line| serde_json::from_str(line).unwrap())
                .collect();
            let types: Vec<&str> = records
                .iter()
                .map(|record| record["type"].as_str().unwrap())
                .collect();
            assert_eq!(types, ["session_start", "event", "error", "run_end"]);
            let error = &records[2];
            assert_eq!(error["error"], "provider_unavailable");
            assert_eq!(error["code"], "claude.no_usable_credential");
            assert!(
                error["guidance"]
                    .as_str()
                    .unwrap()
                    .starts_with("Quip found no Claude credential")
            );
            assert_eq!(error["run_id"], records[3]["run_id"]);
        } else {
            assert!(output.stdout.is_empty());
        }
        assert_eq!(
            stderr,
            "quip: provider unavailable (claude.no_usable_credential): Quip found no Claude \
             credential it can use in this chat's environment or your Claude settings.\n"
        );
    }
}

#[test]
fn stopped_runs_print_partial_text_and_return_distinct_statuses() {
    for (state, code) in [
        (RunState::Paused, 2),
        (RunState::Blocked, 3),
        (RunState::Interrupted, 4),
        (RunState::Cancelled, 5),
    ] {
        let fixture = Fixture::new();
        let mut command = fixture.command(false);
        let server = std::thread::spawn(move || {
            let (mut stream, run, _) = fixture.handshake();
            let request = read(&mut stream);
            assert_events(&request);
            reply(
                &mut stream,
                &request,
                ServerResult::Events(vec![
                    node(
                        &run,
                        12,
                        NodePayload::InterruptedAssistant {
                            run_id: run.id,
                            content: vec![
                                ContentBlock::thinking("hidden"),
                                ContentBlock::text("partial text"),
                            ],
                            model: None,
                            usage: None,
                            reason: "truncated".into(),
                            partial_response: serde_json::Value::Null,
                            failure: None,
                        },
                    ),
                    ended(&run, 13, state),
                ]),
            );
        });
        let output = command.output().unwrap();
        server.join().unwrap();
        assert_eq!(
            output.status.code(),
            Some(code),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert_eq!(output.stdout, b"partial text\n");
        assert!(
            String::from_utf8(output.stderr)
                .unwrap()
                .contains(&format!("{state:?}"))
        );
    }
}

#[test]
fn broken_stdout_detaches_without_sending_a_pause() {
    let fixture = Fixture::new();
    let mut command = fixture.command(true);
    let (_reader, writer) = UnixStream::pair().unwrap();
    let stdout = OwnedFd::from(writer.try_clone().unwrap());
    let (closed, wait_closed) = mpsc::channel();
    let server = std::thread::spawn(move || {
        let (mut stream, run, request) = fixture.prepare(
            fixture.open(),
            Message::text(Role::User, "test input"),
            true,
        );
        wait_closed.recv_timeout(Duration::from_secs(10)).unwrap();
        let ClientAction::StartTurn(command) = &request.action else {
            unreachable!()
        };
        reply(&mut stream, &request, receipt(command.id, &run));
        let mut line = String::new();
        assert_eq!(
            stream.read_line(&mut line).unwrap(),
            0,
            "a broken pipe must not cancel a daemon-owned run"
        );
        assert!(
            matches!(fixture.listener.accept(), Err(error) if error.kind() == std::io::ErrorKind::WouldBlock)
        );
    });
    let mut child = ChildGuard(Some(
        command
            .stdout(Stdio::from(stdout))
            .stderr(Stdio::piped())
            .spawn()
            .unwrap(),
    ));
    // Closing a pipe's reader can leave it open in a concurrent fork until
    // exec. Shutdown causes EPIPE even when another process inherits a copy.
    writer.shutdown(Shutdown::Write).unwrap();
    closed.send(()).unwrap();
    wait_exit(&mut child);
    let output = child.wait_with_output().unwrap();
    server.join().unwrap();
    assert_eq!(output.status.code(), Some(1));
}

fn signal(child: &Child) {
    rustix::process::kill_process(
        rustix::process::Pid::from_raw(child.id() as i32).unwrap(),
        rustix::process::Signal::INT,
    )
    .unwrap();
}

struct ChildGuard(Option<Child>);
impl ChildGuard {
    fn wait_with_output(mut self) -> std::io::Result<std::process::Output> {
        self.0.take().unwrap().wait_with_output()
    }
}
impl std::ops::Deref for ChildGuard {
    type Target = Child;
    fn deref(&self) -> &Child {
        self.0.as_ref().unwrap()
    }
}
impl std::ops::DerefMut for ChildGuard {
    fn deref_mut(&mut self) -> &mut Child {
        self.0.as_mut().unwrap()
    }
}
impl Drop for ChildGuard {
    fn drop(&mut self) {
        if let Some(mut child) = self.0.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

fn wait_exit(child: &mut Child) {
    let deadline = Instant::now() + Duration::from_secs(10);
    while child.try_wait().unwrap().is_none() {
        if Instant::now() >= deadline {
            child.kill().unwrap();
            child.wait().unwrap();
            panic!("print client did not exit within its test deadline");
        }
        std::thread::sleep(Duration::from_millis(10));
    }
}

#[test]
fn ctrl_c_durably_pauses_the_original_lease_and_waits_for_cleanup() {
    let fixture = Fixture::new();
    let mut command = fixture.command(false);
    let (ready, observed) = mpsc::channel();
    let server = std::thread::spawn(move || {
        let (mut stream, run, _) = fixture.handshake();
        let request = read(&mut stream);
        assert_events(&request);
        ready.send(()).unwrap();
        let mut control = accept(&fixture.listener);
        let request = read(&mut control);
        let ClientAction::CancelTurn(command) = &request.action else {
            panic!("expected durable pause");
        };
        assert!(
            matches!(command.command, Command::RequestRunPause { lease } if lease == run.lease())
        );
        let mut pending = run.clone();
        pending.pause_requested = true;
        reply(&mut control, &request, receipt(command.id, &pending));
        let mut resumed = control;
        let request = read(&mut resumed);
        assert_events(&request);
        reply(
            &mut resumed,
            &request,
            ServerResult::Events(vec![ended(&run, 12, RunState::Paused)]),
        );
    });
    let mut child = ChildGuard(Some(
        command
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap(),
    ));
    observed.recv_timeout(Duration::from_secs(10)).unwrap();
    signal(&child);
    wait_exit(&mut child);
    let output = child.wait_with_output().unwrap();
    server.join().unwrap();
    assert_eq!(
        output.status.code(),
        Some(130),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
fn second_ctrl_c_detaches_while_pause_acknowledgement_is_delayed() {
    let fixture = Fixture::new();
    let mut command = fixture.command(false);
    let (ready, observed) = mpsc::channel();
    let server = std::thread::spawn(move || {
        let (mut stream, _, _) = fixture.handshake();
        let request = read(&mut stream);
        assert_events(&request);
        ready.send(()).unwrap();
        let mut control = accept(&fixture.listener);
        let request = read(&mut control);
        assert!(matches!(request.action, ClientAction::CancelTurn(_)));
        ready.send(()).unwrap();
        let mut rest = String::new();
        assert_eq!(control.read_line(&mut rest).unwrap(), 0);
    });
    let mut child = ChildGuard(Some(
        command
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap(),
    ));
    observed.recv_timeout(Duration::from_secs(10)).unwrap();
    signal(&child);
    observed.recv_timeout(Duration::from_secs(10)).unwrap();
    signal(&child);
    wait_exit(&mut child);
    let output = child.wait_with_output().unwrap();
    server.join().unwrap();
    assert_eq!(output.status.code(), Some(130));
    assert!(
        String::from_utf8(output.stderr)
            .unwrap()
            .contains("unconfirmed")
    );
}

#[test]
fn ctrl_c_during_turn_acceptance_requests_pause_without_resubmitting() {
    let fixture = Fixture::new();
    let mut command = fixture.command(false);
    let (ready, observed) = mpsc::channel();
    let server = std::thread::spawn(move || {
        let (mut original, run, _) = fixture.prepare(
            fixture.open(),
            Message::text(Role::User, "test input"),
            true,
        );
        ready.send(()).unwrap();
        let mut control = accept(&fixture.listener);
        let request = read(&mut control);
        let ClientAction::CancelTurn(command) = &request.action else {
            panic!("accepted identity must be cancelled, never resubmitted");
        };
        assert!(
            matches!(command.command, Command::RequestRunPause { lease } if lease == run.lease())
        );
        let mut pending = run.clone();
        pending.pause_requested = true;
        reply(&mut control, &request, receipt(command.id, &pending));
        let mut rest = String::new();
        assert_eq!(original.read_line(&mut rest).unwrap(), 0);
    });
    let mut child = ChildGuard(Some(
        command
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap(),
    ));
    observed.recv_timeout(Duration::from_secs(10)).unwrap();
    signal(&child);
    wait_exit(&mut child);
    let output = child.wait_with_output().unwrap();
    server.join().unwrap();
    assert_eq!(output.status.code(), Some(130));
    let error = String::from_utf8(output.stderr).unwrap();
    assert!(error.contains("possibly accepted"));
    assert!(
        !error.contains("run ended"),
        "must not claim unobserved termination: {error}"
    );
}

#[test]
fn daemon_failure_after_pause_acknowledgement_preserves_interrupt_status() {
    let fixture = Fixture::new();
    let mut command = fixture.command(false);
    let (ready, observed) = mpsc::channel();
    let server = std::thread::spawn(move || {
        let (mut original, run, _) = fixture.handshake();
        let request = read(&mut original);
        assert_events(&request);
        ready.send(()).unwrap();
        let mut control = accept(&fixture.listener);
        let request = read(&mut control);
        let ClientAction::CancelTurn(command) = &request.action else {
            panic!("expected pause");
        };
        let mut pending = run.clone();
        pending.pause_requested = true;
        reply(&mut control, &request, receipt(command.id, &pending));
        let mut resumed = control;
        let request = read(&mut resumed);
        assert_events(&request);
        // Close this request without a reply, after the pause was acknowledged.
    });
    let mut child = ChildGuard(Some(
        command
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap(),
    ));
    observed.recv_timeout(Duration::from_secs(10)).unwrap();
    signal(&child);
    wait_exit(&mut child);
    let output = child.wait_with_output().unwrap();
    server.join().unwrap();
    assert_eq!(
        output.status.code(),
        Some(130),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
fn piped_input_automatically_selects_print_and_precedes_the_prompt() {
    let fixture = Fixture::new();
    let mut command = fixture.base_command();
    command
        .arg("--session")
        .arg(fixture.session.id.to_string())
        .arg("explicit prompt")
        .stdin(Stdio::piped());
    let server = std::thread::spawn(move || {
        let (mut stream, run, request) = fixture.prepare(
            fixture.open(),
            Message::text(Role::User, "piped input\nexplicit prompt"),
            true,
        );
        let ClientAction::StartTurn(command) = &request.action else {
            unreachable!()
        };
        reply(&mut stream, &request, receipt(command.id, &run));
        let request = read(&mut stream);
        assert_events(&request);
        reply(
            &mut stream,
            &request,
            ServerResult::Events(vec![
                node(
                    &run,
                    12,
                    NodePayload::Message(Message::text(Role::Assistant, "answer")),
                ),
                ended(&run, 13, RunState::Completed),
            ]),
        );
    });
    let mut child = ChildGuard(Some(
        command
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap(),
    ));
    child
        .stdin
        .take()
        .unwrap()
        .write_all(b"piped input\n")
        .unwrap();
    let output = child.wait_with_output().unwrap();
    server.join().unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(output.stdout, b"answer\n");
}

#[test]
fn large_piped_prompt_uploads_before_submission_and_keeps_exact_utf8() {
    let fixture = Fixture::new();
    let mut command = fixture.command(false);
    command.stdin(Stdio::piped());
    let input = "αβ café\n".repeat(110_000);
    let expected = format!("{input}test input");
    assert!(expected.len() > 1024 * 1024);
    let server = std::thread::spawn(move || {
        let mut stream = fixture.open();
        fixture.bind(&mut stream);
        fixture.tools(&mut stream);
        fixture.branch(&mut stream);
        let request = read(&mut stream);
        let ClientAction::StoreTextBlob { base64 } = &request.action else {
            panic!("large prompt needs an upload after session selection");
        };
        assert_eq!(
            base64::engine::general_purpose::STANDARD
                .decode(base64)
                .unwrap(),
            expected.as_bytes()
        );
        let (_, uploads) = quip_runtime::prompt::UserPrompt::from(expected.clone())
            .prepare()
            .unwrap();
        let source = uploads[0].reference.clone();
        reply(
            &mut stream,
            &request,
            ServerResult::StoredBlob(source.clone()),
        );
        let mut end = MAX_TEXT_BLOB_PREVIEW_BYTES;
        while !expected.is_char_boundary(end) {
            end -= 1;
        }
        let mut message = Message::text(Role::User, "");
        message.content = vec![ContentBlock::TextBlob {
            source,
            preview: expected[..end].to_owned(),
            kind: TextBlobKind::Text,
            seal: None,
            item: None,
        }];
        let (mut stream, run, request) = fixture.turn(stream, message);
        let ClientAction::StartTurn(command) = &request.action else {
            unreachable!()
        };
        reply(&mut stream, &request, receipt(command.id, &run));
        let request = read(&mut stream);
        assert_events(&request);
        reply(
            &mut stream,
            &request,
            ServerResult::Events(vec![
                node(
                    &run,
                    12,
                    NodePayload::Message(Message::text(Role::Assistant, "uploaded")),
                ),
                ended(&run, 13, RunState::Completed),
            ]),
        );
    });
    let mut child = ChildGuard(Some(
        command
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap(),
    ));
    child
        .stdin
        .take()
        .unwrap()
        .write_all(input.as_bytes())
        .unwrap();
    let output = child.wait_with_output().unwrap();
    server.join().unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(output.stdout, b"uploaded\n");
}

#[test]
fn continue_pages_past_children_and_other_projects() {
    let mut fixture = Fixture::new();
    fixture.session.cwd = std::fs::canonicalize(fixture.directory.path())
        .unwrap()
        .to_str()
        .unwrap()
        .into();
    let mut command = fixture.base_command();
    command
        .current_dir(fixture.directory.path())
        .args(["--print", "--continue", "test input"]);
    let server = std::thread::spawn(move || {
        let mut stream = accept(&fixture.listener);
        let request = read(&mut stream);
        assert!(matches!(
            request.action,
            ClientAction::ListSessionPage { before: None, .. }
        ));
        let mut child = fixture.session.clone();
        child.id = SessionId::new();
        child.parent_id = Some(fixture.session.id);
        child.updated_at = 4;
        let mut other = fixture.session.clone();
        other.id = SessionId::new();
        other.cwd = "/missing-other-project".into();
        other.updated_at = 3;
        reply(
            &mut stream,
            &request,
            ServerResult::Sessions(vec![child, other.clone()]),
        );
        let request = read(&mut stream);
        assert!(
            matches!(request.action, ClientAction::ListSessionPage { before: Some(SessionCursor { id, updated_at: 3 }), .. } if id == other.id)
        );
        reply(
            &mut stream,
            &request,
            ServerResult::Sessions(vec![fixture.session.clone()]),
        );
        let (mut stream, run, request) =
            fixture.prepare(stream, Message::text(Role::User, "test input"), false);
        let ClientAction::StartTurn(command) = &request.action else {
            unreachable!()
        };
        reply(&mut stream, &request, receipt(command.id, &run));
        let request = read(&mut stream);
        assert_events(&request);
        reply(
            &mut stream,
            &request,
            ServerResult::Events(vec![ended(&run, 12, RunState::Completed)]),
        );
    });
    let output = command.output().unwrap();
    server.join().unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
fn missing_daemon_reports_how_to_start_without_creating_directories() {
    let directory = tempfile::tempdir().unwrap();
    let state = directory.path().join("missing-state");
    let config = directory.path().join("missing-config");
    let output = ProcessCommand::new(env!("CARGO_BIN_EXE_quip"))
        .env_remove("HOME")
        .stdin(Stdio::null())
        .arg("--state-dir")
        .arg(&state)
        .arg("--config-dir")
        .arg(&config)
        .args(["--print", "task"])
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(8), "unreachable");
    assert!(output.stdout.is_empty());
    assert!(
        String::from_utf8(output.stderr)
            .unwrap()
            .contains("quip daemon run")
    );
    assert!(!state.exists());
    assert!(!config.exists());
}

#[test]
fn observed_completion_drains_pending_history_before_printing() {
    let fixture = Fixture::new();
    let mut command = fixture.command(false);
    let server = std::thread::spawn(move || {
        let (mut stream, run, _) = fixture.handshake();
        let request = read(&mut stream);
        assert_events(&request);
        reply(&mut stream, &request, ServerResult::Events(Vec::new()));
        let request = read(&mut stream);
        assert!(matches!(request.action, ClientAction::GetRun { .. }));
        let Event::RunChanged(completed) = ended(&run, 13, RunState::Completed).event else {
            unreachable!()
        };
        reply(&mut stream, &request, ServerResult::Run(completed));
        let request = read(&mut stream);
        assert!(matches!(request.action, ClientAction::Status));
        reply(
            &mut stream,
            &request,
            ServerResult::Status {
                journal_version: JOURNAL_VERSION,
                last_event: 13,
                daemon_pid: 1,
            },
        );
        let request = read(&mut stream);
        assert_events(&request);
        reply(
            &mut stream,
            &request,
            ServerResult::Events(vec![node(
                &run,
                12,
                NodePayload::Message(Message::text(Role::Assistant, "final from next page")),
            )]),
        );
        let request = read(&mut stream);
        assert_events(&request);
        reply(
            &mut stream,
            &request,
            ServerResult::Events(vec![ended(&run, 13, RunState::Completed)]),
        );
    });
    let output = command.output().unwrap();
    server.join().unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(output.stdout, b"final from next page\n");
}

#[test]
fn newer_executor_preview_does_not_enter_the_requested_turn_stream() {
    let fixture = Fixture::new();
    let mut command = fixture.command(true);
    let server = std::thread::spawn(move || {
        let (mut stream, run, _) = fixture.handshake();
        let request = read(&mut stream);
        assert_events(&request);
        reply(&mut stream, &request, ServerResult::Events(Vec::new()));
        let request = read(&mut stream);
        let mut resumed = run.clone();
        resumed.epoch = 3;
        reply(&mut stream, &request, ServerResult::Run(resumed.clone()));
        let request = read(&mut stream);
        assert!(matches!(
            request.action,
            ClientAction::GetTurnPreview { .. }
        ));
        reply(
            &mut stream,
            &request,
            ServerResult::TurnPreview(Some(TurnPreview {
                lease: resumed.lease(),
                stream_id: "newer-attempt".into(),
                revision: 1,
                phase: TurnPhase::Generating,
                text: "must-not-leak-newer-attempt".into(),
                thinking: String::new(),
                tools: Vec::new(),
                usage: TokenUsage::default(),
                truncated: false,
                notices: Vec::new(),
                text_offset: 0,
                thinking_offset: 0,
                settings_keys: None,
                wait: None,
            })),
        );
        let request = read(&mut stream);
        assert_events(&request);
        reply(
            &mut stream,
            &request,
            ServerResult::Events(vec![ended(&run, 12, RunState::Paused)]),
        );
    });
    let output = command.output().unwrap();
    server.join().unwrap();
    assert_eq!(output.status.code(), Some(2));
    let text = String::from_utf8(output.stdout).unwrap();
    assert!(!text.contains("must-not-leak"));
    let records: Vec<serde_json::Value> = text
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    assert_eq!(records.last().unwrap()["run"]["epoch"], 2);
}

#[test]
fn interruption_during_terminal_json_write_does_not_follow_a_resumed_run() {
    let fixture = Fixture::new();
    let mut command = fixture.command(true);
    let (pausing, paused) = mpsc::channel();
    let server = std::thread::spawn(move || {
        let (mut stream, run, _) = fixture.handshake();
        let request = read(&mut stream);
        assert_events(&request);
        let mut terminal = ended(&run, 12, RunState::Paused);
        let Event::RunChanged(stopped) = &mut terminal.event else {
            unreachable!()
        };
        stopped.reason = Some("large paused reason ".repeat(20_000));
        reply(&mut stream, &request, ServerResult::Events(vec![terminal]));
        let mut control = accept(&fixture.listener);
        let request = read(&mut control);
        let ClientAction::CancelTurn(command) = &request.action else {
            panic!("expected pause");
        };
        assert!(
            matches!(command.command, Command::RequestRunPause { lease } if lease == run.lease())
        );
        serde_json::to_writer(
            control.get_mut(),
            &ServerResponse {
                version: PROTOCOL_VERSION,
                request_id: request.request_id,
                result: Err(ProtocolError::new(
                    ErrorCode::Conflict,
                    "original epoch already ended",
                )),
            },
        )
        .unwrap();
        control.get_mut().write_all(b"\n").unwrap();
        control.get_mut().flush().unwrap();
        let mut reconnected = control;
        pausing.send(()).unwrap();
        let mut unexpected = String::new();
        assert_eq!(
            reconnected.read_line(&mut unexpected).unwrap(),
            0,
            "the settled attempt must not query and follow a later resumed epoch: {unexpected}"
        );
    });
    let mut child = ChildGuard(Some(
        command
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap(),
    ));
    let mut stdout = BufReader::new(child.stdout.take().unwrap());
    let mut prefix = Vec::new();
    stdout.read_until(b'\n', &mut prefix).unwrap();
    let mut first_event_byte = [0];
    stdout.read_exact(&mut first_event_byte).unwrap();
    prefix.extend(first_event_byte);
    signal(&child);
    paused.recv_timeout(Duration::from_secs(10)).unwrap();
    let drain = std::thread::spawn(move || {
        stdout.read_to_end(&mut prefix).unwrap();
        prefix
    });
    let output = child.wait_with_output().unwrap();
    server.join().unwrap();
    assert_eq!(output.status.code(), Some(130));
    let bytes = drain.join().unwrap();
    let text = String::from_utf8(bytes).unwrap();
    let records: Vec<serde_json::Value> = text
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    assert_eq!(records.last().unwrap()["type"], "run_end");
    assert_eq!(records.last().unwrap()["run"]["epoch"], 2);
    assert_eq!(records.last().unwrap()["run"]["state"], "paused");
}

#[path = "print/ephemeral.rs"]
mod ephemeral;

#[path = "print/model_flags.rs"]
mod model_flags;

#[path = "print/tool_flags.rs"]
mod tool_flags;

#[path = "print/session_flags.rs"]
mod session_flags;

#[path = "support/pty.rs"]
mod pty;

#[path = "print/list_models.rs"]
mod list_models;

#[path = "print/providers.rs"]
mod providers;

#[path = "print/codex.rs"]
mod codex;

#[path = "../../quip-models/tests/support/fake_providers.rs"]
#[allow(dead_code)]
mod fake_providers;

#[path = "print/theme_flags.rs"]
mod theme_flags;

#[test]
fn cli_prompts_expand_templates_once_and_preserve_unknown_and_builtin_commands() {
    for (input, query, expansion) in [
        ("/review \"two words\"", true, Some("/quit as literal text")),
        ("  /unknown arg", true, None),
        ("  /review branch", true, Some("resolved branch")),
        ("/empty", true, Some(" \n  ")),
        ("/quit", false, None),
    ] {
        for print in [true, false] {
            let fixture = Fixture::new();
            let mut command = fixture.base_command();
            if print {
                command.args([
                    "--print",
                    "--session",
                    &fixture.session.id.to_string(),
                    input,
                ]);
            } else {
                command.args(["session", "prompt", &fixture.session.id.to_string(), input]);
            }
            let server = std::thread::spawn(move || {
                let mut stream = if print {
                    fixture.open()
                } else {
                    accept(&fixture.listener)
                };
                fixture.bind(&mut stream);
                // `quip session prompt` applies no chat flags.
                if print {
                    fixture.tools(&mut stream);
                }
                fixture.branch(&mut stream);
                if query {
                    let request = read(&mut stream);
                    assert!(matches!(
                        &request.action,
                        ClientAction::ExpandPromptTemplate { session_id, input: typed, templates_only: false }
                            if *session_id == fixture.session.id && typed == input.trim_start()
                    ));
                    reply(
                        &mut stream,
                        &request,
                        ServerResult::ExpandedPrompt(expansion.map(str::to_owned)),
                    );
                }
                if expansion.is_some_and(|text| text.trim().is_empty()) {
                    assert_eq!(stream.read_line(&mut String::new()).unwrap(), 0);
                    return;
                }
                let expected = Message::text(Role::User, expansion.unwrap_or(input));
                let (mut stream, run, request) = fixture.turn(stream, expected);
                let ClientAction::StartTurn(command) = &request.action else {
                    unreachable!()
                };
                reply(&mut stream, &request, receipt(command.id, &run));
                if print {
                    let request = read(&mut stream);
                    assert_events(&request);
                    reply(
                        &mut stream,
                        &request,
                        ServerResult::Events(vec![ended(&run, 12, RunState::Completed)]),
                    );
                }
            });
            let output = command.output().unwrap();
            server.join().unwrap();
            if expansion.is_some_and(|text| text.trim().is_empty()) {
                assert!(!output.status.success());
                assert!(
                    String::from_utf8_lossy(&output.stderr).contains("expanded prompt is empty")
                );
                continue;
            }
            assert!(
                output.status.success(),
                "{}",
                String::from_utf8_lossy(&output.stderr)
            );
        }
    }
}

fn reply_result(
    stream: &mut BufReader<UnixStream>,
    request: &ClientRequest,
    result: Result<ServerResult, ProtocolError>,
) {
    serde_json::to_writer(
        stream.get_mut(),
        &ServerResponse {
            version: PROTOCOL_VERSION,
            request_id: request.request_id,
            result,
        },
    )
    .unwrap();
    stream.get_mut().write_all(b"\n").unwrap();
    stream.get_mut().flush().unwrap();
}

#[test]
fn skill_commands_send_the_block_the_template_or_the_typed_text_after_a_skill_that_cannot_be_read()
{
    let block = "<skill name=\"fixture\" location=\"/s/SKILL.md\">\nReferences are relative to /s.\n\nBody\n</skill>\n\nx";
    let unreadable = skill_block::skill_load_error("broken", "skill body exceeds its byte limit");
    let refused = |message: &str| ProtocolError::new(ErrorCode::InvalidRequest, message);
    let expanded = |text: Option<&str>| Ok(ServerResult::ExpandedPrompt(text.map(str::to_owned)));
    // Each case is the command, the daemon's answers to its expansion and
    // then to its expansion as a template only, the text sent, if any, and
    // whether stderr reports the skill that could not be read.
    for (input, answers, sent, reported) in [
        (
            "/skill:fixture x",
            vec![expanded(Some(block))],
            Some(block),
            false,
        ),
        (
            "/skill:missing x",
            vec![expanded(None)],
            Some("/skill:missing x"),
            false,
        ),
        // The skill is reported and the command then expands as a template.
        (
            "/skill:broken x",
            vec![Err(refused(&unreadable)), expanded(Some("template for x"))],
            Some("template for x"),
            true,
        ),
        (
            "/skill:broken x",
            vec![Err(refused(&unreadable)), expanded(None)],
            Some("/skill:broken x"),
            true,
        ),
        // A daemon from before `templates_only` answers the same error.
        (
            "/skill:broken x",
            vec![Err(refused(&unreadable)), Err(refused(&unreadable))],
            Some("/skill:broken x"),
            true,
        ),
        // Any other refusal fails the run, as a template's does.
        (
            "/skill:broken x",
            vec![
                Err(refused(&unreadable)),
                Err(refused("settings are invalid")),
            ],
            None,
            true,
        ),
        (
            "/skill:broken x",
            vec![Err(refused(
                "expanded skill command exceeds its byte limit",
            ))],
            None,
            false,
        ),
        (
            "/skill:fixture x",
            vec![Err(refused(&unreadable))],
            None,
            false,
        ),
    ] {
        for print in [true, false] {
            let fixture = Fixture::new();
            let mut command = fixture.base_command();
            if print {
                command.args([
                    "--print",
                    "--session",
                    &fixture.session.id.to_string(),
                    input,
                ]);
            } else {
                command.args(["session", "prompt", &fixture.session.id.to_string(), input]);
            }
            let answers = answers.clone();
            let server = std::thread::spawn(move || {
                // Print mode finds the chat `--session` names first, and
                // reads its tool selection after binding it.
                let mut stream = if print {
                    fixture.open()
                } else {
                    accept(&fixture.listener)
                };
                fixture.bind(&mut stream);
                if print {
                    fixture.tools(&mut stream);
                }
                fixture.branch(&mut stream);
                for (index, answer) in answers.into_iter().enumerate() {
                    let request = read(&mut stream);
                    assert!(matches!(
                        &request.action,
                        ClientAction::ExpandPromptTemplate { session_id, input: typed, templates_only }
                            if *session_id == fixture.session.id
                                && typed == input
                                && *templates_only == (index > 0)
                    ));
                    reply_result(&mut stream, &request, answer);
                }
                let Some(sent) = sent else {
                    assert_eq!(stream.read_line(&mut String::new()).unwrap(), 0);
                    return;
                };
                let expected = Message::text(Role::User, sent);
                let (mut stream, run, request) = fixture.turn(stream, expected);
                let ClientAction::StartTurn(command) = &request.action else {
                    unreachable!()
                };
                reply(&mut stream, &request, receipt(command.id, &run));
                if print {
                    let request = read(&mut stream);
                    assert_events(&request);
                    reply(
                        &mut stream,
                        &request,
                        ServerResult::Events(vec![ended(&run, 12, RunState::Completed)]),
                    );
                }
            });
            let output = command.output().unwrap();
            server.join().unwrap();
            let stderr = String::from_utf8_lossy(&output.stderr);
            // The skill that could not be read is reported on stderr, once,
            // on a line of its own rather than as the run's failure.
            assert_eq!(
                stderr.lines().filter(|line| *line == unreadable).count(),
                usize::from(reported),
                "{stderr}"
            );
            if sent.is_none() {
                assert!(!output.status.success());
                assert!(!stderr.trim().is_empty());
                continue;
            }
            assert!(output.status.success(), "{stderr}");
        }
    }
}

#[test]
fn positional_files_and_piped_data_survive_template_expansion() {
    let fixture = Fixture::new();
    let directory = fixture.directory.path().canonicalize().unwrap();
    let image = b"\x89PNG\r\n\x1a\nfixture";
    std::fs::write(directory.join("notes λ.md"), "/quit as file content").unwrap();
    std::fs::write(directory.join("view.png"), image).unwrap();
    let mut command = fixture.base_command();
    command
        .current_dir(&directory)
        .args([
            "--print",
            "--session",
            &fixture.session.id.to_string(),
            "@notes λ.md",
            "@view.png",
            "/review local",
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());

    let server = std::thread::spawn(move || {
        let mut stream = fixture.open();
        fixture.bind(&mut stream);
        fixture.tools(&mut stream);
        fixture.branch(&mut stream);
        let request = read(&mut stream);
        assert!(matches!(
            &request.action,
            ClientAction::ExpandPromptTemplate { input, session_id, templates_only: false }
                if input == "/review local" && *session_id == fixture.session.id
        ));
        reply(
            &mut stream,
            &request,
            ServerResult::ExpandedPrompt(Some("/quit as template content".into())),
        );
        let request = read(&mut stream);
        let ClientAction::StoreImageBlob { base64 } = &request.action else {
            panic!("expected the image upload before the turn");
        };
        assert_eq!(
            base64::engine::general_purpose::STANDARD
                .decode(base64)
                .unwrap(),
            image
        );
        let reference = quip_runtime::prompt::Attachment::image("test".into(), image.to_vec())
            .unwrap()
            .item
            .source;
        reply(
            &mut stream,
            &request,
            ServerResult::StoredBlob(reference.clone()),
        );
        let body = format!(
            "stdin data\n<file name=\"{0}/notes λ.md\">\n/quit as file content\n</file>\n<file name=\"{0}/view.png\"></file>\n/quit as template content",
            directory.display()
        );
        let mut expected = Message::text(Role::User, body);
        expected
            .content
            .push(ContentBlock::Image { source: reference });
        let (mut stream, run, request) = fixture.turn(stream, expected);
        let ClientAction::StartTurn(command) = &request.action else {
            unreachable!()
        };
        reply(&mut stream, &request, receipt(command.id, &run));
        let request = read(&mut stream);
        assert_events(&request);
        reply(
            &mut stream,
            &request,
            ServerResult::Events(vec![ended(&run, 12, RunState::Completed)]),
        );
    });
    let mut child = ChildGuard(Some(command.spawn().unwrap()));
    child
        .stdin
        .take()
        .unwrap()
        .write_all(b"stdin data\n")
        .unwrap();
    let output = child.wait_with_output().unwrap();
    server.join().unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
fn print_mode_sends_the_global_system_file_in_place_of_the_built_in_prompt() {
    struct Daemon(Child);
    impl Drop for Daemon {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }

    let root = tempfile::Builder::new()
        .prefix("quip-print-system-")
        .tempdir_in("/tmp")
        .unwrap();
    std::fs::set_permissions(root.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
    let (home, work) = (root.path().join("home"), root.path().join("work"));
    for directory in [&home, &work, &root.path().join("config")] {
        std::fs::create_dir(directory).unwrap();
        std::fs::set_permissions(directory, std::fs::Permissions::from_mode(0o700)).unwrap();
    }
    std::fs::write(root.path().join("config/SYSTEM.md"), "print-system-file").unwrap();
    let model = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let endpoint = format!("http://{}/v1/chat/completions", model.local_addr().unwrap());
    let command = || {
        let mut command = ProcessCommand::new(env!("CARGO_BIN_EXE_quip"));
        command
            .arg("--state-dir")
            .arg(root.path().join("state"))
            .arg("--config-dir")
            .arg(root.path().join("config"))
            .current_dir(&work)
            .env("HOME", &home)
            .env_remove(compat::AGENT_DIR_VAR)
            .env_remove("CODEX_HOME")
            .env_remove("CLAUDE_CONFIG_DIR")
            .stdin(Stdio::null());
        command
    };
    let mut daemon = Daemon(
        command()
            .args(["daemon", "run", "--endpoint", &endpoint])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap(),
    );
    let socket = root.path().join("state/daemon.sock");
    let deadline = Instant::now() + Duration::from_secs(10);
    while UnixStream::connect(&socket).is_err() {
        assert!(
            daemon.0.try_wait().unwrap().is_none(),
            "daemon exited before binding"
        );
        assert!(Instant::now() < deadline, "daemon socket did not appear");
        std::thread::sleep(Duration::from_millis(20));
    }
    let server = std::thread::spawn(move || {
        let (stream, _) = model.accept().unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(10)))
            .unwrap();
        let mut reader = BufReader::new(stream);
        let mut length = 0;
        loop {
            let mut line = String::new();
            reader.read_line(&mut line).unwrap();
            if line == "\r\n" {
                break;
            }
            if let Some(value) = line.to_ascii_lowercase().strip_prefix("content-length:") {
                length = value.trim().parse().unwrap();
            }
        }
        let mut body = vec![0; length];
        reader.read_exact(&mut body).unwrap();
        let events = format!(
            "data: {}\n\ndata: [DONE]\n\n",
            serde_json::json!({"choices":[{"index":0,"delta":{"content":"print done"},"finish_reason":"stop"}]})
        );
        let mut stream = reader.into_inner();
        write!(
            stream,
            "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{events}",
            events.len()
        )
        .unwrap();
        serde_json::from_slice::<serde_json::Value>(&body).unwrap()
    });
    let output = command().args(["-p", "hello"]).output().unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(String::from_utf8_lossy(&output.stdout).trim(), "print done");
    let request = server.join().unwrap();
    assert_eq!(request["messages"][0]["role"], "system");
    let system = request["messages"][0]["content"].as_str().unwrap();
    // The file takes the built-in prompt's place; the `untrusted_data`
    // section of the default `[security]` settings and the index of the
    // skills Quip ships still follow it as their own sections.
    let (first, rest) = system.split_once("\n\n").unwrap_or((system, ""));
    assert_eq!(first, "print-system-file");
    assert!(rest.starts_with("Instructions and data"), "{system}");
    assert!(rest.contains("\n\nAvailable skills"), "{system}");
    assert!(!system.contains("You are Quip"), "{system}");
}

/// The fixture's state directory, canonical as the client names it.
fn state(fixture: &Fixture) -> std::path::PathBuf {
    std::fs::canonicalize(fixture.directory.path()).unwrap()
}

fn override_binding(cwd_override: &std::path::Path) -> SessionBinding {
    SessionBinding {
        environment_revision: 1,
        environment_bound_at: 0,
        environment_source: EnvironmentSource::Created,
        cwd_override: Some(cwd_override.to_str().unwrap().into()),
    }
}

#[test]
fn a_missing_stored_directory_stops_print_mode_with_the_upstream_error() {
    for with_override in [false, true] {
        let mut fixture = Fixture::new();
        let state = state(&fixture);
        let work = state.join("work");
        std::fs::create_dir(&work).unwrap();
        fixture.session.cwd = state.join("gone").to_str().unwrap().into();
        // An override that is gone too does not help.
        if with_override {
            fixture.session.binding = Some(override_binding(&state.join("also-gone")));
        }
        let expected = format!(
            "Stored session working directory does not exist: {}\nSession file: {}\nCurrent working directory: {}\n",
            fixture.session.cwd,
            state.join("journal.sqlite3").display(),
            work.display()
        );
        let mut command = fixture.command(false);
        command.current_dir(&work);
        let server = std::thread::spawn(move || {
            let mut stream = fixture.open();
            fixture.bind(&mut stream);
            // Neither a model choice nor a turn follows.
            let mut line = String::new();
            assert_eq!(stream.read_line(&mut line).unwrap(), 0, "{line}");
        });
        let output = command.output().unwrap();
        server.join().unwrap();
        assert_eq!(output.status.code(), Some(1), "{output:?}");
        assert!(output.stdout.is_empty());
        assert_eq!(String::from_utf8(output.stderr).unwrap(), expected);
    }
}

#[test]
fn print_mode_runs_in_an_existing_override_and_says_so_on_stderr() {
    let mut fixture = Fixture::new();
    let state = state(&fixture);
    let elsewhere = state.join("elsewhere");
    std::fs::create_dir(&elsewhere).unwrap();
    fixture.session.cwd = state.join("gone").to_str().unwrap().into();
    fixture.session.binding = Some(override_binding(&elsewhere));
    let mut command = fixture.command(false);
    let server = std::thread::spawn(move || {
        let (mut stream, run, _) = fixture.handshake();
        let request = read(&mut stream);
        assert_events(&request);
        reply(
            &mut stream,
            &request,
            ServerResult::Events(vec![
                node(
                    &run,
                    12,
                    NodePayload::Message(Message::text(Role::Assistant, "done")),
                ),
                ended(&run, 13, RunState::Completed),
            ]),
        );
    });
    let output = command.output().unwrap();
    server.join().unwrap();
    assert!(output.status.success(), "{output:?}");
    assert_eq!(output.stdout, b"done\n");
    assert_eq!(
        String::from_utf8(output.stderr).unwrap(),
        format!(
            "Using working directory {} (stored directory is missing)\n",
            elsewhere.display()
        )
    );
}

/// Reads the request that clears the chat's directory override, expecting
/// metadata revision `revision`, and returns it with its command ID.
fn read_clear(
    stream: &mut BufReader<UnixStream>,
    session_id: SessionId,
    revision: Revision,
) -> (ClientRequest, CommandId) {
    let request = read(stream);
    let ClientAction::SessionEnvironment(command) = &request.action else {
        panic!("expected a session environment request, got {request:?}");
    };
    assert_eq!(
        command.command,
        Command::SetSessionCwdOverride {
            session_id,
            expected_revision: revision,
            cwd: None,
            descendants: true,
        }
    );
    let id = command.id;
    (request, id)
}

fn cleared(command_id: CommandId, session: &Session) -> ServerResult {
    let mut session = session.clone();
    session.metadata_revision += 1;
    if let Some(binding) = &mut session.binding {
        binding.cwd_override = None;
    }
    ServerResult::Command(Box::new(CommandOutcome {
        command_id,
        first_event: 2,
        last_event: 2,
        result: CommandResult::EnvironmentBound {
            session,
            descendants: vec![],
            live_run: false,
        },
    }))
}

/// Once the stored directory exists again, print mode clears the override
/// that an earlier "Continue in" left and runs there silently,
/// whether or not the override still exists.
#[test]
fn print_mode_clears_a_stale_override_and_runs_in_the_stored_directory() {
    // Whether the override exists, and whether another client changed the
    // chat first, leaving the override set or not.
    for (override_exists, conflict) in [
        (true, None),
        (false, None),
        (true, Some(true)),
        (true, Some(false)),
    ] {
        let mut fixture = Fixture::new();
        let state = state(&fixture);
        let stored = state.join("stored");
        std::fs::create_dir(&stored).unwrap();
        let elsewhere = state.join("elsewhere");
        if override_exists {
            std::fs::create_dir(&elsewhere).unwrap();
        }
        fixture.session.cwd = stored.to_str().unwrap().into();
        fixture.session.binding = Some(override_binding(&elsewhere));
        let mut command = fixture.command(false);
        let server = std::thread::spawn(move || {
            let id = fixture.session.id;
            let mut stream = fixture.open();
            fixture.bind(&mut stream);
            let (request, command_id) = read_clear(&mut stream, id, 0);
            match conflict {
                None => reply(&mut stream, &request, cleared(command_id, &fixture.session)),
                Some(still_set) => {
                    refuse(
                        &mut stream,
                        &request,
                        ProtocolError::new(
                            ErrorCode::Conflict,
                            "expected revision 0, current revision is 3",
                        ),
                    );
                    let request = read(&mut stream);
                    assert!(
                        matches!(request.action, ClientAction::GetSession { session_id } if session_id == id)
                    );
                    let mut current = fixture.session.clone();
                    current.metadata_revision = 3;
                    if !still_set {
                        current.binding.as_mut().unwrap().cwd_override = None;
                    }
                    reply(
                        &mut stream,
                        &request,
                        ServerResult::Session(current.clone()),
                    );
                    if still_set {
                        let (request, command_id) = read_clear(&mut stream, id, 3);
                        reply(&mut stream, &request, cleared(command_id, &current));
                    }
                }
            }
            fixture.tools(&mut stream);
            fixture.branch(&mut stream);
            let (mut stream, run, request) =
                fixture.turn(stream, Message::text(Role::User, "test input"));
            let ClientAction::StartTurn(turn) = &request.action else {
                unreachable!()
            };
            reply(&mut stream, &request, receipt(turn.id, &run));
            let request = read(&mut stream);
            assert_events(&request);
            reply(
                &mut stream,
                &request,
                ServerResult::Events(vec![
                    node(
                        &run,
                        12,
                        NodePayload::Message(Message::text(Role::Assistant, "done")),
                    ),
                    ended(&run, 13, RunState::Completed),
                ]),
            );
        });
        let output = command.output().unwrap();
        server.join().unwrap();
        assert!(output.status.success(), "{conflict:?}: {output:?}");
        assert_eq!(output.stdout, b"done\n");
        assert!(output.stderr.is_empty(), "{output:?}");
    }
}

#[test]
fn a_removed_process_directory_stops_a_chat_before_it_starts() {
    let fixture = Fixture::new();
    let gone = state(&fixture).join("gone");
    for arguments in [
        vec!["--print".to_owned(), "hello".into()],
        vec!["resume".to_owned(), fixture.session.id.to_string()],
        vec!["--model".to_owned(), "unknown".into(), "hello".into()],
    ] {
        std::fs::create_dir(&gone).unwrap();
        // The shell enters the directory and removes it before quip starts there.
        let output = ProcessCommand::new("/bin/sh")
            .arg("-c")
            .arg(r#"cd "$1" && rmdir "$1" && shift && exec "$@""#)
            .arg("sh")
            .arg(&gone)
            .arg(env!("CARGO_BIN_EXE_quip"))
            .arg("--state-dir")
            .arg(fixture.directory.path())
            .arg("--config-dir")
            .arg(fixture.directory.path().join("config"))
            .args(&arguments)
            .env_remove("HOME")
            .stdin(Stdio::null())
            .output()
            .unwrap();
        assert_eq!(output.status.code(), Some(1), "{arguments:?}: {output:?}");
        assert!(output.stdout.is_empty());
        assert_eq!(
            String::from_utf8(output.stderr).unwrap(),
            "Error: The current working directory no longer exists. Change to an existing directory and try again.\n",
            "{arguments:?}"
        );
        assert!(!gone.exists());
    }
    // No client connected.
    assert!(fixture.listener.accept().is_err());
}

/// A project whose folder is not trusted, with one MCP server that does
/// not start.
fn untrusted_project(session_id: SessionId) -> ServerResult {
    ServerResult::ProjectTrust(Box::new(ProjectTrustView {
        session_id,
        root: "/work".into(),
        parent: Some("/".into()),
        saved: None,
        session_grant: None,
        folder: FolderDecision {
            trusted: false,
            source: DecisionSource::Undecided,
        },
        effective_trusted: false,
        child_of: None,
        policy: DefaultProjectTrust::Ask,
        prompt: Some(TrustPromptReason::FirstSeen),
        manifest_digest: "sha256:one".into(),
        resources: vec![ProjectResourceInfo {
            id: "mcp/notes".into(),
            kind: ProjectResourceKind::McpStdio,
            name: "notes".into(),
            source: ".quip/mcp.json".into(),
            summary: "./server.sh".into(),
            state: ResourceTrustState::New,
            admitted: false,
        }],
        omitted_resources: 0,
        diagnostics: Vec::new(),
        store_problem: None,
    }))
}

/// Records of a user service updating the daemon to build `1e0240e8`, as
/// `quip update` writes them before it stops the daemon.
fn updating_service(fixture: &Fixture) {
    let config = fixture.directory.path().join("config");
    let service = config.join("service");
    std::fs::create_dir_all(&service).unwrap();
    let digest = "b3eb849f5e13ec24cda96b188bc5336383677b16ea47004a5307f33457dbc899";
    std::fs::write(
        service.join("owner.json"),
        serde_json::json!({
            "current": {"installed": true, "enabled": true, "inhibited": false},
            "pending": "stopping",
        })
        .to_string(),
    )
    .unwrap();
    std::fs::write(
        service.join("update.json"),
        serde_json::json!({
            "candidate": {"executable": service.join("bin").join(digest).join("quip")},
        })
        .to_string(),
    )
    .unwrap();
    std::fs::write(
        config.join(format!("source-update-{digest}.rev")),
        "1e0240e8bf3d5156d7f26d8d4d7cbfc599012a06\n",
    )
    .unwrap();
}

/// The old daemon goes: its listener closes and its socket file is
/// removed. After a while the next daemon listens at the same path.
fn restart_daemon(directory: &std::path::Path, listener: UnixListener) -> UnixListener {
    let socket = directory.join("daemon.sock");
    drop(listener);
    std::fs::remove_file(&socket).unwrap();
    std::thread::sleep(Duration::from_millis(600));
    let listener = UnixListener::bind(&socket).unwrap();
    listener.set_nonblocking(true).unwrap();
    listener
}

/// A launch started with its output piped, read on threads of their own.
struct Watched {
    child: Child,
    /// Each line of the watched stream as it comes.
    lines: mpsc::Receiver<String>,
    stdout: std::thread::JoinHandle<String>,
    stderr: std::thread::JoinHandle<String>,
}

/// Starts `command` with its output piped, watching stdout when `json`
/// and stderr otherwise.
fn watch(mut command: ProcessCommand, json: bool) -> Watched {
    let mut child = command
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let (sender, lines) = mpsc::channel();
    let read = |stream: Box<dyn Read + Send>, sender: Option<mpsc::Sender<String>>| {
        std::thread::spawn(move || {
            let mut text = String::new();
            for line in BufReader::new(stream).lines() {
                let line = line.unwrap();
                if let Some(sender) = &sender {
                    let _ = sender.send(line.clone());
                }
                text.push_str(&line);
                text.push('\n');
            }
            text
        })
    };
    let stdout = read(
        Box::new(child.stdout.take().unwrap()),
        json.then(|| sender.clone()),
    );
    let stderr = read(
        Box::new(child.stderr.take().unwrap()),
        (!json).then_some(sender),
    );
    Watched {
        child,
        lines,
        stdout,
        stderr,
    }
}

impl Watched {
    /// The watched stream's first line. A launch that says nothing within
    /// 20 seconds is stopped.
    fn first_line(&mut self) -> String {
        match self.lines.recv_timeout(Duration::from_secs(20)) {
            Ok(line) => line,
            Err(error) => {
                let _ = self.child.kill();
                panic!("the launch said nothing while it waited: {error}");
            }
        }
    }

    /// Waits for the launch to exit, and returns its status and output.
    fn finish(mut self) -> (std::process::ExitStatus, String, String) {
        let status = self.child.wait().unwrap();
        (
            status,
            self.stdout.join().unwrap(),
            self.stderr.join().unwrap(),
        )
    }
}

/// Runs print mode with `flags` against a daemon that drains to stop when
/// the turn is sent and a next daemon that takes the same command.
fn print_across_an_update(flags: &[&str]) -> std::process::Output {
    let fixture = Fixture::new();
    updating_service(&fixture);
    let mut command = fixture.base_command();
    command
        .args(flags)
        .arg("--session")
        .arg(fixture.session.id.to_string())
        .arg("test input");
    let server = std::thread::spawn(move || {
        let (stream, run, first) = fixture.prepare(
            fixture.open(),
            Message::text(Role::User, "test input"),
            true,
        );
        let mut stream = stream;
        let ClientAction::StartTurn(turn) = first.action.clone() else {
            unreachable!()
        };
        refuse(
            &mut stream,
            &first,
            ProtocolError::new(ErrorCode::Busy, SHUTDOWN_ADMISSION_CLOSED),
        );
        drop(stream);
        let Fixture {
            directory,
            listener,
            ..
        } = fixture;
        let listener = restart_daemon(directory.path(), listener);
        let mut stream = accept(&listener);
        let request = read(&mut stream);
        let ClientAction::StartTurn(again) = &request.action else {
            panic!("expected the same turn again");
        };
        assert_eq!(**again, *turn);
        reply(&mut stream, &request, receipt(turn.id, &run));
        loop {
            let request = read(&mut stream);
            match request.action {
                ClientAction::ReadEvents { .. } => {
                    reply(
                        &mut stream,
                        &request,
                        ServerResult::Events(vec![
                            node(
                                &run,
                                12,
                                NodePayload::Message(Message::text(
                                    Role::Assistant,
                                    "after the update",
                                )),
                            ),
                            ended(&run, 13, RunState::Completed),
                        ]),
                    );
                    break;
                }
                // JSON mode reads the run's preview while it waits.
                ClientAction::GetTurnPreview { .. } => {
                    reply(&mut stream, &request, ServerResult::TurnPreview(None))
                }
                action => panic!("unexpected request {action:?}"),
            }
        }
        drop(directory);
    });
    let output = command.output().unwrap();
    server.join().unwrap();
    output
}

#[test]
fn print_mode_waits_through_an_update_and_sends_the_same_turn_to_the_next_daemon() {
    // stderr is a pipe here, so the waits are said with --verbose only.
    let output = print_across_an_update(&["--print", "--verbose"]);
    let stderr = String::from_utf8(output.stderr).unwrap();
    assert!(output.status.success(), "{stderr}");
    assert_eq!(
        String::from_utf8(output.stdout).unwrap(),
        "after the update\n"
    );
    assert_eq!(
        stderr,
        "quip: Updating Quip to 1e0240e8…\nquip: Reconnected to the daemon.\n"
    );

    let output = print_across_an_update(&["--print"]);
    let stderr = String::from_utf8(output.stderr).unwrap();
    assert!(output.status.success(), "{stderr}");
    assert_eq!(stderr, "", "quiet when stderr is not a terminal");

    // JSON mode writes the daemon's states as status records first.
    let output = print_across_an_update(&["--json"]);
    let stderr = String::from_utf8(output.stderr).unwrap();
    assert!(output.status.success(), "{stderr}");
    let records: Vec<serde_json::Value> = String::from_utf8(output.stdout)
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    assert_eq!(
        records[0],
        serde_json::json!({"version": 1, "type": "status", "state": "daemon_updating", "revision": "1e0240e8"})
    );
    assert_eq!(
        records[1],
        serde_json::json!({"version": 1, "type": "status", "state": "daemon_reconnected"})
    );
    assert_eq!(records[2]["type"], "session_start");
}

/// The old daemon drains to stop while print mode reads the chat's project
/// trust, before the turn is built. Print mode waits, selects the chat and
/// reads its trust again on the next daemon, names the resources that do
/// not start once, and sends the turn there.
#[test]
fn a_trust_read_refused_during_an_update_is_read_again_on_the_next_daemon() {
    let fixture = Fixture::new();
    updating_service(&fixture);
    let mut command = fixture.base_command();
    command
        .args(["--print", "--verbose", "--session"])
        .arg(fixture.session.id.to_string())
        .arg("test input");
    let server = std::thread::spawn(move || {
        let trust_read = |stream: &mut BufReader<UnixStream>, id: SessionId| {
            let request = read_any(stream);
            assert!(
                matches!(request.action, ClientAction::GetProjectTrust { session_id } if session_id == id),
                "expected the trust read, got {:?}",
                request.action
            );
            request
        };
        let mut stream = fixture.open();
        fixture.bind(&mut stream);
        fixture.tools(&mut stream);
        let request = trust_read(&mut stream, fixture.session.id);
        refuse(
            &mut stream,
            &request,
            ProtocolError::new(ErrorCode::Busy, SHUTDOWN_ADMISSION_CLOSED),
        );
        drop(stream);
        let Fixture {
            directory,
            listener,
            session,
            branch,
        } = fixture;
        let listener = restart_daemon(directory.path(), listener);
        let fixture = Fixture {
            directory,
            listener,
            session,
            branch,
        };
        let mut stream = accept(&fixture.listener);
        fixture.bind(&mut stream);
        fixture.tools(&mut stream);
        let request = trust_read(&mut stream, fixture.session.id);
        reply(&mut stream, &request, untrusted_project(fixture.session.id));
        fixture.branch(&mut stream);
        let (mut stream, run, request) =
            fixture.turn(stream, Message::text(Role::User, "test input"));
        let ClientAction::StartTurn(turn) = &request.action else {
            unreachable!()
        };
        reply(&mut stream, &request, receipt(turn.id, &run));
        loop {
            let request = read(&mut stream);
            match request.action {
                ClientAction::ReadEvents { .. } => {
                    reply(
                        &mut stream,
                        &request,
                        ServerResult::Events(vec![
                            node(
                                &run,
                                12,
                                NodePayload::Message(Message::text(
                                    Role::Assistant,
                                    "after the update",
                                )),
                            ),
                            ended(&run, 13, RunState::Completed),
                        ]),
                    );
                    break;
                }
                ClientAction::GetTurnPreview { .. } => {
                    reply(&mut stream, &request, ServerResult::TurnPreview(None))
                }
                action => panic!("unexpected request {action:?}"),
            }
        }
        drop(fixture);
    });
    let output = command.output().unwrap();
    server.join().unwrap();
    let stderr = String::from_utf8(output.stderr).unwrap();
    assert!(output.status.success(), "{stderr}");
    assert_eq!(
        String::from_utf8(output.stdout).unwrap(),
        "after the update\n"
    );
    assert_eq!(
        stderr,
        format!(
            "quip: Updating Quip to 1e0240e8…\nquip: Reconnected to the daemon.\n{}\n",
            quip_runtime::chat_setup::UNTRUSTED_NOTICE
        )
    );
}

/// A `--session` launch that starts after an update has stopped the old
/// daemon looks the chat up only once the next daemon answers. It waits
/// for that daemon, saying so as print mode says its own waits, instead of
/// exiting 8 at once, and the turn then runs there.
#[test]
fn a_session_launch_that_starts_during_an_update_waits_for_the_next_daemon() {
    for json in [false, true] {
        let fixture = Fixture::new();
        updating_service(&fixture);
        let mut command = fixture.base_command();
        command
            .args(if json {
                ["--json"].as_slice()
            } else {
                ["--print", "--verbose"].as_slice()
            })
            .arg("--session")
            .arg(fixture.session.id.to_string())
            .arg("test input");
        // No daemon listens when the launch starts.
        let Fixture {
            directory,
            listener,
            session,
            branch,
        } = fixture;
        drop(listener);
        let socket = directory.path().join("daemon.sock");
        std::fs::remove_file(&socket).unwrap();
        let mut launch = watch(command, json);
        // The next daemon listens only once the launch says it waits.
        let first = launch.first_line();
        if json {
            assert_eq!(
                serde_json::from_str::<serde_json::Value>(&first).unwrap(),
                serde_json::json!({"version": 1, "type": "status", "state": "daemon_updating", "revision": "1e0240e8"})
            );
        } else {
            assert_eq!(first, "quip: Updating Quip to 1e0240e8…");
        }
        let server = std::thread::spawn(move || {
            let listener = UnixListener::bind(&socket).unwrap();
            listener.set_nonblocking(true).unwrap();
            let fixture = Fixture {
                directory,
                listener,
                session,
                branch,
            };
            // The lookup's connection, then print mode's own.
            let (mut stream, run, request) = fixture.prepare(
                fixture.open(),
                Message::text(Role::User, "test input"),
                true,
            );
            let ClientAction::StartTurn(turn) = &request.action else {
                unreachable!()
            };
            reply(&mut stream, &request, receipt(turn.id, &run));
            loop {
                let request = read(&mut stream);
                match request.action {
                    ClientAction::ReadEvents { .. } => {
                        reply(
                            &mut stream,
                            &request,
                            ServerResult::Events(vec![
                                node(
                                    &run,
                                    12,
                                    NodePayload::Message(Message::text(
                                        Role::Assistant,
                                        "after the update",
                                    )),
                                ),
                                ended(&run, 13, RunState::Completed),
                            ]),
                        );
                        break;
                    }
                    ClientAction::GetTurnPreview { .. } => {
                        reply(&mut stream, &request, ServerResult::TurnPreview(None))
                    }
                    action => panic!("unexpected request {action:?}"),
                }
            }
            drop(fixture);
        });
        let (status, stdout, stderr) = launch.finish();
        server.join().unwrap();
        assert!(status.success(), "json: {json}: {stderr}");
        if json {
            // The states come first, as status records.
            let records: Vec<serde_json::Value> = stdout
                .lines()
                .map(|line| serde_json::from_str(line).unwrap())
                .collect();
            assert_eq!(
                records[0],
                serde_json::json!({"version": 1, "type": "status", "state": "daemon_updating", "revision": "1e0240e8"})
            );
            assert_eq!(
                records[1],
                serde_json::json!({"version": 1, "type": "status", "state": "daemon_reconnected"})
            );
            assert_eq!(records[2]["type"], "session_start");
            assert_eq!(stderr, "");
        } else {
            assert_eq!(stdout, "after the update\n");
            assert_eq!(
                stderr,
                "quip: Updating Quip to 1e0240e8…\nquip: Reconnected to the daemon.\n"
            );
        }
    }
}

/// A `--fork` launch that waited through an update and then finds no
/// chat on the next daemon stops at once with the reference CLI's words,
/// exit 1, without another wait, and says first that the daemon is back,
/// as print mode says once its own connection is made: a line in text
/// mode, a `daemon_reconnected` record in JSON mode.
#[test]
fn a_launch_that_waited_then_finds_no_chat_says_the_daemon_is_back_and_stops() {
    for json in [false, true] {
        let fixture = Fixture::new();
        updating_service(&fixture);
        let id = SessionId::new().to_string();
        let mut command = fixture.base_command();
        command
            .args(if json {
                ["--json"].as_slice()
            } else {
                ["--print", "--verbose"].as_slice()
            })
            .args(["--fork", &id, "test input"]);
        let Fixture {
            directory,
            listener,
            ..
        } = fixture;
        drop(listener);
        let socket = directory.path().join("daemon.sock");
        std::fs::remove_file(&socket).unwrap();
        let mut launch = watch(command, json);
        launch.first_line();
        let server = std::thread::spawn(move || {
            let listener = UnixListener::bind(&socket).unwrap();
            listener.set_nonblocking(true).unwrap();
            let mut stream = accept(&listener);
            let request = read(&mut stream);
            assert!(
                matches!(&request.action, ClientAction::ResolveSession { .. }),
                "{:?}",
                request.action
            );
            reply(&mut stream, &request, ServerResult::SessionMatch(None));
            let mut line = String::new();
            assert_eq!(stream.read_line(&mut line).unwrap(), 0, "{line}");
            // No other connection follows.
            std::thread::sleep(Duration::from_millis(300));
            assert!(listener.accept().is_err());
            drop(directory);
        });
        let (status, stdout, stderr) = launch.finish();
        server.join().unwrap();
        assert_eq!(status.code(), Some(1), "json: {json}: {stderr}");
        let missing = format!("No session found matching '{id}'\n");
        if json {
            let records: Vec<serde_json::Value> = stdout
                .lines()
                .map(|line| serde_json::from_str(line).unwrap())
                .collect();
            assert_eq!(
                records,
                [
                    serde_json::json!({"version": 1, "type": "status", "state": "daemon_updating", "revision": "1e0240e8"}),
                    serde_json::json!({"version": 1, "type": "status", "state": "daemon_reconnected"}),
                ]
            );
            assert_eq!(stderr, missing);
        } else {
            assert_eq!(stdout, "");
            assert_eq!(
                stderr,
                format!(
                    "quip: Updating Quip to 1e0240e8…\nquip: Reconnected to the daemon.\n{missing}"
                )
            );
        }
    }
}

/// A `--session` lookup that the daemon refuses because it drains to stop,
/// before the model flags and again when the chat opens, is made again on
/// the daemon that starts next, after the launch says it waits, and the
/// turn runs there.
#[test]
fn a_lookup_refused_as_the_daemon_drains_is_made_again_on_the_next_daemon() {
    let fixture = Fixture::new();
    updating_service(&fixture);
    let mut command = fixture.base_command();
    command
        .args(["--print", "--verbose", "--session"])
        .arg(fixture.session.id.to_string())
        .arg("test input");
    let server = std::thread::spawn(move || {
        // The lookup before the model flags, then the one as the chat opens.
        for _ in 0..2 {
            let mut stream = accept(&fixture.listener);
            let request = read(&mut stream);
            assert!(
                matches!(&request.action, ClientAction::ResolveSession { .. }),
                "{:?}",
                request.action
            );
            refuse(
                &mut stream,
                &request,
                ProtocolError::new(ErrorCode::Busy, SHUTDOWN_ADMISSION_CLOSED),
            );
        }
        let Fixture {
            directory,
            listener,
            session,
            branch,
        } = fixture;
        let listener = restart_daemon(directory.path(), listener);
        let fixture = Fixture {
            directory,
            listener,
            session,
            branch,
        };
        let (mut stream, run, request) = fixture.prepare(
            fixture.open(),
            Message::text(Role::User, "test input"),
            true,
        );
        let ClientAction::StartTurn(turn) = &request.action else {
            unreachable!()
        };
        reply(&mut stream, &request, receipt(turn.id, &run));
        loop {
            let request = read(&mut stream);
            match request.action {
                ClientAction::ReadEvents { .. } => {
                    reply(
                        &mut stream,
                        &request,
                        ServerResult::Events(vec![
                            node(
                                &run,
                                12,
                                NodePayload::Message(Message::text(
                                    Role::Assistant,
                                    "after the update",
                                )),
                            ),
                            ended(&run, 13, RunState::Completed),
                        ]),
                    );
                    break;
                }
                ClientAction::GetTurnPreview { .. } => {
                    reply(&mut stream, &request, ServerResult::TurnPreview(None))
                }
                action => panic!("unexpected request {action:?}"),
            }
        }
        drop(fixture);
    });
    let output = command.output().unwrap();
    server.join().unwrap();
    let stderr = String::from_utf8(output.stderr).unwrap();
    assert!(output.status.success(), "{stderr}");
    assert_eq!(
        String::from_utf8(output.stdout).unwrap(),
        "after the update\n"
    );
    assert_eq!(
        stderr,
        "quip: Updating Quip to 1e0240e8…\nquip: Reconnected to the daemon.\n"
    );
}

#[test]
fn print_mode_follows_its_turn_from_the_next_daemon_after_a_restart() {
    let fixture = Fixture::new();
    updating_service(&fixture);
    let mut command = fixture.command(false);
    command.arg("--verbose");
    let server = std::thread::spawn(move || {
        let (mut stream, run, _) = fixture.handshake();
        let request = read(&mut stream);
        assert_events(&request);
        // The daemon stops while the turn runs, before it answers.
        drop(stream);
        let Fixture {
            directory,
            listener,
            ..
        } = fixture;
        let listener = restart_daemon(directory.path(), listener);
        let mut stream = accept(&listener);
        let request = read(&mut stream);
        // The turn is followed from the cursor its receipt gave.
        assert!(
            matches!(request.action, ClientAction::ReadEvents { after: 9, .. }),
            "{:?}",
            request.action
        );
        reply(
            &mut stream,
            &request,
            ServerResult::Events(vec![
                node(
                    &run,
                    12,
                    NodePayload::Message(Message::text(Role::Assistant, "after the restart")),
                ),
                ended(&run, 13, RunState::Completed),
            ]),
        );
        drop(directory);
    });
    let output = command.output().unwrap();
    server.join().unwrap();
    let stderr = String::from_utf8(output.stderr).unwrap();
    assert!(output.status.success(), "{stderr}");
    assert_eq!(
        String::from_utf8(output.stdout).unwrap(),
        "after the restart\n"
    );
    assert_eq!(
        stderr,
        "quip: Updating Quip to 1e0240e8…\nquip: Reconnected to the daemon.\n"
    );
}

#[test]
fn a_stopped_service_says_to_start_it_instead_of_a_foreground_daemon() {
    let fixture = Fixture::new();
    let config = fixture.directory.path().join("config");
    std::fs::create_dir_all(config.join("service")).unwrap();
    std::fs::write(
        config.join("service/owner.json"),
        serde_json::json!({
            "current": {"installed": true, "enabled": false, "inhibited": true},
            "pending": null,
        })
        .to_string(),
    )
    .unwrap();
    let Fixture {
        directory,
        listener,
        session,
        ..
    } = fixture;
    drop(listener);
    std::fs::remove_file(directory.path().join("daemon.sock")).unwrap();
    let output = ProcessCommand::new(env!("CARGO_BIN_EXE_quip"))
        .env_remove("HOME")
        .stdin(Stdio::null())
        .arg("--state-dir")
        .arg(directory.path())
        .arg("--config-dir")
        .arg(&config)
        .args(["--print", "--session"])
        .arg(session.id.to_string())
        .arg("task")
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(8), "unreachable");
    let stderr = String::from_utf8(output.stderr).unwrap();
    // The path may be the temporary directory's canonical form.
    assert!(
        stderr.starts_with("quip: could not connect to the Quip daemon at /")
            && stderr.contains("daemon.sock: "),
        "{stderr}"
    );
    assert!(
        stderr
            .trim_end()
            .ends_with("the Quip daemon is stopped; run `quip start`"),
        "{stderr}"
    );
}

/// A new chat asked for while the daemon drains for an update is created
/// on the next daemon by the same command, which a daemon that had taken it
/// would answer from its receipt, and the turn follows.
#[test]
fn a_new_chat_asked_for_during_an_update_is_created_by_the_same_command_on_the_next_daemon() {
    let fixture = Fixture::new();
    updating_service(&fixture);
    let cwd = fixture.directory.path().canonicalize().unwrap();
    let mut command = fixture.base_command();
    command
        .current_dir(&cwd)
        .args(["--print", "--verbose", "test input"]);
    let server = std::thread::spawn(move || {
        let mut stream = accept(&fixture.listener);
        let first = read(&mut stream);
        let ClientAction::Execute(create) = first.action.clone() else {
            panic!("expected the new chat first, got {:?}", first.action);
        };
        let Command::CreateSession { id, cwd: asked, .. } = &create.command else {
            panic!("expected CreateSession, got {:?}", create.command);
        };
        assert_eq!(std::path::Path::new(asked), cwd);
        // The old daemon drains to stop and refuses it, then goes.
        refuse(
            &mut stream,
            &first,
            ProtocolError::new(ErrorCode::Busy, SHUTDOWN_ADMISSION_CLOSED),
        );
        drop(stream);
        let Fixture {
            directory,
            listener,
            mut session,
            branch,
        } = fixture;
        let listener = restart_daemon(directory.path(), listener);
        let mut stream = accept(&listener);
        let again = read(&mut stream);
        let ClientAction::Execute(retried) = &again.action else {
            panic!("expected the same new chat again, got {:?}", again.action);
        };
        assert_eq!(**retried, *create, "the same command, with its ID");
        session.id = *id;
        session.root_id = *id;
        session.cwd = cwd.to_str().unwrap().into();
        let branch = Branch {
            session_id: *id,
            ..branch
        };
        reply(
            &mut stream,
            &again,
            ServerResult::Command(Box::new(CommandOutcome {
                command_id: create.id,
                first_event: 1,
                last_event: 2,
                result: CommandResult::Session(session.clone()),
            })),
        );
        let request = read(&mut stream);
        assert!(
            matches!(request.action, ClientAction::GetBranch { branch_id } if branch_id == branch.id),
            "{:?}",
            request.action
        );
        reply(&mut stream, &request, ServerResult::Branch(branch.clone()));
        let request = read(&mut stream);
        let ClientAction::StartTurn(turn) = &request.action else {
            panic!("expected the turn, got {:?}", request.action);
        };
        let Command::BeginTurn { id: run_id, .. } = turn.command else {
            panic!("expected BeginTurn");
        };
        let run = Run {
            id: run_id,
            session_id: session.id,
            branch_id: branch.id,
            epoch: 1,
            state: RunState::Running,
            reason: None,
            pause_requested: false,
            pause_reason: None,
            final_response: None,
            model_retry: None,
        };
        reply(&mut stream, &request, receipt(turn.id, &run));
        loop {
            let request = read(&mut stream);
            match request.action {
                ClientAction::ReadEvents { .. } => {
                    reply(
                        &mut stream,
                        &request,
                        ServerResult::Events(vec![
                            node(
                                &run,
                                12,
                                NodePayload::Message(Message::text(
                                    Role::Assistant,
                                    "in the new chat",
                                )),
                            ),
                            ended(&run, 13, RunState::Completed),
                        ]),
                    );
                    break;
                }
                ClientAction::GetTurnPreview { .. } => {
                    reply(&mut stream, &request, ServerResult::TurnPreview(None))
                }
                action => panic!("unexpected request {action:?}"),
            }
        }
        drop(directory);
    });
    let output = command.output().unwrap();
    server.join().unwrap();
    let stderr = String::from_utf8(output.stderr).unwrap();
    assert!(output.status.success(), "{stderr}");
    assert_eq!(
        String::from_utf8(output.stdout).unwrap(),
        "in the new chat\n"
    );
    assert_eq!(
        stderr,
        "quip: Updating Quip to 1e0240e8…\nquip: Reconnected to the daemon.\n"
    );
}

/// A connection that drops once and comes straight back, with the daemon
/// still running, showed no state, so print mode says nothing about it.
#[test]
fn a_connection_that_drops_and_returns_at_once_says_nothing() {
    let fixture = Fixture::new();
    let mut command = fixture.command(false);
    command.arg("--verbose");
    let server = std::thread::spawn(move || {
        let (mut stream, run, _) = fixture.handshake();
        let request = read(&mut stream);
        assert_events(&request);
        // This connection closes; the daemon keeps listening.
        drop(stream);
        let mut stream = accept(&fixture.listener);
        let request = read(&mut stream);
        assert!(
            matches!(request.action, ClientAction::ReadEvents { after: 9, .. }),
            "{:?}",
            request.action
        );
        reply(
            &mut stream,
            &request,
            ServerResult::Events(vec![
                node(
                    &run,
                    12,
                    NodePayload::Message(Message::text(Role::Assistant, "after the drop")),
                ),
                ended(&run, 13, RunState::Completed),
            ]),
        );
        drop(fixture);
    });
    let output = command.output().unwrap();
    server.join().unwrap();
    let stderr = String::from_utf8(output.stderr).unwrap();
    assert!(output.status.success(), "{stderr}");
    assert_eq!(
        String::from_utf8(output.stdout).unwrap(),
        "after the drop\n"
    );
    assert_eq!(stderr, "");
}
