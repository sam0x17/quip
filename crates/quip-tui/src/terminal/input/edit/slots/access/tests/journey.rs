//! Child of the runtime journey. No server dependency in the terminal.
use super::super::transport::Terminal;
use super::*;
use crate::{
    app::fixture_entry,
    terminal::input::{TurnSender, TurnStart},
};
use quip_runtime::{Client, RuntimePaths};
use quip_types::{
    ClientAction, Command, CommandRequest, CommandResult, Message, NodeId, Role, ServerResult,
};
use std::{env, io::Read, path::PathBuf};
use tokio::time::sleep;

mod family;
mod interactive;
mod typed;

const PROMPT: &str = "Check the latest workflow run.";

#[tokio::test]
#[ignore = "run through scripts/test-secret-review.sh"]
async fn review_client() {
    let case = env::var("QUIP_TEST_REVIEW_CASE").expect("use scripts/test-secret-review.sh");
    let screen = matches!(
        case.as_str(),
        "interactive"
            | "native-editor"
            | "native-generated-reuse"
            | "native-ask-reuse"
            | "native-loan-down"
            | "native-loan-up"
            | "native-send-down"
            | "native-send-up"
            | "live-allow"
            | "live-decline"
            | "live-paste"
            | "live-resize"
            | "live-mixed"
            | "live-format"
            | "family-down"
            | "family-up"
            | "family-withdrawn"
    );
    assert!(
        screen
            || matches!(
                case.as_str(),
                "approved"
                    | "other-client"
                    | "steered"
                    | "native-generated"
                    | "native-typed"
                    | "native-capture-error"
                    | "native-run-error"
                    | "untrusted"
                    | "declined"
                    | "disconnected"
                    | "paused"
                    | "down"
                    | "up"
                    | "withdrawn"
            )
    );
    let root: SessionId = env::var("QUIP_TEST_REVIEW_SESSION")
        .unwrap()
        .parse()
        .unwrap();
    let branch: BranchId = env::var("QUIP_TEST_REVIEW_BRANCH")
        .unwrap()
        .parse()
        .unwrap();
    let run: RunId = env::var("QUIP_TEST_REVIEW_RUN").unwrap().parse().unwrap();
    let home = PathBuf::from(env::var_os("HOME").unwrap());
    assert!(
        home.file_name()
            .unwrap()
            .to_str()
            .unwrap()
            .starts_with("review-")
    );
    assert_eq!(
        home.parent().unwrap(),
        std::fs::canonicalize("/tmp").unwrap()
    );
    assert_eq!(env::current_dir().unwrap(), home.join("project"));
    assert_eq!(env::temp_dir(), home);
    let mut ready = [0];
    std::io::stdin().read_exact(&mut ready).unwrap();
    assert_eq!(ready, b"!"[..]);
    let paths = RuntimePaths::new(home.join("state"), home.join("config")).unwrap();
    if screen {
        Box::pin(interactive::exercise(paths, root, branch)).await;
        return;
    }
    let mut client = Client::connect(&paths).await.unwrap();
    let ServerResult::BoundSession {
        session,
        ephemeral: false,
    } = client
        .request(ClientAction::BindSession { session_id: root })
        .await
        .unwrap()
    else {
        panic!("missing review session");
    };
    let mut binding = crate::network::ReviewBinding::capture(&mut client, &paths, &session)
        .await
        .unwrap();
    assert_eq!(binding.branch.id, branch);
    if matches!(case.as_str(), "native-typed" | "native-generated") {
        Box::pin(typed::exercise(
            &paths,
            &mut client,
            binding,
            run,
            case == "native-generated",
        ))
        .await;
        return;
    }
    if case == "approved" {
        // Keep the same real socket path. No mismatched witness may
        // reach Attach, even for an unchanged session and branch ID.
        let identity = binding.identity.clone();
        let current = binding.branch.clone();
        for change in [
            "metadata",
            "environment",
            "instance",
            "service",
            "executable",
            "pid",
            "root",
            "branch",
            "revision",
            "head",
        ] {
            match change {
                "metadata" => binding.metadata += 1,
                "environment" => binding.environment += 1,
                "instance" => binding.identity.instance_id = quip_types::CommandId::new(),
                "service" => binding.identity.service_id = Some("different".into()),
                "executable" => binding.identity.executable = "/different".into(),
                "pid" => binding.identity.pid += 1,
                "root" => binding.branch.session_id = SessionId::new(),
                "branch" => binding.branch.id = BranchId::new(),
                "revision" => binding.branch.context_revision += 1,
                "head" => binding.branch.head = Some(NodeId::new()),
                _ => unreachable!(),
            }
            assert!(
                Terminal::attach_socket(&paths, &binding).await.is_err(),
                "{change}"
            );
            binding.metadata = session.metadata_revision;
            binding.environment = session.environment_revision();
            binding.identity.clone_from(&identity);
            binding.branch.clone_from(&current);
        }
    }
    let mut terminal = Terminal::attach(&paths, binding).await.unwrap();
    if case == "steered" || case.starts_with("native-") {
        let expected = if matches!(case.as_str(), "native-capture-error" | "native-run-error") {
            quip_types::RunState::Blocked
        } else {
            quip_types::RunState::Completed
        };
        let sender = terminal.arm_start(branch).unwrap();
        let (terminal, proposal) = terminal
            .idle(async {
                start(sender, root, branch, run, PROMPT).await;
            })
            .await
            .unwrap();
        assert!(proposal.is_none());
        wait_without_review(terminal, &mut client, root, branch, run, expected).await;
        return;
    }
    if case == "other-client" {
        timeout(
            Duration::from_secs(10),
            Box::pin(other_client(terminal, &mut client, root, branch, run)),
        )
        .await
        .unwrap();
        return;
    }
    let terminal = if matches!(case.as_str(), "down" | "up" | "withdrawn") {
        Box::pin(family::exercise(
            terminal,
            &mut client,
            root,
            branch,
            run,
            &case,
        ))
        .await
    } else {
        let sender = terminal.arm_start(branch).unwrap();
        let (terminal, early) = terminal
            .idle(async {
                start(sender, root, branch, run, PROMPT).await;
            })
            .await
            .unwrap();
        let (terminal, request) = match early {
            Some(request) => (terminal, request),
            None => next(terminal).await,
        };
        let terminal = Box::pin(entry(
            terminal,
            request,
            &mut client,
            root,
            branch,
            run,
            &case,
        ))
        .await;
        if matches!(case.as_str(), "disconnected" | "paused") {
            assert!(terminal.is_none());
            return;
        }
        terminal.unwrap()
    };
    // Both the tool receipt and the last family barrier precede the
    // final answer. Keep its owner attached until the daemon commits it.
    Box::pin(wait_without_review(
        terminal,
        &mut client,
        root,
        branch,
        run,
        quip_types::RunState::Completed,
    ))
    .await;
}

