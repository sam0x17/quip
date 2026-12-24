use super::*;
use GentSecretDecision::*;

fn review() -> GentSecretReview {
    GentSecretReview {
        id: CommandId::new(),
        request_id: CommandId::new().to_string(),
        purpose: "Fixture".into(),
        chat_id: SessionId::new().to_string(),
        node_id: SessionId::new().to_string(),
        node_name: "fixture-host".into(),
        registration_generation: 3,
        expires_at: quip_runtime::now_ms() / 1000 + 300,
        recipient: None,
        authorize: false,
    }
}

fn offered(review: GentSecretReview) -> Box<MailboxSummary> {
    Box::new(MailboxSummary {
        gent_secret: Some(Box::new(review)),
        ..Default::default()
    })
}

#[tokio::test]
async fn gent_open_and_status_use_the_offering_socket_and_drop_on_revocation() {
    for revoke in [false, true] {
        tokio::time::timeout(Duration::from_secs(10), async {
            let (_dir, paths, listener) = fixture();
            let (chat, _) = session();
            let id = chat.id;
            let offer = review();
            let review_id = offer.id;
            let server = tokio::spawn(async move {
                let mut stream = BufReader::new(listener.accept().await.unwrap().0);
                let poll = read_request(&mut stream).await;
                assert!(matches!(poll.action, ClientAction::GetMailboxSummary { session_id, gent_secrets: true } if session_id == id));
                reply(&mut stream, &poll, ServerResult::MailboxSummary(offered(offer.clone()))).await;
                let open = read_request(&mut stream).await;
                assert!(matches!(open.action, ClientAction::GentSecretDecision { session_id, review, decision: Open } if session_id == id && review == review_id));
                let launch = GentSecretLaunch {
                    binary: std::fs::metadata(std::env::current_exe().unwrap()).unwrap().into(),
                    executable: "/fixtures/gent".into(),
                    home: "/fixtures/node".into(),
                    request_id: offer.request_id.clone(),
                    chat_id: offer.chat_id.clone(),
                    node_id: offer.node_id.clone(),
                    registration_generation: offer.registration_generation,
                    expires_at: offer.expires_at,
                };
                reply(&mut stream, &open, ServerResult::GentSecretReviewed {launch:Some(Box::new(launch))}).await;
                loop {
                    let status = read_request(&mut stream).await;
                    if let ClientAction::GetMailboxSummary {..} = status.action {
                        let summary = if revoke { Box::default() } else { offered(offer.clone()) };
                        reply(&mut stream, &status, ServerResult::MailboxSummary(summary)).await;
                        if revoke { break; }
                    } else {
                        assert!(!revoke);
                        assert!(matches!(status.action, ClientAction::GentSecretDecision { session_id, review, decision: Done } if session_id == id && review == review_id));
                        reply(&mut stream, &status, ServerResult::GentSecretReviewed {launch:None}).await;
                        break;
                    }
                }
            });
            let mut worker = worker(paths);
            worker.attached = Some(chat);
            let (updates, mut rx) = mpsc::channel(8);
            worker.updates = updates;
            worker.refresh_mailbox(id).await;
            assert!(matches!(rx.recv().await, Some(Update::MailboxSummary {..})));
            let ui = async move {
                let Some(Update::GentEntry(mut entry)) = rx.recv().await else { panic!("missing private entry") };
                assert_eq!(entry.session_id, id);
                assert_eq!(entry.review.id, review_id);
                if revoke {
                    entry.finished.closed().await;
                } else {
                    // Refusing or cancelling the helper must still check status.
                    drop(entry);
                }
            };
            let (accepted, ()) = tokio::join!(worker.gent_decision(id, review_id, Open), ui);
            assert_eq!(accepted, !revoke);
            assert!(!worker.gent_decision(id, review_id, Open).await);
            assert!(worker.pending.is_none());
            server.await.unwrap();
        }).await.unwrap();
    }
}

