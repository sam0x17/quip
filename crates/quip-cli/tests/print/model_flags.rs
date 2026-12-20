//! `--provider`, `--model` and `--thinking` against a scripted daemon: the
//! flags resolve once before a chat opens, the selected chat gets one model
//! change before its turn, and a bad flag stops with the upstream text and exit 1.

use super::*;
use crate::pty::{drain, terminal};

const QWEN: [ReasoningLevel; 4] = [
    ReasoningLevel::Off,
    ReasoningLevel::Low,
    ReasoningLevel::High,
    ReasoningLevel::Xhigh,
];

fn model(provider: &str, id: &str, levels: &[ReasoningLevel]) -> ChatModel {
    ChatModel {
        id: id.into(),
        name: id.into(),
        provider: provider.into(),
        thinking_levels: levels.to_vec(),
        ..ChatModel::default()
    }
}

pub(super) fn catalog() -> Vec<ChatModel> {
    vec![
        model("oMLX", "qwen4-abliterated", &QWEN),
        model("oMLX", "qwen4-standard", &QWEN),
        model("OpenAI-compatible", "plain", &[]),
    ]
}

pub(super) fn chat_models(
    session_id: SessionId,
    preferences: ChatModelPreferences,
) -> ChatModelState {
    ChatModelState {
        turn_preferences: None,
        session_id,
        display: DisplayProfile {
            model: preferences
                .model
                .clone()
                .unwrap_or_else(|| "qwen4-abliterated".into()),
            thinking: "high".into(),
            context_tokens: 65_536,
            automatic_compaction: true,
            context_policy: None,
        },
        preferences,
        models: catalog(),
        context_limit: 65_536,
        context_choices: vec![65_536],
        context_reason: String::new(),
        context_hint: String::new(),
        context_conservative: false,
        default_thinking: Some(ReasoningLevel::High),
        thinking_default: Some("high".into()),
        switch_thinking: Default::default(),
        switch_effort: Default::default(),
        providers: Vec::new(),
    }
}

/// Answers the catalog request, which comes on its own connection before
/// any chat is selected.
pub(super) fn serve_catalog(listener: &UnixListener) {
    let mut stream = accept(listener);
    let request = read(&mut stream);
    assert!(matches!(request.action, ClientAction::ListChatModels));
    reply(
        &mut stream,
        &request,
        ServerResult::ChatModelCatalog(ChatModelCatalog {
            models: catalog(),
            default_model: Some("qwen4-abliterated".into()),
        }),
    );
    let mut rest = String::new();
    assert_eq!(stream.read_line(&mut rest).unwrap(), 0, "{rest}");
}

/// Reads the chat's models and expects one write of `expected`.
fn expect_change(fixture: &Fixture, stream: &mut BufReader<UnixStream>, expected: ChatModelChange) {
    let id = fixture.session.id;
    let request = read(stream);
    assert!(
        matches!(request.action, ClientAction::GetChatModels { session_id } if session_id == id)
    );
    let saved = ChatModelPreferences {
        revision: 3,
        ..ChatModelPreferences::default()
    };
    reply(
        stream,
        &request,
        ServerResult::ChatModels(chat_models(id, saved)),
    );
    let request = read(stream);
    let ClientAction::SetChatModels(update) = &request.action else {
        panic!("expected one chat model write, got {:?}", request.action);
    };
    assert_eq!(update.session_id, id);
    assert_eq!(update.expected_revision, 3);
    assert_eq!(update.change, expected);
    let applied = ChatModelPreferences {
        revision: 4,
        ..ChatModelPreferences::default()
    };
    reply(
        stream,
        &request,
        ServerResult::ChatModels(chat_models(id, applied)),
    );
}

/// Starts the turn and completes it with `done`.
pub(super) fn complete_turn(fixture: &Fixture, mut stream: BufReader<UnixStream>) {
    fixture.branch(&mut stream);
    let (mut stream, run, request) = fixture.turn(stream, Message::text(Role::User, "test input"));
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
                NodePayload::Message(Message::text(Role::Assistant, "done")),
            ),
            ended(&run, 13, RunState::Completed),
        ]),
    );
}

