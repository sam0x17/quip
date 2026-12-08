use super::*;

#[test]
fn rejected_ephemeral_session_never_uploads_a_large_prompt_or_saves_its_environment() {
    let fixture = Fixture::new();
    let mut command = fixture.base_command();
    command
        .args(["--ephemeral", "--print"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let server = std::thread::spawn(move || {
        let mut stream = accept(&fixture.listener);
        let request = read(&mut stream);
        let ClientAction::OpenEphemeral {
            request: create, ..
        } = &request.action
        else {
            panic!("session must enter memory-only scope before any upload");
        };
        assert!(matches!(
            create.command,
            Command::CreateSession {
                environment: None,
                ..
            }
        ));
        serde_json::to_writer(
            stream.get_mut(),
            &ServerResponse {
                version: PROTOCOL_VERSION,
                request_id: request.request_id,
                result: Err(ProtocolError {
                    code: ErrorCode::Busy,
                    message: "ephemeral session capacity reached".into(),
                }),
            },
        )
        .unwrap();
        stream.get_mut().write_all(b"\n").unwrap();
        stream.get_mut().flush().unwrap();
        let mut unexpected = String::new();
        assert_eq!(stream.read_line(&mut unexpected).unwrap(), 0);
        assert!(!fixture.directory.path().join("environments").exists());
    });
    let mut child = ChildGuard(Some(command.spawn().unwrap()));
    child
        .stdin
        .take()
        .unwrap()
        .write_all(&vec![b'p'; 1_010_000])
        .unwrap();
    wait_exit(&mut child);
    let output = child.wait_with_output().unwrap();
    server.join().unwrap();
    assert_eq!(output.status.code(), Some(1));
    assert!(output.stdout.is_empty());
    let error = String::from_utf8(output.stderr).unwrap();
    assert!(error.contains("ephemeral session capacity reached"));
    assert!(!error.contains("never-echo-this-environment-value"));
}
