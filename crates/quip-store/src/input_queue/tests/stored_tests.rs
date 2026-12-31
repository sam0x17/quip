use super::*;
use std::sync::Arc;

fn stored(blobs: &BlobStore, text: &str) -> QueuedBody {
    let source = blobs
        .put(text.as_bytes(), "text/plain", MAX_STORED_TEXT_BYTES as u64)
        .unwrap();
    QueuedBody::Stored {
        source: Box::new(source),
        preview: QueuedBody::preview(text),
    }
}

fn command(chat: &Running, text: QueuedBody, expanded: Option<QueuedBody>) -> CommandRequest {
    CommandRequest::new(Command::QueueInput {
        session_id: chat.session_id,
        branch_id: chat.branch_id,
        lease: chat.lease,
        input: QueuedInput {
            id: NodeId::new(),
            kind: QueuedInputKind::Steering,
            text,
            expanded,
            attachments: Vec::new(),
        },
    })
}

#[test]
fn queued_images_come_from_each_draft_even_when_labels_and_blobs_are_unavailable() {
    let mut chat = Running::new();
    let blobs = Arc::new(BlobStore::in_memory());
    chat.store.set_queue_blobs(blobs.clone());
    let text = format!(
        "{} 0.png 1.jpg 2.gif 3.webp 4.png notes.txt",
        "x".repeat(300)
    );
    let mut request = command(&chat, stored(&blobs, &text), None);
    let Command::QueueInput { input, .. } = &mut request.command else {
        unreachable!()
    };
    for (label, media) in [
        ("0.png", "image/png"),
        ("1.jpg", "image/jpeg"),
        ("2.gif", "image/gif"),
        ("3.webp", "image/webp"),
        ("4.png", "image/png"),
        ("notes.txt", "text/plain"),
    ] {
        input.attachments.push(InputAttachment {
            label: label.into(),
            source: blobs.put(label.as_bytes(), media, 32).unwrap(),
        });
    }
    let images = input.attachments[1..5]
        .iter()
        .map(|file| file.source.clone())
        .collect::<Vec<_>>();
    let original = (input.id, input.clone().into_message().unwrap());
    chat.store.execute(&request, 3).unwrap();
    let plain = chat.queue(QueuedInputKind::FollowUp, "4.png");
    let before = chat.store.last_event_sequence().unwrap();
    chat.store.set_queue_blobs(Arc::new(BlobStore::in_memory()));
    assert!(
        chat.store
            .queued_inputs(SessionId::new(), chat.branch_id)
            .is_err()
    );
    let previews = chat
        .store
        .queued_inputs(chat.session_id, chat.branch_id)
        .unwrap();
    assert_eq!(previews.len(), 2);
    assert_eq!(previews[0].id, Some(original.0));
    assert_eq!(previews[0].preview, QueuedBody::preview(&text));
    assert_eq!(previews[0].images, images);
    assert_eq!(previews[1].id, Some(plain));
    assert!(previews[1].images.is_empty());
    assert_eq!(chat.store.last_event_sequence().unwrap(), before);

    chat.store.set_queue_blobs(blobs);
    assert!(matches!(
        chat.advance(InputBoundary::Final, all(u64::MAX)),
        InputAdvance::Appended
    ));
    assert_eq!(
        chat.delivered_messages(),
        [original, (plain, Message::text(Role::User, "4.png"))]
    );
    assert!(chat.queued().is_empty());
}