fn fresh(root: SessionId, branch: BranchId, run: RunId, text: &str) -> Box<CommandRequest> {
    Box::new(CommandRequest::new(Command::BeginTurn {
        id: run,
        session_id: root,
        branch_id: branch,
        expected_revision: 0,
        user_node_id: NodeId::new(),
        message: Message::text(Role::User, text),
        from_queue: None,
        supersede: None,
    }))
}

// Same process, daemon, profile, chat and branch. The unrelated client
// has no permission to offer protected operations for this turn.
async fn other_client(
    mut terminal: Terminal,
    client: &mut Client,
    root: SessionId,
    branch: BranchId,
    run: RunId,
) {
    let sender = terminal.arm_start(branch).unwrap();
    let (terminal, proposal) = terminal.poll().await.unwrap();
    assert!(proposal.is_none());
    let turn = fresh(root, branch, run, PROMPT);
    let command = turn.id;
    let ServerResult::Command(receipt) =
        client.request(ClientAction::StartTurn(turn)).await.unwrap()
    else {
        panic!("missing second terminal receipt");
    };
    assert_eq!(receipt.command_id, command);
    assert!(
        matches!(receipt.result, CommandResult::Run(ref r) if r.id == run && r.session_id == root && r.branch_id == branch)
    );
    let terminal = wait_without_review(
        terminal,
        client,
        root,
        branch,
        run,
        quip_types::RunState::Completed,
    )
    .await;
    assert!(!sender.is_closed());
    drop(terminal);
    assert!(sender.is_closed());
}

