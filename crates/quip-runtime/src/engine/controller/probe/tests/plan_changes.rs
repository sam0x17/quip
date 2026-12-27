//! A real daemon transition around a mock managed Mac engine.
use super::*;
use crate::capacity::elastic::rows_check;

const FIXED: Option<(u8, u64)> = Some((4, 131_072));
const ORDINARY: u64 = 729_088;

async fn fixture(stopped: bool) -> (Harness, Client, SettingsStore) {
    let mut harness = Harness::new(None);
    harness.initialize().await;
    harness.measure(1, ORDINARY);
    rows_check::save_fixture(&harness.paths.state, &harness.receipt().unwrap());
    save_mac_probe(&mut harness, None);
    if stopped {
        harness.inhibit();
    }
    let store = SettingsStore::open(&harness.paths.config).unwrap();
    let client = harness.start().await;
    (harness, client, store)
}

fn request(store: &SettingsStore, rows: Option<(u8, u64)>) -> CapacityCommand {
    let snap = store.load().unwrap();
    CapacityCommand::ApplyPlan {
        revision: snap.stamp.revision,
        digest: snap.stamp.digest,
        model: snap.settings.execution.managed_model().unwrap().into(),
        rows,
        start: CapacityStart::TurnBoundary,
        wait_seconds: Some(10),
    }
}

/// Hold a real turn at the mock model and wait for the daemon's drain
/// barrier. The caller can now race a second client or a settings writer
/// against the accepted selection without relying on process timing.
async fn pending_change(
    h: &Harness,
    client: &mut Client,
    store: &SettingsStore,
) -> (Run, TcpStream, CapacityRun) {
    let upstream = Upstream::start(h).await;
    let session = h.session(client).await;
    let running = turn_run(
        ask(
            client,
            ClientAction::StartTurn(Box::new(begin_turn(&session))),
        )
        .await,
    );
    let (stream, _) = upstream.chat().await;
    let started = capacity(client, request(store, FIXED)).await.run.unwrap();
    let pending = run_until(client, |run| run.phase == CapacityPhase::Pending).await;
    assert_eq!(pending.run_id, started.run_id);
    assert!(pending.after.is_none());
    (running, stream, pending)
}

#[tokio::test]
async fn a_second_apply_cannot_replace_a_choice_waiting_for_a_turn() {
    let (mut h, mut client, store) = fixture(false).await;
    let original = store.load().unwrap();
    let previous = h.receipt();
    let generations = h.generations();
    let (turn, mut stream, pending) = pending_change(&h, &mut client, &store).await;
    let mut other = Client::connect(&h.paths).await.unwrap();
    let duplicate = ask(
        &mut other,
        ClientAction::Capacity(Box::new(request(&store, FIXED))),
    )
    .await
    .unwrap_err();
    assert_eq!(duplicate.code, ErrorCode::Busy);
    assert!(duplicate.message.contains(&pending.run_id));
    let observed = capacity(&mut other, CapacityCommand::Status)
        .await
        .run
        .unwrap();
    assert_eq!(observed.run_id, pending.run_id);
    assert_eq!(observed.phase, CapacityPhase::Pending);
    assert_eq!(store.load().unwrap().stamp, original.stamp);
    assert_eq!(h.generations(), generations);

    sse(&mut stream, &answer("Done.")).await;
    assert_eq!(
        settled(&mut client, turn.id).await.state,
        RunState::Completed
    );
    let applied = finished(&mut other).await;
    assert_eq!(applied.run_id, pending.run_id);
    assert_eq!(applied.phase, CapacityPhase::Applied, "{applied:?}");
    assert_eq!(applied.after.unwrap().context_tokens, 131_072);
    assert_eq!(
        store.load().unwrap().stamp.revision,
        original.stamp.revision + 1
    );
    assert_eq!(h.receipt(), previous);
    let history = read_capacity_history(&h.paths.state).unwrap().unwrap();
    assert_eq!(history.events.len(), 1);
    assert_eq!(history.events[0].run_id, pending.run_id);
    assert!(h.script.trigger().is_none());
    h.stop().await;
}

