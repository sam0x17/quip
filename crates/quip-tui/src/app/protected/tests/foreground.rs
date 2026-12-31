use super::*;

// The select loop polls once per readiness notification. A partial
// frame must yield to ordinary deadlines without losing its bytes.
async fn readable(t: &mut Fixture) -> bool {
    t.source.prepare(&mut t.app).unwrap();
    timeout(Duration::from_secs(2), t.source.wait())
        .await
        .unwrap()
        .unwrap();
    let (quit, dirty) = t
        .source
        .dispatch_ready(&mut t.app, &t.actions, &mut t.schedule)
        .await
        .unwrap();
    assert!(!quit);
    assert!(t.received.try_recv().is_err());
    assert!(!t.app.editor.text().contains(MARKER));
    dirty
}

fn fixture() -> Fixture {
    let mut t = Fixture::new(crate::app::tests::attached());
    t.draw(100, true);
    t
}

#[tokio::test]
async fn a_key_after_approval_belongs_to_the_old_view_until_a_drained_chat_frame() {
    let mut t = fixture();
    t.source.awaiting_chat = true;
    t.write(b"unexpected\r");
    assert!(t.source.input.ready().unwrap());
    let result = std::future::poll_fn(|cx| {
        use std::future::Future;
        std::task::Poll::Ready(std::pin::pin!(t.source.activity()).as_mut().poll(cx))
    })
    .await;
    assert!(result.is_pending());
    t.draw(100, true);
    assert!(t.app.protected.feedback().is_some_and(Feedback::blocked));
    readable(&mut t).await;
    assert!(t.app.editor.is_empty());
    assert!(t.received.try_recv().is_err());
}

#[tokio::test]
async fn an_unused_value_expires_even_if_the_review_connection_does_not_respond() {
    let mut t = fixture();
    t.write(b"\x1b[200~secret`synthetic-value`\x1b[201~");
    t.step().await;
    let Reading::Edit(edit) = t
        .source
        .input
        .next(t.source.generation, true, &t.app.editor, &t.app.keymap)
        .await
        .unwrap()
    else {
        panic!("expected a sealed edit")
    };
    let deadline = Instant::now() + Duration::from_millis(40);
    t.app
        .protected
        .field
        .apply(&mut t.app.editor, edit, deadline)
        .unwrap();
    assert!(t.app.protected.field.live());
    let stalled = std::future::pending::<()>();
    let wait = live::while_reviewing(&mut t.app.protected.field, stalled);
    assert!(timeout(Duration::from_millis(120), wait).await.is_err());
    assert!(!t.app.protected.field.live());
    assert!(t.app.protected.field.next_expiry().is_none());
}

#[tokio::test]
async fn an_expired_review_poll_keeps_other_drafts_until_their_own_deadlines() {
    let mut t = fixture();
    enter(&mut t, false).await;
    let choices = t.app.protected.field.choices(&t.app.editor);
    assert_eq!(choices.len(), 1);
    let end = t.app.protected.field.next_expiry().unwrap();
    t.source.review_expired(&mut t.app);
    assert!(!t.source.can_capture());
    assert!(t.app.protected.feedback().is_some_and(Feedback::blocked));
    assert!(t.app.protected.field.choices(&t.app.editor) == choices);
    assert_eq!(t.app.protected.field.next_expiry(), Some(end));
    t.source.refresh(&mut t.app, end);
    assert!(!t.app.protected.field.live());
}

#[tokio::test]
async fn losing_the_review_socket_retires_sealed_and_incomplete_entries() {
    let mut t = fixture();
    enter(&mut t, false).await;
    t.source.unavailable(&mut t.app);
    assert!(!t.app.protected.field.live());
    assert!(t.app.protected.spans().is_empty());
    assert!(t.app.protected.field.next_expiry().is_none());
    assert!(t.draw(100, true).contains("Secret review unavailable"));
    rejects_another_entry(&mut t).await;
    let mut t = fixture();
    t.type_text("/secret synthetic-value").await;
    t.source.unavailable(&mut t.app);
    assert!(t.app.protected.feedback().is_some_and(Feedback::blocked));
    assert!(t.source.capture_end.is_none());
    assert!(!t.app.editor.text().contains(MARKER));
}

async fn rejects_another_entry(t: &mut Fixture) {
    let original = t.app.editor.text().to_owned();
    assert!(!t.source.can_capture());
    t.feed(b"\x1b[200~before secret`synthetic-value` after\x1b[201~", 2)
        .await;
    assert_eq!(t.app.editor.text(), original);
    assert!(!t.app.protected.field.live());
    let view = t.draw(100, true);
    assert!(view.contains("Review unavailable") && view.contains("Ctrl+G"));
    t.feed(b"\x07", 1).await;
    assert!(!t.app.protected.reserved());
    t.type_text(" ordinary").await;
    assert_eq!(t.app.editor.text(), format!("{original} ordinary"));
}

