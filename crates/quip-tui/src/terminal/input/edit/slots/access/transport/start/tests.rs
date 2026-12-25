//! Exercise the ordinary command frame on the dedicated review stream.
//! Only synthetic input and local socket pairs participate.
use super::*;
use quip_types::{
    ClientRequest, CommandOutcome, CommandRequest, GoalId, Message, NodeId, PROTOCOL_VERSION,
    QueuedDraftId, Run, RunId, ServerResponse, ToolInvocationId,
};
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
    net::{UnixListener, UnixStream},
};

struct Peer(BufReader<UnixStream>);

impl Peer {
    async fn pair(run: &Run) -> (Terminal, Self) {
        let dir = tempfile::tempdir().unwrap();
        let paths = RuntimePaths::new(dir.path(), dir.path()).unwrap();
        let listener = UnixListener::bind(paths.socket()).unwrap();
        let socket = Client::connect(&paths).await.unwrap();
        let (stream, _) = listener.accept().await.unwrap();
        let (owner, slots) = Connection::attach(run.session_id, true, CommandId::new());
        let mut terminal = Terminal::fixture(socket, owner, slots);
        terminal.turn = Turn::Ready(run.branch_id);
        (terminal, Self(BufReader::new(stream)))
    }

    async fn read(&mut self) -> ClientRequest {
        let mut line = String::new();
        assert!(self.0.read_line(&mut line).await.unwrap() > 0);
        let frame: ClientRequest = serde_json::from_str(&line).unwrap();
        assert_eq!(frame.version, PROTOCOL_VERSION);
        frame
    }

    async fn send(&mut self, request_id: CommandId, result: ServerResult) {
        let mut bytes = serde_json::to_vec(&ServerResponse {
            request_id,
            version: PROTOCOL_VERSION,
            result: Ok(result),
        })
        .unwrap();
        bytes.push(b'\n');
        self.0.get_mut().write_all(&bytes).await.unwrap();
    }

    async fn eof(&mut self) {
        assert_eq!(self.0.read(&mut [0; 1]).await.unwrap(), 0);
    }
}

fn fresh() -> (Run, Box<CommandRequest>) {
    let run = Run {
        id: RunId::new(),
        session_id: SessionId::new(),
        branch_id: BranchId::new(),
        epoch: 1,
        state: RunState::Running,
        reason: None,
        pause_requested: false,
        pause_reason: None,
        final_response: None,
        attempt_started_at: Some(1),
        model_retry: None,
    };
    let request = CommandRequest::new(Command::BeginTurn {
        id: run.id,
        session_id: run.session_id,
        branch_id: run.branch_id,
        expected_revision: 0,
        user_node_id: NodeId::new(),
        message: Message::text(Role::User, "Check the workflow."),
        from_queue: None,
        supersede: None,
    });
    (run, Box::new(request))
}

fn receipt(command_id: CommandId, run: Run) -> ServerResult {
    ServerResult::Command(Box::new(CommandOutcome {
        command_id,
        first_event: 1,
        last_event: 1,
        result: CommandResult::Run(run),
    }))
}

#[tokio::test]
async fn rejected_starts_close_without_writing_a_frame() {
    for case in [
        "session",
        "branch",
        "role",
        "queue",
        "resume",
        "command",
        "abandoned",
    ] {
        let (run, mut request) = fresh();
        let (mut terminal, mut peer) = Peer::pair(&run).await;
        assert!(terminal.arm_start(BranchId::new()).is_none());
        let sender = terminal.arm_start(run.branch_id).unwrap();
        assert!(terminal.arm_start(run.branch_id).is_none());
        let (reply, response) = oneshot::channel();
        let Command::BeginTurn {
            session_id,
            branch_id,
            message,
            from_queue,
            supersede,
            ..
        } = &mut request.command
        else {
            unreachable!()
        };
        match case {
            "session" => *session_id = SessionId::new(),
            "branch" => *branch_id = BranchId::new(),
            "role" => message.role = Role::Assistant,
            "queue" => {
                *from_queue = Some(QueuedDraftId {
                    goal_id: GoalId::new(),
                    input_id: NodeId::new(),
                })
            }
            "resume" => *supersede = Some(run.lease()),
            "command" => {
                request.command = Command::ArchiveSession {
                    session_id: run.session_id,
                    expected_revision: 0,
                }
            }
            "abandoned" => drop(response),
            _ => unreachable!(),
        }
        assert!(sender.send(TurnStart { request, reply }).is_ok());
        assert!(
            timeout(CLAIM_TIME, terminal.idle(std::future::pending()))
                .await
                .unwrap()
                .is_err()
        );
        timeout(CLAIM_TIME, peer.eof()).await.unwrap();
    }
}

