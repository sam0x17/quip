use super::*;
use serde_json::json;
use std::io::{BufReader, Cursor, Read, Write};

fn manifest() -> Manifest {
    Manifest {
        tools: vec![ToolSpec {
            name: "echo".into(),
            description: "Echo text".into(),
            parameters: json!({"type": "object", "properties": {"text": {"type": "string"}}}),
        }],
        commands: vec![CommandSpec {
            name: "status".into(),
            description: "Show status".into(),
            argument_hint: Some("[topic]".into()),
        }],
        panels: vec![PanelSpec {
            name: "summary".into(),
            title: "Summary".into(),
        }],
    }
}

fn all() -> std::collections::BTreeSet<Capability> {
    Capability::ALL.into_iter().collect()
}

fn hello(capabilities: Vec<Capability>) -> Request {
    Request::Hello {
        min_protocol: 1,
        max_protocol: 1,
        host: Identity {
            name: "test-host".into(),
            version: "1".into(),
        },
        capabilities,
    }
}

#[test]
fn every_message_round_trips_through_the_codec() {
    let requests = vec![
        hello(Capability::ALL.to_vec()),
        Request::Describe { id: RequestId(1) },
        Request::InvokeTool {
            id: RequestId(2),
            tool: "echo".into(),
            arguments: json!({"text": "hi"}).as_object().unwrap().clone(),
        },
        Request::RunCommand {
            id: RequestId(3),
            command: "status".into(),
            arguments: "two words".into(),
        },
        Request::Cancel { id: RequestId(3) },
        Request::Shutdown,
    ];
    let mut wire = Vec::new();
    for request in &requests {
        write_request(&mut wire, request).unwrap();
    }
    let mut reader = Cursor::new(wire);
    for request in &requests {
        assert_eq!(read_request(&mut reader).unwrap().as_ref(), Some(request));
    }
    assert!(read_request(&mut reader).unwrap().is_none());

    let responses = vec![
        Response::Hello {
            protocol: 1,
            extension: Identity {
                name: "echo".into(),
                version: "0.1.0".into(),
            },
            capabilities: vec![Capability::Tools],
        },
        Response::Manifest {
            id: RequestId(1),
            manifest: manifest(),
        },
        Response::ToolResult {
            id: RequestId(2),
            output: "line one\n\tline two\n".into(),
            is_error: false,
        },
        Response::CommandResult {
            id: RequestId(3),
            output: String::new(),
            is_error: true,
            panel: Some(PanelOutput::new("summary", ["a", "b\tc"])),
        },
        Response::Error {
            id: RequestId(4),
            code: ErrorCode::Cancelled,
            message: "stopped".into(),
        },
    ];
    let mut wire = Vec::new();
    for response in &responses {
        write_response(&mut wire, response).unwrap();
    }
    let mut reader = Cursor::new(wire);
    for response in &responses {
        assert_eq!(read_response(&mut reader).unwrap().as_ref(), Some(response));
    }
    assert!(read_response(&mut reader).unwrap().is_none());
}

struct Counting {
    remaining: usize,
    read: usize,
}

impl Read for Counting {
    fn read(&mut self, buffer: &mut [u8]) -> std::io::Result<usize> {
        let count = buffer.len().min(self.remaining);
        buffer[..count].fill(b'x');
        self.remaining -= count;
        self.read += count;
        Ok(count)
    }
}

