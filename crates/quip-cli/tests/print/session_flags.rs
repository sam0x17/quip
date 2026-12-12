//! `--name` and the other session flags in print mode, against a scripted
//! daemon: a new chat gets its name in the command that creates it, and an
//! existing chat is renamed before its turn.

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

/// Answers the command that creates a chat with the fixture's chat and
/// returns the command.
fn answer_creation(fixture: &Fixture, stream: &mut BufReader<UnixStream>) -> CommandRequest {
    let request = read(stream);
    let (ClientAction::Execute(create)
    | ClientAction::OpenEphemeral {
        request: create, ..
    }) = &request.action
    else {
        panic!("expected the chat creation, got {:?}", request.action);
    };
    reply(
        stream,
        &request,
        ServerResult::Command(Box::new(CommandOutcome {
            command_id: create.id,
            first_event: 1,
            last_event: 1,
            result: CommandResult::Session(fixture.session.clone()),
        })),
    );
    (**create).clone()
}

/// A new chat is created with the trimmed name, in the command that
/// creates it, so no rename follows.
#[test]
fn a_new_chat_is_created_with_its_name() {
    let fixture = Fixture::new();
    let mut command = fixture.base_command();
    command
        .current_dir("/tmp")
        .args(["-p", "-n", "  Refactor auth  ", "test input"]);
    let server = std::thread::spawn(move || {
        let mut stream = accept(&fixture.listener);
        let create = answer_creation(&fixture, &mut stream);
        let Command::CreateSession { name, tools, .. } = &create.command else {
            panic!("expected the chat creation, got {:?}", create.command);
        };
        assert_eq!(name, "Refactor auth");
        assert_eq!(*tools, None);
        complete_turn(&fixture, stream);
    });
    let output = command.output().unwrap();
    server.join().unwrap();
    assert!(output.status.success(), "{output:?}");
    assert_eq!(output.stdout, b"done\n");
    assert!(output.stderr.is_empty(), "{output:?}");
}

