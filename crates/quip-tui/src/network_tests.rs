use super::*;
use std::os::unix::fs::PermissionsExt;
use tokio::{
    io::{AsyncBufReadExt, AsyncWriteExt, BufReader},
    net::UnixListener,
};

fn session() -> (Session, Branch) {
    let id = SessionId::new();
    let branch_id = BranchId::new();
    (
        Session {
            id,
            root_id: id,
            parent_id: None,
            copied_from: None,
            cwd: "/project".into(),
            name: "chat".into(),
            environment: None,
            active_branch: branch_id,
            metadata_revision: 1,
            created_at: 1,
            updated_at: 1,
            archived: false,
        },
        Branch {
            id: branch_id,
            session_id: id,
            head: None,
            context_revision: 2,
        },
    )
}

fn worker(paths: RuntimePaths) -> Worker {
    let (updates, _) = mpsc::channel(8);
    Worker {
        paths,
        client: None,
        updates,
        attached: None,
        branch: None,
        run: None,
        preview: None,
        pending: None,
        pending_attach: None,
        deferred_prompt: None,
        deferred_tree: None,
        viewing_older: false,
    }
}

fn fixture() -> (tempfile::TempDir, RuntimePaths, UnixListener) {
    let directory = tempfile::Builder::new()
        .prefix("quip-ui-")
        .tempdir_in("/tmp")
        .unwrap();
    std::fs::set_permissions(directory.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
    let paths = RuntimePaths::new(directory.path(), directory.path().join("config")).unwrap();
    let listener = UnixListener::bind(paths.socket()).unwrap();
    (directory, paths, listener)
}

#[tokio::test]
async fn disconnected_mutation_reuses_the_exact_durable_command() {
    tokio::time::timeout(Duration::from_secs(5), async {
        let (_directory, paths, listener) = fixture();
        let (session, branch) = session();
        let pending = prompt_pending(session.clone(), branch.clone(), "preserve λ input".into());
        let ClientAction::StartTurn(request) = &pending.action else {
            panic!()
        };
        let expected = request.clone();
        let Command::BeginTurn { id: run_id, .. } = request.command else {
            panic!()
        };
        let server = tokio::spawn(async move {
            for attempt in 0..2 {
                let (stream, _) = listener.accept().await.unwrap();
                let mut stream = BufReader::new(stream);
                let mut line = String::new();
                stream.read_line(&mut line).await.unwrap();
                let request: ClientRequest = serde_json::from_str(&line).unwrap();
                let ClientAction::StartTurn(command) = request.action else {
                    panic!()
                };
                assert_eq!(command, expected);
                if attempt == 0 {
                    continue;
                }
                let response = ServerResponse {
                    version: PROTOCOL_VERSION,
                    request_id: request.request_id,
                    result: Ok(ServerResult::Command(Box::new(CommandOutcome {
                        command_id: command.id,
                        first_event: 1,
                        last_event: 2,
                        result: CommandResult::Run(Run {
                            id: run_id,
                            session_id: session.id,
                            branch_id: branch.id,
                            epoch: 1,
                            state: RunState::Running,
                            reason: None,
                            pause_requested: false,
                            pause_reason: None,
                        }),
                    }))),
                };
                let mut bytes = serde_json::to_vec(&response).unwrap();
                bytes.push(b'\n');
                stream.get_mut().write_all(&bytes).await.unwrap();
            }
        });
        let mut worker = worker(paths);
        worker.viewing_older = true;
        worker.pending = Some(pending);
        worker.finish_pending().await.unwrap();
        assert!(worker.pending.is_some());
        assert!(worker.run.is_none());
        worker.finish_pending().await.unwrap();
        assert!(worker.pending.is_none());
        assert_eq!(worker.run.as_ref().unwrap().id, run_id);
        assert!(!worker.viewing_older);
        server.await.unwrap();
    })
    .await
    .expect("receipt retry must finish");
}

async fn read_request(stream: &mut BufReader<tokio::net::UnixStream>) -> ClientRequest {
    let mut line = String::new();
    assert!(stream.read_line(&mut line).await.unwrap() > 0);
    serde_json::from_str(&line).unwrap()
}
async fn reply(
    stream: &mut BufReader<tokio::net::UnixStream>,
    request: &ClientRequest,
    result: ServerResult,
) {
    let response = ServerResponse {
        version: PROTOCOL_VERSION,
        request_id: request.request_id,
        result: Ok(result),
    };
    let mut bytes = serde_json::to_vec(&response).unwrap();
    bytes.push(b'\n');
    stream.get_mut().write_all(&bytes).await.unwrap();
}

#[tokio::test]
async fn initial_prompt_survives_lost_attachment_after_session_creation() {
    tokio::time::timeout(Duration::from_secs(5), async {
        let (_directory, paths, listener) = fixture(); let (session, branch) = session(); let expected_id = session.id;
        let command = CommandRequest::new(Command::CreateSession { id: session.id, branch_id: branch.id, parent_id: None, cwd: session.cwd.clone(), name: session.name.clone(), environment: None });
        let server = tokio::spawn(async move {
            let (stream,_) = listener.accept().await.unwrap(); let mut stream = BufReader::new(stream);
            let request = read_request(&mut stream).await; let ClientAction::Execute(ref created) = request.action else { panic!() };
            reply(&mut stream, &request, ServerResult::Command(Box::new(CommandOutcome { command_id: created.id, first_event: 1, last_event: 1, result: CommandResult::Session(session.clone()) }))).await;
            let request = read_request(&mut stream).await; assert!(matches!(request.action, ClientAction::GetSession { session_id } if session_id == session.id)); drop(stream);
            let (stream,_) = listener.accept().await.unwrap(); let mut stream = BufReader::new(stream);
            for expected in 0..4 {
                let request = read_request(&mut stream).await;
                let result = match (&request.action,expected) {
                    (ClientAction::GetSession {..},0) => ServerResult::Session(session.clone()),
                    (ClientAction::GetBranch {..},1) => ServerResult::Branch(branch.clone()),
                    (ClientAction::ReadBranch {..},2) => ServerResult::Nodes(Vec::new()),
                    (ClientAction::GetActiveRun {..},3) => ServerResult::ActiveRun(None),
                    _ => panic!("unexpected attach request {request:?}"),
                }; reply(&mut stream,&request,result).await;
            }
        });
        let mut worker = worker(paths); worker.pending = Some(Pending { action: ClientAction::Execute(Box::new(command)), after: After::Create { prompt: Some("initial λ task\n".into()) } });
        assert!(worker.finish_pending().await.is_err()); assert_eq!(worker.pending_attach,Some(expected_id)); assert_eq!(worker.deferred_prompt,Some((expected_id,"initial λ task\n".into())));
        worker.refresh().await.unwrap(); assert!(worker.deferred_prompt.is_none());
        let ClientAction::StartTurn(request) = &worker.pending.as_ref().unwrap().action else { panic!() }; let Command::BeginTurn { session_id,message,.. } = &request.command else { panic!() };
        assert_eq!(*session_id,expected_id); assert_eq!(message,&Message::text(Role::User,"initial λ task\n")); server.await.unwrap();
    }).await.expect("attachment retry must finish");
}

#[tokio::test]
async fn external_branch_selection_discards_previous_branch_run() {
    tokio::time::timeout(Duration::from_secs(5), async {
        let (_directory, paths, listener) = fixture();
        let (old_session, old_branch) = session();
        let old_run = Run {
            id: RunId::new(),
            session_id: old_session.id,
            branch_id: old_branch.id,
            epoch: 1,
            state: RunState::Running,
            reason: None,
            pause_requested: false,
            pause_reason: None,
        };
        let mut new_session = old_session.clone();
        new_session.active_branch = BranchId::new();
        new_session.metadata_revision += 1;
        let new_branch = Branch {
            id: new_session.active_branch,
            session_id: new_session.id,
            head: None,
            context_revision: 0,
        };
        let new_run = Run {
            id: "00000000-0000-0000-0000-000000000001".parse().unwrap(),
            session_id: new_session.id,
            branch_id: new_branch.id,
            epoch: 2,
            state: RunState::Paused,
            reason: None,
            pause_requested: true,
            pause_reason: None,
        };
        let expected = new_run.clone();

        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut stream = BufReader::new(stream);
            for step in 0..4 {
                let request = read_request(&mut stream).await;
                let result = match (&request.action, step) {
                    (ClientAction::GetSession { .. }, 0) => {
                        ServerResult::Session(new_session.clone())
                    }
                    (ClientAction::GetBranch { branch_id }, 1) if *branch_id == new_branch.id => {
                        ServerResult::Branch(new_branch.clone())
                    }
                    (ClientAction::ReadBranch { branch_id, .. }, 2)
                        if *branch_id == new_branch.id =>
                    {
                        ServerResult::Nodes(Vec::new())
                    }
                    (ClientAction::GetActiveRun { session_id }, 3)
                        if *session_id == new_run.session_id =>
                    {
                        ServerResult::ActiveRun(Some(new_run.clone()))
                    }
                    _ => panic!("unexpected branch refresh {request:?}"),
                };
                reply(&mut stream, &request, result).await;
            }
        });
        let mut worker = worker(paths);
        worker.attached = Some(old_session);
        worker.branch = Some(old_branch);
        worker.run = Some(old_run);
        worker.viewing_older = true;
        worker.refresh().await.unwrap();
        assert_eq!(worker.run, Some(expected));
        assert!(!worker.viewing_older);
        server.await.unwrap();
    })
    .await
    .expect("branch refresh must finish");
}

