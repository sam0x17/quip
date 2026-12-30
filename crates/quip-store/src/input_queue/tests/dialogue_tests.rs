use super::*;

#[test]
fn observer_terminal_receipt_survives_reopening_without_ending_interventions() {
    for (kind, complete) in [(OBSERVER_KIND, false), (OBSERVER_FINAL_KIND, true)] {
        let mut chat = Running::new();
        let id = NodeId::new();
        let request = CommandRequest::new(Command::AppendNode {
            session_id: chat.session_id,
            branch_id: chat.branch_id,
            expected_revision: 1,
            id,
            payload: NodePayload::CustomMessage {
                kind: kind.into(),
                display: true,
                content: vec![ContentBlock::text("Observer: Review the first request.")],
            },
            lease: Some(chat.lease),
            consume_mail: None,
        });
        chat.store.execute(&request, 5).unwrap();
        chat.store = Store::open(chat._root.path().join("journal.sqlite3")).unwrap();
        assert_eq!(
            chat.store
                .get_run(chat.lease.run_id)
                .unwrap()
                .final_response,
            complete.then_some(id)
        );
        assert_eq!(
            foreign_custom_kind(kind.to_owned()),
            format!("foreign:{kind}")
        );
    }
}

fn start(chat: &mut Running) -> ToolInvocationId {
    let lease = chat.lease;
    let id = ToolInvocationId::new();
    let call = "slow";
    let args = serde_json::json!({});
    let mut message = Message::text(Role::Assistant, "Checking");
    message
        .content
        .push(ContentBlock::tool_call(call, "read", args.clone()));
    for command in [
        Command::AppendNode {
            session_id: chat.session_id,
            branch_id: chat.branch_id,
            expected_revision: 1,
            id: NodeId::new(),
            payload: NodePayload::Message(message),
            lease: Some(lease),
            consume_mail: None,
        },
        Command::PrepareTool {
            lease,
            id,
            call_id: call.into(),
            name: "read".into(),
            arguments: args,
            effect: EffectKind::ReadOnly,
        },
        Command::StartTool { lease, id },
    ] {
        chat.store
            .execute(&CommandRequest::new(command), 3)
            .unwrap();
    }
    id
}

fn finish(chat: &mut Running, id: ToolInvocationId) {
    let settle = Command::SettleToolAndAppend {
        lease: chat.lease,
        id,
        outcome: ToolOutcome {
            content: vec![ContentBlock::text("actual result")],
            is_error: false,
            structured_content: serde_json::Value::Null,
        },
        expected_revision: 2,
        node_id: NodeId::new(),
    };
    chat.store.execute(&CommandRequest::new(settle), 8).unwrap();
}

fn previews(chat: &Running) -> Vec<Option<String>> {
    chat.store
        .queued_inputs(chat.session_id, chat.branch_id)
        .unwrap()
        .into_iter()
        .map(|row| row.reply_during_tool)
        .collect()
}