#[test]
fn model_flags_apply_to_the_selected_chat_as_one_revision_before_its_turn() {
    let fixture = Fixture::new();
    let mut command = fixture.base_command();
    command.args([
        "--print",
        "--model",
        "standard:low",
        // An explicit level beats the suffix.
        "--thinking",
        "high",
        "--session",
        &fixture.session.id.to_string(),
        "test input",
    ]);
    let server = std::thread::spawn(move || {
        fixture.resolve();
        serve_catalog(&fixture.listener);
        let mut stream = accept(&fixture.listener);
        fixture.bind(&mut stream);
        fixture.tools(&mut stream);
        expect_change(
            &fixture,
            &mut stream,
            ChatModelChange::Batch(vec![
                ChatModelChange::Model("qwen4-standard".into()),
                ChatModelChange::Thinking(ReasoningLevel::High),
            ]),
        );
        complete_turn(&fixture, stream);
    });
    let output = command.output().unwrap();
    server.join().unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(output.stdout, b"done\n");
    assert!(output.stderr.is_empty());
}

/// A model flag that a launch resolves after an update has stopped the old
/// daemon waits for the next one to list its models, saying so as print
/// mode says its own waits, instead of exiting 8 at once. The chat
/// `--session` names is then looked up on that daemon too.
#[test]
fn a_model_flag_during_an_update_waits_for_the_next_daemon_s_catalog() {
    let fixture = Fixture::new();
    updating_service(&fixture);
    let mut command = fixture.base_command();
    command.args([
        "--print",
        "--verbose",
        "--model",
        "standard",
        "--session",
        &fixture.session.id.to_string(),
        "test input",
    ]);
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
    let mut launch = watch(command, false);
    // The next daemon listens only once the launch says it waits.
    assert_eq!(launch.first_line(), "quip: Updating Quip to 1e0240e8…");
    let server = std::thread::spawn(move || {
        let listener = UnixListener::bind(&socket).unwrap();
        listener.set_nonblocking(true).unwrap();
        let fixture = Fixture {
            directory,
            listener,
            session,
            branch,
        };
        serve_catalog(&fixture.listener);
        let mut stream = fixture.open();
        fixture.bind(&mut stream);
        fixture.tools(&mut stream);
        expect_change(
            &fixture,
            &mut stream,
            ChatModelChange::Model("qwen4-standard".into()),
        );
        complete_turn(&fixture, stream);
        drop(fixture);
    });
    let (status, stdout, stderr) = launch.finish();
    server.join().unwrap();
    assert!(status.success(), "{stderr}");
    assert_eq!(stdout, "done\n");
    assert_eq!(
        stderr,
        "quip: Updating Quip to 1e0240e8…\nquip: Reconnected to the daemon.\n"
    );
}

/// A model list read that the daemon refuses because it drains to stop is
/// read again from the daemon that starts next, after the launch says it
/// waits, and the chat found before it opens there with the flag applied.
#[test]
fn a_catalog_read_refused_as_the_daemon_drains_is_read_again_on_the_next_daemon() {
    let fixture = Fixture::new();
    updating_service(&fixture);
    let mut command = fixture.base_command();
    command.args([
        "--print",
        "--verbose",
        "--model",
        "standard",
        "--session",
        &fixture.session.id.to_string(),
        "test input",
    ]);
    let server = std::thread::spawn(move || {
        fixture.resolve();
        let mut stream = accept(&fixture.listener);
        let request = read(&mut stream);
        assert!(matches!(request.action, ClientAction::ListChatModels));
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
        serve_catalog(&fixture.listener);
        let mut stream = accept(&fixture.listener);
        fixture.bind(&mut stream);
        fixture.tools(&mut stream);
        expect_change(
            &fixture,
            &mut stream,
            ChatModelChange::Model("qwen4-standard".into()),
        );
        complete_turn(&fixture, stream);
        drop(fixture);
    });
    let output = command.output().unwrap();
    server.join().unwrap();
    let stderr = String::from_utf8(output.stderr).unwrap();
    assert!(output.status.success(), "{stderr}");
    assert_eq!(output.stdout, b"done\n");
    assert_eq!(
        stderr,
        "quip: Updating Quip to 1e0240e8…\nquip: Reconnected to the daemon.\n"
    );
}