async fn wait_without_review(
    terminal: Terminal,
    client: &mut Client,
    root: SessionId,
    branch: BranchId,
    run: RunId,
    expected: quip_types::RunState,
) -> Terminal {
    let (terminal, proposal) = terminal
        .idle(async {
            loop {
                let ServerResult::Run(current) = client
                    .request(ClientAction::GetRun { run_id: run })
                    .await
                    .unwrap()
                else {
                    panic!("missing reviewed turn");
                };
                assert_eq!(
                    (current.id, current.session_id, current.branch_id),
                    (run, root, branch)
                );
                match current.state {
                    state if state == expected => return,
                    quip_types::RunState::Running | quip_types::RunState::Waiting => {
                        sleep(Duration::from_millis(25)).await
                    }
                    state => panic!("unexpected turn state {state:?}, expected {expected:?}"),
                }
            }
        })
        .await
        .unwrap();
    assert!(proposal.is_none());
    let (terminal, proposal) = terminal.poll().await.unwrap();
    assert!(proposal.is_none());
    terminal
}

async fn start(
    sender: TurnSender,
    root: SessionId,
    branch: BranchId,
    run: RunId,
    text: &str,
) -> quip_types::Run {
    let (reply, response) = tokio::sync::oneshot::channel();
    assert!(
        sender
            .send(TurnStart {
                request: fresh(root, branch, run, text),
                reply
            })
            .is_ok()
    );
    let ServerResult::Command(receipt) = response.await.unwrap().unwrap() else {
        panic!("missing receipt")
    };
    let CommandResult::Run(r) = receipt.result else {
        panic!("missing run")
    };
    assert_eq!(r.id, run);
    r
}

