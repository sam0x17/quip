//! Escape during a turn pauses it, then brings its queue back to the editor
//! above the draft in a chat where the turn can start over, and Enter then
//! sends the restored text in place of the stopped turn.

use super::super::tests::{attached, key, running};
use super::*;
use crate::network::Update;
use crossterm::event::{KeyCode, KeyModifiers};
use quip_types::{
    GoalCard, GoalStatusKind, NodeId, QueuedInputKind, QueuedInputPreview, Run, RunState,
};

const PAUSING: &str = "Requesting pause; waiting for tool cleanup.";

/// A change to a working chat or its run.
type Configure = dyn Fn(&mut App, &mut Run);

fn queued(kind: QueuedInputKind, text: &str) -> QueuedInput {
    QueuedInput {
        id: NodeId::new(),
        kind,
        text: text.into(),
        expanded: None,
        attachments: Vec::new(),
    }
}

/// The pending lines for one steering message and one follow-up.
fn previews(app: &mut App) {
    let branch = app.branch.as_ref().unwrap().id;
    app.input_queue = Some((
        branch,
        vec![
            QueuedInputPreview {
                images: Vec::new(),
                observer_reply: false,
                reply_during_tool: None,
                waiting_for_workspace: false,
                id: None,
                goal_id: None,
                kind: QueuedInputKind::Steering,
                preview: "steer one".into(),
            },
            QueuedInputPreview {
                images: Vec::new(),
                observer_reply: false,
                reply_during_tool: None,
                waiting_for_workspace: false,
                id: None,
                goal_id: None,
                kind: QueuedInputKind::FollowUp,
                preview: "follow two".into(),
            },
        ],
    ));
}

/// An attached chat without a goal, as the worker reported, whose turn
/// works with one steering message and one follow-up queued, as the pending
/// lines show them.
fn working() -> (App, Run) {
    let mut app = attached();
    let run = running(&app);
    app.run = Some(run.clone());
    let session_id = app.session.as_ref().unwrap().id;
    app.update(Update::GoalCard {
        session_id,
        goal: None,
    });
    previews(&mut app);
    (app, run)
}

fn escape(app: &mut App, actions: &mpsc::Sender<Action>) {
    assert!(!app.key(key(KeyCode::Esc, KeyModifiers::NONE), actions));
}

fn streaming() -> (App, Run, NodeId) {
    let (mut app, run) = working();
    let id = NodeId::new();
    let first = &mut app.input_queue.as_mut().unwrap().1[0];
    first.id = Some(id);
    first.goal_id = Some(quip_types::GoalId::new());
    app.update(Update::Preview(TurnPreview {
        steerable: true,
        settled_tools: None,
        cache_apart: None,
        lease: run.lease(),
        stream_id: "live".into(),
        revision: 1,
        phase: TurnPhase::Generating,
        text: "draft answer".into(),
        thinking: String::new(),
        tools: Vec::new(),
        usage: Default::default(),
        truncated: false,
        notices: Vec::new(),
        text_offset: 0,
        thinking_offset: 0,
        settings_keys: None,
        summarized_bytes: None,
        prefill: None,
        wait: None,
    }));
    (app, run, id)
}

#[test]
fn escape_immediately_after_the_first_steering_receipt_never_pauses_the_run() {
    for goal in [false, true] {
        let (mut app, run, _) = streaming();
        let (tx, mut rx) = mpsc::channel(4);
        app.input_queue = Some((run.branch_id, Vec::new()));
        if goal {
            app.goal = Some(GoalCard {
                id: Some(quip_types::GoalId::new()),
                status: GoalStatusKind::Running,
                objective: "keep going".into(),
                blocked_on: None,
            });
        }
        app.insert("new direction");
        assert!(!app.key(key(KeyCode::Enter, KeyModifiers::NONE), &tx));
        assert!(matches!(
            rx.try_recv(),
            Ok(Action::QueueInput {
                kind: QueuedInputKind::Steering,
                ..
            })
        ));
        assert!(app.pending);
        let input_id = NodeId::new();
        app.update(Update::SteeringAccepted {
            images: Vec::new(),
            waiting_for_workspace: false,
            branch_id: run.branch_id,
            input_id,
            preview: "new direction".into(),
        });
        // The full InputQueue read is still in flight.
        assert!(!app.pending);
        escape(&mut app, &tx);
        assert!(matches!(rx.try_recv(), Ok(Action::SteerTurn(request))
            if request.input_id == input_id && request.lease == run.lease()));
        assert!(!app.pending);
        assert!(app.pause_restore.is_none());
        assert!(rx.try_recv().is_err());
        app.update(Update::InputQueue {
            branch_id: run.branch_id,
            items: Vec::new(),
        });
        assert!(!app.can_steer_now());
    }
}

#[test]
fn escape_during_generation_requests_saved_steering_and_preserves_the_draft() {
    let (mut app, run, input_id) = streaming();
    let (tx, mut rx) = mpsc::channel(4);
    app.insert("draft λ");
    assert!(app.can_steer_now());
    escape(&mut app, &tx);
    let Ok(Action::SteerTurn(request)) = rx.try_recv() else {
        panic!("expected immediate steering");
    };
    assert_eq!(
        request,
        SteeringRequest {
            lease: run.lease(),
            stream_id: "live".into(),
            input_id
        }
    );
    assert!(rx.try_recv().is_err());
    assert_eq!(app.editor.text(), "draft λ");
    assert_eq!(app.input_queue.as_ref().unwrap().1.len(), 2);
    assert!(app.pause_restore.is_none());
    assert!(!app.pending);

    // Explicit pause stays available even while Escape would steer.
    app.interrupt(&tx);
    assert!(matches!(rx.try_recv(), Ok(Action::Pause(lease)) if lease == run.lease()));
}

