//! A chat's saved tool selection in print mode, against a scripted daemon:
//! an existing chat opened without tool flags keeps its selection and says
//! so on stderr, which leaves stdout to the answer or the records.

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
