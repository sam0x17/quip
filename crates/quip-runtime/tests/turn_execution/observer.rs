use super::{agents::say, memory::wire, permissions_live::advertised, settings::turn, *};

const CONTEXT: &str = "mcp__observer__read_parent_context";
const MEMORY: &str = "mcp__observer__read_parent_memory";
const PRIVATE: &str = "raw-file-content-4312";

async fn enable(client: &mut Client, session_id: SessionId) {
    let settings = ObserverSettings {
        enabled: true,
        ..Default::default()
    };
    let action = ClientAction::SetObserverSettings {
        session_id,
        settings,
    };
    assert!(matches!(
        ask(client, action).await,
        ServerResult::ObserverSettings(saved) if saved == settings
    ));
}

fn check_observer(body: &Value) {
    assert_eq!(body["model"], "fixture-qwen");
    assert!(settings::system(body).contains("Quip observer"));
    assert!(!body.to_string().contains(PRIVATE));
    for tool in body["tools"].as_array().into_iter().flatten() {
        assert!(matches!(
            tool["function"]["name"].as_str(),
            Some(CONTEXT | MEMORY)
        ));
    }
}

fn notes(nodes: &[ConversationNode]) -> Vec<&str> {
    nodes
        .iter()
        .filter_map(|node| match &node.payload {
            NodePayload::CustomMessage {
                kind,
                content,
                display: true,
            } if is_observer_kind(kind) => {
                let [ContentBlock::Text { text, .. }] = content.as_slice() else {
                    panic!("expected a text note");
                };
                Some(text.as_str())
            }
            _ => None,
        })
        .collect()
}

async fn expect_completion(client: &mut Client, run: &Run, listener: &TcpListener) {
    tokio::select! {
        done = finished_run(client, run.id) => assert_eq!(done.state, RunState::Completed),
        _ = listener.accept() => panic!("unexpected generation after the observer replied"),
    }
}

#[tokio::test]
async fn a_shell_call_from_the_observer_never_reaches_the_parent_executor() {
    let (listener, endpoint) = listener().await;
    let fixture = Fixture::new();
    let (daemon, mut client) = fixture.start(&endpoint).await;
    let session = fixture.session(&mut client).await;
    enable(&mut client, session.id).await;
    let run = turn(&mut client, &session, "/observer What remains?").await;
    let (mut stream, body) = wire(&listener).await;
    check_observer(&body);
    reply(
        &mut stream,
        &tool("unexpected", "bash", json!({"command":"pwd"})),
    )
    .await;
    expect_completion(&mut client, &run, &listener).await;
    assert!(invocations(&mut client, run.id).await.is_empty());
    let nodes = history(&mut client, session.active_branch).await;
    let replies = notes(&nodes);
    assert_eq!(replies.len(), 1);
    assert!(replies[0].starts_with("Observer: I couldn’t complete this review."));
    assert!(
        !nodes.iter().any(|node| {
            matches!(&node.payload, NodePayload::Message(m) if m.role != Role::User)
        })
    );
    daemon.stop().await;
}

#[tokio::test]
async fn a_memory_write_gets_one_edit_pass_before_the_parent_resumes() {
    const OLD: &str = "- Build using version one";
    const CURRENT: &str = "- Build using version two now replaces version one";
    const NOTE: &str = "Observer for memory: Condensed MEMORY.md after the latest edit.";

    let (listener, endpoint) = listener().await;
    let fixture = Fixture::new();
    let (daemon, mut client) = fixture.start(&endpoint).await;
    let session = fixture.session(&mut client).await;
    enable(&mut client, session.id).await;
    let run = turn(&mut client, &session, "Remember the current build version.").await;
    let (mut stream, first) = wire(&listener).await;
    assert!(advertised(&first, "write"));
    let content = &first["messages"].as_array().unwrap().last().unwrap()["content"];
    let path = content
        .as_str()
        .or_else(|| content.as_array()?.last()?["text"].as_str())
        .unwrap()
        .lines()
        .find_map(|line| line.strip_prefix("Quip chat memory file: "))
        .unwrap();
    let args = json!({"path":path, "content":format!("{OLD}\n{CURRENT}\n")});
    reply(&mut stream, &tool("save", "write", args)).await;

    let (mut stream, review) = wire(&listener).await;
    check_observer(&review);
    let input = review["messages"].as_array().unwrap().last().unwrap()["content"].to_string();
    for text in ["Current memory excerpt", OLD, CURRENT] {
        assert!(input.contains(text));
    }
    let edit = json!({"old":OLD, "new":"", "evidence":CURRENT});
    say(&mut stream, &format!("EDIT {edit}")).await;

    let (mut stream, resumed) = wire(&listener).await;
    assert!(advertised(&resumed, "write"));
    assert!(resumed["messages"].to_string().contains(NOTE));
    assert_eq!(fs::read_to_string(path).unwrap().trim_end(), CURRENT);
    say(&mut stream, "Done.").await;
    let (mut stream, final_review) = wire(&listener).await;
    check_observer(&final_review);
    let final_input = final_review["messages"].to_string();
    for text in ["Current memory excerpt", OLD, CURRENT] {
        assert!(!final_input.contains(text));
    }
    say(&mut stream, "QUIET").await;
    expect_completion(&mut client, &run, &listener).await;

    let saved = fixture
        .paths
        .state
        .join("memory")
        .join(session.id.to_string())
        .join("MEMORY.md");
    assert_eq!(fs::read_to_string(saved).unwrap().trim_end(), CURRENT);
    let calls = invocations(&mut client, run.id).await;
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].name, "write");
    assert!(!calls[0].outcome.as_ref().unwrap().is_error);
    let nodes = history(&mut client, session.active_branch).await;
    assert_eq!(notes(&nodes), [NOTE]);
    daemon.stop().await;
}

