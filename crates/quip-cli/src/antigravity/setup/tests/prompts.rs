use super::super::turn::{Choice, Event, Permission, Scope, Stop, ToolState};
use super::*;
use tokio::sync::oneshot;

async fn read(peer: &mut Peer) -> Value {
    let mut line = String::new();
    timeout(Duration::from_secs(5), peer.read_line(&mut line))
        .await
        .unwrap()
        .unwrap();
    serde_json::from_str(&line).unwrap()
}

fn notice(update: Value) -> Value {
    json!({"jsonrpc":"2.0","method":"session/update","params":{
        "sessionId":"session","update":update
    }})
}

fn chunk(text: &str) -> Value {
    notice(json!({"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":text}}))
}

fn permission(id: Value) -> Value {
    json!({"jsonrpc":"2.0","id":id,"method":"session/request_permission","params":{
        "sessionId":"session",
        "toolCall":{"toolCallId":"run","title":"List files","rawInput":{"text":SECRET}},
        "options":[
            {"optionId":"one","kind":"allow_once","name":"Once"},
            {"optionId":"deny","kind":"reject_once","name":"Reject"}
        ]
    }})
}

fn answer(id: Value, selected: Option<&str>) -> Value {
    let outcome = match selected {
        None => json!({"outcome":"cancelled"}),
        Some(value) => json!({"outcome":"selected","optionId":value}),
    };
    json!({"jsonrpc":"2.0","id":id,"result":{"outcome":outcome}})
}

async fn prompted(peer: &mut Peer, id: u64) {
    assert_eq!(
        request(peer, id, "session/prompt").await,
        json!({"sessionId":"session","prompt":[{"type":"text","text":"Review."}]})
    );
}

#[tokio::test]
async fn one_instruction_streams_public_progress_and_rechecks_split_secrets() {
    let (_dir, workspace) = workspace();
    let (mut session, mut peer) = start(&workspace).await;
    let (_keep, cancel) = oneshot::channel();
    let mut statuses = Vec::new();
    let mut progress = 0;
    let mut usage = None;
    let mut changed = false;
    let mut omitted = false;
    let (turn, ()) = tokio::join!(
        session.prompt("Review.", cancel, |event| match event {
            Event::TextProgress { bytes } => progress = bytes,
            Event::Tool { number, state } => statuses.push((number, state)),
            Event::Usage { used, size } => usage = Some((used, size)),
            Event::SettingsChanged => changed = true,
            Event::ContentOmitted => omitted = true,
            _ => panic!("unexpected event"),
        }),
        async {
            prompted(&mut peer, 3).await;
            let hidden =
                json!({"type":"text","text":"invisible","annotations":{"audience":["assistant"]}});
            let mut aside = chunk(" Next.");
            aside["params"]["update"]["content"]["annotations"] = json!({"audience":["user"]});
            aside["params"]["update"]["messageId"] = json!("aside");
            for frame in [
                chunk(&format!("OK {}", &SECRET[..3])),
                aside,
                notice(
                    json!({"sessionUpdate":"agent_thought_chunk","content":{"type":"text","text":"private-thought"}}),
                ),
                notice(json!({"sessionUpdate":"agent_message_chunk","content":hidden})),
                notice(
                    json!({"sessionUpdate":"tool_call","toolCallId":"id","title":SECRET,"rawInput":SECRET}),
                ),
                notice(
                    json!({"sessionUpdate":"tool_call_update","toolCallId":"id","status":"completed","content":SECRET}),
                ),
                chunk(&format!("{}\u{1b}\u{202e}\nDone.", &SECRET[3..])),
                notice(json!({"sessionUpdate":"usage_update","used":15,"size":16000})),
                update("session", "second-id"),
                result(
                    3,
                    json!({"stopReason":"end_turn","_meta":{"private":"private-meta"}}),
                ),
            ] {
                send(&mut peer, frame).await;
            }
        }
    );
    let reply = turn.unwrap();
    assert_eq!(reply.stop, Stop::EndTurn);
    assert!(!reply.cancel_sent);
    assert_eq!(reply.text, "OK <redacted:TEST_TOKEN>\nDone. Next.");
    assert!(progress > 0 && changed && omitted);
    assert_eq!(usage, Some((15, 16000)));
    assert_eq!(
        statuses,
        [(1, ToolState::Pending), (1, ToolState::Completed)]
    );
    assert!(session.screen().unwrap().0[0].groups[0].choices[1].current);
    no_more(session, peer).await;
}