#[test]
fn a_one_turn_mail_answer_keeps_escape_as_pause_even_with_saved_steering() {
    let (mut app, run, _) = streaming();
    let (tx, mut rx) = mpsc::channel(2);
    app.preview.as_mut().unwrap().steerable = false;
    assert!(!app.can_steer_now());
    escape(&mut app, &tx);
    assert!(matches!(rx.try_recv(), Ok(Action::Pause(lease)) if lease == run.lease()));
}

#[test]
fn only_a_live_stream_with_identified_steering_can_be_interrupted_for_delivery() {
    let changes: &[fn(&mut App)] = &[
        |app| app.preview.as_mut().unwrap().lease.epoch += 1,
        |app| app.preview.as_mut().unwrap().phase = TurnPhase::WaitingForModel,
        |app| app.input_queue.as_mut().unwrap().0 = BranchId::new(),
        |app| app.input_queue.as_mut().unwrap().1[0].id = None,
        |app| app.input_queue.as_mut().unwrap().1[0].kind = QueuedInputKind::FollowUp,
        |app| app.run.as_mut().unwrap().pause_requested = true,
        |app| app.run.as_mut().unwrap().branch_id = BranchId::new(),
        |app| app.session.as_mut().unwrap().parent_id = Some(SessionId::new()),
        |app| app.pending = true,
        |app| app.restoring_inputs = true,
    ];
    for change in changes {
        let (mut app, _, _) = streaming();
        change(&mut app);
        assert!(!app.can_steer_now());
    }
}

/// The worker's answer to the pause: the run it paused, then `Accepted`,
/// each followed by the run loop's call.
fn pause_accepted(app: &mut App, run: &Run, actions: &mpsc::Sender<Action>) {
    let mut paused = run.clone();
    paused.pause_requested = true;
    for update in [Update::Run(Some(paused)), Update::Accepted] {
        app.update(update);
        app.follow_pause(actions);
    }
}

/// The worker's answer to the take after the pause.
fn restored(app: &mut App, items: Vec<QueuedInput>, actions: &mpsc::Sender<Action>) {
    let branch_id = app.branch.as_ref().unwrap().id;
    app.update(Update::RestoredAfterPause { branch_id, items });
    app.follow_pause(actions);
}

#[test]
fn escape_pauses_first_then_puts_the_queue_above_the_draft_and_enter_starts_over() {
    let (mut app, run) = working();
    let (tx, mut rx) = mpsc::channel(4);
    app.editor.set_text("draft λ").unwrap();
    escape(&mut app, &tx);
    assert!(matches!(rx.try_recv(), Ok(Action::Pause(lease)) if lease == run.lease()));
    assert_eq!(app.status, PAUSING);
    // Nothing is taken before the daemon accepts the pause.
    app.follow_pause(&tx);
    assert!(rx.try_recv().is_err());

    pause_accepted(&mut app, &run, &tx);
    let session = app.session.as_ref().unwrap().id;
    let branch = app.branch.as_ref().unwrap().id;
    let Ok(Action::TakeQueuedInputs {
        session_id,
        branch_id,
        max_bytes,
        after_pause,
    }) = rx.try_recv()
    else {
        panic!("expected the queue to be taken");
    };
    assert_eq!((session_id, branch_id), (session, branch));
    assert_eq!(max_bytes, MAX_INPUT_BYTES - "draft λ".len() - 2);
    assert_eq!(after_pause, Some(run.lease()));
    assert!(app.pending && app.restoring_inputs);
    assert!(rx.try_recv().is_err(), "the queue was asked for twice");

    restored(
        &mut app,
        vec![
            queued(QueuedInputKind::Steering, "steer one"),
            queued(QueuedInputKind::FollowUp, "follow two"),
        ],
        &tx,
    );
    assert_eq!(app.editor.text(), "steer one\n\nfollow two\n\ndraft λ");
    assert_eq!(app.status, "", "the restore shows no status");
    assert!(!app.pending && !app.restoring_inputs);
    assert!(app.input_queue.as_ref().unwrap().1.is_empty());
    assert!(rx.try_recv().is_err());

    // Once the turn stopped, Enter sends the restored text in its place.
    let mut stopped = run.clone();
    stopped.state = RunState::Paused;
    stopped.pause_requested = true;
    stopped.epoch += 1;
    app.update(Update::Run(Some(stopped.clone())));
    assert!(!app.key(key(KeyCode::Enter, KeyModifiers::NONE), &tx));
    let Ok(Action::Submit {
        text, supersede, ..
    }) = rx.try_recv()
    else {
        panic!("expected a new turn");
    };
    assert_eq!(text, "steer one\n\nfollow two\n\ndraft λ");
    assert_eq!(supersede, Some(stopped.lease()));
}

/// A draft of only whitespace gives way to the queue, which then has the
/// whole editor, and an empty queue leaves the editor and status alone.
#[test]
fn a_blank_draft_gives_way_and_an_empty_queue_changes_nothing() {
    let (mut app, run) = working();
    let (tx, mut rx) = mpsc::channel(4);
    app.editor.set_text("  \n ").unwrap();
    escape(&mut app, &tx);
    rx.try_recv().unwrap();
    pause_accepted(&mut app, &run, &tx);
    assert!(matches!(rx.try_recv(),
        Ok(Action::TakeQueuedInputs { max_bytes, .. }) if max_bytes == MAX_INPUT_BYTES));
    restored(
        &mut app,
        vec![queued(QueuedInputKind::FollowUp, "follow two")],
        &tx,
    );
    assert_eq!(app.editor.text(), "follow two");

    let (mut app, run) = working();
    app.editor.set_text("draft").unwrap();
    escape(&mut app, &tx);
    rx.try_recv().unwrap();
    pause_accepted(&mut app, &run, &tx);
    rx.try_recv().unwrap();
    app.status = "kept".into();
    restored(&mut app, Vec::new(), &tx);
    assert_eq!(app.editor.text(), "draft");
    assert_eq!(app.status, "kept");
    assert!(!app.pending && !app.restoring_inputs);
}

