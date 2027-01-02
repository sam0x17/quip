use super::*;

async fn ask_summaries(
    client: &mut Client,
    session_id: SessionId,
    call_ids: &[&str],
) -> Result<ServerResult, RuntimeError> {
    bounded(client.request(ClientAction::GetToolSummaries {
        session_id,
        call_ids: call_ids.iter().map(|id| (*id).to_owned()).collect(),
    }))
    .await
}

fn answered(result: Result<ServerResult, RuntimeError>) -> (Vec<ToolSummary>, Vec<String>) {
    match result {
        Ok(ServerResult::ToolSummaries { summaries, more }) => (summaries, more),
        other => panic!("expected tool summaries, got {other:?}"),
    }
}

fn stop() -> String {
    delta(json!({"content":"Done."}), json!("stop")) + "data: [DONE]\n\n"
}

#[tokio::test]
async fn a_turns_file_tools_are_summarised_without_their_arguments_or_output() {
    let (listener, endpoint) = listener().await;
    let provider = ProviderTask(Some(tokio::spawn(async move {
        let mut requests = Vec::new();
        for body in [
            tool(
                "write-1",
                "write",
                json!({"path":"notes.txt","content":"alpha secret\nbeta\n"}),
            ),
            silent_tool(
                "edit-1",
                "edit",
                json!({"path":"notes.txt","edits":[{"oldText":"beta","newText":"gamma\ndelta"}]}),
            ),
            silent_tool("read-1", "read", json!({"path":"notes.txt"})),
            silent_tool("read-2", "read", json!({"path":"absent.txt"})),
            stop(),
        ] {
            let (mut stream, request) = request(&listener).await;
            requests.push(request);
            reply(&mut stream, &body).await;
        }
        requests
    })));
    let fixture = Fixture::new();
    let (daemon, mut client) = fixture.start(&endpoint).await;
    let session = fixture.session(&mut client).await;
    let run = receipt_run(&command(
        ask(
            &mut client,
            ClientAction::StartTurn(Box::new(prompt(&session, 0))),
        )
        .await,
    ));
    assert_eq!(
        finished_run(&mut client, run.id).await.state,
        RunState::Completed
    );
    provider.finish().await;
    // The daemon names each call itself, in the order the model made them.
    let tools = invocations(&mut client, run.id).await;
    let [write, edit, read, failed] = [0, 1, 2, 3].map(|index| tools[index].call_id.as_str());

    let (summaries, more) = answered(
        ask_summaries(
            &mut client,
            session.id,
            &[read, "unknown", write, edit, failed],
        )
        .await,
    );
    assert!(more.is_empty());
    let settled = |call_id: &str, name: &str| ToolSummary {
        call_id: call_id.into(),
        tool_id: tools
            .iter()
            .find(|tool| tool.call_id == call_id)
            .unwrap()
            .id,
        run_id: Some(run.id),
        name: name.into(),
        state: ToolState::Settled,
        is_error: Some(false),
        uncertain: false,
        exit_code: None,
        wall_ms: None,
        lines: None,
        diff: None,
        created: None,
        has_patch: false,
        job: None,
    };
    assert_eq!(
        summaries,
        [
            ToolSummary {
                lines: Some(3),
                ..settled(read, "read")
            },
            ToolSummary {
                lines: Some(2),
                created: Some(true),
                has_patch: true,
                diff: Some(DiffStat {
                    added: 2,
                    removed: 0,
                    hunks: 1,
                }),
                ..settled(write, "write")
            },
            ToolSummary {
                diff: Some(DiffStat {
                    added: 2,
                    removed: 1,
                    hunks: 1,
                }),
                has_patch: true,
                ..settled(edit, "edit")
            },
            ToolSummary {
                is_error: Some(true),
                ..settled(failed, "read")
            },
        ]
    );
    let text = serde_json::to_string(&summaries).unwrap();
    assert!(!text.contains("secret") && !text.contains("notes.txt"));

    // A chat's summaries are found only under that chat.
    let other = fixture.session(&mut client).await;
    assert_eq!(
        answered(ask_summaries(&mut client, other.id, &[write]).await),
        (Vec::new(), Vec::new())
    );
    daemon.stop().await;
}