#[test]
fn an_observer_question_gets_a_separate_receipt_during_a_tool() {
    let mut chat = Running::new();
    let tool = start(&mut chat);
    let lease = chat.lease;
    let mode = all(u64::MAX);
    let first = chat.queue(QueuedInputKind::Steering, "First");
    let question = chat.queue(QueuedInputKind::Steering, "/observer Ready?");
    let last = chat.queue(QueuedInputKind::Steering, "Last");
    let next = |chat: &Running| {
        chat.store
            .tool_dialogue(lease, tool, mode)
            .unwrap()
            .unwrap()
    };
    let batch = next(&chat);
    assert!(!batch.asks_observer());
    assert_eq!(batch.pending, [(first, Message::text(Role::User, "First"))]);
    // A matching prefix can occur in an ordinary assistant's reply. Its
    // role cannot be promoted, either here or after reopening the journal.
    let ordinary = Message::text(Role::Assistant, "Observer: Quoted");
    let note = Message::text(Role::User, "Observer: Still waiting.");
    assert!(
        chat.store
            .answer_during_tool(lease, tool, mode, &batch.inputs, &note, 4)
            .is_err()
    );
    assert!(
        chat.store
            .answer_during_tool(lease, tool, mode, &batch.inputs, &ordinary, 4)
            .unwrap()
    );
    let batch = next(&chat);
    assert!(batch.asks_observer());
    assert_eq!(
        batch.pending,
        [(question, Message::text(Role::User, "/observer Ready?"))]
    );
    assert!(batch.observer_replies.is_empty());
    assert!(
        chat.store
            .answer_during_tool(lease, tool, mode, &batch.inputs, &ordinary, 5)
            .is_err()
    );
    assert!(
        chat.store
            .answer_during_tool(lease, tool, mode, &batch.inputs, &note, 5)
            .unwrap()
    );
    assert!(
        !chat
            .store
            .answer_during_tool(lease, tool, mode, &batch.inputs, &note, 6)
            .unwrap()
    );
    assert_eq!(
        previews(&chat),
        [
            Some("Observer: Quoted".into()),
            Some("Observer: Still waiting.".into()),
            None
        ]
    );
    let answered = chat
        .store
        .queued_inputs(chat.session_id, chat.branch_id)
        .unwrap();
    assert_eq!(
        answered
            .iter()
            .map(|row| row.observer_reply)
            .collect::<Vec<_>>(),
        [false, true, false]
    );
    chat.store = Store::open(chat._root.path().join("journal.sqlite3")).unwrap();
    assert_eq!(
        chat.store
            .queued_inputs(chat.session_id, chat.branch_id)
            .unwrap(),
        answered
    );
    let batch = next(&chat);
    assert_eq!(batch.observer_replies, [3]);
    assert_eq!(batch.exchanges[1], ordinary);
    assert_eq!(batch.exchanges[3], note);
    assert_eq!(batch.pending, [(last, Message::text(Role::User, "Last"))]);
    assert_eq!(chat.store.get_tool(tool).unwrap().state, ToolState::Started);
    finish(&mut chat, tool);
    assert!(matches!(
        chat.advance(InputBoundary::Request, mode),
        InputAdvance::Appended
    ));
    let mut history = chat.store.read_branch(chat.branch_id, None, 100).unwrap();
    history.reverse();
    assert_eq!(history[4].payload, NodePayload::Message(ordinary));
    assert_eq!(history[5].id, question);
    assert_eq!(
        history[6].payload,
        NodePayload::CustomMessage {
            kind: OBSERVER_KIND.into(),
            display: true,
            content: note.content,
        }
    );
    assert_eq!(history.last().unwrap().id, last);
    assert!(chat.queued().is_empty());
}

#[test]
fn all_mode_keeps_steering_and_follow_ups_in_order_around_observer_questions() {
    let mut chat = Running::new();
    let mode = all(u64::MAX);
    let later = chat.queue(QueuedInputKind::FollowUp, "/observer And now?");
    let end = chat.queue(QueuedInputKind::FollowUp, "End");
    let one = chat.queue(QueuedInputKind::Steering, "One");
    let two = chat.queue(QueuedInputKind::Steering, "Two");
    let question = chat.queue(QueuedInputKind::Steering, " /observer   Ready?");
    let three = chat.queue(QueuedInputKind::Steering, "Three");
    for (boundary, expected) in [
        (InputBoundary::Steering(one), vec![one, two]),
        (InputBoundary::Request, vec![question]),
        (InputBoundary::Final, vec![three]),
        (InputBoundary::Final, vec![later]),
        (InputBoundary::Final, vec![end]),
    ] {
        let before = chat.delivered().len();
        assert!(matches!(
            chat.advance(boundary, mode),
            InputAdvance::Appended
        ));
        let delivered = chat
            .delivered()
            .into_iter()
            .skip(before)
            .map(|(id, _)| id)
            .collect::<Vec<_>>();
        assert_eq!(delivered, expected);
    }
    assert!(chat.queued().is_empty());
}