#[tokio::test]
async fn ordinary_chat_cannot_capture_before_the_reviewer_attaches() {
    let mut t = fixture();
    t.source.live = live::Flow::default();
    t.app.protected.notice = live::Notice::Connecting;
    assert!(t.draw(100, true).contains("Connecting to secret review"));
    rejects_another_entry(&mut t).await;
}

fn offered() -> Fixture {
    let mut t = fixture();
    t.source.live = live::Flow::default();
    let branch = t.app.branch.as_ref().unwrap();
    t.app.paths =
        Some(quip_runtime::RuntimePaths::new("/fixture/state", "/fixture/config").unwrap());
    // The initial background capacity check has already been sent.
    t.app.probe.asked = true;
    t.app.goal_loaded = true;
    t.app.input_queue = Some((branch.id, vec![]));
    t.source.launch(LaunchReview {
        root: branch.session_id,
        branch: branch.id,
        target: crate::app::protected::Endpoint::Workflow(tokio::io::duplex(1).0),
    });
    assert!(t.source.prepare(&mut t.app).unwrap());
    assert!(!t.source.can_capture());
    assert!(matches!(t.app.protected.notice, live::Notice::OptIn(_)));
    t
}

#[tokio::test]
async fn command_review_discloses_retention_before_the_first_key() {
    let mut t = offered();
    assert!(t.app.review_banner().unwrap().contains("next prompt only"));
    let branch = t.app.branch.as_ref().unwrap();
    t.source.launch(LaunchReview {
        root: branch.session_id,
        branch: branch.id,
        target: crate::app::protected::Endpoint::Commands,
    });
    assert!(t.source.prepare(&mut t.app).unwrap());
    assert!(!t.app.protected.painted);
    let banner = t.app.review_banner().unwrap();
    assert!(banner.contains("Approve each turn") && banner.contains("Disconnect forgets secrets"));
    assert!(!banner.contains("next prompt only"));
    assert!(!t.source.can_capture());
}

#[tokio::test]
async fn offering_one_turn_cannot_attach_or_capture_on_its_own() {
    let mut t = offered();
    t.feed(b"\x1b[21~", 1).await;
    assert!(!t.source.live.needs_fullscreen());
    let mut clipped = Terminal::new(TestBackend::new(40, 4)).unwrap();
    clipped.draw(|frame| t.app.draw(frame)).unwrap();
    t.source.displayed(&mut t.app, 40, 4).unwrap();
    assert!(!t.app.protected.painted);
    t.feed(b"\x1b[21~", 1).await;
    assert!(!t.source.live.needs_fullscreen());
    let view = t.draw(100, true);
    assert!(view.contains("F10 enable secret review for the next prompt only"));
    assert!(view.contains("Each use needs approval.") && !view.contains("Secrets ready"));
    assert!(t.app.protected.painted);
    assert!(!t.source.prepare(&mut t.app).unwrap());
    assert!(t.app.take_review_start().is_none());
    rejects_another_entry(&mut t).await;
}

#[tokio::test]
async fn an_opt_in_requires_an_idle_local_chat_and_an_unbound_shortcut() {
    use quip_types::{NodeId, QueuedInputKind, QueuedInputPreview};
    for change in [
        "remote",
        "unsaved",
        "unknown queue",
        "queued",
        "submitting",
        "running",
        "goal",
        "remap",
        "unfocused",
        "inline",
    ] {
        let mut t = offered();
        t.draw(100, true);
        match change {
            "remote" => t.app.paths.as_mut().unwrap().remote = true,
            "unsaved" => t.app.fresh.id = t.app.session.as_ref().map(|session| session.id),
            "unknown queue" => t.app.input_queue = None,
            "queued" => t
                .app
                .input_queue
                .as_mut()
                .unwrap()
                .1
                .push(QueuedInputPreview {
                    images: Vec::new(),
                    observer_reply: false,
                    reply_during_tool: None,
                    waiting_for_workspace: false,
                    id: Some(NodeId::new()),
                    kind: QueuedInputKind::Steering,
                    goal_id: None,
                    preview: "Queued".into(),
                }),
            "submitting" => t.app.pending = true,
            "running" => t.app.run = Some(crate::app::tests::running(&t.app)),
            "goal" => t.app.started_goal = Some(quip_types::GoalId::new()),
            "remap" => t
                .app
                .set_keymap(Keymap::test_bindings(&[(KeyAction::TuiInputSubmit, "f10")])),
            "unfocused" => t.app.terminal_unfocused = true,
            "inline" => t.app.fullscreen = false,
            _ => unreachable!(),
        }
        assert!(t.source.prepare(&mut t.app).unwrap(), "{change}");
        assert!(t.app.review_banner().is_none(), "{change}");
        assert!(
            !t.source.can_capture() && !t.source.live.needs_fullscreen(),
            "{change}"
        );
    }
}