/// `/pause` pauses and restores as Escape does.
#[test]
fn slash_pause_restores_the_queue_too() {
    let (mut app, run) = working();
    let (tx, mut rx) = mpsc::channel(4);
    app.editor.set_text("/pause").unwrap();
    assert!(!app.key(key(KeyCode::Enter, KeyModifiers::NONE), &tx));
    assert!(matches!(rx.try_recv(), Ok(Action::Pause(lease)) if lease == run.lease()));
    assert!(app.editor.is_empty());
    pause_accepted(&mut app, &run, &tx);
    assert!(matches!(rx.try_recv(),
        Ok(Action::TakeQueuedInputs { max_bytes, after_pause: Some(lease), .. })
            if lease == run.lease() && max_bytes == MAX_INPUT_BYTES));
    restored(
        &mut app,
        vec![queued(QueuedInputKind::Steering, "steer one")],
        &tx,
    );
    assert_eq!(app.editor.text(), "steer one");
}

#[test]
fn a_different_pause_of_the_same_run_cannot_restore_the_queue() {
    let (mut app, mut run) = working();
    let (tx, mut rx) = mpsc::channel(4);
    app.editor.set_text("draft").unwrap();
    escape(&mut app, &tx);
    assert!(matches!(rx.try_recv(), Ok(Action::Pause(lease)) if lease == run.lease()));
    run.epoch += 2;
    pause_accepted(&mut app, &run, &tx);
    assert!(rx.try_recv().is_err());
    assert_eq!(app.editor.text(), "draft");
    assert!(!app.pending && !app.restoring_inputs);
    assert_eq!(app.input_queue.as_ref().unwrap().1.len(), 2);
}

/// A goal's turn, a sub-agent's and one on another branch only pause: their
/// queue stays for when they go on.
#[test]
fn turns_that_cannot_start_over_keep_their_queue() {
    let configure: [&Configure; 3] = [
        &|app, _| {
            app.goal = Some(GoalCard {
                id: None,
                objective: "ship it".into(),
                status: GoalStatusKind::Running,
                blocked_on: None,
            });
        },
        &|app, _| app.session.as_mut().unwrap().parent_id = Some(SessionId::new()),
        &|_, run| run.branch_id = BranchId::new(),
    ];
    for configure in configure {
        let (mut app, mut run) = working();
        configure(&mut app, &mut run);
        app.run = Some(run.clone());
        let (tx, mut rx) = mpsc::channel(4);
        app.editor.set_text("draft").unwrap();
        escape(&mut app, &tx);
        assert!(matches!(rx.try_recv(), Ok(Action::Pause(lease)) if lease == run.lease()));
        pause_accepted(&mut app, &run, &tx);
        assert!(rx.try_recv().is_err(), "the queue was taken");
        assert_eq!(app.editor.text(), "draft");
        assert!(!app.input_queue.as_ref().unwrap().1.is_empty());
    }
}

/// Until the worker reports the goal card after the chat was shown, as
/// after a reattach of the same chat, a goal's turn looks like a one-off
/// turn, so Escape only pauses and the goal keeps its queue.
#[test]
fn escape_before_the_goal_card_is_read_only_pauses() {
    let (mut app, run) = working();
    let session = app.session.clone().unwrap();
    app.update(Update::GoalCard {
        session_id: session.id,
        goal: Some(GoalCard {
            id: None,
            objective: "ship it".into(),
            status: GoalStatusKind::Running,
            blocked_on: None,
        }),
    });
    app.update(Update::Attached {
        ephemeral: false,
        session: Box::new(session),
        branch: app.branch.clone().unwrap(),
        nodes: Vec::new(),
        run: Some(run.clone()),
        summaries: Vec::new(),
        names: Default::default(),
    });
    assert!(app.goal.is_none());
    previews(&mut app);
    let (tx, mut rx) = mpsc::channel(4);
    app.editor.set_text("draft").unwrap();
    escape(&mut app, &tx);
    assert!(matches!(rx.try_recv(), Ok(Action::Pause(lease)) if lease == run.lease()));
    pause_accepted(&mut app, &run, &tx);
    assert!(rx.try_recv().is_err(), "the queue was taken");
    assert_eq!(app.editor.text(), "draft");
    assert_eq!(app.input_queue.as_ref().unwrap().1.len(), 2);
}