#[tokio::test]
async fn interrupted_memory_review_yields_to_steering_and_retries_after_the_next_tool() {
    let (listener, endpoint) = listener().await;
    let fixture = Fixture::new();
    let (daemon, mut client) = fixture.start(&endpoint).await;
    let session = fixture.session(&mut client).await;
    enable(&mut client, session.id).await;
    let run = turn(&mut client, &session, "Remember the build name.").await;
    let (mut stream, first) = wire(&listener).await;
    let content = &first["messages"].as_array().unwrap().last().unwrap()["content"];
    let path = content
        .as_str()
        .or_else(|| content.as_array()?.last()?["text"].as_str())
        .unwrap()
        .lines()
        .find_map(|line| line.strip_prefix("Quip chat memory file: "))
        .unwrap();
    let args = json!({"path":path,"content":"- Build name is Copper.\n"});
    reply(&mut stream, &tool("save", "write", args)).await;
    let (_held, review) = wire(&listener).await;
    check_observer(&review);
    assert!(
        review["messages"]
            .to_string()
            .contains("Current memory excerpt")
    );
    queue_modes::queue(
        &mut client,
        &session,
        &run,
        QueuedInputKind::Steering,
        "Also check the files.",
    )
    .await;
    let (mut stream, parent) = wire(&listener).await;
    assert!(advertised(&parent, "read"));
    assert!(
        parent["messages"]
            .to_string()
            .contains("Also check the files.")
    );
    reply(&mut stream, &tool("list", "ls", json!({}))).await;
    let (mut stream, retry) = wire(&listener).await;
    check_observer(&retry);
    assert!(
        retry["messages"]
            .to_string()
            .contains("Build name is Copper.")
    );
    say(&mut stream, "QUIET").await;
    let (mut stream, parent) = wire(&listener).await;
    assert!(advertised(&parent, "read"));
    say(&mut stream, "Checked.").await;
    let (mut stream, last) = wire(&listener).await;
    check_observer(&last);
    assert!(
        !last["messages"]
            .to_string()
            .contains("Current memory excerpt")
    );
    say(&mut stream, "QUIET").await;
    expect_completion(&mut client, &run, &listener).await;
    assert_eq!(invocations(&mut client, run.id).await.len(), 2);
    daemon.stop().await;
}