#[tokio::test]
async fn a_replayed_or_modified_key_cannot_start_secret_review() {
    use crossterm::event::KeyCode;
    let mut t = offered();
    t.draw(100, true);
    t.app.event(Event::Key(KeyCode::F(10).into()), &t.actions);
    assert!(!t.source.live.needs_fullscreen());
    for bytes in [b"\x1b[21;1:2~".as_slice(), b"\x1b[21;2~", b"\x1b[21~x"] {
        t.draw(100, true);
        t.feed(bytes, 1).await;
        assert!(!t.source.live.needs_fullscreen() && !t.source.can_capture());
    }
    t.step().await;
    assert_eq!(t.app.editor.text(), "x");
}

#[tokio::test]
async fn a_completed_use_disables_capture_and_preserves_its_outcome() {
    use quip_types::secret_use::Status;
    for (status, message) in [
        (Status::Passed, "workflow passed"),
        (Status::Refused, "service refused"),
        (Status::Unavailable, "service is unavailable"),
        (Status::Uncertain, "Outcome unknown"),
    ] {
        let mut t = fixture();
        t.source.live.finish(&mut t.app, status);
        let view = t.draw(100, true);
        assert!(view.contains("Secret review finished.") && view.contains(message));
        assert!(!view.contains("Secrets ready") && !view.contains("F8 reserve"));
        rejects_another_entry(&mut t).await;
        assert!(t.app.review_banner().unwrap().contains(message));
    }
}

#[tokio::test]
async fn a_partial_marker_explains_why_review_and_reservation_are_paused() {
    for requested in [false, true] {
        let mut t = if requested { requesting() } else { fixture() };
        if !requested {
            t.app.protected.notice = live::Notice::Ready;
        }
        t.type_text("secret`synthetic-value` notes").await;
        t.draw(100, true);
        let view = t.draw(100, true);
        assert!(view.contains("Finish the partial marker or type a space"));
        assert_eq!(view.contains("F7 decline"), requested);
        for action in ["F5 choose", "F6 review", "F8 reserve"] {
            assert!(!view.contains(action));
        }
        t.type_text(" ").await;
        t.draw(100, true);
        let view = t.draw(100, true);
        assert!(view.contains(if requested { "F5 choose" } else { "F8 reserve" }));
        assert!(!view.contains("partial marker"));
    }
}

#[tokio::test]
async fn command_banner_explains_a_partial_marker_even_without_a_typed_value() {
    for text in [
        "Generate a secret",
        "Release notes",
        "secret`synthetic-value` notes",
    ] {
        let mut t = fixture();
        t.app.protected.notice = live::Notice::Commands;
        t.type_text(text).await;
        t.draw(100, true);
        let paused = t.draw(100, true);
        assert!(!t.source.input.idle().unwrap());
        assert!(paused.contains("Finish the partial marker or type a space"));
        assert!(paused.contains("F7 forget secrets"));
        assert!(!paused.contains("Enter to review command access."));

        t.type_text(" ").await;
        t.draw(100, true);
        let ready = t.draw(100, true);
        assert!(t.source.input.idle().unwrap());
        assert!(ready.contains("Enter to review command access."));
        assert!(!ready.contains("partial marker"));
    }
}

#[tokio::test]
async fn declining_keeps_a_possible_marker_prefix_bound_to_its_editor() {
    let mut t = fixture();
    t.type_text("notes").await;
    t.draw(100, true);
    assert!(!t.source.input.idle().unwrap());
    assert!(t.source.input.can_decline().unwrap());
    assert_eq!(t.app.editor.text(), "notes");
}