/// `--models` warns on stderr before the turn while stdout keeps only the
/// answer, and the chat, which has no history, gets the scope and starts on
/// its first model, since the scope leaves out the daemon's default, in the
/// same revision.
#[test]
fn a_model_scope_warns_on_stderr_and_reaches_the_chat_before_its_turn() {
    let fixture = Fixture::new();
    let mut command = fixture.base_command();
    command.args([
        "--print",
        "--models",
        "nomatch*, standard:low",
        "--session",
        &fixture.session.id.to_string(),
        "test input",
    ]);
    let server = std::thread::spawn(move || {
        fixture.resolve();
        serve_catalog(&fixture.listener);
        let mut stream = accept(&fixture.listener);
        fixture.bind(&mut stream);
        fixture.tools(&mut stream);
        // Whether the chat has history decides whether the scope picks its
        // model.
        let request = read(&mut stream);
        assert!(
            matches!(request.action, ClientAction::GetSession { session_id } if session_id == fixture.session.id),
            "{:?}",
            request.action
        );
        reply(
            &mut stream,
            &request,
            ServerResult::Session(fixture.session.clone()),
        );
        fixture.branch(&mut stream);
        expect_change(
            &fixture,
            &mut stream,
            ChatModelChange::Batch(vec![
                ChatModelChange::Scope(vec!["qwen4-standard".into()]),
                ChatModelChange::ScopedThinking(
                    [("qwen4-standard".to_owned(), ThinkingLevel::Low)].into(),
                ),
                ChatModelChange::Model("qwen4-standard".into()),
                ChatModelChange::Thinking(ReasoningLevel::Low),
            ]),
        );
        complete_turn(&fixture, stream);
    });
    let output = command.output().unwrap();
    server.join().unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(output.stdout, b"done\n");
    assert_eq!(
        String::from_utf8(output.stderr).unwrap(),
        "Warning: No models match pattern \"nomatch*\"\n"
    );
}

#[test]
fn a_thinking_flag_alone_reads_no_catalog_and_clamps_to_the_chats_model() {
    let fixture = Fixture::new();
    let mut command = fixture.base_command();
    command.args([
        "--print",
        "--session",
        &fixture.session.id.to_string(),
        "--thinking",
        "minimal",
        "test input",
    ]);
    let server = std::thread::spawn(move || {
        // After the chat lookup, the first request is the chat binding,
        // not a catalog read.
        let mut stream = fixture.open();
        fixture.bind(&mut stream);
        fixture.tools(&mut stream);
        expect_change(
            &fixture,
            &mut stream,
            ChatModelChange::Thinking(ReasoningLevel::Low),
        );
        complete_turn(&fixture, stream);
    });
    let output = command.output().unwrap();
    server.join().unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(output.stdout, b"done\n");
}

#[test]
fn an_unknown_model_stops_with_upstream_text_before_a_prompt_is_needed_or_a_chat_opens() {
    let fixture = Fixture::new();
    let mut command = fixture.base_command();
    command.args(["--print", "--thinking", "bogus", "--model", "nosuch"]);
    let server = std::thread::spawn(move || {
        serve_catalog(&fixture.listener);
        fixture
    });
    let output = command.output().unwrap();
    let fixture = server.join().unwrap();
    assert_eq!(output.status.code(), Some(1));
    assert!(output.stdout.is_empty());
    assert_eq!(
        String::from_utf8(output.stderr).unwrap(),
        "Warning: Invalid thinking level \"bogus\". Valid values: off, minimal, low, medium, high, xhigh, max\n\
         Error: Model \"nosuch\" not found. Use --list-models to see available models.\n"
    );
    // No second connection: nothing was created or bound.
    assert_eq!(
        fixture.listener.accept().unwrap_err().kind(),
        std::io::ErrorKind::WouldBlock
    );
}