#[tokio::test]
async fn streams_complete_lines_and_holds_ambiguous_or_interleaved_text() {
    let (_dir, workspace) = workspace();
    let (mut session, mut peer) = start(&workspace).await;
    let (_keep, cancel) = oneshot::channel();
    let (sent, shown) = oneshot::channel();
    let mut sent = Some(sent);
    let (turn, ()) = tokio::join!(
        session.prompt("Review.", cancel, |event| {
            if let Event::Lines(text) = event {
                assert_eq!(text, "Public answer.\n");
                sent.take().unwrap().send(()).unwrap();
            }
        }),
        async {
            prompted(&mut peer, 3).await;
            send(&mut peer, chunk("Public ")).await;
            send(&mut peer, chunk("answer.\nPass")).await;
            timeout(Duration::from_secs(5), shown)
                .await
                .unwrap()
                .unwrap();
            let mut aside = chunk("Later.\n");
            aside["params"]["update"]["messageId"] = json!("aside");
            send(&mut peer, aside).await;
            send(&mut peer, chunk("word = \n")).await;
            send(&mut peer, chunk("sensitive-value\n")).await;
            send(&mut peer, result(3, json!({"stopReason":"end_turn"}))).await;
        }
    );
    assert_eq!(turn.unwrap().text, "Public answer.\n<redacted>\nLater.\n");
    no_more(session, peer).await;
}

#[tokio::test]
async fn decisions_select_only_the_offered_ids_and_dropped_questions_are_cancelled() {
    let (_dir, workspace) = workspace();
    let (mut session, mut peer) = start(&workspace).await;
    let (_keep, cancel) = oneshot::channel();
    let mut seen = 0;
    let mut withheld = 0;
    let (turn, ()) = tokio::join!(
        session.prompt("Review.", cancel, |event| match event {
            Event::Permission(question) => {
                let choices: &[Choice] = question.choices();
                assert_eq!(question.title(), "List files");
                assert_eq!(choices[0].scope, Scope::AllowOnce);
                assert_eq!(choices[1].scope, Scope::RejectOnce);
                assert_eq!(choices[0].name, "Once");
                seen += 1;
                match seen {
                    1 => assert!(question.select(1)),
                    2 => assert!(question.select(0)),
                    3 => assert!(!question.select(20)),
                    4 => drop(question),
                    _ => panic!("bad question"),
                }
            }
            Event::PermissionWithheld => withheld += 1,
            _ => panic!("unexpected event"),
        }),
        async {
            prompted(&mut peer, 3).await;
            // Incoming request IDs are independent of the client request ID.
            for (id, selected) in [
                (json!(3), Some("deny")),
                (json!("3"), Some("one")),
                (json!(4), None),
                (json!(5), None),
            ] {
                send(&mut peer, permission(id.clone())).await;
                assert_eq!(read(&mut peer).await, answer(id, selected));
            }
            let mut sensitive = permission(json!(6));
            sensitive["params"]["toolCall"]["title"] = json!(SECRET);
            let mut duplicate = permission(json!(7));
            duplicate["params"]["options"][1]["optionId"] = json!("one");
            for (id, frame) in [(6, sensitive), (7, duplicate)] {
                send(&mut peer, frame).await;
                assert_eq!(read(&mut peer).await, answer(json!(id), None));
            }
            send(&mut peer, result(3, json!({"stopReason":"end_turn"}))).await;
        }
    );
    assert_eq!(turn.unwrap().stop, Stop::EndTurn);
    assert_eq!((seen, withheld), (4, 2));
    no_more(session, peer).await;
}

#[tokio::test]
async fn swapped_workspace_cancels_a_reviewed_grant_before_delivery() {
    let (dir, workspace) = workspace();
    let (mut session, mut peer) = start(&workspace).await;
    let (_keep, cancel) = oneshot::channel();
    let (turn, ()) = tokio::join!(
        session.prompt("Review.", cancel, |event| {
            if let Event::Permission(question) = event {
                std::fs::rename(workspace.path(), dir.path().join("saved")).unwrap();
                std::fs::create_dir(workspace.path()).unwrap();
                assert!(question.select(0));
            }
        }),
        async {
            prompted(&mut peer, 3).await;
            send(&mut peer, permission(json!("change"))).await;
            assert_eq!(read(&mut peer).await, answer(json!("change"), None));
        }
    );
    assert!(turn.is_err());
    assert!(session.screen().is_err());
    no_more(session, peer).await;
}