/// A refused pause takes nothing, a queue too large for the editor stays
/// queued with the worker's status, and a later Alt+Up keeps its own status.
#[test]
fn a_refusal_leaves_the_queue_queued() {
    let (mut app, _) = working();
    let (tx, mut rx) = mpsc::channel(4);
    escape(&mut app, &tx);
    rx.try_recv().unwrap();
    app.update(Update::Error {
        message: "the run already ended".into(),
        draft: None,
    });
    app.follow_pause(&tx);
    app.update(Update::Accepted);
    app.follow_pause(&tx);
    assert!(rx.try_recv().is_err(), "the queue was taken");

    let (mut app, run) = working();
    app.editor.set_text("draft").unwrap();
    escape(&mut app, &tx);
    rx.try_recv().unwrap();
    pause_accepted(&mut app, &run, &tx);
    assert!(matches!(rx.try_recv(), Ok(Action::TakeQueuedInputs { .. })));
    let too_large =
        "Queued messages stay queued: the queued messages exceed the remaining editor space.";
    app.update(Update::Error {
        message: too_large.into(),
        draft: None,
    });
    assert_eq!(app.status, too_large);
    assert_eq!(app.editor.text(), "draft");
    assert!(!app.pending && !app.restoring_inputs);
    assert_eq!(app.input_queue.as_ref().unwrap().1.len(), 2);

    assert!(!app.key(key(KeyCode::Up, KeyModifiers::ALT), &tx));
    assert!(matches!(
        rx.try_recv(),
        Ok(Action::TakeQueuedInputs {
            after_pause: None,
            ..
        })
    ));
    app.update(Update::RestoredInputs(vec![queued(
        QueuedInputKind::Steering,
        "steer one",
    )]));
    app.follow_pause(&tx);
    assert_eq!(app.status, "Restored 1 queued message to editor");
    assert_eq!(app.editor.text(), "steer one\n\ndraft");
}

/// Escape while a command waits for its receipt, or a switch to another
/// chat before the pause is accepted, takes nothing.
#[test]
fn a_pending_command_or_another_chat_takes_nothing() {
    let (mut app, _) = working();
    let (tx, mut rx) = mpsc::channel(4);
    app.pending = true;
    escape(&mut app, &tx);
    assert!(rx.try_recv().is_err());
    assert_eq!(app.status, "Waiting for the command receipt.");
    assert!(app.pause_restore.is_none());

    let (mut app, run) = working();
    let other = attached();
    escape(&mut app, &tx);
    rx.try_recv().unwrap();
    app.update(Update::Attached {
        ephemeral: false,
        session: Box::new(other.session.clone().unwrap()),
        branch: other.branch.clone().unwrap(),
        nodes: Vec::new(),
        run: None,
        summaries: Vec::new(),
        names: Default::default(),
    });
    pause_accepted(&mut app, &run, &tx);
    assert!(rx.try_recv().is_err(), "the queue was taken");
}

#[test]
fn automatic_and_explicit_restore_keep_literal_messages_out_of_command_dispatch() {
    for automatic in [true, false] {
        for literal in [
            "!echo example",
            " !!pwd",
            "/debug",
            "/goal resume",
            "/quit",
            "/close",
            "/anon",
            "/skill:review",
        ] {
            let mut app = attached();
            let (tx, mut rx) = mpsc::channel(2);
            let items = vec![queued(QueuedInputKind::FollowUp, literal)];
            if automatic {
                restored(&mut app, items, &tx);
            } else {
                app.update(Update::RestoredInputs(items));
            }
            assert_eq!(app.editing_queued(), None);
            app.refresh_completion();
            assert!(!app.input.menu.open());
            assert!(!app.key(key(KeyCode::Enter, KeyModifiers::NONE), &tx));
            assert!(matches!(
                rx.try_recv(),
                Ok(Action::Submit { text, from_queue: Some(QueuedText::Literal), .. }) if text == literal
            ));
            assert!(rx.try_recv().is_err());
        }
    }
}

#[test]
fn restored_text_survives_edits_history_and_rejection_but_a_fresh_command_runs() {
    for typed_ahead in [true, false] {
        let mut app = attached();
        let session = app.session.as_ref().unwrap().id;
        let (tx, mut rx) = mpsc::channel(4);
        app.update(Update::RestoredInputs(vec![queued(
            QueuedInputKind::FollowUp,
            "!echo",
        )]));
        app.editor.insert(" one").unwrap();
        app.editor.kill_to_start();
        app.editor.yank().unwrap();
        assert_eq!(app.editor.queued, Some(QueuedText::Literal));
        app.editor.clear();
        app.editor.undo();
        assert_eq!(app.editor.text(), "!echo one");
        assert!(app.save_draft());
        app.editor.set_text("picker").unwrap();
        app.restore_chat_draft(session);
        app.finish_external_edit(Ok("!echo two\n".into()));
        app.submit(&tx, QueuedInputKind::Steering);
        assert!(
            matches!(rx.try_recv(), Ok(Action::Submit { text, from_queue: Some(QueuedText::Literal), .. }) if text == "!echo two")
        );
        if typed_ahead {
            app.editor.insert("next").unwrap();
        }
        app.update(Update::Error {
            message: "rejected".into(),
            draft: Some("!echo two".into()),
        });
        if typed_ahead {
            assert_eq!(app.editor.text(), "next");
            assert!(app.editor.queued.is_none());
            app.editor.history_previous();
        }
        app.submit(&tx, QueuedInputKind::Steering);
        assert!(
            matches!(rx.try_recv(), Ok(Action::Submit { text, from_queue: Some(QueuedText::Literal), .. }) if text == "!echo two")
        );
        app.update(Update::Accepted);
        app.editor.history_previous();
        assert_eq!(app.editor.queued, Some(QueuedText::Literal));
        app.editor.clear();
        app.editor.insert("!echo two").unwrap();
        app.submit(&tx, QueuedInputKind::Steering);
        assert!(
            matches!(rx.try_recv(), Ok(Action::RunShell(request)) if request.command == "echo two")
        );
        app.editor.history_previous();
        assert!(app.editor.queued.is_none());
    }
}

#[test]
fn requeue_only_expands_a_single_previously_expanded_template() {
    for (expanded, draft, literal) in [
        (true, "", false),
        (false, "", true),
        (true, "!echo example", true),
    ] {
        let (mut app, _) = working();
        let (tx, mut rx) = mpsc::channel(2);
        let mut input = queued(QueuedInputKind::FollowUp, "/review file");
        input.expanded = expanded.then(|| "template body".into());
        app.editor.set_text(draft).unwrap();
        app.update(Update::RestoredInputs(vec![input]));
        app.submit(&tx, QueuedInputKind::Steering);
        assert!(
            matches!(rx.try_recv(), Ok(Action::QueueInput { literal: actual, .. }) if actual == literal)
        );
    }
}