#[tokio::test]
async fn wait_for_poll_then_bind_only_the_fresh_receipt() {
    let (run, request) = fresh();
    let (mut terminal, mut peer) = Peer::pair(&run).await;
    let sender = terminal.arm_start(run.branch_id).unwrap();
    terminal.next_poll = now();
    let (reply, response) = oneshot::channel();
    let actor = Actor {
        session: run.session_id,
        root: run.session_id,
        branch: run.branch_id,
        lease: run.lease(),
        parent: None,
        assignment: 0,
    };
    let entry = |from| {
        Some(Box::new(TimedReview {
            review: Request {
                purpose: Purpose::Entry,
                from,
                recipient: from,
                invocation: ToolInvocationId::new(),
                snapshot: CommandId::new(),
                repository: Repository::new("fixture", "checks").unwrap(),
            },
            remaining_ms: MAX_REVIEW_MS,
        }))
    };
    assert!(terminal.observe(now(), entry(actor)).is_err());
    let drive = terminal.idle(async {
        assert!(matches!(response.await, Ok(Ok(ServerResult::Command(_)))));
    });
    let server = async {
        let first = peer.read().await;
        assert!(
            matches!(first.action, ClientAction::SecretReview(action) if matches!(*action, Exchange::Poll { .. }))
        );
        let command = request.id;
        assert!(sender.send(TurnStart { request, reply }).is_ok());
        tokio::task::yield_now().await;
        assert!(peer.0.buffer().is_empty());
        assert_eq!(
            peer.0.get_ref().try_read(&mut [0; 1]).unwrap_err().kind(),
            std::io::ErrorKind::WouldBlock
        );
        peer.send(
            first.request_id,
            ServerResult::SecretReview(Box::new(Reply::Pending {
                retained: vec![],
                review: None,
            })),
        )
        .await;
        let next = peer.read().await;
        assert!(matches!(next.action, ClientAction::StartTurn(start) if start.id == command));
        peer.send(next.request_id, receipt(command, run)).await;
    };
    let (result, ()) = timeout(CLAIM_TIME, async { tokio::join!(drive, server) })
        .await
        .unwrap();
    let (mut terminal, review) = result.unwrap();
    assert!(review.is_none());
    assert!(terminal.arm_start(actor.branch).is_none());
    let mut stale = actor;
    stale.lease.epoch += 1;
    assert!(terminal.observe(now(), entry(stale)).is_err());
    stale = actor;
    stale.lease.run_id = RunId::new();
    assert!(terminal.observe(now(), entry(stale)).is_err());
    assert!(terminal.observe(now(), entry(actor)).unwrap().is_some());
}

#[tokio::test]
async fn missing_or_mismatched_receipt_never_retries_or_accepts_a_review() {
    for case in [
        "closed", "command", "epoch", "run", "state", "session", "branch", "pause",
    ] {
        let (mut run, request) = fresh();
        let (mut terminal, mut peer) = Peer::pair(&run).await;
        let sender = terminal.arm_start(run.branch_id).unwrap();
        let (reply, response) = oneshot::channel();
        let mut command = request.id;
        assert!(sender.send(TurnStart { request, reply }).is_ok());
        let server = async {
            let frame = peer.read().await;
            assert!(matches!(frame.action, ClientAction::StartTurn(start) if start.id == command));
            match case {
                "closed" => {
                    peer.0.get_mut().shutdown().await.unwrap();
                    return;
                }
                "session" => run.session_id = SessionId::new(),
                "branch" => run.branch_id = BranchId::new(),
                "pause" => run.pause_requested = true,
                "command" => command = CommandId::new(),
                "epoch" => run.epoch += 1,
                "run" => run.id = RunId::new(),
                "state" => run.state = RunState::Completed,
                _ => unreachable!(),
            }
            peer.send(frame.request_id, receipt(command, run)).await;
        };
        let (result, ()) = timeout(CLAIM_TIME, async {
            tokio::join!(terminal.idle(std::future::pending()), server)
        })
        .await
        .unwrap();
        assert!(result.is_err());
        assert!(response.await.is_err());
        timeout(CLAIM_TIME, peer.eof()).await.unwrap();
    }
}

#[tokio::test]
async fn review_binding_requires_a_verified_attachment_before_publication() {
    use crate::terminal::input::{
        Buffer, Syntax,
        edit::{Edit, Part},
    };
    for syntax in [Syntax::Command, Syntax::Inline, Syntax::Fence] {
        let (run, _) = fresh();
        let (mut terminal, mut peer) = Peer::pair(&run).await;
        let actor = Actor {
            session: run.session_id,
            root: run.session_id,
            branch: run.branch_id,
            lease: run.lease(),
            parent: None,
            assignment: 0,
        };
        // Even a matching process on a local socket lacks the original
        // attachment checks that only Terminal::attach performs.
        terminal.turn = Turn::Started(actor);
        let mut value = Buffer::new();
        assert!(value.push(b"synthetic-value"));
        let mut draft = Slots::new();
        let inserted = draft
            .insert(
                Edit {
                    remove_before: 0,
                    parts: vec![Part::Value(syntax, value)],
                },
                &[],
                now() + REVIEW_TIME,
                |_| Ok(()),
            )
            .unwrap();
        let submission = Submission::single(terminal, draft, inserted.keys).unwrap();
        let selection = Selection {
            owner: actor,
            recipient: actor,
        };
        assert!(
            timeout(CLAIM_TIME, submission.publish(selection))
                .await
                .unwrap()
                .is_err()
        );
        timeout(CLAIM_TIME, peer.eof()).await.unwrap();
    }
}