#[tokio::test]
async fn a_changed_tool_or_setting_cannot_receive_an_earlier_permission() {
    for change in [
        notice(
            json!({"sessionUpdate":"tool_call_update","toolCallId":"run","title":"Write instead"}),
        ),
        notice(json!({"sessionUpdate":"tool_call_update","toolCallId":"run","status":"completed"})),
        notice(json!({"sessionUpdate":"current_mode_update","currentModeId":"new-mode"})),
        update("session", "second-id"),
    ] {
        let (_dir, workspace) = workspace();
        let (mut session, mut peer) = start(&workspace).await;
        let (_keep, cancel) = oneshot::channel();
        let (ready, reviewed) = oneshot::channel();
        let mut ready = Some(ready);
        let (turn, ()) = tokio::join!(
            session.prompt("Review.", cancel, |event| {
                if let Event::Permission(question) = event {
                    assert!(ready.take().unwrap().send(question).is_ok());
                }
            }),
            async {
                prompted(&mut peer, 3).await;
                send(&mut peer, notice(json!({"sessionUpdate":"tool_call","toolCallId":"run","title":"List files"}))).await;
                send(&mut peer, permission(json!(1))).await;
                let question = reviewed.await.unwrap();
                let line = format!("{change}\n");
                let (head, tail) = line.split_at(10);
                peer.get_mut().write_all(head.as_bytes()).await.unwrap();
                assert!(question.select(0));
                tokio::task::yield_now().await;
                peer.get_mut().write_all(tail.as_bytes()).await.unwrap();
                assert_eq!(read(&mut peer).await, answer(json!(1), None));
                send(&mut peer, result(3, json!({"stopReason":"end_turn"}))).await;
            }
        );
        assert_eq!(turn.unwrap().stop, Stop::EndTurn);
        no_more(session, peer).await;
    }
}

#[tokio::test]
async fn cancellation_answers_pending_and_late_requests_then_awaits_the_prompt() {
    for (stop, expected) in [("cancelled", Stop::Cancelled), ("end_turn", Stop::EndTurn)] {
        let (_dir, workspace) = workspace();
        let (mut session, mut peer) = start(&workspace).await;
        let (cancel, cancelled) = oneshot::channel();
        let mut cancel = Some(cancel);
        let mut held: Vec<Permission> = Vec::new();
        let (turn, ()) = tokio::join!(
            session.prompt("Review.", cancelled, |event| {
                if let Event::Permission(question) = event {
                    held.push(question);
                    if held.len() == 2 {
                        cancel.take().unwrap().send(()).unwrap();
                    }
                }
            }),
            async {
                prompted(&mut peer, 3).await;
                send(&mut peer, permission(json!("a"))).await;
                send(&mut peer, permission(json!("b"))).await;
                assert_eq!(
                    read(&mut peer).await,
                    json!({"jsonrpc":"2.0","method":"session/cancel","params":{"sessionId":"session"}})
                );
                for id in ["b", "a"] {
                    assert_eq!(read(&mut peer).await, answer(json!(id), None));
                }
                send(&mut peer, permission(json!("late"))).await;
                assert_eq!(read(&mut peer).await, answer(json!("late"), None));
                send(&mut peer, update("session", "second-id")).await;
                send(&mut peer, result(3, json!({"stopReason":stop}))).await;
            }
        );
        let reply = turn.unwrap();
        assert!(reply.cancel_sent);
        assert_eq!(reply.stop, expected);
        assert_eq!(held.len(), 2);
        assert!(held.into_iter().all(|question| !question.select(0)));
        assert!(session.screen().unwrap().0[0].groups[0].choices[1].current);
        no_more(session, peer).await;
    }
}