#[test]
fn replies_survive_reopen_and_follow_the_actual_result_once() {
    let mut chat = Running::new();
    let tool = start(&mut chat);
    let lease = chat.lease;
    let first = chat.queue(QueuedInputKind::Steering, "one");
    let second = chat.queue(QueuedInputKind::Steering, "two");
    let third = chat.queue(QueuedInputKind::Steering, "three");
    chat.queue(QueuedInputKind::FollowUp, "later");
    let mode = all(6);
    let snapshot = chat
        .store
        .tool_dialogue(lease, tool, mode)
        .unwrap()
        .unwrap();
    assert!(snapshot.exchanges.is_empty());
    assert_eq!(
        snapshot.pending,
        [
            (first, Message::text(Role::User, "one")),
            (second, Message::text(Role::User, "two")),
        ]
    );
    let before = chat.queue_changes();
    assert!(chat.store.has_unanswered_steering(chat.branch_id).unwrap());
    let mut reply = Message::text(Role::Assistant, "Still checking");
    reply.model = Some("model".into());
    reply.usage = Some(TokenUsage {
        output: 7,
        ..Default::default()
    });
    assert!(
        chat.store
            .answer_during_tool(lease, tool, mode, &snapshot.inputs, &reply, 4)
            .unwrap()
    );
    assert!(
        !chat
            .store
            .answer_during_tool(lease, tool, mode, &snapshot.inputs, &reply, 4)
            .unwrap()
    );
    assert_eq!(chat.queue_changes(), before + 1);
    assert_eq!(
        previews(&chat),
        [
            Some(String::new()),
            Some("Still checking".into()),
            None,
            None
        ]
    );
    assert_eq!(
        chat.store
            .get_branch(chat.branch_id)
            .unwrap()
            .context_revision,
        2
    );
    assert_eq!(chat.store.get_tool(tool).unwrap().state, ToolState::Started);
    assert!(chat.store.advance_input(lease, false, 5).is_err());
    chat.store = Store::open(chat._root.path().join("journal.sqlite3")).unwrap();
    let snapshot = chat
        .store
        .tool_dialogue(lease, tool, mode)
        .unwrap()
        .unwrap();
    assert_eq!(
        snapshot.exchanges,
        [
            Message::text(Role::User, "one"),
            Message::text(Role::User, "two"),
            reply.clone(),
        ]
    );
    assert_eq!(
        snapshot.pending,
        [(third, Message::text(Role::User, "three"))]
    );
    let more = Message::text(Role::Assistant, "No result yet");
    assert!(
        chat.store
            .answer_during_tool(lease, tool, mode, &snapshot.inputs, &more, 6)
            .unwrap()
    );
    assert!(
        chat.store
            .tool_dialogue(lease, tool, mode)
            .unwrap()
            .is_none()
    );
    assert!(!chat.store.has_unanswered_steering(chat.branch_id).unwrap());
    assert!(chat.store.has_queued_steering(chat.branch_id).unwrap());
    finish(&mut chat, tool);
    assert!(matches!(
        chat.advance(InputBoundary::Request, QueueDelivery::default()),
        InputAdvance::Appended
    ));
    assert!(matches!(
        chat.advance(InputBoundary::Request, mode),
        InputAdvance::Empty
    ));
    assert_eq!(chat.queued(), ["later"]);
    assert_eq!(
        chat.store.get_run(lease.run_id).unwrap().final_response,
        None
    );
    let mut history = chat.store.read_branch(chat.branch_id, None, 100).unwrap();
    history.reverse();
    assert_eq!(history.len(), 9);
    assert!(matches!(&history[2].payload, NodePayload::Message(m) if m.role == Role::Tool));
    assert_eq!(
        [history[3].id, history[4].id, history[6].id],
        [first, second, third]
    );
    assert_eq!(history[5].payload, NodePayload::Message(reply));
    assert_eq!(history[7].payload, NodePayload::Message(more));
    assert!(
        matches!(&history[8].payload, NodePayload::CustomMessage { kind, display: false, .. } if kind == TOOL_DIALOGUE_CONTINUE)
    );
}