async fn next(mut terminal: Terminal) -> (Terminal, Request) {
    timeout(Duration::from_secs(10), async {
        loop {
            let (next, current) = terminal.poll().await.unwrap();
            if let Some(review) = current {
                break (next, review);
            }
            terminal = next;
            sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("missing review")
}

async fn entry(
    terminal: Terminal,
    request: Request,
    client: &mut Client,
    root: SessionId,
    branch: BranchId,
    run: RunId,
    case: &str,
) -> Option<Terminal> {
    assert_eq!(request.from.session, root);
    assert_eq!(request.from.lease.run_id, run);
    assert_eq!(request.from.branch, branch);
    assert_eq!(request.purpose, Purpose::Entry);
    assert_eq!(
        request.repository,
        Repository::new("fixture", "checks").unwrap()
    );
    let devices = foreground();
    let (mut terminal, key, mut ui) = terminal
        .entry(
            &request,
            |field| {
                fixture_entry(
                    root,
                    branch,
                    field,
                    matches!(case, "untrusted" | "disconnected"),
                    devices,
                )
            },
            |ui| ui.editor(),
        )
        .await
        .unwrap();
    let review = terminal.propose(&key, &request).unwrap();
    if case == "declined" {
        let (terminal, result) = terminal
            .while_current(&request, ui.answer(review, true, None))
            .await
            .unwrap();
        assert!(result.is_err());
        ui.recover().await;
        let terminal = terminal
            .decline(request.snapshot, quip_types::secret_use::NonUse::Declined)
            .await
            .unwrap();
        assert!(!terminal.slots.matches(&key));
        return Some(terminal);
    }
    if case == "paused" {
        {
            let (pressed, signal) = tokio::sync::oneshot::channel();
            let waiting = terminal.while_current(&request, ui.answer(review, false, Some(pressed)));
            tokio::pin!(waiting);
            tokio::select! {
                _ = &mut waiting => panic!("early confirmation"),
                ready = timeout(Duration::from_secs(4), signal) => ready.unwrap().unwrap(),
            }
            let pause = CommandRequest::new(Command::RequestRunPause {
                lease: request.from.lease,
            });
            let receipt = client
                .request(ClientAction::CancelTurn(Box::new(pause)))
                .await
                .unwrap();
            assert!(matches!(receipt, ServerResult::Command(_)));
            assert!(
                timeout(Duration::from_secs(5), waiting)
                    .await
                    .unwrap()
                    .is_err()
            );
        }
        ui.recover().await;
        assert!(key.owner.upgrade().is_none());
        return None;
    }
    let (terminal, decision) = terminal
        .while_current(&request, ui.answer(review, false, None))
        .await
        .unwrap();
    let decision = decision.unwrap();
    Box::pin(execute(terminal, decision, &key, case)).await
}

async fn execute(
    terminal: Terminal,
    decision: review::Consent,
    key: &SlotKey,
    case: &str,
) -> Option<Terminal> {
    let (stream, peer) = tokio::io::duplex(32 * 1024);
    let destination = github::Destination::Fixture {
        stream,
        trust: case != "untrusted",
        wrong_name: false,
    };
    let checked = terminal.checked.clone();
    let execute = terminal.execute(decision, destination);
    if case == "untrusted" {
        let (client, server) = tokio::join!(execute, async { acceptor().accept(peer).await });
        assert!(server.is_err());
        let (terminal, outcome) = client.unwrap();
        assert_eq!(outcome, Outcome::Unavailable);
        assert!(!terminal.slots.matches(key));
        return Some(terminal);
    }
    tokio::pin!(execute);
    let mut service = tokio::select! {
        _ = &mut execute => panic!("client finished before receiving a response"),
        server = request_received(peer) => server,
    };
    if case == "disconnected" {
        // Drop the owning future after the service has seen the whole
        // request but before any response or Finish could be recorded.
        return None;
    }
    let response = async {
        // Require a confirmed in-flight health check before replying.
        checked.cancelled().await;
        respond_ok(&mut service).await;
    };
    let (result, ()) = tokio::join!(execute, response);
    let (terminal, outcome) = result.unwrap();
    assert_eq!(outcome, Outcome::Passed);
    assert!(!terminal.slots.matches(key));
    Some(terminal)
}

async fn respond_ok(service: &mut tokio_rustls::server::TlsStream<tokio::io::DuplexStream>) {
    let body = r#"{"workflow_runs":[{"status":"completed","conclusion":"success","title":"synthetic-value"}]}"#;
    let response = format!(
        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nX-Reflected: synthetic-value\r\nContent-Length: {}\r\n\r\n{body}",
        body.len()
    );
    service.write_all(response.as_bytes()).await.unwrap();
    service.shutdown().await.unwrap();
}

async fn request_received(
    stream: tokio::io::DuplexStream,
) -> tokio_rustls::server::TlsStream<tokio::io::DuplexStream> {
    let mut peer = acceptor().accept(stream).await.unwrap();
    assert_eq!(peer.get_ref().1.server_name(), Some("api.github.com"));
    let mut buffer = [0; 1024];
    let mut used = 0;
    while !buffer[..used].ends_with(b"\r\n\r\n") {
        let n = peer.read(&mut buffer[used..]).await.unwrap();
        assert!(n > 0);
        used += n;
    }
    let header = std::str::from_utf8(&buffer[..used]).unwrap();
    assert!(header.starts_with(
        "GET /repos/fixture/checks/actions/runs?per_page=1 HTTP/1.1\r\nHost: api.github.com\r\n"
    ));
    assert!(header.ends_with("Authorization: Bearer synthetic-value\r\n\r\n"));
    assert_eq!(header.matches("Authorization:").count(), 1);
    assert_eq!(header.matches("synthetic-value").count(), 1);
    peer
}

mod peer;

/// Called only in the isolated one-test child created by the daemon.
fn foreground() -> (std::os::fd::OwnedFd, std::os::fd::OwnedFd) {
    use rustix::{
        fs::{Mode, OFlags, open},
        process::{getpgrp, setsid},
        pty::ptsname,
        termios::{Winsize, tcgetpgrp, tcsetwinsize},
    };
    setsid().unwrap();
    let (writer, embedded) = pair().unwrap();
    // A session leader receives SIGHUP if the last master closes while
    // the harness is still running. Keep one CLOEXEC master until exit.
    let _hold = std::mem::ManuallyDrop::new(writer.try_clone().unwrap());
    let path = ptsname(&writer, Vec::new()).unwrap();
    let tty = open(
        path.as_c_str(),
        OFlags::RDWR | OFlags::CLOEXEC,
        Mode::empty(),
    )
    .unwrap();
    assert_eq!(tcgetpgrp(&tty).unwrap(), getpgrp());
    drop(embedded);
    tcsetwinsize(
        &tty,
        Winsize {
            ws_col: 100,
            ws_row: 20,
            ws_xpixel: 0,
            ws_ypixel: 0,
        },
    )
    .unwrap();
    (writer, tty)
}