#[test]
fn restoring_different_versions_of_one_path_never_sends_both_from_a_single_label() {
    let path = "/draft/readme.txt";
    let old = Attachment::text(path.into(), "old".into());
    let new = Attachment::text(path.into(), "new".into());
    for automatic in [false, true] {
        let mut app = attached();
        let session = app.session.as_ref().unwrap().id;
        let (tx, mut rx) = mpsc::channel(2);
        app.attachments.restore(session, vec![new.clone()]);
        app.editor.set_text("current /draft/readme.txt").unwrap();
        let mut item = queued(QueuedInputKind::FollowUp, "old /draft/readme.txt");
        item.attachments.push(old.item.clone());
        if automatic {
            restored(&mut app, vec![item], &tx);
        } else {
            app.update(Update::RestoredInputs(vec![item]));
        }
        app.editor.set_text("current /draft/readme.txt").unwrap();
        app.submit(&tx, QueuedInputKind::Steering);
        assert!(rx.try_recv().is_err());
        assert!(app.status.contains("Two versions"));
        assert_eq!(app.editor.text(), "current /draft/readme.txt");
        assert_eq!(app.attachments.selected(session, path).len(), 2);

        // Replacing the ambiguous label with a fresh drop recovers
        // without leaving the earlier stored snapshot selected.
        app.editor.set_text("current ").unwrap();
        assert!(app.finish_paste(
            session,
            super::super::attachments::Pasted::Files(path.into(), vec![new.clone()]),
        ));
        app.submit(&tx, QueuedInputKind::Steering);
        assert!(matches!(
            rx.try_recv(),
            Ok(Action::Submit { attachments, .. }) if attachments == vec![new.clone()]
        ));
        assert!(rx.try_recv().is_err());
    }
}

fn idle_timer(app: &mut App) -> crate::network::Timer {
    let timer = crate::network::Timer {
        session_id: app.session.as_ref().unwrap().id,
        invocation: quip_types::ToolInvocationId::new(),
    };
    app.update(Update::MailboxSummary {
        session_id: timer.session_id,
        summary: Some(Box::new(quip_types::MailboxSummary {
            timer: Some(timer.invocation),
            ..Default::default()
        })),
    });
    timer
}

#[test]
fn idle_timer_can_be_cancelled_by_escape_or_pause_without_sending_a_prompt() {
    for slash in [false, true] {
        let mut app = attached();
        let timer = idle_timer(&mut app);
        assert!(
            app.inline_document(100, 32)
                .iter()
                .any(|line| line.to_string().contains("Waiting on a timer"))
        );
        let (tx, mut rx) = mpsc::channel(2);
        if slash {
            app.editor.set_text("/pause").unwrap();
            assert!(!app.key(key(KeyCode::Enter, KeyModifiers::NONE), &tx));
            assert!(app.editor.is_empty());
        } else {
            app.editor.set_text("draft").unwrap();
            escape(&mut app, &tx);
            assert_eq!(app.editor.text(), "draft");
        }
        assert!(matches!(rx.try_recv(), Ok(Action::CancelTimer(target)) if target == timer));
        assert!(app.pending);
        app.update(Update::TimerCancelled {
            timer,
            cancelled: true,
        });
        assert!(app.standalone_timer().is_none());
        assert!(!app.pending);
        assert!(rx.try_recv().is_err());
    }
}

#[test]
fn idle_timer_double_clear_pins_the_first_invocation_and_waits_for_confirmation() {
    for stale in [false, true] {
        let mut app = attached();
        super::super::tests::prime_patch_subscription(&mut app);
        let timer = idle_timer(&mut app);
        let (tx, mut rx) = mpsc::channel(2);
        let clear = key(KeyCode::Char('c'), KeyModifiers::CONTROL);
        assert!(!app.key(clear, &tx));
        assert!(rx.try_recv().is_err());
        let replacement = stale.then(|| idle_timer(&mut app));
        if stale {
            for _ in 0..2 {
                assert!(tx.try_send(Action::Latest).is_ok());
            }
        }
        assert!(!app.key(clear, &tx));
        if stale {
            assert!(app.needs_close_slot());
            for _ in 0..2 {
                assert!(matches!(rx.try_recv(), Ok(Action::Latest)));
            }
            assert!(!app.finish_close(&tx));
        }
        assert!(matches!(rx.try_recv(), Ok(Action::CancelTimer(target)) if target == timer));
        assert!(!app.worker_update(Update::Status("Reconnecting…".into()), &tx));
        assert!(app.input.closing && app.pending);
        let closed = app.worker_update(
            Update::TimerCancelled {
                timer,
                cancelled: !stale,
            },
            &tx,
        );
        assert_eq!(closed, !stale);
        assert_eq!(app.standalone_timer(), replacement);
        assert!(!app.pending);
        assert!(rx.try_recv().is_err());
    }
}

#[test]
fn idle_timer_survives_both_detach_shortcuts() {
    for slash in [false, true] {
        let mut app = attached();
        let timer = idle_timer(&mut app);
        let (tx, mut rx) = mpsc::channel(2);
        let exit = if slash {
            app.editor.set_text("/close").unwrap();
            key(KeyCode::Enter, KeyModifiers::NONE)
        } else {
            key(KeyCode::Char('d'), KeyModifiers::CONTROL)
        };
        assert!(app.key(exit, &tx));
        assert_eq!(app.standalone_timer(), Some(timer));
        assert!(rx.try_recv().is_err());
    }
}

