//! The extension fake, decoded frame by frame with the extension protocol's
//! own codec under each POSIX shell, so protocol drift fails here.

use super::{Peer, shells};
use quip_test_support::{
    extension::{CommandReply, ExtensionScript, InvokeBehavior, PROTOCOL, SHUTDOWN_ENTRY},
    ledger::EffectLedger,
    script::{environment, pids},
};
use quip_tools::extension::{
    Capability, ErrorCode, Identity, MAX_FRAME_BYTES, PanelOutput, ProtocolError, Request,
    RequestId, Response, decode_response, encode_request, read_frame,
};
use serde_json::{Map, json};
use std::{collections::BTreeSet, ffi::OsStr, time::Duration};

fn send(peer: &mut Peer, request: &Request) {
    let frame = encode_request(request).expect("a valid request");
    peer.send(std::str::from_utf8(frame.strip_suffix(b"\n").unwrap()).unwrap());
}

/// The next frame, read with the protocol's own framing and decoding.
fn receive(peer: &Peer) -> Result<Response, ProtocolError> {
    let line = peer.line();
    match read_frame(&mut line.as_slice())? {
        Some(frame) => decode_response(&frame),
        None => panic!("an empty line"),
    }
}

fn hello() -> Request {
    Request::Hello {
        min_protocol: PROTOCOL,
        max_protocol: PROTOCOL,
        host: Identity {
            name: "quip".into(),
            version: "self-check".into(),
        },
        capabilities: Capability::ALL.to_vec(),
    }
}

fn invoke(id: u64, tool: &str) -> Request {
    let mut arguments = Map::new();
    arguments.insert("text".into(), json!("it's \"quoted\"\n"));
    Request::InvokeTool {
        id: RequestId(id),
        tool: tool.into(),
        arguments,
    }
}

fn output(response: Response) -> (u64, String) {
    match response {
        Response::ToolResult {
            id,
            output,
            is_error: false,
        } => (id.0, output),
        other => panic!("expected a tool result: {other:?}"),
    }
}

fn error_code(response: Response) -> (u64, ErrorCode) {
    match response {
        Response::Error { id, code, .. } => (id.0, code),
        other => panic!("expected an error: {other:?}"),
    }
}

/// Starts the fake and completes the handshake, returning the capabilities.
fn start(
    shell: &str,
    script: &ExtensionScript,
    directory: &std::path::Path,
) -> (Peer, Vec<Capability>) {
    let mut peer = Peer::spawn(shell, script.command(), directory, &[("LABEL", "a")]);
    send(&mut peer, &hello());
    let Response::Hello {
        protocol,
        extension,
        capabilities,
    } = receive(&peer).unwrap()
    else {
        panic!("expected hello first");
    };
    assert_eq!(protocol, PROTOCOL, "{shell}");
    assert_eq!(extension.name, "fake");
    (peer, capabilities)
}

#[test]
fn extension_script_frames_decode_with_the_extension_codec() {
    for shell in shells() {
        let directory = tempfile::tempdir().unwrap();
        let path = |name: &str| directory.path().join(name);
        let script = ExtensionScript::new("fake")
            .tool("echo", json!({"type": "object"}))
            .tool("other", json!({"type": "object"}))
            .slash_command("show")
            .slash_command("nope")
            .panel("summary", "Summary")
            .on_invoke(
                "echo",
                InvokeBehavior::Output("first line\n\tsecond line".into()),
            )
            .on_invoke("echo", InvokeBehavior::Output("again".into()))
            .on_slash_command(
                "show",
                CommandReply::new("shown").panel("summary", &["one", "two"]),
            )
            .ledger(path("calls"))
            .ledger_tag("LABEL")
            .pid_file(path("pids"))
            .env_dump(path("environment"))
            .require_env("LABEL", "a")
            .arg("--flag");
        let (mut peer, capabilities) = start(shell, &script, directory.path());
        assert_eq!(
            capabilities,
            [
                Capability::Tools,
                Capability::Commands,
                Capability::Panels,
                Capability::Cancellation
            ]
        );

        send(&mut peer, &Request::Describe { id: RequestId(1) });
        let Response::Manifest { id, manifest } = receive(&peer).unwrap() else {
            panic!("expected a manifest");
        };
        assert_eq!(id, RequestId(1));
        manifest
            .validate(&capabilities.iter().copied().collect::<BTreeSet<_>>())
            .unwrap();
        let tools: Vec<_> = manifest
            .tools
            .iter()
            .map(|tool| tool.name.as_str())
            .collect();
        assert_eq!(tools, ["echo", "other"]);
        assert_eq!(manifest.commands[0].name, "show");
        assert_eq!(manifest.panels[0].title, "Summary");

        send(&mut peer, &invoke(2, "echo"));
        assert_eq!(
            output(receive(&peer).unwrap()),
            (2, "first line\n\tsecond line".into())
        );
        for id in [3, 4] {
            send(&mut peer, &invoke(id, "echo"));
            assert_eq!(output(receive(&peer).unwrap()), (id, "again".into()));
        }
        send(&mut peer, &invoke(5, "other"));
        assert_eq!(output(receive(&peer).unwrap()), (5, "ok".into()));
        send(&mut peer, &invoke(6, "missing"));
        assert_eq!(
            error_code(receive(&peer).unwrap()),
            (6, ErrorCode::UnknownTool)
        );

        send(
            &mut peer,
            &Request::RunCommand {
                id: RequestId(7),
                command: "show".into(),
                arguments: "with 'arguments'".into(),
            },
        );
        let Response::CommandResult {
            id,
            output,
            is_error: false,
            panel,
        } = receive(&peer).unwrap()
        else {
            panic!("expected a command result");
        };
        assert_eq!((id, output.as_str()), (RequestId(7), "shown"));
        assert_eq!(panel, Some(PanelOutput::new("summary", ["one", "two"])));
        send(
            &mut peer,
            &Request::RunCommand {
                id: RequestId(8),
                command: "nope".into(),
                arguments: String::new(),
            },
        );
        let Response::CommandResult { id, output, .. } = receive(&peer).unwrap() else {
            panic!("expected the default command result");
        };
        assert_eq!((id, output.as_str()), (RequestId(8), "ok"));
        send(
            &mut peer,
            &Request::RunCommand {
                id: RequestId(9),
                command: "missing".into(),
                arguments: String::new(),
            },
        );
        assert_eq!(
            error_code(receive(&peer).unwrap()),
            (9, ErrorCode::UnknownCommand)
        );

        send(&mut peer, &Request::Cancel { id: RequestId(10) });
        assert_eq!(
            error_code(receive(&peer).unwrap()),
            (10, ErrorCode::Cancelled)
        );

        let pid = peer.pid();
        send(&mut peer, &Request::Shutdown);
        assert!(peer.ended());
        assert!(peer.wait().success(), "{shell}");
        let shutdown = format!("{SHUTDOWN_ENTRY} a");
        assert_eq!(
            EffectLedger::new(path("calls")).entries(),
            [
                "echo a",
                "echo a",
                "echo a",
                "other a",
                "missing a",
                "/show a",
                "/nope a",
                "/missing a",
                shutdown.as_str(),
            ],
            "{shell}"
        );
        assert_eq!(pids(&path("pids")), [pid]);
        assert_eq!(
            environment(&path("environment"))
                .get(OsStr::new("LABEL"))
                .map(|value| value.as_os_str()),
            Some(OsStr::new("a"))
        );
    }
}