#[test]
fn a_stored_input_checks_the_whole_body_and_refuses_forged_metadata_before_migration() {
    let mut chat = Running::new();
    let blobs = Arc::new(BlobStore::in_memory());
    chat.store.set_queue_blobs(blobs.clone());
    let text = format!("{} label.txt", "λ".repeat(512));
    let valid = stored(&blobs, &text);
    let before = schema::version(&chat.store.connection).unwrap();
    for field in ["preview", "length", "digest", "media", "zero", "huge"] {
        let mut body = valid.clone();
        let QueuedBody::Stored { source, preview } = &mut body else {
            unreachable!()
        };
        match field {
            "preview" => {
                let _ = preview.pop();
            }
            "length" => source.byte_length -= 1,
            "digest" => source.sha256 = "f".repeat(64),
            "media" => source.media_type = "image/png".into(),
            "zero" => source.byte_length = 0,
            "huge" => source.byte_length = u64::MAX,
            _ => unreachable!(),
        }
        let request = command(&chat, body, None);
        assert!(chat.store.execute(&request, 3).is_err(), "{field}");
    }
    for invalid in [
        stored(&blobs, " \n  "),
        stored(&blobs, "draft\0body"),
        QueuedBody::Restored {
            text_base64: "not a submitted draft".into(),
        },
    ] {
        let request = command(&chat, valid.clone(), Some(invalid));
        assert!(chat.store.execute(&request, 3).is_err());
    }
    assert_eq!(schema::version(&chat.store.connection).unwrap(), before);
    assert!(chat.queued().is_empty());
    let mut request = command(&chat, valid, None);
    let Command::QueueInput { input, .. } = &mut request.command else {
        unreachable!()
    };
    input.attachments.push(InputAttachment {
        label: "label.txt".into(),
        source: blobs.put(&b"contents"[..], "text/plain", 8).unwrap(),
    });
    chat.store.execute(&request, 3).unwrap();
    assert_eq!(chat.queued(), [QueuedBody::preview(&text)]);
    assert!(matches!(
        schema::validate(&chat.store.connection, schema::GOAL_INPUTS_SCHEMA_VERSION),
        Err(StoreError::UnsupportedSchema {
            found: schema::QUEUED_BODIES_SCHEMA_VERSION,
            ..
        })
    ));
}

#[test]
fn a_missing_blob_rolls_back_both_take_and_delivery_then_delivers_the_frozen_body_once() {
    let mut chat = Running::new();
    let blobs = Arc::new(BlobStore::in_memory());
    chat.store.set_queue_blobs(blobs.clone());
    let draft = "/review large file";
    let expanded = stored(&blobs, &"λ".repeat(1 << 20));
    let request = command(&chat, draft.into(), Some(expanded.clone()));
    chat.store.execute(&request, 3).unwrap();
    let take = CommandRequest::new(Command::TakeQueuedInputs {
        session_id: chat.session_id,
        branch_id: chat.branch_id,
        max_bytes: draft.len(),
    });
    chat.store.set_queue_blobs(Arc::new(BlobStore::in_memory()));
    assert!(chat.store.execute(&take, 4).is_err());
    assert!(chat.store.replay_command(&take).unwrap().is_none());
    assert!(chat.store.advance_input(chat.lease, false, 5).is_err());
    assert_eq!(chat.queued(), [draft]);
    chat.store.set_queue_blobs(blobs);
    chat.queue(QueuedInputKind::Steering, "later");
    assert!(matches!(
        chat.advance(InputBoundary::Request, all(1024)),
        InputAdvance::Appended
    ));
    assert_eq!(chat.queued(), ["later"]);
    let messages = chat.delivered_messages();
    assert_eq!(messages.len(), 1);
    let QueuedBody::Stored { source, preview } = expanded else {
        unreachable!()
    };
    assert!(matches!(messages[0].1.content.as_slice(),
        [ContentBlock::TextBlob {source: actual, preview: visible, kind: TextBlobKind::Text, ..}]
        if *source == *actual && *visible == preview));
    chat.store.execute(&request, 11).unwrap();
    assert_eq!(chat.queued(), ["later"]);
}