#[test]
fn restore_while_browsing_uses_the_unfinished_edit_and_its_file() {
    for automatic in [true, false] {
        let (mut app, run) = working();
        let session = app.session.as_ref().unwrap().id;
        let file = Attachment::text("[note]".into(), "contents".into());
        let draft = "my unfinished edit [note]";
        let (tx, mut rx) = mpsc::channel(4);
        app.attachments.restore(session, vec![file.clone()]);
        app.editor.record_history("old");
        app.editor
            .set_draft(draft, Some(QueuedText::Literal))
            .unwrap();
        app.editor.history_previous();
        if automatic {
            escape(&mut app, &tx);
            assert!(matches!(rx.try_recv(), Ok(Action::Pause(_))));
            pause_accepted(&mut app, &run, &tx);
        } else {
            app.key(key(KeyCode::Up, KeyModifiers::ALT), &tx);
        }
        let Ok(Action::TakeQueuedInputs { max_bytes, .. }) = rx.try_recv() else {
            panic!("expected a take");
        };
        assert_eq!(max_bytes, MAX_INPUT_BYTES - draft.len() - 2);
        let items = vec![queued(QueuedInputKind::FollowUp, "!example")];
        if automatic {
            restored(&mut app, items, &tx);
        } else {
            app.update(Update::RestoredInputs(items));
        }
        let expected = format!("!example\n\n{draft}");
        assert_eq!(app.editor.text(), expected);
        assert_eq!(app.editor.queued, Some(QueuedText::Literal));
        assert!(rx.try_recv().is_err());
        app.update(Update::Run(None));
        app.key(key(KeyCode::Enter, KeyModifiers::NONE), &tx);
        assert!(
            matches!(rx.try_recv(), Ok(Action::Submit {text, attachments, from_queue: Some(QueuedText::Literal), ..}) if text == expected && attachments == vec![file])
        );
        assert!(rx.try_recv().is_err());
    }
}

#[test]
fn overflow_recovers_the_queue_separately_from_the_unfinished_edit() {
    let body = "q".repeat(MAX_INPUT_BYTES);
    for automatic in [true, false] {
        let (mut app, _) = working();
        let (tx, mut rx) = mpsc::channel(2);
        let session = app.session.as_ref().unwrap().id;
        let file = Attachment::text("[note]".into(), "keep".into());
        app.attachments.restore(session, vec![file.clone()]);
        // The worker took a queue that fit before new typing arrived.
        app.editor.record_history("old");
        app.editor
            .set_draft("next [note]", Some(QueuedText::Literal))
            .unwrap();
        app.editor.select(2, 2);
        app.editor.history_previous();
        let mut item = queued(QueuedInputKind::FollowUp, &body);
        item.expanded = Some("expanded".into());
        if automatic {
            restored(&mut app, vec![item], &tx);
        } else {
            app.update(Update::RestoredInputs(vec![item]));
        }
        assert!(app.status.contains("input history"));
        assert!(app.editor.text() == "old");
        app.editor.history_next();
        assert_eq!(app.editor.text(), "next [note]");
        assert_eq!(app.editor.cursor(), 2);
        assert_eq!(app.editor.queued, Some(QueuedText::Literal));
        assert!(app.attachments.selected(session, app.editor.text()) == vec![file]);
        app.editor.history_previous();
        app.editor.history_previous();
        assert!(app.editor.text() == body);
        assert_eq!(app.editor.queued, Some(QueuedText::Template));
        assert!(rx.try_recv().is_err());
    }
}

#[test]
fn restored_bang_survives_idle_escape() {
    let mut app = attached();
    let (tx, mut rx) = mpsc::channel(1);
    let literal = " !example";
    app.update(Update::RestoredInputs(vec![queued(
        QueuedInputKind::FollowUp,
        literal,
    )]));
    escape(&mut app, &tx);
    assert_eq!(app.editor.text(), literal);
    assert_eq!(app.editor.queued, Some(QueuedText::Literal));
    assert!(rx.try_recv().is_err());
}

#[test]
fn protected_queue_filters_before_staging_and_never_promotes_the_only_safe_template() {
    for automatic in [false, true] {
        let mut app = attached();
        let session = app.session.as_ref().unwrap().id;
        let branch_id = app.branch.as_ref().unwrap().id;
        let (tx, mut rx) = mpsc::channel(4);
        let keep = Attachment::text("[note]".into(), "public".into()).item;
        let skip = Attachment::text("[other]".into(), "private".into()).item;
        let mut rejected = queued(QueuedInputKind::Steering, "/secret fixture [other]");
        rejected.attachments.push(skip);
        let mut accepted = queued(QueuedInputKind::FollowUp, "/review [note]");
        accepted.expanded = Some("review body".into());
        accepted.attachments.push(keep.clone());
        let later = NodeId::new();
        let previews = [rejected.id, accepted.id, later]
            .into_iter()
            .map(|id| QueuedInputPreview {
                images: Vec::new(),
                observer_reply: false,
                reply_during_tool: None,
                waiting_for_workspace: false,
                id: Some(id),
                goal_id: None,
                kind: QueuedInputKind::FollowUp,
                preview: String::new(),
            })
            .collect();
        app.input_queue = Some((branch_id, previews));
        app.pending = true;
        app.restoring_inputs = true;
        let items = vec![rejected, accepted];
        if automatic {
            restored(&mut app, items, &tx);
        } else {
            app.update(Update::RestoredInputs(items));
        }
        assert!(!app.pending && !app.restoring_inputs);
        let left = &app.input_queue.as_ref().unwrap().1;
        assert_eq!(left.len(), 1);
        assert_eq!(left[0].id, Some(later));
        assert_eq!(app.editor.text(), "/review [note]");
        assert_eq!(app.editor.queued, Some(QueuedText::Literal));
        assert!(app.attachments.selected(session, "[note] [other]") == [Attachment::stored(keep)]);
        app.key(key(KeyCode::Enter, KeyModifiers::NONE), &tx);
        assert!(app.protected.reserved() && rx.try_recv().is_err());
        app.key(key(KeyCode::Char('g'), KeyModifiers::CONTROL), &tx);
        app.key(key(KeyCode::Enter, KeyModifiers::NONE), &tx);
        assert!(matches!(
            rx.try_recv(),
            Ok(Action::Submit { text, from_queue: Some(QueuedText::Literal), .. })
                if text == "/review [note]"
        ));
    }
}