#[tokio::test]
async fn harmless_child_activity_survives_review_but_a_new_assignment_interrupts() {
    use crate::network::Update;
    use quip_types::{ActiveAgent, AgentState, MailboxSummary, RunId, TurnPhase};
    let mut t = fixture();
    let session_id = t.app.session.as_ref().unwrap().id;
    let mut summary = Box::new(MailboxSummary::default());
    summary.active_agents.push(ActiveAgent {
        agent_id: SessionId::new(),
        assignment_event: Some(8),
        name: "Worker".into(),
        model: None,
        effort: None,
        context_tokens: None,
        run_id: Some(RunId::new()),
        started_at_ms: 1,
        model_wait_started_at_ms: None,
        phase: Some(TurnPhase::Generating),
        state: AgentState::Running,
    });
    t.app.mailbox = Some(summary.clone());
    let mut held = None;
    let mut sample = |summary| {
        live::during_review(
            &mut t.app,
            &mut held,
            Some(Update::MailboxSummary {
                session_id,
                summary: Some(summary),
            }),
        )
    };
    summary.active_agents[0].phase = Some(TurnPhase::ExecutingTool);
    assert!(sample(summary.clone()).is_ok());
    summary.active_agents[0].assignment_event = Some(9);
    assert!(sample(summary).is_err());
    assert!(held.is_some());
    assert_eq!(t.app.active_agents()[0].assignment_event, Some(8));
    assert_eq!(
        t.app.active_agents()[0].phase,
        Some(TurnPhase::ExecutingTool)
    );
}

#[tokio::test]
async fn review_only_accepts_the_same_completed_post_run_trust_check() {
    use crate::network::{Update, trust::Read};
    use quip_types::{DecisionSource, DefaultProjectTrust, FolderDecision, ProjectTrustView};
    let mut t = fixture();
    let app = &mut t.app;
    let session = app.session.as_ref().unwrap();
    let view = ProjectTrustView {
        session_id: session.id,
        root: session.cwd.clone(),
        parent: None,
        saved: None,
        session_grant: None,
        folder: FolderDecision {
            trusted: false,
            source: DecisionSource::Undecided,
        },
        effective_trusted: false,
        child_of: None,
        policy: DefaultProjectTrust::Ask,
        prompt: None,
        manifest_digest: "sha256:one".into(),
        resources: vec![],
        omitted_resources: 0,
        diagnostics: vec![],
        store_problem: None,
    };
    let update = |v: &ProjectTrustView, read| Update::Trust {
        view: Box::new(v.clone()),
        read,
    };
    let reject = |app: &mut App, v: &ProjectTrustView, reason| {
        let mut held = None;
        assert!(live::during_review(app, &mut held, Some(update(v, reason))).is_err());
        assert!(
            matches!(held,Some(Some(Update::Trust {view, read})) if *view == *v && read == reason)
        );
    };
    reject(app, &view, Read::RunEnded);
    app.update(update(&view, Read::Saved));
    // A saved view alone does not establish that its warning was handled.
    reject(app, &view, Read::RunEnded);
    app.update(update(&view, Read::Attached));
    for reason in [Read::Attached, Read::Saved, Read::Fallback, Read::Reloaded] {
        reject(app, &view, reason);
    }
    for change in ["chat", "grant", "root", "digest", "problem", "resource"] {
        let mut changed = view.clone();
        match change {
            "chat" => changed.session_id = SessionId::new(),
            "grant" => changed.session_grant = Some(true),
            "root" => changed.root.push('x'),
            "digest" => changed.manifest_digest.push('x'),
            "problem" => changed.store_problem = Some("unavailable".into()),
            "resource" => changed.omitted_resources = 1,
            _ => unreachable!(),
        }
        reject(app, &changed, Read::RunEnded);
    }
    let mut held = None;
    assert!(live::during_review(app, &mut held, Some(update(&view, Read::RunEnded))).is_ok());
    assert!(held.is_none());
    assert_eq!(app.trust.view.as_ref(), Some(&view));
}

#[tokio::test]
async fn only_the_displayed_heads_activity_time_can_catch_up_during_review() {
    use crate::network::Update;
    use quip_types::{ConversationNode, Message, NodeId, NodePayload, Role};
    let mut t = fixture();
    let app = &mut t.app;
    let current = app.session.clone().unwrap();
    let mut next = current.clone();
    next.updated_at += 2;
    let head = NodeId::new();
    app.nodes.push(ConversationNode {
        id: head,
        parent: None,
        session_id: current.id,
        branch_id: current.active_branch,
        created_at: next.updated_at,
        step_ms: None,
        payload: NodePayload::Message(Message::text(Role::Assistant, "Done.")),
    });
    let mut held = None;
    assert!(live::during_review(app, &mut held, Some(Update::Session(next.clone()))).is_err());
    app.branch.as_mut().unwrap().head = Some(head);
    for change in [
        "other", "earlier", "later", "name", "cwd", "revision", "archived", "branch",
    ] {
        let mut differs = next.clone();
        match change {
            "other" => differs.id = SessionId::new(),
            "earlier" => differs.updated_at -= 1,
            "later" => differs.updated_at += 1,
            "name" => differs.name.push('x'),
            "cwd" => differs.cwd.push('x'),
            "revision" => differs.metadata_revision += 1,
            "archived" => differs.archived = true,
            "branch" => differs.active_branch = BranchId::new(),
            _ => unreachable!(),
        }
        let mut held = None;
        assert!(
            live::during_review(app, &mut held, Some(Update::Session(differs.clone()))).is_err()
        );
        assert!(matches!(held,Some(Some(Update::Session(row))) if row==differs));
        assert!(app.session.as_ref() == Some(&current));
    }
    let mut held = None;
    assert!(live::during_review(app, &mut held, Some(Update::Session(next.clone()))).is_ok());
    assert!(held.is_none() && app.session.as_ref() == Some(&next));
}