#[test]
fn a_missing_attachment_rolls_back_the_whole_mixed_final_delivery() {
    let mut chat = Running::new();
    let blobs = Arc::new(BlobStore::in_memory());
    chat.store.set_queue_blobs(blobs.clone());
    let attachment = InputAttachment {
        label: "notes.txt".into(),
        source: blobs.put(&b"contents"[..], "text/plain", 8).unwrap(),
    };
    let later = chat.queue(QueuedInputKind::FollowUp, "later");
    let first = chat.queue(QueuedInputKind::Steering, "first");
    let last = chat.queue_with(
        QueuedInputKind::FollowUp,
        "read notes.txt",
        vec![attachment.clone()],
    );
    let second = chat.queue(QueuedInputKind::Steering, "second");
    let pending = chat.queued();
    assert_eq!(pending, ["first", "second", "later", "read notes.txt"]);
    let before = chat.store.last_event_sequence().unwrap();
    let branch = chat.store.get_branch(chat.branch_id).unwrap();
    chat.store.set_queue_blobs(Arc::new(BlobStore::in_memory()));
    let result = chat
        .store
        .advance_input_with(chat.lease, InputBoundary::Final, all(u64::MAX), 4);
    assert!(matches!(
        result,
        Err(StoreError::Invalid(message))
            if message.contains("queued attachment") && message.contains("reattach")
    ));
    assert_eq!(chat.store.last_event_sequence().unwrap(), before);
    assert_eq!(chat.store.get_branch(chat.branch_id).unwrap(), branch);
    assert_eq!(chat.queued(), pending);
    assert!(chat.delivered_messages().is_empty());

    chat.store.set_queue_blobs(blobs);
    assert!(matches!(
        chat.advance(InputBoundary::Final, all(u64::MAX)),
        InputAdvance::Appended
    ));
    assert!(chat.queued().is_empty());
    let mut attached = Message::text(Role::User, "read notes.txt");
    attached.content.push(attachment.block());
    assert_eq!(
        chat.delivered_messages(),
        [
            (first, Message::text(Role::User, "first")),
            (second, Message::text(Role::User, "second")),
            (later, Message::text(Role::User, "later")),
            (last, attached),
        ]
    );
    let events = chat.store.read_events(before, 10).unwrap();
    assert_eq!(events.len(), 5);
    for (event, id) in events.iter().zip([first, second, later, last]) {
        assert!(matches!(&event.event, Event::NodeAppended { node, .. } if node.id == id));
    }
    assert!(matches!(
        events[4].event,
        Event::InputQueueChanged { branch_id } if branch_id == chat.branch_id
    ));
}

#[test]
fn replacing_a_blocked_turn_delivers_pending_messages_before_the_new_prompt_once() {
    let mut chat = Running::new();
    let blobs = Arc::new(BlobStore::in_memory());
    chat.store.set_queue_blobs(blobs.clone());
    let first = chat.queue(QueuedInputKind::FollowUp, "one");
    let mut queued = command(
        &chat,
        "/review chart.png".into(),
        Some(stored(&blobs, &"λ".repeat(512))),
    );
    let Command::QueueInput { input, .. } = &mut queued.command else {
        unreachable!()
    };
    input.attachments.push(InputAttachment {
        label: "chart.png".into(),
        source: blobs.put(&b"chart"[..], "image/png", 5).unwrap(),
    });
    let steering = (input.id, input.clone().into_message().unwrap());
    chat.store.execute(&queued, 3).unwrap();
    let second = chat.queue(QueuedInputKind::FollowUp, "two");
    let pending = chat.queued();
    assert_eq!(pending, ["/review chart.png", "one", "two"]);
    let block = CommandRequest::new(Command::SetRunState {
        lease: chat.lease,
        state: RunState::Blocked,
        reason: Some("model unavailable".into()),
    });
    let CommandResult::Run(blocked) = chat.store.execute(&block, 4).unwrap().result else {
        unreachable!()
    };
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
        message: Message::text(Role::User, "three"),
        from_queue: None,
        supersede: Some(blocked.lease()),
    });
    let before = chat.store.last_event_sequence().unwrap();
    let changes = chat.queue_changes();
    chat.store.set_queue_blobs(Arc::new(BlobStore::in_memory()));
    assert!(chat.store.execute(&request, 5).is_err());
    assert!(chat.store.replay_command(&request).unwrap().is_none());
    let missing_image = Arc::new(BlobStore::in_memory());
    stored(&missing_image, &"λ".repeat(512));
    chat.store.set_queue_blobs(missing_image);
    assert!(matches!(
        chat.store.execute(&request, 5),
        Err(StoreError::Invalid(message)) if message.contains("queued attachment")
    ));
    chat.store.set_queue_blobs(blobs);
    // A collision on the last append rolls back the whole queue and run.
    let mut collision = request.clone();
    if let Command::BeginTurn { user_node_id, .. } = &mut collision.command {
        *user_node_id = second;
    }
    assert!(matches!(
        chat.store.execute(&collision, 6),
        Err(StoreError::Conflict(_))
    ));
    assert_eq!(chat.store.last_event_sequence().unwrap(), before);
    assert_eq!(chat.store.get_run(blocked.id).unwrap(), blocked);
    assert!(chat.delivered_messages().is_empty());
    assert_eq!(chat.queued(), pending);

    let receipt = chat.store.execute(&request, 7).unwrap();
    let CommandResult::Run(run) = &receipt.result else {
        unreachable!()
    };
    assert_eq!(
        chat.store.active_run(chat.session_id).unwrap().as_ref(),
        Some(run)
    );
    assert_eq!(
        chat.store.get_run(blocked.id).unwrap().state,
        RunState::Cancelled
    );
    assert_eq!(chat.queue_changes(), changes + 1);
    assert!(chat.queued().is_empty());
    assert_eq!(
        chat.delivered_messages(),
        [
            steering,
            (first, Message::text(Role::User, "one")),
            (second, Message::text(Role::User, "two")),
            (prompt, Message::text(Role::User, "three")),
        ]
    );
    chat.lease = run.lease();
    chat.queue(QueuedInputKind::Steering, "later");
    let after = chat.store.last_event_sequence().unwrap();
    assert_eq!(chat.store.execute(&request, 8).unwrap(), receipt);
    assert_eq!(chat.store.last_event_sequence().unwrap(), after);
    assert_eq!(chat.queued(), ["later"]);
}