#[tokio::test]
async fn large_prompt_upload_preserves_all_bytes_and_references_the_blob() {
    tokio::time::timeout(Duration::from_secs(5), async {
        let (_directory, paths, listener) = fixture();
        let (session, branch) = session();
        let text = format!("{}\nlast line", "λ🙂".repeat(100_000));
        let expected = text.clone();
        let length = text.len() as u64;
        let source = BlobRef {
            sha256: "a".repeat(64),
            byte_length: length,
            media_type: "text/plain".into(),
        };
        let returned = source.clone();
        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut stream = BufReader::new(stream);
            let mut line = String::new();
            stream.read_line(&mut line).await.unwrap();
            let request: ClientRequest = serde_json::from_str(&line).unwrap();
            let ClientAction::StoreTextBlob { base64 } = request.action else {
                panic!()
            };
            assert_eq!(
                base64::engine::general_purpose::STANDARD
                    .decode(base64)
                    .unwrap(),
                expected.as_bytes()
            );
            let response = ServerResponse {
                version: PROTOCOL_VERSION,
                request_id: request.request_id,
                result: Ok(ServerResult::StoredBlob(returned)),
            };
            let mut bytes = serde_json::to_vec(&response).unwrap();
            bytes.push(b'\n');
            stream.get_mut().write_all(&bytes).await.unwrap();
        });
        let mut worker = worker(paths);
        worker.pending = Some(prompt_pending(session, branch, text.clone()));
        worker.finish_pending().await.unwrap();
        let pending = worker.pending.as_ref().unwrap();
        let ClientAction::StartTurn(request) = &pending.action else {
            panic!()
        };
        let Command::BeginTurn {
            message,
            expected_revision,
            ..
        } = &request.command
        else {
            panic!()
        };
        assert_eq!(*expected_revision, 2);
        let [
            ContentBlock::TextBlob {
                source: actual,
                preview,
                kind,
            },
        ] = message.content.as_slice()
        else {
            panic!()
        };
        assert_eq!(actual, &source);
        assert_eq!(*kind, TextBlobKind::Text);
        assert!(preview.len() <= 16 * 1024);
        assert!(text.starts_with(preview));
        assert!(matches!(&pending.after, After::Submit { draft } if draft == &text));
        server.await.unwrap();
    })
    .await
    .expect("blob upload must finish");
}