#[tokio::test]
async fn review_accepts_status_samples_and_yields_other_updates_to_the_chat() {
    use crate::network::Update;
    use quip_types::ModelLoad;
    let mut t = fixture();
    let session_id = t.app.session.as_ref().unwrap().id;
    let mut held = None;
    for load in [ModelLoad::Loaded, ModelLoad::Active] {
        let sample = Update::ModelLoad {
            session_id,
            model: "local".into(),
            load,
            observed: Instant::now(),
        };
        assert!(live::during_review(&mut t.app, &mut held, Some(sample)).is_ok());
        assert!(held.is_none());
    }
    assert!(matches!(t.app.models.load, Some((_, ModelLoad::Active, _))));
    assert!(live::during_review(&mut t.app, &mut held, Some(Update::Run(None))).is_err());
    assert!(matches!(held.take(), Some(Some(Update::Run(None)))));
    assert!(live::during_review(&mut t.app, &mut held, None).is_err());
    assert!(matches!(held, Some(None)));
}

fn requesting() -> Fixture {
    use quip_types::{
        CommandId, ToolInvocationId,
        secret_use::{Actor, GitHubRepository, Review, ReviewPurpose},
    };
    let mut t = fixture();
    let run = crate::app::tests::running(&t.app);
    let actor = Actor {
        root: run.session_id,
        session: run.session_id,
        parent: None,
        branch: run.branch_id,
        assignment: 0,
        lease: run.lease(),
    };
    t.app.run = Some(run);
    t.app.protected.notice = live::Notice::Asked(Box::new(Review {
        purpose: ReviewPurpose::Entry,
        from: actor,
        recipient: actor,
        invocation: ToolInvocationId::new(),
        snapshot: CommandId::new(),
        repository: GitHubRepository::new("fixture", "checks").unwrap(),
    }));
    t
}

#[tokio::test]
async fn the_actual_wrapped_notice_is_required_and_a_pause_disarms_it() {
    let mut t = requesting();
    for width in [40, 72, 100] {
        t.draw(width, true);
        assert!(t.app.protected.painted, "width {width}");
    }
    let mut terminal = Terminal::new(TestBackend::new(72, 5)).unwrap();
    terminal.draw(|frame| t.app.draw(frame)).unwrap();
    assert!(!t.app.protected.painted);
    t.app.run.as_mut().unwrap().pause_requested = true;
    t.draw(100, true);
    assert!(!t.app.protected.painted);
}

#[tokio::test]
async fn an_edit_or_cursor_move_requires_a_fresh_choice_even_after_returning_to_the_same_text() {
    let mut t = requesting();
    t.feed(b"\x1b[200~A secret`first` B secret`second`\x1b[201~", 2)
        .await;
    t.draw(100, true);
    let banner = |t: &Fixture| t.app.review_banner().unwrap();
    assert!(banner(&t).contains("F5 choose") && !banner(&t).contains("F6 review"));
    for width in [100, 72, 40] {
        let selected = t.app.protected.field.choices(&t.app.editor).pop().unwrap();
        let label = selected.label().to_owned();
        t.app.protected.chosen = Some(selected);
        t.draw(width, true);
        assert!(t.app.protected.painted && banner(&t).contains(&label));
        assert!(banner(&t).contains("Value 2/2"));
        t.feed(b"\x1b[D\x1b[C", 2).await;
        assert!(!t.app.protected.painted);
        t.draw(width, true);
        assert!(banner(&t).contains("F5 choose") && !banner(&t).contains("F6 review"));
    }
    t.app.protected.chosen = t.app.protected.field.choices(&t.app.editor).pop();
    let original = t.app.editor.text().to_owned();
    t.feed(b"x\x7f", 2).await;
    assert_eq!(t.app.editor.text(), original);
    assert!(banner(&t).contains("F5 choose") && !banner(&t).contains("F6 review"));
}