#[test]
fn restoration_counts_real_bytes_and_separators_and_keeps_the_receipt_compact() {
    let mut chat = Running::new();
    let blobs = Arc::new(BlobStore::in_memory());
    chat.store.set_queue_blobs(blobs.clone());
    let text = "λ".repeat(1 << 20);
    let body = stored(&blobs, &text);
    let request = command(&chat, body.clone(), None);
    chat.store.execute(&request, 3).unwrap();
    let extra = command(&chat, body.clone(), Some(stored(&blobs, "z")));
    assert!(matches!(
        chat.store.execute(&extra, 4),
        Err(StoreError::Busy(_))
    ));
    chat.queue(QueuedInputKind::FollowUp, "next");
    let take = |max_bytes| {
        CommandRequest::new(Command::TakeQueuedInputs {
            session_id: chat.session_id,
            branch_id: chat.branch_id,
            max_bytes,
        })
    };
    let required = text.len() + 2 + 4;
    assert!(chat.store.execute(&take(required - 1), 5).is_err());
    assert_eq!(chat.queued().len(), 2);
    let request = take(required);
    let outcome = chat.store.execute(&request, 6).unwrap();
    let CommandResult::TakenInputs(items) = &outcome.result else {
        unreachable!()
    };
    assert_eq!(items[0].text.complete(), Some(text.as_str()));
    assert_eq!(items[1].text.complete(), Some("next"));
    let bytes: u32 = chat
        .store
        .connection
        .query_row(
            "SELECT length(CAST(outcome AS BLOB)) FROM commands WHERE id = ?1",
            [request.id.to_string()],
            |row| row.get(0),
        )
        .unwrap();
    assert!(bytes < 4096);
    assert!(chat.store.replay_command(&request).unwrap().unwrap() == outcome);
    // Goal transactions consult the same receipt path before deciding
    // whether to apply an operation. Inspect it, then abort the inspection.
    let inspected =
        chat.store
            .execute_goal_operation(&blobs, CommandId::new(), &"check", 7, |tx| {
                assert!(tx.replay_command(&request)?.unwrap() == outcome);
                Err(StoreError::Conflict("inspection".into()))
            });
    assert!(matches!(inspected, Err(StoreError::Conflict(reason)) if reason == "inspection"));
    chat.queue(QueuedInputKind::Steering, "new");
    assert!(chat.store.execute(&request, 7).unwrap() == outcome);
    assert_eq!(chat.queued(), ["new"]);
}