#[test]
fn reply_loses_to_changed_batch_edit_pause_and_tool_completion() {
    let mut chat = Running::new();
    let tool = start(&mut chat);
    let lease = chat.lease;
    let mode = all(1024);
    let reply = Message::text(Role::Assistant, "Waiting");
    let first = chat.queue(QueuedInputKind::Steering, "first");
    let other = chat.queue(QueuedInputKind::Steering, "other");
    let stale = RunLease {
        epoch: lease.epoch + 1,
        ..lease
    };
    let original = chat
        .store
        .tool_dialogue(lease, tool, mode)
        .unwrap()
        .unwrap()
        .inputs;
    let mut edited = original.clone();
    edited[0].text = "replacement".into();
    for (attempt, invocation, inputs) in [
        (stale, tool, &original[..]),
        (lease, ToolInvocationId::new(), &original),
        (lease, tool, &original[1..]),
        (lease, tool, &edited),
    ] {
        assert!(
            !chat
                .store
                .answer_during_tool(attempt, invocation, mode, inputs, &reply, 4)
                .unwrap()
        );
    }
    let take = |id| {
        CommandRequest::new(Command::TakeQueuedInput {
            session_id: chat.session_id,
            branch_id: chat.branch_id,
            id,
            max_bytes: 256,
        })
    };
    chat.store.execute(&take(first), 5).unwrap();
    assert!(
        !chat
            .store
            .answer_during_tool(lease, tool, mode, &original, &reply, 6)
            .unwrap()
    );
    assert!(
        chat.store
            .answer_during_tool(lease, tool, mode, &original[1..], &reply, 6)
            .unwrap()
    );
    assert!(matches!(
        chat.store.execute(&take(other), 6),
        Err(StoreError::Conflict(_))
    ));
    let later = chat.queue(QueuedInputKind::Steering, "later");
    let pending = chat
        .store
        .tool_dialogue(lease, tool, mode)
        .unwrap()
        .unwrap()
        .inputs;
    chat.store
        .execute(&CommandRequest::new(Command::RequestRunPause { lease }), 7)
        .unwrap();
    assert!(
        !chat
            .store
            .answer_during_tool(lease, tool, mode, &pending, &reply, 7)
            .unwrap()
    );
    let restore = CommandRequest::new(Command::TakePausedInputs {
        session_id: chat.session_id,
        branch_id: chat.branch_id,
        lease,
        max_bytes: 256,
    });
    assert!(matches!(
        chat.store.execute(&restore, 7).unwrap().result,
        CommandResult::TakenInputs(items) if items.len() == 1 && items[0].id == later
    ));
    assert_eq!(chat.queued(), ["other"]);

    let mut chat = Running::new();
    let tool = start(&mut chat);
    chat.queue(QueuedInputKind::Steering, "late");
    let pending = chat
        .store
        .tool_dialogue(chat.lease, tool, mode)
        .unwrap()
        .unwrap()
        .inputs;
    finish(&mut chat, tool);
    assert!(
        !chat
            .store
            .answer_during_tool(chat.lease, tool, mode, &pending, &reply, 9)
            .unwrap()
    );
    assert_eq!(previews(&chat), [None]);
}

#[test]
fn invalid_and_oversized_replies_leave_the_whole_batch_editable() {
    let mut chat = Running::new();
    let tool = start(&mut chat);
    chat.queue(QueuedInputKind::Steering, "first");
    chat.queue(
        QueuedInputKind::Steering,
        &"x".repeat(QUEUE_RECORD_BUDGET - 4096),
    );
    let pending = chat
        .store
        .tool_dialogue(chat.lease, tool, all(u64::MAX))
        .unwrap()
        .unwrap()
        .inputs;
    let changes = chat.queue_changes();
    let mut call = Message::text(Role::Assistant, "ok");
    call.content.push(ContentBlock::tool_call(
        "call",
        "read",
        serde_json::Value::Null,
    ));
    for invalid in [
        Message::text(Role::User, "wrong role"),
        Message::text(Role::Assistant, " "),
        Message::text(Role::Assistant, "é".repeat(4097)),
        call,
    ] {
        assert!(matches!(
            chat.store
                .answer_during_tool(chat.lease, tool, all(u64::MAX), &pending, &invalid, 5),
            Err(StoreError::Invalid(_))
        ));
    }
    let large = Message::text(Role::Assistant, "\"".repeat(8192));
    assert!(
        !chat
            .store
            .answer_during_tool(chat.lease, tool, all(u64::MAX), &pending, &large, 6)
            .unwrap()
    );
    assert_eq!(previews(&chat), [None, None]);
    assert_eq!(chat.queue_changes(), changes);
}