#[tokio::test]
async fn replacing_the_editor_with_a_clone_retires_the_original_slots() {
    let mut t = requesting();
    enter(&mut t, false).await;
    let restored = t.app.editor.clone();
    assert_eq!(t.app.editor.revision, restored.revision);
    assert_ne!(t.app.editor.identity(), restored.identity());
    t.app.editor = restored;
    assert!(t.source.bind_before_delivery(&t.app));
    assert!(t.app.protected.field.choices(&t.app.editor).is_empty());
    t.draw(100, true);
    assert!(!t.app.protected.field.live());
    assert!(t.app.review_banner().unwrap().contains("Use /secret"));
}

#[tokio::test]
async fn an_inert_label_cannot_become_an_implicit_choice_beside_a_real_one() {
    let mut t = requesting();
    enter(&mut t, false).await;
    let copy = t.app.editor.text().to_owned();
    assert!(t.app.review_banner().unwrap().contains("F6 review"));
    t.type_text(&copy).await;
    t.draw(100, true);
    assert!(t.app.review_banner().unwrap().contains("F5 choose"));
    assert_eq!(t.app.protected.field.choices(&t.app.editor).len(), 1);
    t.app.protected.field.invalidate();
    t.draw(100, true);
    assert!(t.app.review_banner().unwrap().contains("Use /secret"));
    assert_eq!(t.app.editor.text(), copy.repeat(2));
}

#[tokio::test]
async fn an_incomplete_scalar_allows_a_held_draw_and_stays_with_the_reader() {
    let mut t = fixture();
    t.write(&[0xf0, 0x9f]);
    timeout(Duration::from_secs(2), t.source.wait())
        .await
        .unwrap()
        .unwrap();
    let held = t
        .source
        .deadline(&t.app, &mut t.schedule, true, false)
        .unwrap()
        .unwrap();
    assert!(!readable(&mut t).await);
    assert!(!t.source.can_release(&mut t.app).unwrap());
    tokio::select! {
        _ = t.source.wait() => panic!("a scalar prefix is not a complete event"),
        () = crate::app::schedule::until(Some(held)) => {}
    }
    assert!(t.app.editor.is_empty());
    t.draw(39, true);
    t.write(&[0x8c, 0xbf]);
    assert!(readable(&mut t).await);
    assert_eq!(t.app.editor.text(), "🌿");
    assert!(t.source.can_release(&mut t.app).unwrap());
}

#[tokio::test]
async fn redraws_cannot_release_a_partial_paste_or_its_pending_edit() {
    let mut t = fixture();
    for byte in b"\x1b[200~secret`synthetic-value`\x1b[201~" {
        t.write(&[*byte]);
        readable(&mut t).await;
        assert!(!t.source.can_release(&mut t.app).unwrap());
        t.draw(38, false);
    }
    assert_eq!(t.app.protected.spans().len(), 1);
    t.write(b"\x7f");
    readable(&mut t).await;
    assert!(t.app.editor.is_empty());
    assert!(t.source.can_release(&mut t.app).unwrap());
}

#[tokio::test]
async fn a_release_split_across_draws_unblocks_backspace_after_the_last_byte() {
    let mut t = fixture();
    t.write(b"\x1b[200~secret`synthetic-value`\x1b[201~\x1b[97;1:");
    readable(&mut t).await;
    readable(&mut t).await;
    assert_eq!(t.app.protected.spans().len(), 1);
    t.draw(60, true);
    readable(&mut t).await;
    t.draw(60, true);
    t.write(b"3u");
    assert!(readable(&mut t).await);
    t.draw(60, true);
    t.write(b"\x7f");
    readable(&mut t).await;
    assert!(t.app.editor.is_empty());
    assert!(t.source.can_release(&mut t.app).unwrap());
}

#[tokio::test]
async fn a_return_behind_a_paste_requests_the_frame_that_allows_the_next_key() {
    let mut t = fixture();
    t.write(b"\x1b[200~secret`synthetic-value`\x1b[201~\r");
    readable(&mut t).await;
    readable(&mut t).await;
    assert_eq!(t.app.protected.spans().len(), 1);
    t.draw(60, true);
    assert!(readable(&mut t).await);
    t.draw(60, true);
    t.write(b"\x7f");
    readable(&mut t).await;
    assert!(t.app.editor.is_empty());
    assert!(t.source.can_release(&mut t.app).unwrap());
}