#[test]
fn a_provider_without_a_model_is_refused_without_a_daemon() {
    let directory = tempfile::tempdir().unwrap();
    let state = directory.path().join("missing-state");
    let config = directory.path().join("missing-config");
    let session = SessionId::new().to_string();
    for (flags, expected) in [
        (
            &["--provider", "oMLX"][..],
            "Error: --provider requires --model (for example: --provider oMLX --model <pattern>)\n",
        ),
        (
            &["--provider", "oMLX", "resume", "--provider", "llama.cpp"][..],
            "Error: --provider requires --model (for example: --provider llama.cpp --model <pattern>)\n",
        ),
        // Without a daemon the chat's directory cannot be checked first.
        (
            &[
                "--print",
                "--provider",
                "oMLX",
                "--session",
                &session,
                "hello",
            ][..],
            "Error: --provider requires --model (for example: --provider oMLX --model <pattern>)\n",
        ),
    ] {
        let output = ProcessCommand::new(env!("CARGO_BIN_EXE_quip"))
            .env_remove("HOME")
            .stdin(Stdio::null())
            .arg("--state-dir")
            .arg(&state)
            .arg("--config-dir")
            .arg(&config)
            .args(flags)
            .output()
            .unwrap();
        assert_eq!(output.status.code(), Some(1));
        assert!(output.stdout.is_empty());
        assert_eq!(String::from_utf8(output.stderr).unwrap(), expected);
    }
    assert!(!state.exists() && !config.exists());
}

/// A resumed chat's stored directory is checked before the model flags
/// resolve, so a missing one is reported in place of a bad flag. A chat that
/// could run leaves the flag's error, even through an override.
#[test]
fn a_missing_stored_directory_is_reported_before_a_bad_model_flag() {
    for (flags, stored_exists, with_override) in [
        (&["--provider", "oMLX"][..], false, false),
        (&["--model", "nosuch"][..], false, false),
        (&["--model", "nosuch"][..], true, false),
        (&["--model", "nosuch"][..], false, true),
    ] {
        let mut fixture = Fixture::new();
        let state = state(&fixture);
        let work = state.join("work");
        std::fs::create_dir(&work).unwrap();
        let stored = state.join("stored");
        if stored_exists {
            std::fs::create_dir(&stored).unwrap();
        }
        fixture.session.cwd = stored.to_str().unwrap().into();
        if with_override {
            fixture.session.binding = Some(override_binding(&work));
        }
        let expected = if stored_exists || with_override {
            "Error: Model \"nosuch\" not found. Use --list-models to see available models.\n"
                .to_owned()
        } else {
            format!(
                "Stored session working directory does not exist: {}\nSession file: {}\nCurrent working directory: {}\n",
                stored.display(),
                state.join("journal.sqlite3").display(),
                work.display()
            )
        };
        let mut command = fixture.base_command();
        command.current_dir(&work).arg("--print").args(flags).args([
            "--session",
            &fixture.session.id.to_string(),
            "hello",
        ]);
        let needs_catalog = flags.contains(&"--model");
        let server = std::thread::spawn(move || {
            fixture.resolve();
            if needs_catalog {
                serve_catalog(&fixture.listener);
            }
            // The chat is looked up, and nothing follows.
            let mut stream = accept(&fixture.listener);
            fixture.bind(&mut stream);
            let mut rest = String::new();
            assert_eq!(stream.read_line(&mut rest).unwrap(), 0, "{rest}");
            fixture
        });
        let output = command.output().unwrap();
        let fixture = server.join().unwrap();
        assert_eq!(output.status.code(), Some(1), "{flags:?}: {output:?}");
        assert!(output.stdout.is_empty());
        assert_eq!(
            String::from_utf8(output.stderr).unwrap(),
            expected,
            "{flags:?}"
        );
        assert_eq!(
            fixture.listener.accept().unwrap_err().kind(),
            std::io::ErrorKind::WouldBlock
        );
    }
}