#[tokio::test]
async fn the_settings_and_base_are_rechecked_after_the_turn_before_stopping() {
    for replace_base in [false, true] {
        let (mut h, mut client, store) = fixture(false).await;
        let generations = h.generations();
        let original = engine(&mut client, EngineCommand::Status).await.unwrap();
        let (turn, mut stream, pending) = pending_change(&h, &mut client, &store).await;
        let mut expected = store.load().unwrap();
        let mut receipt = h.receipt().unwrap();
        if replace_base {
            // The same sizes on a different measurement need a new review.
            receipt.measured_at_ms += 1;
            write_receipt(&h.paths.state, &receipt).unwrap();
            rows_check::save_fixture(&h.paths.state, &receipt);
        } else {
            expected = store
                .update_document(&expected.stamp, &format!("# Changed.\n{}", expected.toml))
                .unwrap();
        }
        sse(&mut stream, &answer("Done.")).await;
        assert_eq!(
            settled(&mut client, turn.id).await.state,
            RunState::Completed
        );
        let refused = finished(&mut client).await;
        assert_eq!(refused.run_id, pending.run_id);
        assert_eq!(refused.phase, CapacityPhase::Deferred, "{refused:?}");
        assert!(
            refused
                .detail
                .as_deref()
                .unwrap()
                .contains("saved Mac capacity plan")
        );
        assert!(refused.after.is_none());
        assert_eq!(store.load().unwrap().toml, expected.toml);
        assert_eq!(h.receipt(), Some(receipt));
        assert_eq!(h.generations(), generations);
        let live = engine(&mut client, EngineCommand::Status).await.unwrap();
        assert_eq!(live.process_id, original.process_id);
        assert!(!live.inhibited);
        assert!(h.script.trigger().is_none());
        h.stop().await;
    }
}

#[tokio::test]
async fn only_a_forced_engine_stop_preempts_a_choice_draining_a_turn() {
    let (mut h, mut client, store) = fixture(false).await;
    let original = store.load().unwrap();
    let previous = h.receipt();
    let generations = h.generations();
    let (turn, _stream, pending) = pending_change(&h, &mut client, &store).await;
    let busy = engine(&mut client, EngineCommand::Stop { force: false })
        .await
        .unwrap_err();
    assert_eq!(busy.code, ErrorCode::Busy);
    let observed = capacity(&mut client, CapacityCommand::Status)
        .await
        .run
        .unwrap();
    assert_eq!(observed.run_id, pending.run_id);
    assert_eq!(observed.phase, CapacityPhase::Pending);

    let stopped = engine(&mut client, EngineCommand::Stop { force: true })
        .await
        .unwrap();
    assert!(stopped.inhibited);
    assert_eq!(stopped.process_id, None);
    let cancelled = finished(&mut client).await;
    assert_eq!(cancelled.run_id, pending.run_id);
    assert_eq!(cancelled.phase, CapacityPhase::Cancelled, "{cancelled:?}");
    assert!(cancelled.after.is_none());
    assert_eq!(settled(&mut client, turn.id).await.state, RunState::Blocked);
    assert_eq!(store.load().unwrap().stamp, original.stamp);
    assert_eq!(h.receipt(), previous);
    assert_eq!(h.generations(), generations);
    assert!(h.script.trigger().is_none());
    h.stop().await;
}

#[tokio::test]
async fn a_verified_choice_and_automatic_share_the_same_base() {
    for stopped in [false, true] {
        let (mut h, mut client, store) = fixture(stopped).await;
        let previous = h.receipt();
        let generation = h.generations();
        let original = store.load().unwrap();
        for (i, rows) in [FIXED, None].into_iter().enumerate() {
            let window = rows.map_or(ORDINARY, |(_, window)| window);
            let start = capacity(&mut client, request(&store, rows))
                .await
                .run
                .unwrap();
            let run = finished(&mut client).await;
            assert_eq!(run.run_id, start.run_id);
            assert_eq!(run.phase, CapacityPhase::Applied, "{run:?}");
            assert_eq!(run.applies_at_next_start, stopped);
            let after = run.after.unwrap();
            assert_eq!(after.context_tokens, window);
            assert_eq!(after.automatic, rows.is_none());
            assert_eq!(h.receipt(), previous);
            assert!(h.script.trigger().is_none());
            let saved = store.load().unwrap();
            assert_eq!(saved.stamp.revision, original.stamp.revision + 1 + i as u64);
            assert_eq!(saved.settings.capacity.plan.is_some(), rows.is_some());
            let status = engine(&mut client, EngineCommand::Status).await.unwrap();
            assert_eq!(status.inhibited, stopped);
            assert_eq!(status.process_id.is_none(), stopped);
            if stopped {
                assert_eq!(generation, h.generations());
            } else {
                let applied = read_applied(&h.paths.state).unwrap().unwrap();
                assert_eq!(applied.context_tokens, window);
                let maximum = rows.map_or(FULL_CONTEXT_TOKENS, |(_, window)| window);
                assert_eq!(staged(&h.newest_generation()).1, [maximum].into());
                let row = &chat_model_catalog(&mut client).await.models[0];
                assert_eq!(row.context_tokens, maximum);
                assert_eq!(row.context.as_ref().unwrap().default, window);
            }
        }
        assert_eq!(
            read_capacity_history(&h.paths.state)
                .unwrap()
                .unwrap()
                .events
                .len(),
            2
        );
        h.stop().await;
    }
}