#[tokio::test]
async fn direct_question_reads_the_parent_and_saves_only_the_observer_reply() {
    let (listener, endpoint) = listener().await;
    let fixture = Fixture::new();
    let (daemon, mut client) = fixture.start(&endpoint).await;
    let session = fixture.session(&mut client).await;
    let first = turn(&mut client, &session, "Choose a project color.").await;
    let (mut stream, body) = wire(&listener).await;
    assert!(advertised(&body, "read"));
    assert!(!advertised(&body, CONTEXT));
    say(&mut stream, "I chose copper.").await;
    assert_eq!(
        finished_run(&mut client, first.id).await.state,
        RunState::Completed
    );

    enable(&mut client, session.id).await;
    let run = turn(&mut client, &session, "/observer Which color was chosen?").await;
    let (mut stream, body) = wire(&listener).await;
    check_observer(&body);
    assert!(advertised(&body, CONTEXT));
    assert!(
        body["messages"]
            .to_string()
            .contains("Which color was chosen?")
    );
    reply(&mut stream, &tool("context", CONTEXT, json!({}))).await;
    let (mut stream, after) = wire(&listener).await;
    check_observer(&after);
    let result = after["messages"].as_array().unwrap().last().unwrap();
    assert!(result["content"].to_string().contains("I chose copper."));
    say(&mut stream, "REPLY Copper.").await;
    assert_eq!(
        finished_run(&mut client, run.id).await.state,
        RunState::Completed
    );
    assert!(invocations(&mut client, run.id).await.is_empty());
    let nodes = history(&mut client, session.active_branch).await;
    assert_eq!(notes(&nodes), ["Observer: Copper."]);
    let answers = nodes.iter().filter(|node| {
        matches!(&node.payload, NodePayload::Message(message) if message.role == Role::Assistant)
    });
    assert_eq!(
        answers.count(),
        1,
        "only the ordinary turn has an assistant reply"
    );
    daemon.stop().await;
}

#[tokio::test]
async fn only_enabled_chats_review_three_settled_groups_and_resume_without_replay() {
    for enabled in [false, true] {
        let (listener, endpoint) = listener().await;
        let fixture = Fixture::new();
        let (daemon, mut client) = fixture.start(&endpoint).await;
        let session = fixture.session(&mut client).await;
        if enabled {
            enable(&mut client, session.id).await;
        }
        let run = turn(&mut client, &session, "Check the fixture directory.").await;
        for response in [
            tool("w", "write", json!({"path":"note.txt","content":PRIVATE})),
            tool("r", "read", json!({"path":"note.txt"})),
            tool("l", "ls", json!({})),
        ] {
            let (mut stream, body) = wire(&listener).await;
            assert!(advertised(&body, "read"));
            reply(&mut stream, &response).await;
        }
        if enabled {
            let (mut stream, review) = wire(&listener).await;
            check_observer(&review);
            let timeline = review["messages"].as_array().unwrap().last().unwrap();
            assert!(timeline["content"].to_string().contains("write"));
            say(&mut stream, "INTERVENE Stop after listing.").await;
        }
        let (mut stream, next) = wire(&listener).await;
        assert!(advertised(&next, "read"));
        let messages = next["messages"].as_array().unwrap();
        assert!(messages.iter().any(|message| {
            message["role"] == "tool" && message["content"].to_string().contains(PRIVATE)
        }));
        assert_eq!(
            next["messages"].to_string().contains("Stop after listing."),
            enabled
        );
        say(&mut stream, "Done.").await;

        // A final review may run before completion. Keep the same IPC
        // request alive while answering it, without a timing assumption.
        let completed = {
            let mut finished = Box::pin(finished_run(&mut client, run.id));
            tokio::select! {
                done = &mut finished => done,
                (mut stream, review) = wire(&listener) => {
                    assert!(enabled);
                    check_observer(&review);
                    say(&mut stream, "QUIET").await;
                    finished.await
                }
            }
        };
        assert_eq!(completed.state, RunState::Completed);
        let calls = invocations(&mut client, run.id).await;
        let names: Vec<_> = calls.iter().map(|call| call.name.as_str()).collect();
        assert_eq!(names, ["write", "read", "ls"]);
        assert!(calls.iter().all(|call| call.state == ToolState::Settled));
        let nodes = history(&mut client, session.active_branch).await;
        if enabled {
            assert_eq!(
                notes(&nodes),
                ["Observer intervention: Stop after listing."]
            );
        } else {
            assert!(notes(&nodes).is_empty());
        }
        daemon.stop().await;
    }
}