#[tokio::test(start_paused = true)]
async fn deadline_reports_cancellation_even_if_work_finishes_during_permission_review() {
    let (_dir, workspace) = workspace();
    let (mut session, mut peer) = start(&workspace).await;
    let (_keep, cancel) = oneshot::channel();
    let (sent, held) = oneshot::channel();
    let mut sent = Some(sent);
    let (turn, ()) = tokio::join!(
        session.prompt("Review.", cancel, |event| {
            if let Event::Permission(question) = event {
                assert!(sent.take().unwrap().send(question).is_ok());
            }
        }),
        async {
            prompted(&mut peer, 3).await;
            send(&mut peer, permission(json!("pending"))).await;
            let question = held.await.unwrap();
            tokio::time::advance(Duration::from_secs(3601)).await;
            assert_eq!(read(&mut peer).await["method"], "session/cancel");
            assert_eq!(read(&mut peer).await, answer(json!("pending"), None));
            assert!(!question.select(0));
            send(&mut peer, result(3, json!({"stopReason":"end_turn"}))).await;
        }
    );
    let reply = turn.unwrap();
    assert!(reply.cancel_sent);
    assert_eq!(reply.stop, Stop::EndTurn);
    no_more(session, peer).await;
}

#[tokio::test]
async fn preflight_blocks_sensitive_stale_and_precancelled_prompts_without_sending() {
    let (_dir, workspace) = workspace();
    let (mut session, mut peer) = start(&workspace).await;
    for prompt in [SECRET, "", "a\u{1b}b", &"a".repeat(65537)] {
        let (_keep, cancelled) = oneshot::channel();
        let err = session
            .prompt(prompt, cancelled, |_| panic!())
            .await
            .err()
            .unwrap();
        assert!(!err.to_string().contains(SECRET));
    }
    let (cancel, cancelled) = oneshot::channel();
    cancel.send(()).unwrap();
    assert!(
        session
            .prompt("Review.", cancelled, |_| panic!())
            .await
            .is_err()
    );
    send(&mut peer, update("session", "second-id")).await;
    let (_keep, cancelled) = oneshot::channel();
    assert!(
        session
            .prompt("Review.", cancelled, |_| panic!())
            .await
            .is_err()
    );
    assert!(session.screen().unwrap().0[0].groups[0].choices[1].current);
    no_more(session, peer).await;
}

#[tokio::test]
async fn terminal_reasons_are_distinct_and_only_new_prompts_can_start_more_work() {
    let (_dir, workspace) = workspace();
    let (mut session, mut peer) = start(&workspace).await;
    for (id, reason, expected) in [
        (3, "max_tokens", Stop::Length),
        (4, "max_turn_requests", Stop::TurnBudget),
        (5, "refusal", Stop::Refusal),
    ] {
        let (_keep, cancelled) = oneshot::channel();
        let (turn, ()) = tokio::join!(session.prompt("Review.", cancelled, |_| panic!()), async {
            prompted(&mut peer, id).await;
            send(&mut peer, result(id, json!({"stopReason":reason}))).await;
        });
        assert_eq!(turn.unwrap().stop, expected);
    }
    no_more(session, peer).await;
}

#[tokio::test]
async fn invalid_or_lost_acknowledgements_never_replay_or_echo_diagnostics() {
    let (_dir, workspace) = workspace();
    let mut unrelated = permission(json!(1));
    unrelated["params"]["sessionId"] = json!("other");
    let mut inputs = vec![
        String::new(),
        "{".to_owned(),
        "{\"jsonrpc\":\"2.0\",\"id\":3,\"id\":3,\"result\":{\"stopReason\":\"end_turn\"}}\n"
            .to_owned(),
    ];
    for item in [
        update("other", "first-id"),
        unrelated,
        result(4, json!({"stopReason":"end_turn"})),
        result(3, json!({"stopReason":"unknown"})),
        result(3, json!({"sessionId":"other","stopReason":"end_turn"})),
        json!({"jsonrpc":"2.0","id":3,"error":{"code":-32000,"message":SECRET}}),
        json!({"jsonrpc":"2.0","id":3,"error":{"code":-32001,"message":SECRET},"result":{}}),
        notice(json!({"sessionUpdate":"tool_call_update","toolCallId":"absent"})),
        notice(json!({"sessionUpdate":"agent_message_chunk","content":{"type":"text"}})),
    ] {
        inputs.push(format!("{item}\n"));
    }
    for raw in inputs {
        let (mut session, mut peer) = start(&workspace).await;
        let (_keep, cancelled) = oneshot::channel();
        let (turn, ()) = tokio::join!(session.prompt("Review.", cancelled, |_| panic!()), async {
            prompted(&mut peer, 3).await;
            peer.get_mut().write_all(raw.as_bytes()).await.unwrap();
            peer.get_mut().shutdown().await.unwrap();
        });
        let error = turn.err().unwrap().to_string();
        assert!(!error.contains(SECRET));
        assert_eq!(session.session_id(), "session");
        assert!(session.screen().is_err());
        let (_keep, cancelled) = oneshot::channel();
        assert!(
            session
                .prompt("Review.", cancelled, |_| panic!())
                .await
                .is_err()
        );
        no_more(session, peer).await;
    }
}