#[test]
fn frames_are_bounded_terminated_and_well_formed() {
    let mut source = Counting {
        remaining: 64 * MAX_FRAME_BYTES,
        read: 0,
    };
    let mut reader = BufReader::with_capacity(8192, &mut source);
    assert!(matches!(
        read_frame(&mut reader),
        Err(ProtocolError::FrameTooLarge)
    ));
    drop(reader);
    assert!(source.read <= MAX_FRAME_BYTES + 8192 + 1);

    let mut exact = vec![b' '; MAX_FRAME_BYTES - 1];
    exact.push(b'\n');
    assert_eq!(
        read_frame(&mut Cursor::new(exact)).unwrap().unwrap().len(),
        MAX_FRAME_BYTES - 1
    );
    assert!(matches!(
        read_frame(&mut Cursor::new(b"{\"type\":\"shutdown\"}".to_vec())),
        Err(ProtocolError::Truncated)
    ));
    assert!(matches!(
        read_request(&mut Cursor::new(b"not json\n".to_vec())),
        Err(ProtocolError::Malformed(_))
    ));
    assert!(matches!(
        read_request(&mut Cursor::new(
            b"{\"type\":\"launch_missiles\"}\n".to_vec()
        )),
        Err(ProtocolError::Malformed(_))
    ));
    assert_eq!(
        read_request(&mut Cursor::new(b"{\"type\":\"shutdown\"}\r\n".to_vec())).unwrap(),
        Some(Request::Shutdown)
    );
    let oversized = Response::ToolResult {
        id: RequestId(1),
        output: "x".repeat(MAX_OUTPUT_BYTES + 1),
        is_error: false,
    };
    assert!(matches!(
        encode_response(&oversized),
        Err(ProtocolError::Invalid(_))
    ));
}

#[test]
fn manifests_require_negotiated_capabilities_and_valid_unique_names() {
    assert!(manifest().validate(&all()).is_ok());
    let tools_only = [Capability::Tools].into_iter().collect();
    assert!(manifest().validate(&tools_only).is_err());
    assert_eq!(
        manifest()
            .restricted_to(&tools_only)
            .required_capabilities(),
        tools_only
    );

    let mut duplicate = manifest();
    duplicate.tools.push(duplicate.tools[0].clone());
    assert!(duplicate.validate(&all()).is_err());

    let mut schema = manifest();
    schema.tools[0].parameters = json!("object");
    assert!(schema.validate(&all()).is_err());

    for bad in ["", "has space", "slash/name", "Upper", "-leading"] {
        let mut command = manifest();
        command.commands[0].name = bad.into();
        assert!(command.validate(&all()).is_err(), "{bad:?}");
    }
    let mut tool = manifest();
    tool.tools[0].name = "Mixed_Case-ok".into();
    assert!(tool.validate(&all()).is_ok());
    tool.tools[0].name = "x".repeat(MAX_NAME_BYTES + 1);
    assert!(tool.validate(&all()).is_err());
}

#[test]
fn panel_output_and_tool_names_are_bounded() {
    assert!(
        PanelOutput::new("summary", ["one", "two"])
            .validate()
            .is_ok()
    );
    assert!(
        PanelOutput::new("summary", ["one\ntwo"])
            .validate()
            .is_err()
    );
    assert!(
        PanelOutput::new("summary", vec!["x"; MAX_PANEL_LINES + 1])
            .validate()
            .is_err()
    );
    assert!(
        PanelOutput::new("summary", ["x".repeat(MAX_PANEL_LINE_BYTES + 1)])
            .validate()
            .is_err()
    );

    assert_eq!(
        qualified_tool_name("hello", "greet").unwrap(),
        "ext__hello__greet"
    );
    assert_eq!(
        split_tool_name("ext__hello__greet_two"),
        Some(("hello", "greet_two"))
    );
    assert_eq!(split_tool_name("mcp__hello__greet"), None);
    assert!(qualified_tool_name("Hello", "greet").is_err());
    assert!(qualified_tool_name("under_score", "greet").is_err());
    assert!(qualified_tool_name(&"a".repeat(32), &"b".repeat(40)).is_err());
}

#[derive(Default)]
struct Fixture {
    calls: usize,
}

impl Extension for Fixture {
    fn identity(&self) -> Identity {
        Identity {
            name: "fixture".into(),
            version: "1".into(),
        }
    }

    fn manifest(&self) -> Manifest {
        manifest()
    }