#[test]
fn protected_queue_rejects_marked_expansion_or_label_without_disturbing_history() {
    let mut app = attached();
    app.editor.record_history("old");
    app.editor
        .set_draft("unfinished", Some(QueuedText::Literal))
        .unwrap();
    app.editor.history_previous();
    let mut expansion = queued(QueuedInputKind::FollowUp, "/review");
    expansion.expanded = Some("before /secret fixture".into());
    let mut label = queued(QueuedInputKind::Steering, "body");
    label
        .attachments
        .push(Attachment::text("/secret fixture".into(), "body".into()).item);
    app.update(Update::RestoredInputs(vec![expansion, label]));
    assert!(app.attachments.is_empty());
    assert!(app.protected.reserved());
    assert!(!app.status.contains("history"));
    assert_eq!(app.editor.text(), "old");
    app.editor.history_next();
    assert_eq!(app.editor.text(), "unfinished");
    assert_eq!(app.editor.queued, Some(QueuedText::Literal));
    app.editor.history_previous();
    app.editor.history_previous();
    assert_eq!(app.editor.text(), "old");
}

#[test]
fn protected_queue_preserves_safe_order_and_hidden_unsent_edits() {
    let mut app = attached();
    app.editor.record_history("old");
    app.editor.set_text("unsent").unwrap();
    app.editor.history_previous();
    app.update(Update::RestoredInputs(vec![
        queued(QueuedInputKind::Steering, "/quit"),
        queued(QueuedInputKind::Steering, "/secret"),
        queued(QueuedInputKind::FollowUp, "later"),
    ]));
    assert_eq!(app.editor.text(), "/quit\n\nlater\n\nunsent");
    assert_eq!(app.editor.queued, Some(QueuedText::Literal));
    assert!(app.protected.reserved());
    app.editor.history_previous();
    assert_eq!(app.editor.text(), "old");
}

#[test]
fn search_then_completion_take_escape_before_immediate_steering() {
    let (mut app, _, _) = streaming();
    app.fullscreen = true;
    let (tx, mut rx) = mpsc::channel(4);
    app.key(key(KeyCode::Char('/'), KeyModifiers::NONE), &tx);
    assert!(app.input.menu.open());
    app.key(
        key(
            KeyCode::Char('f'),
            KeyModifiers::CONTROL | KeyModifiers::SHIFT,
        ),
        &tx,
    );
    assert!(app.search.is_some());
    escape(&mut app, &tx);
    assert!(app.search.is_none() && app.input.menu.open());
    assert!(rx.try_recv().is_err());
    // Old focus left on a finished child cannot eat the menu's Escape.
    app.agent_panel.focus = Some(SessionId::new());
    escape(&mut app, &tx);
    assert!(app.agent_panel.focus.is_none());
    assert!(!app.input.menu.active());
    assert_eq!(app.editor.text(), "/");
    assert!(rx.try_recv().is_err());
    escape(&mut app, &tx);
    assert!(matches!(rx.try_recv(), Ok(Action::SteerTurn(_))));
}

#[test]
fn interrupt_hints_agree_with_the_action_for_the_first_queued_message() {
    use super::super::tests::drawn_screen;
    use crate::keymap::{Action::AppInterrupt, Keymap};

    for key in ["esc", "f3"] {
        let (mut app, _, _) = streaming();
        if key != "esc" {
            app.set_keymap(Keymap::test_bindings(&[(AppInterrupt, key)]));
        }
        let hint = format!("{key} to interrupt and send now");
        for width in [80, 120] {
            let screen = drawn_screen(&mut app, width, 32);
            assert!(screen.contains(&format!("(press {hint})")), "{screen}");
            assert!(app.turn_label("Working", Some("0s"), width).contains(&hint));
        }
        assert_eq!(app.turn_label("Working", Some("0s"), 30), "Working (0s)");
        app.preview.as_mut().unwrap().prefill = Some(quip_types::PreviewPrefill {
            processed: 1,
            total: 1,
            eta_seconds: None,
            updated_at: 0,
        });
        assert_eq!(
            app.wait_progress(56).unwrap(),
            "Prompt read · waiting for reply"
        );
        assert!(app.wait_progress(80).unwrap().contains(&hint));
        app.input_queue.as_mut().unwrap().1[0].waiting_for_workspace = true;
        let screen = drawn_screen(&mut app, 120, 32);
        assert!(!screen.contains("send now"), "{screen}");
        assert!(
            app.turn_label("Working", Some("0s"), 80)
                .contains(&format!("{key} to interrupt"))
        );
    }
}