#[tokio::test]
async fn a_sparse_question_uses_only_the_matching_active_tools_public_title() {
    let (_dir, workspace) = workspace();
    let (mut session, mut peer) = start(&workspace).await;
    let (_keep, cancel) = oneshot::channel();
    let mut questions = 0;
    let (turn, ()) = tokio::join!(
        session.prompt("Review.", cancel, |event| {
            if let Event::Permission(permission) = event {
                questions += 1;
                assert_eq!(permission.title(), "Inspect Cargo files");
                assert!(permission.select(1));
            }
        }),
        async {
            prompted(&mut peer, 3).await;
            send(&mut peer,notice(json!({"sessionUpdate":"tool_call","toolCallId":"run","title":"Inspect Cargo files"}))).await;
            let mut sparse = permission(json!(1));
            sparse["params"]["toolCall"] = json!({"toolCallId":"run"});
            send(&mut peer, sparse.clone()).await;
            assert_eq!(read(&mut peer).await, answer(json!(1), Some("deny")));
            send(&mut peer,notice(json!({"sessionUpdate":"tool_call_update","toolCallId":"run","status":"completed"}))).await;
            sparse["id"] = json!(2);
            send(&mut peer, sparse).await;
            assert_eq!(read(&mut peer).await, answer(json!(2), None));
            send(&mut peer, result(3, json!({"stopReason":"end_turn"}))).await;
        }
    );
    assert_eq!(turn.unwrap().stop, Stop::EndTurn);
    assert_eq!(questions, 1);
    no_more(session, peer).await;
}

#[tokio::test]
async fn a_changed_action_or_closed_call_cannot_reuse_a_tool_title() {
    let (_dir, workspace) = workspace();
    let (mut session, mut peer) = start(&workspace).await;
    let (_keep, cancel) = oneshot::channel();
    let mut withheld = 0;
    let (turn, ()) = tokio::join!(
        session.prompt("Review.", cancel, |event| match event {
            Event::Permission(_) => panic!("offered stale permission"),
            Event::PermissionWithheld => withheld += 1,
            _ => {}
        }),
        async {
            prompted(&mut peer, 3).await;
            let initial = json!({"sessionUpdate":"tool_call","toolCallId":"run","kind":"read","title":"Inspect files"});
            send(&mut peer, notice(initial.clone())).await;
            let mut fresh = initial;
            fresh["sessionUpdate"] = json!("tool_call_update");
            for (index, change) in [
                json!({"kind":"edit"}),
                json!({"locations":[{"path":"elsewhere"}]}),
                json!({"rawInput":{"path":"elsewhere"}}),
            ]
            .into_iter()
            .enumerate()
            {
                let mut changed = change.clone();
                changed["sessionUpdate"] = json!("tool_call_update");
                changed["toolCallId"] = json!("run");
                send(&mut peer, notice(changed)).await;
                for (n, fields) in [json!({}), change].into_iter().enumerate() {
                    let id = json!(index * 2 + n);
                    let mut request = permission(id.clone());
                    request["params"]["toolCall"] = fields;
                    request["params"]["toolCall"]["toolCallId"] = json!("run");
                    send(&mut peer, request).await;
                    assert_eq!(read(&mut peer).await, answer(id, None));
                    send(&mut peer, notice(fresh.clone())).await;
                }
            }
            for status in ["completed", "failed", "unknown"] {
                let mut request = permission(json!(status));
                request["params"]["toolCall"]["status"] = json!(status);
                send(&mut peer, request).await;
                assert_eq!(read(&mut peer).await, answer(json!(status), None));
            }
            send(&mut peer, result(3, json!({"stopReason":"end_turn"}))).await;
        }
    );
    assert_eq!(turn.unwrap().stop, Stop::EndTurn);
    assert_eq!(withheld, 9);
    no_more(session, peer).await;
}