#[tokio::test]
async fn summary_requests_are_bounded_per_request_and_per_connection() {
    let fixture = Fixture::new();
    let (daemon, mut client) = fixture.start_config(None).await;
    let session = fixture.session(&mut client).await;
    let too_many = (0..=MAX_TOOL_SUMMARY_IDS)
        .map(|index| index.to_string())
        .collect::<Vec<_>>();
    let result = bounded(client.request(ClientAction::GetToolSummaries {
        session_id: session.id,
        call_ids: too_many,
    }))
    .await;
    assert!(
        matches!(
            &result,
            Err(RuntimeError::Remote(ProtocolError {
                code: ErrorCode::InvalidRequest,
                ..
            }))
        ),
        "{result:?}"
    );

    // The refused request above takes one of the four this connection may
    // make at once.
    for _ in 0..3 {
        answered(ask_summaries(&mut client, session.id, &["call"]).await);
    }
    busy(
        ask_summaries(&mut client, session.id, &["call"]).await,
        "4 requests a second",
    );
    // Other requests on the connection, and other connections, are not held back.
    assert!(matches!(
        ask(
            &mut client,
            ClientAction::GetSession {
                session_id: session.id
            }
        )
        .await,
        ServerResult::Session(_)
    ));
    let mut other = Client::connect(&fixture.paths).await.unwrap();
    answered(ask_summaries(&mut other, session.id, &["call"]).await);
    sleep(Duration::from_millis(1100)).await;
    answered(ask_summaries(&mut client, session.id, &["call"]).await);

    // A terminal asks at most once per 250 ms refresh, some time after the
    // tick. History refreshes on consecutive ticks are all answered, even
    // when a later one asks sooner after its tick than the first did.
    let mut terminal = Client::connect(&fixture.paths).await.unwrap();
    let mut tick = tokio::time::interval(Duration::from_millis(250));
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    for refresh in 0..6 {
        tick.tick().await;
        if refresh == 0 {
            sleep(Duration::from_millis(20)).await;
        }
        answered(ask_summaries(&mut terminal, session.id, &["call"]).await);
    }
    daemon.stop().await;
}

#[tokio::test]
async fn an_ephemeral_chats_summaries_are_read_through_its_bound_connection() {
    let (listener, endpoint) = listener().await;
    let (seen, settled) = oneshot::channel();
    let (release, finish) = oneshot::channel::<()>();
    let provider = ProviderTask(Some(tokio::spawn(async move {
        let (mut stream, first) = request(&listener).await;
        reply(
            &mut stream,
            &tool(
                "write-ephemeral",
                "write",
                json!({"path":"scratch.txt","content":"one\n"}),
            ),
        )
        .await;
        let (mut stream, second) = request(&listener).await;
        seen.send(()).unwrap();
        bounded(finish).await.unwrap();
        reply(&mut stream, &stop()).await;
        vec![first, second]
    })));
    let fixture = Fixture::new();
    let (daemon, mut owner) = fixture.start(&endpoint).await;
    let receipt = command(ask(&mut owner, fixture.ephemeral_create()).await);
    let CommandResult::Session(session) = receipt.result else {
        panic!("expected session")
    };
    let run = receipt_run(&command(
        ask(
            &mut owner,
            ClientAction::StartTurn(Box::new(prompt(&session, 0))),
        )
        .await,
    ));
    // The write has settled once the model is asked to continue.
    bounded(settled).await.unwrap();

    let tools = invocations(&mut owner, run.id).await;
    let write = tools[0].call_id.as_str();
    let (seen_summaries, _) = answered(ask_summaries(&mut owner, session.id, &[write]).await);
    assert_eq!(seen_summaries.len(), 1);
    assert_eq!(seen_summaries[0].name, "write");
    assert_eq!(seen_summaries[0].created, Some(true));
    assert_eq!(seen_summaries[0].lines, Some(1));

    let mut stranger = Client::connect(&fixture.paths).await.unwrap();
    assert_eq!(
        answered(ask_summaries(&mut stranger, session.id, &[write]).await),
        (Vec::new(), Vec::new())
    );

    release.send(()).unwrap();
    assert_eq!(
        finished_run(&mut owner, run.id).await.state,
        RunState::Completed
    );
    provider.finish().await;
    daemon.stop().await;
}