#[tokio::test]
async fn stale_requests_and_a_second_config_are_rejected_before_drain() {
    let (mut h, mut client, store) = fixture(false).await;
    let generations = h.generations();
    let initial = store.load().unwrap();
    let request_fixed = request(&store, FIXED);
    let other = h.paths.config.with_file_name("other config");
    let another = SettingsStore::open(&other).unwrap();
    assert_eq!(
        another.initialize(initial.settings.clone()).unwrap().stamp,
        initial.stamp
    );
    let paths = RuntimePaths::new(&h.paths.state, other).unwrap();
    let mut wrong = Client::connect(&paths).await.unwrap();
    let error = ask(
        &mut wrong,
        ClientAction::Capacity(Box::new(request_fixed.clone())),
    )
    .await
    .unwrap_err();
    assert!(error.message.contains("model location"), "{error:?}");
    let edited = store
        .update_document(&initial.stamp, &format!("# Changed.\n{}", initial.toml))
        .unwrap();
    for command in [
        request_fixed,
        request(&store, Some((2, 65_536))),
        request(&store, None),
    ] {
        let error = ask(&mut client, ClientAction::Capacity(Box::new(command)))
            .await
            .unwrap_err();
        assert_eq!(error.code, ErrorCode::Conflict);
    }
    assert_eq!(store.load().unwrap().stamp, edited.stamp);
    assert_eq!(h.generations(), generations);
    assert!(read_probe_run(&h.paths.state).unwrap().is_none());
    h.stop().await;
}

#[tokio::test]
async fn an_unpublished_launch_cannot_change_settings_or_lose_a_newer_edit() {
    for problem in ["cancel", "edit", "launch", "measurement"] {
        let (mut h, mut client, store) = fixture(false).await;
        h.script.hold_launch();
        let mut expected = store.load().unwrap();
        let mut base = h.receipt().unwrap();
        let start = capacity(&mut client, request(&store, FIXED))
            .await
            .run
            .unwrap();
        bounded(h.script.launch_held()).await;
        assert_eq!(store.load().unwrap().toml, expected.toml);
        match problem {
            "cancel" => {
                capacity(
                    &mut client,
                    CapacityCommand::CancelObserved {
                        run_id: start.run_id,
                    },
                )
                .await;
            }
            "edit" => {
                expected = store
                    .update_document(&expected.stamp, &format!("# Changed.\n{}", expected.toml))
                    .unwrap();
            }
            "launch" => fs::write(h.python.join("fail-launches"), "1").unwrap(),
            "measurement" => {
                base.measured_at_ms += 1;
                write_receipt(&h.paths.state, &base).unwrap();
                rows_check::save_fixture(&h.paths.state, &base);
            }
            _ => unreachable!(),
        }
        h.script.let_launch();
        let run = finished(&mut client).await;
        assert_eq!(
            run.phase,
            if problem == "cancel" {
                CapacityPhase::Cancelled
            } else {
                CapacityPhase::Failed
            },
            "{problem}: {run:?}"
        );
        assert!(run.after.is_none());
        assert_eq!(store.load().unwrap().toml, expected.toml);
        assert_eq!(h.receipt(), Some(base));
        assert_eq!(
            read_applied(&h.paths.state)
                .unwrap()
                .unwrap()
                .context_tokens,
            ORDINARY
        );
        assert!(
            engine(&mut client, EngineCommand::Status)
                .await
                .unwrap()
                .process_id
                .is_some()
        );
        h.stop().await;
    }
}
