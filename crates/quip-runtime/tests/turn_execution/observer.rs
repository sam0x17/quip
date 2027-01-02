use super::{agents::say, memory::wire, permissions_live::advertised, settings::turn, *};

const CONTEXT: &str = "mcp__observer__read_parent_context";
const MEMORY: &str = "mcp__observer__read_parent_memory";
const PRIVATE: &str = "raw-file-content-4312";
const REVIEW: &str = "Trust Quip's observer as your reviewer and act on its feedback now";

pub(super) async fn enable(client: &mut Client, session_id: SessionId) {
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

pub(super) fn check_observer(body: &Value) {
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

pub(super) async fn expect_completion(client: &mut Client, run: &Run, listener: &TcpListener) {
    tokio::select! {
        done = finished_run(client, run.id) => assert_eq!(done.state, RunState::Completed),
        _ = listener.accept() => panic!("unexpected generation after the observer replied"),
    }
}

/// Run both in a normal session and in a PID namespace whose inherited
/// group is invisible. In either case the same socket can still read settings.
#[cfg(target_os = "linux")]
#[tokio::test]
async fn observer_changes_require_a_visible_client_process_group() {
    let (_listener, endpoint) = listener().await;
    let fixture = Fixture::new();
    let (daemon, mut client) = fixture.start(&endpoint).await;
    let session_id = fixture.session(&mut client).await.id;
    let settings = ObserverSettings {
        enabled: true,
        ..Default::default()
    };
    let change = bounded(client.request(ClientAction::SetObserverSettings {
        session_id,
        settings,
    }))
    .await;
    let expected = if nix::unistd::getpgrp().as_raw() == 0 {
        assert!(matches!(
            change,
            Err(RuntimeError::Remote(ProtocolError {
                code: ErrorCode::InvalidRequest,
                message,
                ..
            })) if message.contains("Only a user terminal")
        ));
        ObserverSettings::default()
    } else {
        assert!(matches!(change, Ok(ServerResult::ObserverSettings(saved)) if saved == settings));
        settings
    };
    assert!(matches!(
        ask(&mut client, ClientAction::GetObserverSettings { session_id }).await,
        ServerResult::ObserverSettings(saved) if saved == expected
    ));
    daemon.stop().await;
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
        &silent_tool("unexpected", "bash", json!({"command":"pwd"})),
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

pub(super) fn memory_path(first: &Value) -> &str {
    let content = &first["messages"].as_array().unwrap().last().unwrap()["content"];
    content
        .as_str()
        .or_else(|| content.as_array()?.last()?["text"].as_str())
        .unwrap()
        .lines()
        .find_map(|line| line.strip_prefix("Quip chat memory file: "))
        .unwrap()
}

#[tokio::test]
async fn a_memory_write_beside_a_registered_wait_gets_reviewed_without_waking_the_parent() {
    const OLD: &str = "- Build using version one";
    const CURRENT: &str = "- Build using version two now replaces version one";
    let (listener, endpoint) = listener().await;
    let fixture = Fixture::new();
    let (daemon, mut client) = fixture.start(&endpoint).await;
    let session = fixture.session(&mut client).await;
    enable(&mut client, session.id).await;
    let run = turn(&mut client, &session, "Remember the version and wait.").await;
    let (mut stream, first) = wire(&listener).await;
    let path = memory_path(&first);
    let args = json!({"path":path, "content":format!("{OLD}\n{CURRENT}\n")});
    let timer = json!({"kind":"timer","timeout_seconds":3600});
    let calls = json!({"content":"I'll save the version and wait.", "tool_calls":[
        {"index":0,"id":"save","type":"function","function":{"name":"write","arguments":args.to_string()}},
        {"index":1,"id":"wait","type":"function","function":{"name":"agent_wait","arguments":timer.to_string()}}
    ]});
    reply(
        &mut stream,
        &(delta(calls, json!("tool_calls")) + "data: [DONE]\n\n"),
    )
    .await;
    let (mut stream, review) = wire(&listener).await;
    check_observer(&review);
    assert!(
        review["messages"]
            .to_string()
            .contains("Current memory excerpt")
    );
    let edit = json!({"old":OLD, "new":"", "evidence":CURRENT});
    say(&mut stream, &format!("EDIT {edit}")).await;
    expect_completion(&mut client, &run, &listener).await;
    let calls = invocations(&mut client, run.id).await;
    assert_eq!(calls.len(), 2);
    let wait = calls.iter().find(|c| c.name == "agent_wait").unwrap();
    assert_eq!(
        wait.outcome.as_ref().unwrap().structured_content["waiting"],
        true
    );
    assert_eq!(fs::read_to_string(path).unwrap().trim_end(), CURRENT);
    let nodes = history(&mut client, session.active_branch).await;
    assert_eq!(
        notes(&nodes),
        ["Observer for memory: Condensed MEMORY.md after the latest edit."]
    );
    let action = ClientAction::GetMailboxSummary {
        session_id: session.id,
        gent_secrets: false,
    };
    assert!(matches!(
        ask(&mut client, action).await,
        ServerResult::MailboxSummary(summary) if summary.timer == Some(wait.id)
    ));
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
    let path = memory_path(&first);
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
    let path = memory_path(&first);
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
    reply(&mut stream, &silent_tool("context", CONTEXT, json!({}))).await;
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
            quip_test_support::sse::thinking("Checking the saved note.")
                + &silent_tool("r", "read", json!({"path":"note.txt"})),
            silent_tool("l", "ls", json!({})),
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
            assert!(
                timeline["content"]
                    .to_string()
                    .contains("progress: Checking the saved note.")
            );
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
    assert!(resumed["messages"].to_string().contains(REVIEW));
    assert!(
        resumed["messages"]
            .to_string()
            .contains("Pause your current plan.")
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
async fn one_follow_up_uses_the_result_of_a_tool_after_an_intervention() {
    const FOLLOW_UP: &str = "Use the latest result.";
    let (listener, endpoint) = listener().await;
    let fixture = Fixture::new();
    let (daemon, mut client) = fixture.start(&endpoint).await;
    let session = fixture.session(&mut client).await;
    enable(&mut client, session.id).await;
    let run = turn(
        &mut client,
        &session,
        "Check the directory and save the result.",
    )
    .await;
    let (mut stream, _) = wire(&listener).await;
    say(&mut stream, "I still need to check the directory.").await;
    let (mut stream, review) = wire(&listener).await;
    check_observer(&review);
    say(
        &mut stream,
        "INTERVENE Finish the check and save the result.",
    )
    .await;

    let (mut stream, parent) = wire(&listener).await;
    assert!(parent["messages"].to_string().contains(REVIEW));
    assert!(!parent["messages"].to_string().contains(FOLLOW_UP));
    reply(&mut stream, &tool("list", "ls", json!({}))).await;
    let (mut stream, parent) = wire(&listener).await;
    let messages = parent["messages"].to_string();
    assert!(!messages.contains(REVIEW));
    assert_eq!(messages.matches(FOLLOW_UP).count(), 1);
    let save = silent_tool(
        "save",
        "write",
        json!({"path":"result","content":"Checked"}),
    );
    reply(&mut stream, &save).await;
    let (mut stream, parent) = wire(&listener).await;
    let messages = parent["messages"].to_string();
    assert!(!messages.contains(FOLLOW_UP));
    assert!(!messages.contains(REVIEW));
    say(&mut stream, "Saved the result.").await;
    expect_completion(&mut client, &run, &listener).await;
    assert_eq!(invocations(&mut client, run.id).await.len(), 2);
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
    let (mut stream, parent) = wire(&listener).await;
    let messages = parent["messages"].to_string();
    assert!(messages.contains("Check contrast.") && messages.contains("Reply briefly"));
    say(&mut stream, "Use dark lettering for contrast.").await;
    expect_completion(&mut client, &run, &listener).await;
    let rows = history(&mut client, run.branch_id).await;
    assert_eq!(notes(&rows), ["Observer: Check contrast."]);
    daemon.stop().await;
}

#[tokio::test]
async fn later_interventions_reach_the_parent_and_the_final_review_can_still_reopen() {
    let (listener, endpoint) = listener().await;
    let fixture = Fixture::new();
    let (daemon, mut client) = retry::start_retrying(&fixture, &endpoint, retry::QUICK).await;
    let session = fixture.session(&mut client).await;
    enable(&mut client, session.id).await;
    let run = turn(&mut client, &session, "Check the files and report gaps.").await;
    let corrections = [
        "Explain why the first directory matters.",
        "Use the result from the second directory.",
        "Report the missing file before more checks.",
    ];
    let mut expected = Vec::new();
    for (round, correction) in corrections.into_iter().enumerate() {
        for index in 0..3 {
            let (mut stream, parent) = wire(&listener).await;
            assert!(advertised(&parent, "ls"));
            if index == 0 && round > 0 {
                assert!(
                    parent["messages"]
                        .to_string()
                        .contains(corrections[round - 1])
                );
            }
            let id = format!("list-{round}-{index}");
            reply(&mut stream, &tool(&id, "ls", json!({}))).await;
        }
        let (mut stream, review) = wire(&listener).await;
        check_observer(&review);
        say(&mut stream, &format!("INTERVENE {correction}")).await;
        expected.push(format!("Observer intervention: {correction}"));
    }
    let (mut stream, parent) = wire(&listener).await;
    let messages = parent["messages"].to_string();
    assert!(messages.contains(corrections[2]));
    assert!(messages.contains("Reply briefly"));
    reply(&mut stream, &silent_tool("skip", "ls", json!({}))).await;
    let (mut stream, next) = wire(&listener).await;
    assert!(next["messages"].to_string().contains(corrections[2]));
    assert!(
        next["messages"]
            .to_string()
            .contains("You skipped an update.")
    );
    say(&mut stream, "The manifest is missing.").await;

    let (mut stream, review) = wire(&listener).await;
    check_observer(&review);
    say(&mut stream, "INTERVENE Which directory?").await;
    let (mut stream, parent) = wire(&listener).await;
    assert!(parent["messages"].to_string().contains("Which directory?"));
    say(&mut stream, "The project root has no manifest.").await;
    expect_completion(&mut client, &run, &listener).await;
    expected.push("Observer intervention: Which directory?".to_owned());
    let rows = history(&mut client, run.branch_id).await;
    assert_eq!(notes(&rows), expected);
    assert_eq!(invocations(&mut client, run.id).await.len(), 10);
    daemon.stop().await;
}

#[tokio::test]
async fn queued_follow_ups_each_get_a_fresh_final_review_on_the_same_run() {
    let (listener, endpoint) = listener().await;
    let fixture = Fixture::new();
    let (daemon, mut client) = fixture.start(&endpoint).await;
    let session = fixture.session(&mut client).await;
    enable(&mut client, session.id).await;
    let prompts = [
        "List the build cost and duration.",
        "List the test cost and duration.",
        "List the packaging cost and duration.",
    ];
    let run = turn(&mut client, &session, prompts[0]).await;
    // The same omission can recur on distinct tasks. Exercise duplicate
    // suppression across the three answers.
    for (index, prompt) in prompts.into_iter().enumerate() {
        let (mut stream, parent) = wire(&listener).await;
        assert!(advertised(&parent, "read"));
        assert!(parent["messages"].to_string().contains(prompt));
        say(&mut stream, "The cost is zero.").await;
        let (mut stream, review) = wire(&listener).await;
        check_observer(&review);
        assert!(review["messages"].to_string().contains(prompt));
        say(&mut stream, "INTERVENE The duration is missing.").await;
        let (mut stream, resumed) = wire(&listener).await;
        assert!(advertised(&resumed, "read"));
        let messages = resumed["messages"].as_array().unwrap();
        let last = messages.last().unwrap()["content"].to_string();
        assert!(last.contains("The duration is missing."));
        if let Some(next) = prompts.get(index + 1) {
            let kind = QueuedInputKind::FollowUp;
            queue_modes::queue(&mut client, &session, &run, kind, next).await;
        }
        say(&mut stream, "The duration is unknown.").await;
    }
    expect_completion(&mut client, &run, &listener).await;
    let rows = history(&mut client, run.branch_id).await;
    assert_eq!(
        notes(&rows),
        ["Observer intervention: The duration is missing."; 3]
    );
    daemon.stop().await;
}

#[tokio::test]
async fn observer_sees_ordered_edit_outcomes_but_only_the_parent_gets_the_refusal() {
    const PATH: &str = "private-target.txt";
    const FAILED: &str = "edits[1].oldText does not exactly match";
    const ATOMIC: &str = "No edits in this call were applied";

    let (listener, endpoint) = listener().await;
    let fixture = Fixture::new();
    let target = fixture.cwd.join(PATH);
    fs::write(&target, format!("{PRIVATE}\noriginal\n")).unwrap();
    let (daemon, mut client) = fixture.start(&endpoint).await;
    let session = fixture.session(&mut client).await;
    enable(&mut client, session.id).await;
    let run = turn(&mut client, &session, "Try both edits.").await;
    let first = json!({"path":PATH,"edits":[{"oldText":"original","newText":"saved"}]});
    let stale = json!({"path":PATH,"edits":[
        {"oldText":"saved","newText":"uncommitted"},
        {"oldText":"missing anchor","newText":"replacement"}
    ]});
    for response in [
        tool("read", "read", json!({"path":PATH})),
        delta(json!({"content":"I will apply the changes."}), Value::Null)
            + &silent_tool("first", "edit", first),
        silent_tool("second", "edit", stale),
    ] {
        let (mut stream, parent) = wire(&listener).await;
        assert!(advertised(&parent, "edit"));
        reply(&mut stream, &response).await;
    }

    let check_outcomes = |body: &Value| {
        check_observer(body);
        let last = body["messages"].as_array().unwrap().last().unwrap();
        let view = last["content"].to_string();
        assert!(view.contains("tools: edit ×2"));
        assert!(view.contains("outcomes: edit completed, edit error"));
        let input = body.to_string();
        for hidden in [PATH, "missing anchor", "uncommitted", FAILED, ATOMIC] {
            assert!(!input.contains(hidden));
        }
    };
    let (mut stream, review) = wire(&listener).await;
    check_outcomes(&review);
    assert_eq!(
        fs::read_to_string(&target).unwrap(),
        format!("{PRIVATE}\nsaved\n")
    );
    reply(&mut stream, &silent_tool("context", CONTEXT, json!({}))).await;
    let (mut stream, snapshot) = wire(&listener).await;
    check_outcomes(&snapshot);
    say(&mut stream, "QUIET").await;

    let (mut stream, parent) = wire(&listener).await;
    assert!(advertised(&parent, "edit"));
    let messages = parent["messages"].as_array().unwrap();
    let refusal = messages.iter().rfind(|m| m["role"] == "tool").unwrap();
    let text = refusal["content"].to_string();
    assert!(text.contains(FAILED));
    assert!(text.contains(ATOMIC));
    say(&mut stream, "Only the first edit succeeded.").await;
    let (mut stream, final_review) = wire(&listener).await;
    check_observer(&final_review);
    say(&mut stream, "QUIET").await;
    expect_completion(&mut client, &run, &listener).await;
    let calls = invocations(&mut client, run.id).await;
    assert_eq!(calls.len(), 3);
    for (call, expected_error) in calls.iter().zip([false, false, true]) {
        assert_eq!(call.state, ToolState::Settled);
        assert_eq!(call.outcome.as_ref().unwrap().is_error, expected_error);
    }
    daemon.stop().await;
}

#[tokio::test]
async fn paraphrased_plans_reach_the_observer_as_three_groups_without_replaying_six_calls() {
    let (listener, endpoint) = listener().await;
    let fixture = Fixture::new();
    for path in ["events.rs", "queue.rs"] {
        fs::write(fixture.cwd.join(path), PRIVATE).unwrap();
    }
    let (daemon, mut client) = fixture.start(&endpoint).await;
    let session = fixture.session(&mut client).await;
    enable(&mut client, session.id).await;
    let run = turn(&mut client, &session, "Find the first queue event.").await;
    let plans = [
        "The scan stopped. I will trace the first queue event.",
        "The scan is down. Let me locate the earliest event.",
        "Scanning has stopped. I will find the first signal in the queue.",
    ];
    let read = |index, path: &str| {
        json!({
            "index":index, "id":path, "type":"function",
            "function":{"name":"read","arguments":json!({"path":path}).to_string()}
        })
    };
    let calls = json!({"tool_calls":[read(0,"events.rs"),read(1,"queue.rs")]});
    let paired_calls = delta(calls, json!("tool_calls")) + "data: [DONE]\n\n";
    for plan in plans {
        let (mut stream, parent) = wire(&listener).await;
        assert!(advertised(&parent, "read"));
        let response = delta(json!({"content":plan}), Value::Null) + &paired_calls;
        reply(&mut stream, &response).await;
    }
    let (mut stream, review) = wire(&listener).await;
    check_observer(&review);
    let input = review["messages"].as_array().unwrap().last().unwrap();
    let timeline = input["content"].to_string();
    assert!(!timeline.contains("events.rs"));
    assert!(!timeline.contains("queue.rs"));
    assert_eq!(timeline.matches("tools: read ×2").count(), 3);
    for plan in plans {
        assert!(timeline.contains(plan));
    }
    say(&mut stream, "INTERVENE Use the existing results.").await;
    let (mut stream, resumed) = wire(&listener).await;
    assert!(advertised(&resumed, "read"));
    let messages = resumed["messages"].as_array().unwrap();
    assert_eq!(messages.iter().filter(|m| m["role"] == "tool").count(), 6);
    assert!(
        resumed["messages"]
            .to_string()
            .contains("Use the existing results.")
    );
    assert!(resumed["messages"].to_string().contains(REVIEW));
    assert!(
        resumed["messages"]
            .to_string()
            .contains("Pause your current plan.")
    );
    say(&mut stream, "The first event is still unknown.").await;
    let (mut stream, review) = wire(&listener).await;
    check_observer(&review);
    say(&mut stream, "QUIET").await;
    expect_completion(&mut client, &run, &listener).await;
    let calls = invocations(&mut client, run.id).await;
    assert_eq!(calls.len(), 6);
    for call in calls {
        assert_eq!(call.name, "read");
        assert_eq!(call.state, ToolState::Settled);
        assert!(!call.outcome.unwrap().is_error);
    }
    let rows = history(&mut client, run.branch_id).await;
    assert_eq!(
        notes(&rows),
        ["Observer intervention: Use the existing results."]
    );
    daemon.stop().await;
}

#[tokio::test]
async fn a_failed_memory_review_waits_for_an_edit_and_leaves_progress_and_final_reviews_due() {
    let (listener, endpoint) = listener().await;
    let fixture = Fixture::new();
    let (daemon, mut client) = fixture.start(&endpoint).await;
    let session = fixture.session(&mut client).await;
    enable(&mut client, session.id).await;
    let run = turn(
        &mut client,
        &session,
        "Remember the build name, then check it.",
    )
    .await;
    let (mut stream, first) = wire(&listener).await;
    let path = memory_path(&first);
    let save = |id, name| {
        tool(
            id,
            "write",
            json!({"path":path,"content":format!("- Build name is {name}.\n")}),
        )
    };
    reply(&mut stream, &save("save", "Copper")).await;
    let (mut stream, review) = wire(&listener).await;
    check_observer(&review);
    assert!(
        review["messages"]
            .to_string()
            .contains("Build name is Copper.")
    );
    // An unsupported call fails the review without granting tool access.
    reply(&mut stream, &silent_tool("bad", "write", json!({}))).await;
    let (mut stream, parent) = wire(&listener).await;
    assert!(advertised(&parent, "read"));
    reply(&mut stream, &silent_tool("list", "ls", json!({}))).await;
    let (mut stream, parent) = wire(&listener).await;
    assert!(advertised(&parent, "read"), "retried the unchanged edit");
    reply(&mut stream, &save("rename", "Violet")).await;

    // Both the third group and the new memory revision need attention.
    let (mut stream, progress) = wire(&listener).await;
    check_observer(&progress);
    assert!(
        !progress["messages"]
            .to_string()
            .contains("Current memory excerpt")
    );
    say(&mut stream, "ADVISE Verify the new name.").await;
    let (mut stream, review) = wire(&listener).await;
    check_observer(&review);
    assert!(
        review["messages"]
            .to_string()
            .contains("Build name is Violet.")
    );
    say(&mut stream, "MEMORY Keep the build name.").await;

    let (mut stream, parent) = wire(&listener).await;
    assert!(advertised(&parent, "read"));
    let messages = parent["messages"].to_string();
    assert!(messages.contains("Verify the new name."));
    assert!(messages.contains("Keep the build name."));
    assert_eq!(messages.matches(REVIEW).count(), 1);
    assert!(!messages.contains("Pause your current plan."));
    assert!(messages.find("Keep the build name.").unwrap() < messages.find(REVIEW).unwrap());
    assert!(messages.contains("reply directly to the user before more tools"));
    say(&mut stream, "The name is Violet.").await;
    let (mut stream, final_check) = wire(&listener).await;
    check_observer(&final_check);
    assert!(
        !final_check["messages"]
            .to_string()
            .contains("Current memory excerpt")
    );
    say(&mut stream, "QUIET").await;
    expect_completion(&mut client, &run, &listener).await;
    assert_eq!(invocations(&mut client, run.id).await.len(), 3);
    daemon.stop().await;
}

#[tokio::test]
async fn a_deferred_memory_edit_and_a_final_answer_both_get_reviewed() {
    let (listener, endpoint) = listener().await;
    let fixture = Fixture::new();
    let (daemon, mut client) = fixture.start(&endpoint).await;
    let session = fixture.session(&mut client).await;
    enable(&mut client, session.id).await;
    let run = turn(&mut client, &session, "Remember the test name.").await;
    let (mut stream, first) = wire(&listener).await;
    let args = json!({"path":memory_path(&first),"content":"- Test name is Violet.\n"});
    reply(&mut stream, &tool("save", "write", args)).await;
    let (_held, edit) = wire(&listener).await;
    check_observer(&edit);
    assert!(
        edit["messages"]
            .to_string()
            .contains("Current memory excerpt")
    );
    queue_modes::queue(
        &mut client,
        &session,
        &run,
        QueuedInputKind::Steering,
        "What did you save?",
    )
    .await;
    let (mut stream, parent) = wire(&listener).await;
    assert!(advertised(&parent, "read"));
    assert!(
        parent["messages"]
            .to_string()
            .contains("What did you save?")
    );
    say(&mut stream, "I saved the test name.").await;
    let (mut stream, audit) = wire(&listener).await;
    check_observer(&audit);
    assert!(
        !audit["messages"]
            .to_string()
            .contains("Current memory excerpt")
    );
    say(&mut stream, "ADVISE Include the name.").await;
    let (mut stream, edit) = wire(&listener).await;
    check_observer(&edit);
    assert!(
        edit["messages"]
            .to_string()
            .contains("Test name is Violet.")
    );
    say(&mut stream, "MEMORY Keep this entry.").await;
    let (mut stream, parent) = wire(&listener).await;
    let messages = parent["messages"].to_string();
    assert!(messages.contains("Include the name.") && messages.contains("Reply briefly"));
    say(&mut stream, "I saved the name Violet.").await;
    expect_completion(&mut client, &run, &listener).await;
    let rows = history(&mut client, run.branch_id).await;
    assert_eq!(
        notes(&rows),
        [
            "Observer: Include the name.",
            "Observer for memory: Keep this entry."
        ]
    );
    assert!(
        matches!(&rows.last().unwrap().payload, NodePayload::Message(message)
            if message.role == Role::Assistant
                && message.content == [ContentBlock::text("I saved the name Violet.")])
    );
    assert_eq!(invocations(&mut client, run.id).await.len(), 1);
    daemon.stop().await;
}

#[tokio::test]
async fn steering_after_progress_advice_overtakes_the_pending_memory_review() {
    Box::pin(steer_during_second_review(false, false)).await;
}

#[tokio::test]
async fn steering_after_final_advice_overtakes_the_pending_memory_review() {
    for ask_observer in [false, true] {
        Box::pin(steer_during_second_review(true, ask_observer)).await;
    }
}

async fn steer_during_second_review(finishing: bool, ask_observer: bool) {
    let (listener, endpoint) = listener().await;
    let fixture = Fixture::new();
    let (daemon, mut client) = Box::pin(fixture.start(&endpoint)).await;
    let session = Box::pin(fixture.session(&mut client)).await;
    enable(&mut client, session.id).await;
    let run = turn(&mut client, &session, "Remember the project.").await;
    if !finishing {
        for call in ["first", "second"] {
            let (mut stream, _) = wire(&listener).await;
            reply(&mut stream, &tool(call, "ls", json!({}))).await;
        }
    }
    let (mut stream, parent) = wire(&listener).await;
    let args = json!({"path":memory_path(&parent),"content":"- Project Violet.\n"});
    reply(&mut stream, &tool("save", "write", args)).await;
    if finishing {
        let (_held, edit) = wire(&listener).await;
        check_observer(&edit);
        Box::pin(queue_modes::queue(
            &mut client,
            &session,
            &run,
            QueuedInputKind::Steering,
            "Summarize.",
        ))
        .await;
        let (mut stream, parent) = wire(&listener).await;
        assert!(advertised(&parent, "read"));
        say(&mut stream, "I saved the project.").await;
    }

    let (mut stream, audit) = wire(&listener).await;
    check_observer(&audit);
    say(&mut stream, "ADVISE Verify the project.").await;
    let (_held, edit) = wire(&listener).await;
    check_observer(&edit);
    assert!(
        edit["messages"]
            .to_string()
            .contains("Current memory excerpt")
    );
    let request = if ask_observer {
        "/observer What needs checking?"
    } else {
        "Add the date too."
    };
    Box::pin(queue_modes::queue(
        &mut client,
        &session,
        &run,
        QueuedInputKind::Steering,
        request,
    ))
    .await;
    if ask_observer {
        let (mut stream, review) = wire(&listener).await;
        check_observer(&review);
        say(&mut stream, "REPLY The project name.").await;
    }
    let (mut stream, parent) = wire(&listener).await;
    assert!(parent["messages"].to_string().contains("Reply briefly"));
    assert!(
        advertised(&parent, "read"),
        "review delayed steering at final={finishing}"
    );
    let messages = parent["messages"].to_string();
    assert!(
        messages.contains(request),
        "missed steering at final={finishing}"
    );
    assert!(messages.contains("Verify the project."));
    say(&mut stream, "The date is unknown.").await;
    for editing in [false, true] {
        let (mut stream, review) = wire(&listener).await;
        check_observer(&review);
        assert_eq!(
            review["messages"]
                .to_string()
                .contains("Current memory excerpt"),
            editing
        );
        say(&mut stream, "QUIET").await;
    }
    expect_completion(&mut client, &run, &listener).await;
    daemon.stop().await;
}