    fn invoke_tool(
        &mut self,
        call: ToolCall<'_>,
    ) -> std::result::Result<ToolOutput, ExtensionError> {
        self.calls += 1;
        if let Some(count) = call.arguments.get("controls").and_then(Value::as_u64) {
            return Ok(ToolOutput::text("\u{1}".repeat(count as usize)));
        }
        if call.arguments.contains_key("wait") {
            while !call.cancellation.is_cancelled() {
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
            return Err(ExtensionError::cancelled());
        }
        let text = call
            .arguments
            .get("text")
            .and_then(Value::as_str)
            .ok_or_else(|| ExtensionError::invalid_arguments("text is required"))?;
        Ok(ToolOutput::text(format!("{text}\n#{}", self.calls)))
    }

    fn run_command(
        &mut self,
        call: CommandCall<'_>,
    ) -> std::result::Result<CommandOutput, ExtensionError> {
        Ok(
            CommandOutput::text(format!("args={}", call.arguments)).with_panel(PanelOutput::new(
                "summary",
                [format!("calls={}", self.calls)],
            )),
        )
    }
}

fn run(requests: &[Request]) -> (Result<()>, Vec<Response>) {
    let mut input = Vec::new();
    for request in requests {
        input.extend(encode_request(request).unwrap());
    }
    let mut output = Vec::new();
    let result = serve_io(Fixture::default(), Cursor::new(input), &mut output);
    let mut reader = Cursor::new(output);
    let mut responses = Vec::new();
    while let Some(response) = read_response(&mut reader).unwrap() {
        responses.push(response);
    }
    (result, responses)
}

fn arguments(value: serde_json::Value) -> Map<String, Value> {
    value.as_object().unwrap().clone()
}

#[test]
fn serve_negotiates_and_dispatches_tools_commands_and_panels() {
    let (result, responses) = run(&[
        hello(Capability::ALL.to_vec()),
        Request::Describe { id: RequestId(1) },
        Request::InvokeTool {
            id: RequestId(2),
            tool: "echo".into(),
            arguments: arguments(json!({"text": "hi"})),
        },
        Request::InvokeTool {
            id: RequestId(3),
            tool: "missing".into(),
            arguments: Map::new(),
        },
        Request::InvokeTool {
            id: RequestId(4),
            tool: "echo".into(),
            arguments: Map::new(),
        },
        Request::RunCommand {
            id: RequestId(5),
            command: "status".into(),
            arguments: " spaced ".into(),
        },
        Request::Shutdown,
        Request::Describe { id: RequestId(6) },
    ]);
    result.unwrap();
    assert_eq!(responses.len(), 6);
    let Response::Hello {
        protocol,
        capabilities,
        ..
    } = &responses[0]
    else {
        panic!("expected hello");
    };
    assert_eq!(*protocol, PROTOCOL_VERSION);
    assert_eq!(capabilities, &Capability::ALL.to_vec());
    assert_eq!(
        responses[1],
        Response::Manifest {
            id: RequestId(1),
            manifest: manifest()
        }
    );
    assert_eq!(
        responses[2],
        Response::ToolResult {
            id: RequestId(2),
            output: "hi\n#1".into(),
            is_error: false
        }
    );
    assert!(matches!(
        responses[3],
        Response::Error {
            id: RequestId(3),
            code: ErrorCode::UnknownTool,
            ..
        }
    ));
    assert!(matches!(
        responses[4],
        Response::Error {
            id: RequestId(4),
            code: ErrorCode::InvalidArguments,
            ..
        }
    ));
    assert_eq!(
        responses[5],
        Response::CommandResult {
            id: RequestId(5),
            output: "args= spaced ".into(),
            is_error: false,
            panel: Some(PanelOutput::new("summary", ["calls=2"])),
        }
    );
}

#[test]
fn results_that_outgrow_a_frame_after_escaping_fail_without_ending_the_session() {
    // Each control character becomes a six-byte JSON escape.
    let count = 200_000;
    assert!(count <= MAX_OUTPUT_BYTES && count * 6 > MAX_FRAME_BYTES);
    let (result, responses) = run(&[
        hello(Capability::ALL.to_vec()),
        Request::InvokeTool {
            id: RequestId(1),
            tool: "echo".into(),
            arguments: arguments(json!({"controls": count})),
        },
        Request::InvokeTool {
            id: RequestId(2),
            tool: "echo".into(),
            arguments: arguments(json!({"text": "after"})),
        },
    ]);
    result.unwrap();
    assert_eq!(responses.len(), 3);
    let Response::Error {
        id: RequestId(1),
        code: ErrorCode::Failed,
        message,
    } = &responses[1]
    else {
        panic!("expected an error response, got {:?}", responses[1]);
    };
    assert!(message.contains("could not be sent"), "{message}");
    assert_eq!(
        responses[2],
        Response::ToolResult {
            id: RequestId(2),
            output: "after\n#2".into(),
            is_error: false
        }
    );
}

#[test]
fn serve_drops_capabilities_the_host_does_not_offer() {
    let (result, responses) = run(&[
        hello(vec![Capability::Commands, Capability::Unknown]),
        Request::Describe { id: RequestId(1) },
        Request::RunCommand {
            id: RequestId(2),
            command: "status".into(),
            arguments: String::new(),
        },
    ]);
    result.unwrap();
    assert!(matches!(
        &responses[0],
        Response::Hello { capabilities, .. } if capabilities == &[Capability::Commands]
    ));
    let Response::Manifest { manifest, .. } = &responses[1] else {
        panic!("expected manifest");
    };
    assert!(manifest.tools.is_empty() && manifest.panels.is_empty());
    assert_eq!(manifest.commands.len(), 1);
    assert!(matches!(
        &responses[2],
        Response::CommandResult { panel: None, .. }
    ));
}

#[test]
fn serve_reports_protocol_mismatch_and_ordering_errors() {
    let (result, responses) = run(&[Request::Hello {
        min_protocol: 2,
        max_protocol: 3,
        host: Identity {
            name: "future".into(),
            version: "9".into(),
        },
        capabilities: Vec::new(),
    }]);
    assert!(matches!(
        result,
        Err(ProtocolError::UnsupportedVersion {
            offered: 1,
            min: 2,
            max: 3
        })
    ));
    assert!(matches!(
        responses[..],
        [Response::Hello { protocol: 1, .. }]
    ));

    let (result, responses) = run(&[Request::Describe { id: RequestId(1) }]);
    assert!(matches!(result, Err(ProtocolError::Unexpected(_))));
    assert!(responses.is_empty());

    let mut output = Vec::new();
    assert!(serve_io(Fixture::default(), Cursor::new(Vec::new()), &mut output).is_ok());
    assert!(output.is_empty());
}

#[test]
fn cancel_reaches_a_running_handler() {
    let (host_input, mut extension_output) = std::io::pipe().unwrap();
    let (extension_input, mut host_output) = std::io::pipe().unwrap();
    let server = std::thread::spawn(move || {
        serve_io(Fixture::default(), extension_input, &mut extension_output)
    });
    let mut responses = BufReader::new(host_input);
    write_request(&mut host_output, &hello(Capability::ALL.to_vec())).unwrap();
    assert!(matches!(
        read_response(&mut responses).unwrap(),
        Some(Response::Hello { .. })
    ));
    write_request(
        &mut host_output,
        &Request::InvokeTool {
            id: RequestId(7),
            tool: "echo".into(),
            arguments: arguments(json!({"wait": true})),
        },
    )
    .unwrap();
    std::thread::sleep(std::time::Duration::from_millis(20));
    write_request(&mut host_output, &Request::Cancel { id: RequestId(7) }).unwrap();
    assert!(matches!(
        read_response(&mut responses).unwrap(),
        Some(Response::Error {
            id: RequestId(7),
            code: ErrorCode::Cancelled,
            ..
        })
    ));
    // A cancel that arrives before its request still applies to it.
    write_request(&mut host_output, &Request::Cancel { id: RequestId(8) }).unwrap();
    write_request(
        &mut host_output,
        &Request::InvokeTool {
            id: RequestId(8),
            tool: "echo".into(),
            arguments: arguments(json!({"wait": true})),
        },
    )
    .unwrap();
    assert!(matches!(
        read_response(&mut responses).unwrap(),
        Some(Response::Error {
            id: RequestId(8),
            code: ErrorCode::Cancelled,
            ..
        })
    ));
    host_output.write_all(b"{\"type\":\"shutdown\"}\n").unwrap();
    server.join().unwrap().unwrap();
    assert!(read_response(&mut responses).unwrap().is_none());
}
