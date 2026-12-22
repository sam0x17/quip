use super::*;
use quip_runtime::{
    Settings, SettingsStore, abort_shutdown, commit_shutdown, lifecycle_status, prepare_shutdown,
    update_queue::UpdateQueue,
};

fn waiter(fixture: &Fixture) -> impl Drop + use<> {
    let paths = &fixture.paths;
    let queue = UpdateQueue::open(paths).unwrap().unwrap();
    let config = paths.config.canonicalize().unwrap();
    queue
        .stage(None, &"a".repeat(64), |digest| {
            Ok(config.join("service/bin").join(digest).join("quip"))
        })
        .unwrap();
    queue.announce_wait().unwrap()
}

// Let a scheduler race the installer for several turns of the event
// loop. This inspection must still show an open, idle daemon.
async fn prepare_after_turn(client: &mut Client, listener: &TcpListener) -> ShutdownTicket {
    let status = bounded(async {
        loop {
            let status = lifecycle_status(client).await.unwrap();
            assert!(status.admission_open);
            if !status.update_busy {
                return status;
            }
            sleep(Duration::from_millis(5)).await;
        }
    })
    .await;
    assert!(
        request_within(listener, Duration::from_millis(100))
            .await
            .is_none()
    );
    let ticket = ShutdownTicket::new(&status, false);
    let prepared = prepare_shutdown(client, &ticket).await.unwrap();
    assert_eq!(prepared.operation.unwrap().phase, ShutdownPhase::Prepared);
    ticket
}

#[tokio::test]
async fn update_keeps_the_runs_follow_up_and_leaves_its_successor_for_restart() {
    for resume in [true, false] {
        let fixture = Fixture::new();
        let (listener, endpoint) = listener().await;
        let store = SettingsStore::open(&fixture.paths.config).unwrap();
        let mut settings = Settings::default();
        settings.skills.enabled = false;
        settings.goals.resume_after_restart = resume;
        store.initialize(settings).unwrap();
        let (mut daemon, mut client) = fixture.start(&endpoint).await;
        let session = fixture.session(&mut client).await;
        let (run, mut first, next) =
            goals::queue_behind_user_turn(&mut client, &listener, &session).await;
        let waiting = waiter(&fixture);
        let follow_up = "Explain the first result as well.";
        queue_modes::queue(
            &mut client,
            &session,
            &run,
            QueuedInputKind::FollowUp,
            follow_up,
        )
        .await;
        goals::say(&mut first, "Here is the result.").await;
        let (mut second, body) = request(&listener).await;
        assert_eq!(agents::active_run(&mut client, session.id).await.id, run.id);
        assert_eq!(body.to_string().matches(follow_up).count(), 1);
        goals::say(&mut second, "Here is the explanation.").await;

        let ticket = prepare_after_turn(&mut client, &listener).await;
        let promoted = goals::view(&mut client, session.id, next).await;
        assert_eq!(promoted.record.slot, GoalSlot::Active);
        assert!(promoted.record.checkpoint.attempt.is_none());
        assert!(promoted.record.checkpoint.wake_at.unwrap() <= quip_runtime::now_ms());
        let committed = commit_shutdown(&mut client, &ticket).await.unwrap();
        assert_eq!(committed.operation.unwrap().phase, ShutdownPhase::Committed);
        bounded(daemon.task.take().unwrap()).await.unwrap().unwrap();
        drop(waiting);
        let (daemon, mut client) = settings::goal_daemon(&fixture, &endpoint, &store).await;
        assert_eq!(
            get_run(&mut client, run.id).await.state,
            RunState::Completed
        );
        if resume {
            let (mut call, body) = request(&listener).await;
            assert_eq!(body.to_string().matches(follow_up).count(), 1);
            assert!(body.to_string().contains("Cover the second result."));
            assert!(!body.to_string().contains("Only for the original goal."));
            goals::say(
                &mut call,
                &goals::completion("Covered the second result.", &[]),
            )
            .await;
            goals::await_status(&mut client, session.id, next, GoalStatusKind::Complete).await;
        } else {
            let paused = goals::view(&mut client, session.id, next).await;
            assert_eq!(paused.record.checkpoint.status, GoalStatusKind::Paused);
            assert_eq!(paused.reason.as_deref(), Some("RuntimeStopped"));
            assert!(paused.record.checkpoint.attempt.is_none());
        }
        assert!(
            request_within(&listener, Duration::from_millis(80))
                .await
                .is_none()
        );
        daemon.stop().await;
    }
}

#[tokio::test]
async fn abort_releases_the_child_and_a_vanished_waiter_releases_its_parent() {
    let fixture = Fixture::new();
    let (listener, endpoint) = listener().await;
    let (daemon, mut client) = fixture.start(&endpoint).await;
    let parent = fixture.session(&mut client).await;
    settings::turn(&mut client, &parent, "Check the fixture.").await;
    let (mut call, _) = request(&listener).await;
    reply(
        &mut call,
        &tool(
            "spawn",
            "agent_spawn",
            json!({"objective": "Check the fixture value", "workspace": "research"}),
        ),
    )
    .await;
    let (mut call, _) = request(&listener).await;
    let child = agents::list(&mut client, parent.id).await.pop().unwrap();
    let waiting = waiter(&fixture);
    // An installer that arrives too early cannot interrupt the parent.
    let busy = lifecycle_status(&mut client).await.unwrap();
    assert!(busy.update_busy);
    let early = ShutdownTicket::new(&busy, false);
    let refused = prepare_shutdown(&mut client, &early).await.unwrap();
    assert_eq!(refused.operation.unwrap().phase, ShutdownPhase::Refused);
    assert!(refused.admission_open);
    abort_shutdown(&mut client, &early).await.unwrap();

    agents::wait_for_child(&mut call, child.id, "wait").await;
    let ticket = prepare_after_turn(&mut client, &listener).await;
    assert!(
        abort_shutdown(&mut client, &ticket)
            .await
            .unwrap()
            .admission_open
    );
    let (mut call, _) = request_within(&listener, Duration::from_secs(3))
        .await
        .expect("child turn");
    agents::child_at(&mut client, child.id, AgentState::Running).await;
    goals::say(&mut call, "The fixture is ready.").await;
    agents::child_at(&mut client, child.id, AgentState::Complete).await;
    assert!(
        request_within(&listener, Duration::from_millis(100))
            .await
            .is_none()
    );
    drop(waiting);
    let (mut call, _) = request_within(&listener, Duration::from_secs(3))
        .await
        .expect("parent wake");
    let run = agents::active_run(&mut client, parent.id).await;
    goals::say(&mut call, "Confirmed.").await;
    assert_eq!(
        finished_run(&mut client, run.id).await.state,
        RunState::Completed
    );
    daemon.stop().await;
}