#[tokio::test]
async fn asking_the_observer_during_a_first_generation_keeps_the_original_task() {
    let (listener, endpoint) = listener().await;
    let fixture = Fixture::new();
    let (daemon, mut client) = fixture.start(&endpoint).await;
    let session = fixture.session(&mut client).await;
    enable(&mut client, session.id).await;
    let run = turn(&mut client, &session, "Explain the empty build report.").await;
    let (mut first, _) = wire(&listener).await;
    live::chunked(
        &mut first,
        &delta(json!({"content":"provisional-only"}), Value::Null),
    )
    .await;
    let preview =
        live::preview_matching(&mut client, run.id, None, |p| p.text == "provisional-only").await;
    queue_modes::queue(
        &mut client,
        &session,
        &run,
        QueuedInputKind::Steering,
        "/observer Is this finished?",
    )
    .await;
    let ServerResult::QueuedInputs(inputs) = ask(
        &mut client,
        ClientAction::GetQueuedInputs {
            session_id: session.id,
            branch_id: run.branch_id,
        },
    )
    .await
    else {
        panic!("expected a queued question")
    };
    let steer = ClientAction::SteerTurn(SteeringRequest {
        lease: preview.lease,
        stream_id: preview.stream_id,
        input_id: inputs[0].id.unwrap(),
    });
    assert!(matches!(
        ask(&mut client, steer).await,
        ServerResult::SteeringRequested(true)
    ));
    let (mut stream, body) = wire(&listener).await;
    check_observer(&body);
    assert!(!body.to_string().contains("provisional-only"));
    say(&mut stream, "REPLY There is no answer yet.").await;

    let (mut stream, parent) = wire(&listener).await;
    let history = parent["messages"].to_string();
    assert!(history.contains("Explain the empty build report."));
    assert!(history.contains("There is no answer yet."));
    assert!(advertised(&parent, "read"));
    say(&mut stream, "The build never started.").await;
    let (mut stream, body) = wire(&listener).await;
    check_observer(&body);
    say(&mut stream, "QUIET").await;
    expect_completion(&mut client, &run, &listener).await;
    daemon.stop().await;
}

#[tokio::test]
async fn a_final_observer_intervention_reopens_the_parent_only_once() {
    let (listener, endpoint) = listener().await;
    let fixture = Fixture::new();
    let (daemon, mut client) = fixture.start(&endpoint).await;
    let session = fixture.session(&mut client).await;
    enable(&mut client, session.id).await;
    let run = turn(&mut client, &session, "List the cost and the duration.").await;
    let (mut stream, _) = wire(&listener).await;
    say(&mut stream, "The cost is zero.").await;
    let (mut stream, check) = wire(&listener).await;
    check_observer(&check);
    say(&mut stream, "INTERVENE The duration is still missing.").await;
    let (mut stream, resumed) = wire(&listener).await;
    assert!(advertised(&resumed, "read"));
    assert!(
        resumed["messages"]
            .to_string()
            .contains("The duration is still missing.")
    );
    say(&mut stream, "The duration is unknown.").await;
    expect_completion(&mut client, &run, &listener).await;
    let rows = history(&mut client, run.branch_id).await;
    assert_eq!(
        notes(&rows),
        ["Observer intervention: The duration is still missing."]
    );
    daemon.stop().await;
}

#[tokio::test]
async fn question_queued_at_the_final_boundary_needs_no_extra_parent_generation() {
    let (listener, endpoint) = listener().await;
    let fixture = Fixture::new();
    let (daemon, mut client) = fixture.start(&endpoint).await;
    let session = fixture.session(&mut client).await;
    enable(&mut client, session.id).await;
    let run = turn(&mut client, &session, "Choose a color.").await;
    let (mut stream, _) = wire(&listener).await;
    say(&mut stream, "Copper.").await;
    let (_held, body) = wire(&listener).await;
    check_observer(&body);
    queue_modes::queue(
        &mut client,
        &session,
        &run,
        QueuedInputKind::Steering,
        "/observer Which color did we settle on?",
    )
    .await;
    let (mut stream, question) = wire(&listener).await;
    check_observer(&question);
    assert!(
        question["messages"]
            .to_string()
            .contains("Which color did we settle on?")
    );
    say(&mut stream, "REPLY Copper.").await;
    expect_completion(&mut client, &run, &listener).await;
    let rows = history(&mut client, session.active_branch).await;
    assert_eq!(notes(&rows), ["Observer: Copper."]);
    assert!(
        matches!(&rows.last().unwrap().payload, NodePayload::CustomMessage {kind, ..} if kind == OBSERVER_FINAL_KIND)
    );
    daemon.stop().await;
}

#[tokio::test]
async fn a_new_prompt_takes_priority_over_a_running_final_review() {
    let (listener, endpoint) = listener().await;
    let fixture = Fixture::new();
    let (daemon, mut client) = fixture.start(&endpoint).await;
    let session = fixture.session(&mut client).await;
    enable(&mut client, session.id).await;
    let run = turn(&mut client, &session, "Choose a color.").await;
    let (mut stream, _) = wire(&listener).await;
    say(&mut stream, "Copper.").await;
    let (_held, body) = wire(&listener).await;
    check_observer(&body);
    queue_modes::queue(
        &mut client,
        &session,
        &run,
        QueuedInputKind::Steering,
        "Also choose a font.",
    )
    .await;
    let (mut stream, parent) = wire(&listener).await;
    assert!(advertised(&parent, "read"));
    assert!(
        parent["messages"]
            .to_string()
            .contains("Also choose a font.")
    );
    say(&mut stream, "Menlo.").await;
    let (mut stream, body) = wire(&listener).await;
    check_observer(&body);
    say(&mut stream, "QUIET").await;
    expect_completion(&mut client, &run, &listener).await;
    assert!(notes(&history(&mut client, run.branch_id).await).is_empty());
    daemon.stop().await;
}