#[test]
fn retyping_after_interruption_preserves_the_earlier_exchange() {
    let (mut chat, _) = legacy_goal_queue();
    let tool = start(&mut chat);
    let mode = QueueDelivery::default();
    let pending = chat
        .store
        .tool_dialogue(chat.lease, tool, mode)
        .unwrap()
        .unwrap()
        .inputs;
    let first = pending[0].id;
    let reply = Message::text(Role::Assistant, "Working");
    assert!(
        chat.store
            .answer_during_tool(chat.lease, tool, mode, &pending, &reply, 4)
            .unwrap()
    );
    assert_eq!(
        retyped_steering(
            &chat.store.connection,
            chat.session_id,
            chat.branch_id,
            &Message::text(Role::User, "shared")
        )
        .unwrap(),
        None
    );
    chat.store.recover_interrupted(5).unwrap();
    let stopped = chat.store.get_run(chat.lease.run_id).unwrap();
    let next = CommandRequest::new(Command::BeginTurn {
        id: RunId::new(),
        session_id: chat.session_id,
        branch_id: chat.branch_id,
        expected_revision: 2,
        user_node_id: NodeId::new(),
        message: Message::text(Role::User, "shared"),
        from_queue: None,
        supersede: Some(stopped.lease()),
    });
    chat.store.execute(&next, 6).unwrap();
    assert_eq!(chat.queued(), ["goal"]);
    let users = chat.delivered();
    assert_eq!(users.len(), 2);
    assert_eq!(users[0], (first, "shared".into()));
    assert_eq!(users[1].1, "shared");
    let history = chat.store.read_branch(chat.branch_id, None, 100).unwrap();
    assert_eq!(history[2].payload, NodePayload::Message(reply));
}

#[test]
fn observer_questions_stay_separate_when_a_new_prompt_replaces_a_stopped_turn() {
    for interrupted in [false, true] {
        let mut chat = Running::new();
        let first = chat.queue(QueuedInputKind::Steering, "first");
        let question = chat.queue(QueuedInputKind::Steering, " /observer Status?");
        let last = chat.queue(QueuedInputKind::FollowUp, "last");
        let later = chat.queue(QueuedInputKind::FollowUp, "/observer Done?");
        if interrupted {
            chat.store.recover_interrupted(4).unwrap();
        } else {
            let block = CommandRequest::new(Command::SetRunState {
                lease: chat.lease,
                state: RunState::Blocked,
                reason: Some("model unavailable".into()),
            });
            chat.store.execute(&block, 4).unwrap();
        }
        let stopped = chat.store.get_run(chat.lease.run_id).unwrap();
        let prompt = NodeId::new();
        let request = CommandRequest::new(Command::BeginTurn {
            id: RunId::new(),
            session_id: chat.session_id,
            branch_id: chat.branch_id,
            expected_revision: chat
                .store
                .get_branch(chat.branch_id)
                .unwrap()
                .context_revision,
            user_node_id: prompt,
            message: Message::text(
                Role::User,
                if interrupted { "/observer Now?" } else { "new" },
            ),
            from_queue: None,
            supersede: Some(stopped.lease()),
        });
        let changes = chat.queue_changes();
        let receipt = chat.store.execute(&request, 5).unwrap();
        assert_eq!(chat.queue_changes(), changes + usize::from(!interrupted));
        chat.store = Store::open(chat._root.path().join("journal.sqlite3")).unwrap();
        assert_eq!(chat.store.execute(&request, 6).unwrap(), receipt);
        let CommandResult::Run(run) = receipt.result else {
            unreachable!()
        };
        chat.lease = run.lease();
        let ids = |chat: &Running| {
            chat.delivered()
                .into_iter()
                .map(|(id, _)| id)
                .collect::<Vec<_>>()
        };
        let (mut expected, pending) = if interrupted {
            (vec![prompt], vec![first, question, last, later])
        } else {
            (vec![first, last, prompt], vec![question, later])
        };
        assert_eq!(ids(&chat), expected);
        for id in pending {
            assert!(matches!(
                chat.advance(InputBoundary::Final, all(u64::MAX)),
                InputAdvance::Appended
            ));
            expected.push(id);
            assert_eq!(ids(&chat), expected);
        }
        assert!(chat.queued().is_empty());
    }
}