#[test]
fn interrupt_hints_skip_keys_claimed_by_clipboard_paste() {
    use super::super::tests::drawn_screen;
    use crate::keymap::{
        Action::{AppClipboardPasteImage, AppInterrupt},
        Keymap,
    };

    let (mut app, _, _) = streaming();
    let (tx, mut rx) = mpsc::channel(2);
    let bind =
        |keys| Keymap::test_bindings(&[(AppInterrupt, keys), (AppClipboardPasteImage, "f3")]);
    app.set_keymap(bind("f3"));
    app.preview.as_mut().unwrap().phase = TurnPhase::Compacting;
    let screen = drawn_screen(&mut app, 120, 32);
    assert!(screen.contains("Auto-compacting"), "{screen}");
    assert!(!screen.contains("f3 to cancel"), "{screen}");
    app.set_keymap(bind("f3 f4"));
    assert!(drawn_screen(&mut app, 120, 32).contains("f4 to cancel"));
    app.preview.as_mut().unwrap().phase = TurnPhase::Generating;
    app.set_keymap(bind("f3"));
    assert!(!drawn_screen(&mut app, 120, 32).contains("send now"));
    assert!(!app.turn_label("Working", None, 120).contains("interrupt"));
    app.key(key(KeyCode::F(3), KeyModifiers::NONE), &tx);
    assert!(app.attachments.paste.take().is_some());
    assert!(rx.try_recv().is_err());

    app.set_keymap(bind("f3 f4"));
    let hint = "f4 to interrupt and send now";
    let screen = drawn_screen(&mut app, 120, 32);
    assert!(screen.contains(&format!("(press {hint})")), "{screen}");
    assert!(app.turn_label("Working", None, 120).contains(hint));
    app.key(key(KeyCode::F(4), KeyModifiers::NONE), &tx);
    assert!(matches!(rx.try_recv(), Ok(Action::SteerTurn(_))));
}

#[test]
fn interrupt_hints_follow_legacy_aliases_and_active_viewport_keys() {
    use crate::keymap::{
        Action::{AppClipboardPasteImage, AppInterrupt},
        Keymap,
    };

    let (mut app, _, _) = streaming();
    let hint = |app: &App| app.turn_label("Working", None, 120);
    app.set_keymap(Keymap::test_bindings(&[(AppClipboardPasteImage, "ctrl+[")]));
    assert!(!hint(&app).contains("interrupt"));
    app.set_keymap(Keymap::test_bindings(&[(AppInterrupt, "pageUp")]));
    app.fullscreen = false;
    assert!(hint(&app).contains("pageUp to interrupt and send now"));
    app.fullscreen = true;
    assert!(!hint(&app).contains("interrupt"));

    // Interrupt also wins over detach when both are bound to Ctrl+D.
    app.set_keymap(Keymap::test_bindings(&[(AppInterrupt, "ctrl+d")]));
    let label = hint(&app);
    assert!(
        label.contains("ctrl+d to interrupt and send now"),
        "{label}"
    );
    assert!(
        !label.contains("close") && !label.contains("detach"),
        "{label}"
    );
    let (tx, mut rx) = mpsc::channel(2);
    assert!(!app.key(key(KeyCode::Char('d'), KeyModifiers::CONTROL), &tx));
    assert!(matches!(rx.try_recv(), Ok(Action::SteerTurn(_))));
}

#[test]
fn inspecting_live_output_hides_the_send_now_hint_until_escape_closes_it() {
    use super::super::tests::drawn_screen;

    let (mut app, _, _) = streaming();
    let (tx, mut rx) = mpsc::channel(2);
    app.preview.as_mut().unwrap().truncated = true;
    assert!(app.toggle_stream(&tx));
    let Action::InspectTurnPreview { reply, .. } = rx.try_recv().unwrap() else {
        panic!("expected preview request");
    };
    assert!(!drawn_screen(&mut app, 120, 32).contains("esc to interrupt"));
    escape(&mut app, &tx);
    assert!(reply.is_closed() && rx.try_recv().is_err());
    assert!(drawn_screen(&mut app, 120, 32).contains("esc to interrupt and send now"));
    escape(&mut app, &tx);
    assert!(matches!(rx.try_recv(), Ok(Action::SteerTurn(_))));
}

#[test]
fn focused_agents_take_escape_before_immediate_steering() {
    let (mut app, _, _) = streaming();
    let (tx, mut rx) = mpsc::channel(2);
    // An agent that just finished leaves focus on the panel until Esc.
    app.agent_panel.focus = Some(SessionId::new());
    let screen = super::super::tests::drawn_screen(&mut app, 120, 32);
    assert!(!screen.contains("esc to interrupt"));
    escape(&mut app, &tx);
    assert!(rx.try_recv().is_err());
    let screen = super::super::tests::drawn_screen(&mut app, 120, 32);
    assert!(screen.contains("esc to interrupt and send now"));
    escape(&mut app, &tx);
    assert!(matches!(rx.try_recv(), Ok(Action::SteerTurn(_))));
}

#[test]
fn attachment_read_takes_escape_before_immediate_steering() {
    use super::super::tests::drawn_screen;
    use crossterm::event::Event;

    let (mut app, _, _) = streaming();
    let (tx, mut rx) = mpsc::channel(2);
    app.attachments.reading = true;
    let screen = drawn_screen(&mut app, 120, 32);
    assert!(!screen.contains("esc to interrupt"));
    assert!(!screen.contains("edit all queued messages"));
    app.event(Event::Key(key(KeyCode::Esc, KeyModifiers::NONE)), &tx);
    assert!(!app.attachments.reading);
    assert!(rx.try_recv().is_err());
    let screen = drawn_screen(&mut app, 120, 32);
    assert!(screen.contains("esc to interrupt and send now"));
    assert!(screen.contains("edit all queued messages"));
    escape(&mut app, &tx);
    assert!(matches!(rx.try_recv(), Ok(Action::SteerTurn(_))));
}