#[tokio::test]
async fn a_terminal_interrupt_requires_recovery_after_draining_the_whole_frame() {
    let mut t = fixture();
    assert!(!t.source.interrupt(&mut t.app).unwrap());
    t.write(b"\x1b[200~secret`synthetic");
    readable(&mut t).await;
    assert!(t.source.interrupt(&mut t.app).unwrap());
    let draining = t.draw(60, true);
    assert!(draining.contains("Discarding") && !draining.contains("Ctrl+G"));
    t.write(b"-value`\x07\x1b[201~");
    readable(&mut t).await;
    assert!(t.app.editor.is_empty());
    assert!(!t.source.can_release(&mut t.app).unwrap());
    assert!(t.draw(60, true).contains("Ctrl+G"));
    t.write(b"\x07");
    readable(&mut t).await;
    assert!(t.source.can_release(&mut t.app).unwrap());
}

#[tokio::test]
async fn cancelling_a_lone_escape_redraws_the_dismissal_without_another_key() {
    let mut t = fixture();
    t.write(b"\x1b");
    readable(&mut t).await;
    assert!(t.source.interrupt(&mut t.app).unwrap());
    assert!(t.draw(60, true).contains("Discarding"));
    assert!(readable(&mut t).await);
    assert!(t.draw(60, true).contains("Ctrl+G"));
    t.feed(b"\x07", 1).await;
    assert!(t.source.can_release(&mut t.app).unwrap());
}

#[tokio::test]
async fn shutdown_withdraws_the_field_and_rechecks_the_reader_after_cleanup() {
    let mut t = fixture();
    t.type_text("/secret synthetic-value").await;
    t.feed(b"\r", 1).await;
    assert_eq!(t.app.protected.spans().len(), 1);
    assert!(!t.source.input.idle().unwrap());
    t.draw(60, true);
    assert!(t.source.input.idle().unwrap());
    t.source.withdraw(&mut t.app).unwrap();
    assert!(!t.app.protected.reserved());
    assert!(t.source.input.idle().unwrap());
    t.write(b"\x1b[200~secret`synthetic");
    t.source.wait().await.unwrap();
    t.source.withdraw(&mut t.app).unwrap();
    assert_eq!(t.source.input.feedback(), Some(Feedback::Blocked));
    assert!(!t.source.input.idle().unwrap());
    readable(&mut t).await;
    assert!(!t.source.input.discard_drained().unwrap());
    t.write(b"-value`\x1b[201~");
    readable(&mut t).await;
    assert!(t.source.input.discard_drained().unwrap());
    assert!(!t.source.input.idle().unwrap());
}

#[tokio::test]
async fn pending_bytes_and_undelivered_edits_cannot_cross_a_required_reopen() {
    let mut t = fixture();
    t.write(b"/secret synthetic-value\r");
    timeout(Duration::from_secs(2), t.source.wait())
        .await
        .unwrap()
        .unwrap();
    assert!(!t.source.can_release(&mut t.app).unwrap());
    for _ in "/secret synthetic-value".bytes() {
        readable(&mut t).await;
    }
    let receipt = t.source.next(&t.app).await.unwrap();
    assert!(!t.source.can_release(&mut t.app).unwrap());
    assert!(t.source.interrupt(&mut t.app).unwrap());
    assert_eq!(
        t.source
            .dispatch(&mut t.app, receipt, &t.actions, &mut t.schedule),
        (false, true)
    );
    assert!(t.app.protected.spans().is_empty());
    assert_eq!(t.app.protected.feedback(), Some(Feedback::Blocked));
    assert!(!t.source.can_release(&mut t.app).unwrap());
}

#[tokio::test]
async fn unreported_focus_blocks_private_capture_but_keeps_the_public_reader_usable() {
    let mut t = fixture();
    t.source.focus.lost();
    t.source.prepare(&mut t.app).unwrap();
    assert!(!t.source.can_capture());
    t.type_text("draft ").await;
    assert_eq!(t.app.editor.text(), "draft ");
    rejects_another_entry(&mut t).await;
    drop(t.source);
    let replacement = Source::new(&t.tty, &mut t.app).unwrap();
    assert!(!replacement.focus.verified() && !t.app.protected.focused);
}