#[tokio::test]
async fn gent_entry_ignores_old_or_foreign_reviews_and_never_reconnects() {
    let (_dir, paths, listener) = fixture();
    let (chat, _) = session();
    let id = chat.id;
    let offer = review();
    let review_id = offer.id;
    let mut worker = worker(paths);
    worker.attached = Some(chat);
    worker.gent_review = Some(review_id);
    worker.mailbox = Some(offered(offer));
    assert!(!worker.gent_decision(id, review_id, Open).await);
    assert!(worker.client.is_none());
    worker.client = Some(Client::connect(&worker.paths).await.unwrap());
    let (mut stream, _) = listener.accept().await.unwrap();
    assert!(
        !worker
            .gent_decision(SessionId::new(), review_id, Open)
            .await
    );
    assert!(!worker.gent_decision(id, CommandId::new(), Open).await);
    assert!(!worker.gent_decision(id, review_id, Allow).await);
    worker.paths.remote = true;
    assert!(!worker.gent_decision(id, review_id, Open).await);
    assert!(
        tokio::time::timeout(Duration::from_millis(50), stream.read_u8())
            .await
            .is_err()
    );
}

#[test]
fn gent_launch_cannot_change_the_reviewed_request_or_binding() {
    let review = review();
    let launch = GentSecretLaunch {
        binary: std::fs::metadata(std::env::current_exe().unwrap())
            .unwrap()
            .into(),
        executable: "/fixtures/gent".into(),
        home: "/fixtures/node".into(),
        request_id: review.request_id.clone(),
        chat_id: review.chat_id.clone(),
        node_id: review.node_id.clone(),
        registration_generation: review.registration_generation,
        expires_at: review.expires_at,
    };
    let mut entry = GentEntry {
        session_id: SessionId::new(),
        review: Box::new(review),
        launch: Box::new(launch.clone()),
        finished: oneshot::channel().0,
    };
    assert!(entry.matches_review());
    for change in 0..5 {
        *entry.launch = launch.clone();
        match change {
            0 => entry.launch.request_id = CommandId::new().to_string(),
            1 => entry.launch.chat_id = SessionId::new().to_string(),
            2 => entry.launch.node_id = SessionId::new().to_string(),
            3 => entry.launch.registration_generation += 1,
            _ => entry.launch.expires_at += 1,
        }
        assert!(!entry.matches_review());
    }
}

#[tokio::test]
async fn saved_chat_opts_in_on_the_submitting_socket_before_an_immediate_prompt() {
    for launch in [false, true] {
        tokio::time::timeout(Duration::from_secs(5), async {
            let (_dir,paths,listener) = fixture();
            let (chat,branch) = session();
            let id = chat.id;
            let mut client = worker(paths);
            client.attached = Some(chat.clone());
            client.branch = Some(branch.clone());
            client.client = Some(connect(&client.paths).await.unwrap());
            let server = async {
                let mut stream = BufReader::new(listener.accept().await.unwrap().0);
                let first = read_request(&mut stream).await;
                assert!(matches!(first.action, ClientAction::GetMailboxSummary {session_id,gent_secrets:true} if session_id==id));
                reply(&mut stream, &first, ServerResult::MailboxSummary(Box::default())).await;
                let turn = read_request(&mut stream).await;
                assert!(matches!(turn.action, ClientAction::StartTurn(_)));
                reply_result(&mut stream, &turn, Err(ProtocolError::new(ErrorCode::InvalidRequest, "fixture declined"))).await;
            };
            let send = async {
                if launch {
                    client.send_launch_prompt(chat, UserPrompt::new("Hello".into(), vec![]), None).await.unwrap();
                    let _ = client.finish_pending().await;
                } else {
                    let _ = client.handle(submit("Hello")(chat,branch)).await;
                }
            };
            tokio::join!(server,send);
        }).await.unwrap();
    }
}