#[test]
fn extension_script_faults_break_frames_as_scripted() {
    for shell in shells() {
        let directory = tempfile::tempdir().unwrap();
        let script = ExtensionScript::new("fake")
            .tool("hang", json!({"type": "object"}))
            .tool("wrong_id", json!({"type": "object"}))
            .tool("not_json", json!({"type": "object"}))
            .tool("large", json!({"type": "object"}))
            .tool("truncated", json!({"type": "object"}))
            .tool("exit", json!({"type": "object"}))
            .tool("stall", json!({"type": "object"}))
            .on_invoke("hang", InvokeBehavior::Hang)
            .on_invoke("wrong_id", InvokeBehavior::WrongId)
            .on_invoke("not_json", InvokeBehavior::NonJson)
            .on_invoke("large", InvokeBehavior::Oversized(MAX_FRAME_BYTES))
            .on_invoke("truncated", InvokeBehavior::TruncatedLine)
            .on_invoke("exit", InvokeBehavior::Exit(3))
            .on_invoke("stall", InvokeBehavior::Stall);

        let (mut peer, _) = start(shell, &script, directory.path());
        send(&mut peer, &invoke(1, "hang"));
        assert!(peer.quiet_for(Duration::from_millis(200)), "{shell}");
        // A hanging invocation still reads, so it acknowledges a cancel.
        send(&mut peer, &Request::Cancel { id: RequestId(1) });
        assert_eq!(
            error_code(receive(&peer).unwrap()),
            (1, ErrorCode::Cancelled)
        );
        send(&mut peer, &invoke(2, "wrong_id"));
        let (id, _) = output(receive(&peer).unwrap());
        assert_ne!(id, 2);
        send(&mut peer, &invoke(3, "not_json"));
        assert!(matches!(receive(&peer), Err(ProtocolError::Malformed(_))));
        send(&mut peer, &invoke(4, "large"));
        assert!(matches!(receive(&peer), Err(ProtocolError::FrameTooLarge)));
        assert!(peer.close().success(), "{shell}");

        let (mut peer, _) = start(shell, &script, directory.path());
        send(&mut peer, &invoke(5, "truncated"));
        assert!(matches!(receive(&peer), Err(ProtocolError::Truncated)));
        assert!(peer.ended());
        assert!(peer.wait().success(), "{shell}");

        let (mut peer, _) = start(shell, &script, directory.path());
        send(&mut peer, &invoke(6, "exit"));
        assert!(peer.ended());
        assert_eq!(peer.wait().code(), Some(3), "{shell}");

        let (mut peer, _) = start(shell, &script, directory.path());
        send(&mut peer, &invoke(7, "stall"));
        send(&mut peer, &Request::Cancel { id: RequestId(7) });
        assert!(peer.quiet_for(Duration::from_millis(300)), "{shell}");
        drop(peer.stdin.take());
        assert!(peer.quiet_for(Duration::from_millis(100)));
        assert!(peer.running(), "{shell}");

        let quiet = ExtensionScript::new("fake")
            .tool("echo", json!({"type": "object"}))
            .protocol(7)
            .without_cancellation()
            .stop_reading_after_describe();
        let mut peer = Peer::spawn(shell, quiet.command(), directory.path(), &[]);
        send(&mut peer, &hello());
        let Response::Hello {
            protocol,
            capabilities,
            ..
        } = receive(&peer).unwrap()
        else {
            panic!("expected hello");
        };
        assert_eq!((protocol, capabilities), (7, vec![Capability::Tools]));
        send(&mut peer, &Request::Describe { id: RequestId(1) });
        assert!(matches!(receive(&peer), Ok(Response::Manifest { .. })));
        send(&mut peer, &invoke(2, "echo"));
        assert!(peer.quiet_for(Duration::from_millis(300)), "{shell}");
        assert!(peer.running());
    }
}