/// Interactive resume validates model flags before offering directory recovery.
/// Print mode handles the same faults in the opposite order.
#[test]
fn terminal_resume_reports_bad_model_flags_before_a_missing_directory() {
    for selector in ["resume", "--session"] {
        for (flags, expected) in [
            (
                ["--model", "nosuch"],
                "Error: Model \"nosuch\" not found. Use --list-models to see available models.\n",
            ),
            (
                ["--provider", "oMLX"],
                "Error: --provider requires --model (for example: --provider oMLX --model <pattern>)\n",
            ),
        ] {
            let mut fixture = Fixture::new();
            let cwd = state(&fixture);
            fixture.session.cwd = cwd.join("gone").to_str().unwrap().into();
            let (controller, terminal) = terminal();
            let original = rustix::termios::tcgetattr(&terminal).unwrap().local_modes;
            let mut command = fixture.base_command();
            command
                .current_dir(&cwd)
                .env_clear()
                .env("PATH", "/usr/bin:/bin")
                .arg("--offline")
                .args(flags)
                .arg(selector)
                .arg(fixture.session.id.to_string())
                .stdin(Stdio::from(terminal.try_clone().unwrap()))
                .stdout(Stdio::from(terminal.try_clone().unwrap()))
                .stderr(Stdio::piped());
            let mut child = ChildGuard::spawn(&mut command).unwrap();
            drop(command);
            if selector == "--session" {
                fixture.resolve();
            }
            if flags[0] == "--model" {
                serve_catalog(&fixture.listener);
            }
            wait_exit(&mut child);
            let output = child.wait_with_output().unwrap();
            let case = format!("{selector} {flags:?}");
            assert_eq!(output.status.code(), Some(1), "{case}: {output:?}");
            assert_eq!(
                String::from_utf8(output.stderr).unwrap(),
                expected,
                "{case}"
            );
            assert!(drain(&controller).is_empty(), "{case}");
            assert_eq!(
                rustix::termios::tcgetattr(&terminal).unwrap().local_modes,
                original,
                "{case}"
            );
            // No additional connection to bind the chat or start a turn.
            assert_eq!(
                fixture.listener.accept().unwrap_err().kind(),
                std::io::ErrorKind::WouldBlock,
                "{case}"
            );
        }
    }
}

#[test]
fn terminal_resume_with_a_valid_model_offers_directory_recovery() {
    use quip_test_support::{
        fixture_bin::fixture_bin,
        pty::{Predicate, Spawn, Terminal},
    };

    let mut fixture = Fixture::new();
    let cwd = state(&fixture);
    fixture.session.cwd = cwd.join("gone").to_str().unwrap().into();
    let mut terminal = Terminal::spawn(
        Spawn::new(
            fixture_bin("quip-test-support", "quip-pty-exec"),
            env!("CARGO_BIN_EXE_quip"),
        )
        .cwd(&cwd)
        .env("HOME", &cwd)
        .env("PATH", "/usr/bin:/bin")
        .env("SHELL", "/bin/sh")
        .env("TERM", "xterm-256color")
        .arg("--state-dir")
        .arg(&cwd)
        .arg("--config-dir")
        .arg(cwd.join("config"))
        .args(["--offline", "--model", "standard", "resume"])
        .arg(fixture.session.id.to_string()),
    )
    .unwrap();
    serve_catalog(&fixture.listener);
    let mut preflight = accept(&fixture.listener);
    let request = read_any(&mut preflight);
    assert!(matches!(request.action, ClientAction::GetDisplayProfile));
    reply(&mut preflight, &request, ServerResult::DisplayProfile(None));
    let request = read_any(&mut preflight);
    assert!(
        matches!(request.action, ClientAction::GetSession { session_id } if session_id == fixture.session.id)
    );
    reply(
        &mut preflight,
        &request,
        ServerResult::Session(fixture.session.clone()),
    );
    drop(preflight);
    let mut stream = accept(&fixture.listener);
    fixture.bind(&mut stream);
    let limit = Duration::from_secs(10);
    terminal
        .wait_for(
            Predicate::all([
                Predicate::contains(format!(
                    "Session cwd does not exist: {}",
                    fixture.session.cwd
                )),
                Predicate::contains("Continue in "),
                Predicate::contains("Fork into "),
                Predicate::contains("Cancel"),
            ]),
            limit,
        )
        .unwrap_or_else(|error| panic!("{error:?}\n{}", terminal.contents()));
    terminal.write(b"\x1b").unwrap();
    let finish = terminal.finish(limit).unwrap();
    assert!(finish.status.is_some_and(|s| s.success()), "{finish:?}");
    assert!(finish.terminal_restored(), "{finish:?}");
}