/// A chat `--session` opens is renamed before its turn, after its tool
/// selection is read, against the revision it has, with the last name the
/// command line gives.
#[test]
fn an_existing_chat_is_renamed_before_its_turn() {
    let fixture = Fixture::new();
    let mut command = fixture.base_command();
    command.args([
        "--print",
        "-n",
        "first",
        "--session",
        &fixture.session.id.to_string(),
        "--name",
        "Renamed",
        "test input",
    ]);
    let server = std::thread::spawn(move || {
        let mut stream = fixture.open();
        fixture.bind(&mut stream);
        fixture.tools(&mut stream);
        let request = read(&mut stream);
        assert!(matches!(
            request.action,
            ClientAction::GetSession { session_id } if session_id == fixture.session.id
        ));
        reply(
            &mut stream,
            &request,
            ServerResult::Session(fixture.session.clone()),
        );
        let request = read(&mut stream);
        let ClientAction::Execute(rename) = &request.action else {
            panic!("expected the rename, got {:?}", request.action);
        };
        let Command::RenameSession {
            session_id,
            expected_revision,
            name,
        } = &rename.command
        else {
            panic!("expected the rename, got {:?}", rename.command);
        };
        assert_eq!(*session_id, fixture.session.id);
        assert_eq!(*expected_revision, fixture.session.metadata_revision);
        assert_eq!(name, "Renamed");
        let mut renamed = fixture.session.clone();
        renamed.name = name.clone();
        renamed.metadata_revision += 1;
        reply(
            &mut stream,
            &request,
            ServerResult::Command(Box::new(CommandOutcome {
                command_id: rename.id,
                first_event: 1,
                last_event: 1,
                result: CommandResult::Session(renamed),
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

/// `--no-session` is `--ephemeral`: the chat lives only in the daemon's
/// memory, with the name the command line gives, and the last of a repeated
/// `-p` and `--no-session` stand.
#[test]
fn no_session_opens_a_chat_only_the_daemon_memory_keeps() {
    let fixture = Fixture::new();
    let mut command = fixture.base_command();
    command.current_dir("/tmp").args([
        "--no-session",
        "-p",
        "--no-session",
        "--print",
        "-n",
        "scratch",
        "test input",
    ]);
    let server = std::thread::spawn(move || {
        let mut stream = accept(&fixture.listener);
        let request = read(&mut stream);
        let ClientAction::OpenEphemeral {
            request: create, ..
        } = &request.action
        else {
            panic!("expected an ephemeral chat, got {:?}", request.action);
        };
        let Command::CreateSession {
            name, environment, ..
        } = &create.command
        else {
            panic!("expected the chat creation, got {:?}", create.command);
        };
        assert_eq!(name, "scratch");
        assert_eq!(*environment, None);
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
        assert!(!fixture.directory.path().join("environments").exists());
    });
    let output = command.output().unwrap();
    server.join().unwrap();
    assert!(output.status.success(), "{output:?}");
    assert_eq!(output.stdout, b"done\n");
    assert!(output.stderr.is_empty(), "{output:?}");
}

/// `--session` with the whole ID of an ephemeral chat that is answering,
/// which the journal does not name, attaches to it as `quip resume ID`
/// does: the client asks the daemon for its running ephemeral chats, then
/// binds that one and runs the turn there.
#[test]
fn a_whole_id_the_journal_does_not_name_opens_a_running_ephemeral_chat() {
    let fixture = Fixture::new();
    let mut command = fixture.command(false);
    let server = std::thread::spawn(move || {
        let mut stream = accept(&fixture.listener);
        let request = read(&mut stream);
        assert!(
            matches!(&request.action, ClientAction::ResolveSession { .. }),
            "{:?}",
            request.action
        );
        reply(&mut stream, &request, ServerResult::SessionMatch(None));
        let request = read(&mut stream);
        assert!(
            matches!(request.action, ClientAction::ListEphemeral),
            "{:?}",
            request.action
        );
        let mut other = fixture.session.clone();
        other.id = SessionId::new();
        reply(
            &mut stream,
            &request,
            ServerResult::Sessions(vec![other, fixture.session.clone()]),
        );
        drop(stream);
        let mut stream = accept(&fixture.listener);
        let request = read(&mut stream);
        assert!(
            matches!(request.action, ClientAction::BindSession { session_id } if session_id == fixture.session.id),
            "{:?}",
            request.action
        );
        reply(
            &mut stream,
            &request,
            ServerResult::BoundSession {
                session: fixture.session.clone(),
                ephemeral: true,
            },
        );
        fixture.tools(&mut stream);
        complete_turn(&fixture, stream);
    });
    let output = command.output().unwrap();
    server.join().unwrap();
    assert!(output.status.success(), "{output:?}");
    assert_eq!(output.stdout, b"done\n");
    assert!(output.stderr.is_empty(), "{output:?}");
}

/// `--fork` with a whole ID the journal does not name stops with the
/// reference CLI's words without asking for the running ephemeral chats,
/// since an ephemeral chat cannot be copied.
#[test]
fn a_fork_never_looks_for_an_ephemeral_chat() {
    let fixture = Fixture::new();
    let id = fixture.session.id.to_string();
    let mut command = fixture.base_command();
    command.args(["--print", "--fork", &id, "test input"]);
    let server = std::thread::spawn(move || {
        let mut stream = accept(&fixture.listener);
        let request = read(&mut stream);
        assert!(
            matches!(&request.action, ClientAction::ResolveSession { .. }),
            "{:?}",
            request.action
        );
        reply(&mut stream, &request, ServerResult::SessionMatch(None));
        let mut line = String::new();
        assert_eq!(stream.read_line(&mut line).unwrap(), 0, "{line}");
    });
    let output = command.output().unwrap();
    server.join().unwrap();
    assert_eq!(output.status.code(), Some(1), "{output:?}");
    assert!(output.stdout.is_empty(), "{output:?}");
    assert_eq!(
        String::from_utf8(output.stderr).unwrap(),
        format!("No session found matching '{id}'\n")
    );
}