#[tokio::test]
async fn only_a_raw_focus_report_and_fresh_frame_can_arm_the_offer() {
    let mut t = offered();
    t.source.focus.lost();
    t.source.prepare(&mut t.app).unwrap();
    assert!(t.app.review_banner().is_none());
    t.app.event(Event::FocusGained, &t.actions);
    assert!(!t.source.check_focus(&mut t.app).await);
    assert!(t.app.review_banner().is_none());
    t.feed(b"\x1b[200~\x1b[I\x1b[201~", 2).await;
    assert!(!t.source.check_focus(&mut t.app).await);
    if t.source.input.feedback().is_some_and(Feedback::blocked) {
        t.draw(100, true);
        t.feed(b"\x07", 1).await;
    }
    t.draw(100, true);
    t.write(b"\x1b[");
    readable(&mut t).await;
    assert!(!t.source.focus.verified());
    t.write(b"I\x1b[21~");
    readable(&mut t).await;
    assert!(t.source.check_focus(&mut t.app).await);
    t.source.prepare(&mut t.app).unwrap();
    assert!(t.draw(100, true).contains("F10 enable secret review"));
    readable(&mut t).await;
    assert!(!t.source.live.needs_fullscreen());
    assert!(matches!(t.app.protected.notice, live::Notice::OptIn(_)));
}

#[tokio::test]
async fn losing_the_client_before_delivery_discards_the_uncommitted_edit() {
    let mut t = fixture();
    t.type_text("/secret synthetic-value").await;
    t.source.focus.fail_probe();
    t.write(b"\r");
    assert!(readable(&mut t).await);
    assert!(!t.source.can_capture());
    assert!(!t.app.protected.field.live());
    assert!(t.app.protected.feedback().is_some_and(Feedback::blocked));
    assert_eq!(t.app.editor.text(), "/secret");
    assert!(t.source.pending.is_none());
    assert!(t.draw(80, true).contains("Ctrl+G"));
    assert!(t.app.protected.recovery == Recovery::Unavailable);
    // The next bind sees the fresh dismissal waiting in the reader.
    // The displayed cue is transient, the capture decision is not.
    t.write(b"\x07");
    timeout(Duration::from_secs(2), t.source.wait())
        .await
        .unwrap()
        .unwrap();
    t.source.bind(&mut t.app, false);
    assert!(t.app.protected.recovery == Recovery::Draining);
    assert!(t.step().await);
    assert!(!t.app.protected.reserved());
    assert!(t.source.input.feedback().is_none());
    assert!(t.app.editor.is_empty());
    t.feed(b" ", 1).await;
    assert_eq!(t.app.editor.text(), " ");
    assert!(!t.app.protected.reserved());
    t.type_text("ok").await;
    assert_eq!(t.app.editor.text(), " ok");
    assert!(!t.source.can_capture());
}

#[tokio::test]
async fn dismissing_an_unavailable_capture_preserves_a_selected_command() {
    let mut t = fixture();
    t.type_text("/secret synthetic-value").await;
    t.source.unavailable(&mut t.app);
    t.app.editor.select(0, "/secret".len());
    assert!(t.draw(80, true).contains("Ctrl+G"));
    t.feed(b"\x07", 1).await;
    assert!(!t.app.protected.reserved());
    assert_eq!(t.app.editor.text(), "/secret");
    assert_eq!(t.app.editor.selection(), Some(0.."/secret".len()));
}

#[tokio::test]
async fn a_failed_idle_recheck_retires_even_a_sealed_draft() {
    let mut t = fixture();
    enter(&mut t, false).await;
    t.source.focus.fail_probe();
    t.source.focus.request();
    let change = timeout(Duration::from_secs(1), t.source.activity())
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert!(matches!(*change, Ok(Transition::CheckFocus)));
    assert!(!t.source.check_focus(&mut t.app).await);
    assert!(!t.app.protected.field.live());
    assert!(!t.source.can_capture() && !t.app.protected.focused);
    assert!(t.app.review_banner().unwrap().contains("unavailable"));
}

#[tokio::test]
async fn revalidate_consent_after_the_socket_responds_even_if_no_loss_was_dispatched() {
    for loss in ["none", "client", "queued"] {
        let mut t = fixture();
        match loss {
            "client" => t.source.focus.fail_probe(),
            "queued" => {
                t.write(b"\x1b[O\x1b[I");
                timeout(Duration::from_secs(2), t.source.wait())
                    .await
                    .unwrap()
                    .unwrap();
            }
            _ => {}
        }
        assert_eq!(t.source.consent_ready(&mut t.app).await, loss == "none");
        assert_eq!(t.source.can_capture(), loss == "none");
        assert_eq!(t.app.protected.focused, loss == "none");
    }
}

#[tokio::test]
async fn public_typing_and_repaint_do_not_probe_the_client() {
    let mut t = fixture();
    t.source.focus.fail_probe();
    t.write(b"x");
    readable(&mut t).await;
    assert_eq!(t.app.editor.text(), "x");
    t.draw(80, true);
    assert!(t.source.can_capture());
    assert!(!t.source.check_focus(&mut t.app).await);
    assert!(!t.source.can_capture());
}