#[test]
fn a_terminal_launch_with_an_unknown_model_exits_before_the_alternate_screen() {
    let fixture = Fixture::new();
    let (controller, terminal) = terminal();
    let mut command = fixture.base_command();
    command
        .args(["--model", "nosuch"])
        .stdin(Stdio::from(terminal.try_clone().unwrap()))
        .stdout(Stdio::from(terminal.try_clone().unwrap()))
        .stderr(Stdio::piped());
    let server = std::thread::spawn(move || {
        serve_catalog(&fixture.listener);
        fixture
    });
    let mut child = ChildGuard::spawn(&mut command).unwrap();
    drop(command);
    wait_exit(&mut child);
    let output = child.wait_with_output().unwrap();
    let fixture = server.join().unwrap();
    assert_eq!(output.status.code(), Some(1));
    assert_eq!(
        String::from_utf8(output.stderr).unwrap(),
        "Error: Model \"nosuch\" not found. Use --list-models to see available models.\n"
    );
    // Nothing reached the terminal: no alternate screen, no raw mode.
    assert_eq!(String::from_utf8_lossy(&drain(&controller)), "");
    drop(terminal);
    assert_eq!(
        fixture.listener.accept().unwrap_err().kind(),
        std::io::ErrorKind::WouldBlock
    );
}

/// The control for the test above: the same terminal launch with a known
/// model gets past the flags and enters the alternate screen.
#[test]
fn a_terminal_launch_with_a_known_model_enters_the_alternate_screen() {
    use rustix::fs::{OFlags, fcntl_setfl};
    let fixture = Fixture::new();
    let (controller, terminal) = terminal();
    let mut command = fixture.base_command();
    command
        .args(["--model", "standard"])
        .stdin(Stdio::from(terminal.try_clone().unwrap()))
        .stdout(Stdio::from(terminal.try_clone().unwrap()))
        .stderr(Stdio::null());
    // Later connections wait unanswered in the listener's backlog; the
    // client times out its display profile request and starts anyway.
    let server = std::thread::spawn(move || {
        serve_catalog(&fixture.listener);
        fixture
    });
    let child = ChildGuard::spawn(&mut command).unwrap();
    drop(command);
    fcntl_setfl(&controller, OFlags::RDWR | OFlags::NONBLOCK).unwrap();
    let deadline = Instant::now() + Duration::from_secs(10);
    let mut output = Vec::new();
    let mut buffer = [0; 4096];
    while !String::from_utf8_lossy(&output).contains("\u{1b}[?1049h") {
        assert!(Instant::now() < deadline, "no alternate screen: {output:?}");
        match rustix::io::read(&controller, &mut buffer) {
            Ok(count) => output.extend_from_slice(&buffer[..count]),
            Err(_) => std::thread::sleep(Duration::from_millis(10)),
        }
    }
    drop(child);
    drop(terminal);
    let _fixture = server.join().unwrap();
}
