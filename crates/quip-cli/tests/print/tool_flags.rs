//! Tool flags and a chat's saved tool selection in print mode, against a
//! scripted daemon: a new chat is created with the flags' selection, an
//! existing chat's different selection is replaced and one opened without
//! tool flags keeps its selection, each saying so on stderr, which leaves
//! stdout to the answer or the records. A list the selection refuses stops
//! with exit 1 before any daemon is asked.

use super::*;

/// Completes the turn with the answer `done`.
fn complete_turn(fixture: &Fixture, mut stream: BufReader<UnixStream>) {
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
fn a_chat_opened_without_tool_flags_keeps_its_selection_and_says_so_on_stderr() {
    for json in [false, true] {
        let fixture = Fixture::new();
        let id = fixture.session.id;
        let mut command = fixture.command(json);
        let server = std::thread::spawn(move || {
            let mut stream = accept(&fixture.listener);
            fixture.bind(&mut stream);
            fixture.saved_tools(
                &mut stream,
                ToolFlags {
                    tools: Some(vec!["read".into(), "grep".into()]),
                    no_mcp: true,
                    ..ToolFlags::default()
                },
            );
            // Nothing is written: the chat keeps its selection.
            complete_turn(&fixture, stream);
        });
        let output = command.output().unwrap();
        server.join().unwrap();
        assert!(output.status.success(), "{output:?}");
        assert_eq!(
            String::from_utf8(output.stderr).unwrap(),
            format!(
                "Warning: This chat keeps its saved tool selection: --tools read,grep --no-mcp. \
                 Run quip session tools {id} --reset to clear it.\n"
            )
        );
        let stdout = String::from_utf8(output.stdout).unwrap();
        if json {
            for line in stdout.lines() {
                serde_json::from_str::<serde_json::Value>(line)
                    .unwrap_or_else(|error| panic!("not a record: {line:?}: {error}"));
            }
            assert!(!stdout.contains("Warning"), "{stdout}");
        } else {
            assert_eq!(stdout, "done\n");
        }
    }
}

fn flags(tools: Option<&[&str]>, exclude: &[&str], no_tools: Option<NoTools>) -> ToolFlags {
    let strings = |entries: &[&str]| entries.iter().map(|entry| (*entry).to_owned()).collect();
    ToolFlags {
        tools: tools.map(strings),
        no_tools,
        exclude: strings(exclude),
        no_mcp: false,
    }
}

/// Expects the chat's selection to be replaced by `expected` under the
/// revision the read gave.
fn expect_tools_write(
    fixture: &Fixture,
    stream: &mut BufReader<UnixStream>,
    saved: &ToolFlags,
    expected: &ToolFlags,
) {
    let request = read(stream);
    let ClientAction::Execute(command) = &request.action else {
        panic!(
            "expected the tool selection write, got {:?}",
            request.action
        );
    };
    let Command::SetChatTools {
        session_id,
        expected_revision,
        flags,
    } = &command.command
    else {
        panic!(
            "expected the tool selection write, got {:?}",
            command.command
        );
    };
    assert_eq!(*session_id, fixture.session.id);
    assert_eq!(*expected_revision, u64::from(!saved.is_default()));
    assert_eq!(flags, expected);
    reply(
        stream,
        &request,
        ServerResult::Command(Box::new(CommandOutcome {
            command_id: command.id,
            first_event: 3,
            last_event: 3,
            result: CommandResult::ChatTools(ToolFlagRecord {
                revision: expected_revision + 1,
                flags: flags.clone(),
            }),
        })),
    );
}

/// Both directions: a restricted chat opened with other flags and a chat
/// with an exclusion opened with `-nt` each have their selection replaced,
/// and a warning names the old and the new one. A chat without a saved
/// selection takes the flags silently.
#[test]
fn tool_flags_replace_an_existing_chats_selection_and_name_both_on_stderr() {
    let no_tools = flags(None, &[], Some(NoTools::All));
    let exclude_foo = flags(None, &["foo"], None);
    for (saved, arguments, expected, warning) in [
        (
            no_tools.clone(),
            &["-xt", "foo"][..],
            exclude_foo.clone(),
            Some("--no-tools \u{2192} --exclude-tools foo"),
        ),
        (
            exclude_foo.clone(),
            &["-nt"],
            no_tools.clone(),
            Some("--exclude-tools foo \u{2192} --no-tools"),
        ),
        (
            ToolFlags::default(),
            &["-t", "read", "--no-mcp"],
            ToolFlags {
                no_mcp: true,
                ..flags(Some(&["read"]), &[], None)
            },
            None,
        ),
    ] {
        let fixture = Fixture::new();
        let mut command = fixture.base_command();
        command
            .args(["--print", "--session", &fixture.session.id.to_string()])
            .args(arguments)
            .arg("test input");
        let server = std::thread::spawn(move || {
            let mut stream = accept(&fixture.listener);
            fixture.bind(&mut stream);
            fixture.saved_tools(&mut stream, saved.clone());
            expect_tools_write(&fixture, &mut stream, &saved, &expected);
            complete_turn(&fixture, stream);
        });
        let output = command.output().unwrap();
        server.join().unwrap();
        assert!(output.status.success(), "{arguments:?}: {output:?}");
        assert_eq!(output.stdout, b"done\n");
        let expected = warning.map_or_else(String::new, |warning| {
            format!("Warning: Saved tool selection for this chat replaced: {warning}\n")
        });
        assert_eq!(
            String::from_utf8(output.stderr).unwrap(),
            expected,
            "{arguments:?}"
        );
    }
}

/// A selection the flags replaced is named on stderr when a later flag is
/// refused, before the refusal, and print mode exits 1 without a turn.
#[test]
fn a_replaced_selection_is_named_before_a_later_refusal() {
    let fixture = Fixture::new();
    let mut command = fixture.base_command();
    command.args([
        "--print",
        "--session",
        &fixture.session.id.to_string(),
        "-nt",
        "--thinking",
        "high",
        "test input",
    ]);
    let server = std::thread::spawn(move || {
        let mut stream = accept(&fixture.listener);
        fixture.bind(&mut stream);
        let saved = flags(None, &["foo"], None);
        fixture.saved_tools(&mut stream, saved.clone());
        expect_tools_write(
            &fixture,
            &mut stream,
            &saved,
            &flags(None, &[], Some(NoTools::All)),
        );
        let request = read(&mut stream);
        assert!(matches!(request.action, ClientAction::GetChatModels { .. }));
        reply(
            &mut stream,
            &request,
            ServerResult::ChatModels(super::model_flags::chat_models(
                fixture.session.id,
                ChatModelPreferences::default(),
            )),
        );
        let request = read(&mut stream);
        assert!(matches!(request.action, ClientAction::SetChatModels(_)));
        refuse(
            &mut stream,
            &request,
            ProtocolError::new(ErrorCode::InvalidRequest, "fixture refusal"),
        );
    });
    let output = command.output().unwrap();
    server.join().unwrap();
    assert_eq!(output.status.code(), Some(1), "{output:?}");
    assert!(output.stdout.is_empty(), "{output:?}");
    assert_eq!(
        String::from_utf8(output.stderr).unwrap(),
        "Warning: Saved tool selection for this chat replaced: --exclude-tools foo \u{2192} --no-tools\n\
         quip: InvalidRequest: fixture refusal\n"
    );
}

/// The same selection is read and left alone, without a write or a word.
#[test]
fn the_selection_a_chat_already_has_is_left_alone() {
    let fixture = Fixture::new();
    let mut command = fixture.base_command();
    command.args([
        "--print",
        "--session",
        &fixture.session.id.to_string(),
        "--no-tools",
        "test input",
    ]);
    let server = std::thread::spawn(move || {
        let mut stream = accept(&fixture.listener);
        fixture.bind(&mut stream);
        fixture.saved_tools(&mut stream, flags(None, &[], Some(NoTools::All)));
        complete_turn(&fixture, stream);
    });
    let output = command.output().unwrap();
    server.join().unwrap();
    assert!(output.status.success(), "{output:?}");
    assert!(output.stderr.is_empty(), "{output:?}");
}

/// A new chat gets the selection in the command that creates it, and the
/// selection is not read or written again.
#[test]
fn a_new_chat_is_created_with_the_tool_flags() {
    let fixture = Fixture::new();
    let mut command = fixture.base_command();
    command.current_dir("/tmp").args([
        "--print",
        "--tools",
        "read,grep",
        "-xt",
        "mcp__*",
        "test input",
    ]);
    let server = std::thread::spawn(move || {
        let mut stream = accept(&fixture.listener);
        let request = read(&mut stream);
        let ClientAction::Execute(create) = &request.action else {
            panic!("expected the chat creation, got {:?}", request.action);
        };
        let Command::CreateSession { tools, .. } = &create.command else {
            panic!("expected the chat creation, got {:?}", create.command);
        };
        assert_eq!(
            tools.as_ref(),
            Some(&flags(Some(&["read", "grep"]), &["mcp__*"], None))
        );
        reply(
            &mut stream,
            &request,
            ServerResult::Command(Box::new(CommandOutcome {
                command_id: create.id,
                first_event: 1,
                last_event: 1,
                result: CommandResult::Session(fixture.session.clone()),
            })),
        );
        complete_turn(&fixture, stream);
    });
    let output = command.output().unwrap();
    server.join().unwrap();
    assert!(output.status.success(), "{output:?}");
    assert_eq!(output.stdout, b"done\n");
    assert!(output.stderr.is_empty(), "{output:?}");
}

/// A tool list the selection refuses stops before any daemon is asked,
/// with the flag as typed, and exits 1, in print mode and before the
/// terminal would start.
#[test]
fn a_refused_tool_list_exits_1_before_the_daemon_is_asked() {
    for (arguments, error) in [
        (
            &["--print", "--tools", "read,+grep", "hello"][..],
            "Error: --tools: tool names cannot be mixed with +name or -name entries\n",
        ),
        (
            &["-t", "+gr*p", "hello"],
            "Error: -t: +name and -name entries take exact tool names, not patterns: +gr*p\n",
        ),
        (
            &["--thinking", "bogus", "resume", "-t", "read,-bash"],
            "Warning: Invalid thinking level \"bogus\". Valid values: off, minimal, low, medium, high, xhigh, max\n\
             Error: -t: tool names cannot be mixed with +name or -name entries\n",
        ),
        // Each list is checked, though a later valid one would replace it,
        // and the diagnostics follow the command line.
        (
            &["-p", "--tools", "read,+grep", "--tools", "read", "hi"],
            "Error: --tools: tool names cannot be mixed with +name or -name entries\n",
        ),
        (
            &["-t", "read,+grep", "--thinking", "bogus", "-p", "hi"],
            "Error: -t: tool names cannot be mixed with +name or -name entries\n\
             Warning: Invalid thinking level \"bogus\". Valid values: off, minimal, low, medium, high, xhigh, max\n",
        ),
        // The flags are checked before the help or the version is printed,
        // wherever they stand.
        (
            &["--tools", "read,+grep", "--help"],
            "Error: --tools: tool names cannot be mixed with +name or -name entries\n",
        ),
        (
            &["-h", "-t", "read,+grep"],
            "Error: -t: tool names cannot be mixed with +name or -name entries\n",
        ),
        (
            &["resume", "--help", "--tools", "read,+grep"],
            "Error: --tools: tool names cannot be mixed with +name or -name entries\n",
        ),
        (
            &["--version", "-t", "+gr*p"],
            "Error: -t: +name and -name entries take exact tool names, not patterns: +gr*p\n",
        ),
    ] {
        let fixture = Fixture::new();
        let output = fixture.base_command().args(arguments).output().unwrap();
        assert_eq!(output.status.code(), Some(1), "{arguments:?}: {output:?}");
        assert!(output.stdout.is_empty());
        assert_eq!(
            String::from_utf8(output.stderr).unwrap(),
            error,
            "{arguments:?}"
        );
        assert_eq!(
            fixture.listener.accept().unwrap_err().kind(),
            std::io::ErrorKind::WouldBlock,
            "{arguments:?}"
        );
    }
}

/// Valid chat flags leave the help as it is, and their warnings come
/// before it.
#[test]
fn the_help_follows_the_flags_warnings() {
    let fixture = Fixture::new();
    let output = fixture
        .base_command()
        .args(["--tools", "read", "--help"])
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    assert!(output.stderr.is_empty(), "{output:?}");
    let help = String::from_utf8(output.stdout).unwrap();
    assert!(help.contains("--exclude-tools <TOOLS>"), "{help}");
    let output = fixture
        .base_command()
        .args(["--help", "--thinking", "bogus"])
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    assert_eq!(
        String::from_utf8(output.stderr).unwrap(),
        "Warning: Invalid thinking level \"bogus\". Valid values: off, minimal, low, medium, high, xhigh, max\n"
    );
    assert_eq!(String::from_utf8(output.stdout).unwrap(), help);
}

/// After `--`, a short tool flag is the prompt, and the chat keeps its
/// selection.
#[test]
fn a_tool_flag_after_the_separator_is_the_prompt() {
    let fixture = Fixture::new();
    let mut command = fixture.base_command();
    command.args([
        "--print",
        "--session",
        &fixture.session.id.to_string(),
        "--",
        "-nt",
    ]);
    let server = std::thread::spawn(move || {
        let mut stream = accept(&fixture.listener);
        fixture.bind(&mut stream);
        fixture.tools(&mut stream);
        fixture.branch(&mut stream);
        let (mut stream, run, request) = fixture.turn(stream, Message::text(Role::User, "-nt"));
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
    assert!(output.status.success(), "{output:?}");
    assert!(output.stderr.is_empty(), "{output:?}");
}