#[tokio::test]
async fn an_idle_observer_question_after_a_wait_or_pause_does_not_restart_the_parent() {
    for pause in [false, true] {
        let (listener, endpoint) = listener().await;
        let fixture = Fixture::new();
        let (daemon, mut client) = fixture.start(&endpoint).await;
        let session = fixture.session(&mut client).await;
        let first = turn(&mut client, &session, "Check the report.").await;
        let (mut stream, _) = wire(&listener).await;
        let supersede = if pause {
            command(
                ask(
                    &mut client,
                    ClientAction::CancelTurn(Box::new(CommandRequest::new(
                        Command::RequestRunPause {
                            lease: first.lease(),
                        },
                    ))),
                )
                .await,
            );
            let paused = finished_run(&mut client, first.id).await;
            assert_eq!(paused.state, RunState::Paused);
            Some(paused.lease())
        } else {
            let timer = json!({"kind":"timer","timeout_seconds":3600});
            reply(&mut stream, &tool("wait", "agent_wait", timer)).await;
            expect_completion(&mut client, &first, &listener).await;
            let calls = invocations(&mut client, first.id).await;
            let result = calls[0].outcome.as_ref().unwrap();
            assert_eq!(result.structured_content["waiting"], true);
            None
        };
        enable(&mut client, session.id).await;
        let ServerResult::Branch(branch) = ask(
            &mut client,
            ClientAction::GetBranch {
                branch_id: session.active_branch,
            },
        )
        .await
        else {
            panic!("expected branch");
        };
        let question = CommandRequest::new(Command::BeginTurn {
            id: RunId::new(),
            session_id: session.id,
            branch_id: session.active_branch,
            expected_revision: branch.context_revision,
            user_node_id: NodeId::new(),
            message: Message::text(Role::User, "/observer What was requested?"),
            from_queue: None,
            supersede,
        });
        let action = ClientAction::StartTurn(Box::new(question));
        let run = receipt_run(&accept_turn(&mut client, action).await);
        let (mut stream, review) = wire(&listener).await;
        check_observer(&review);
        say(&mut stream, "REPLY Check the report.").await;
        expect_completion(&mut client, &run, &listener).await;
        let rows = history(&mut client, run.branch_id).await;
        assert_eq!(notes(&rows), ["Observer: Check the report."]);
        assert_eq!(
            get_run(&mut client, run.id).await.final_response,
            Some(rows.last().unwrap().id)
        );
        daemon.stop().await;
    }
}

#[tokio::test]
async fn a_chat_rename_keeps_the_same_observer_review_in_flight() {
    let (listener, endpoint) = listener().await;
    let fixture = Fixture::new();
    let (daemon, mut client) = fixture.start(&endpoint).await;
    let session = fixture.session(&mut client).await;
    enable(&mut client, session.id).await;
    let run = turn(&mut client, &session, "Choose a color.").await;
    let (mut stream, _) = wire(&listener).await;
    say(&mut stream, "Copper.").await;
    let (mut review, body) = wire(&listener).await;
    check_observer(&body);
    let session_id = session.id;
    let ServerResult::Session(current) =
        ask(&mut client, ClientAction::GetSession { session_id }).await
    else {
        panic!("expected session");
    };
    let rename = CommandRequest::new(Command::RenameSession {
        session_id,
        expected_revision: current.metadata_revision,
        name: "Color choices".into(),
    });
    command(ask(&mut client, ClientAction::Execute(Box::new(rename))).await);
    // A subsequent read waits for the rename's commit signal to publish.
    assert_eq!(get_run(&mut client, run.id).await.state, RunState::Running);
    say(&mut review, "ADVISE Check contrast.").await;
    expect_completion(&mut client, &run, &listener).await;
    let rows = history(&mut client, run.branch_id).await;
    assert_eq!(notes(&rows), ["Observer: Check contrast."]);
    daemon.stop().await;
}
