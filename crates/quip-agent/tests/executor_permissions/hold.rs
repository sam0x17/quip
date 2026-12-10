//! While the settings cannot be read, a turn neither loses nor gains a
//! tool: it waits, holding no inference slot, and goes on once they read.
use super::*;

const KEYS: &str = "invalid TOML at line 3";

/// The longest a held turn takes to notice that the settings read again.
const RECHECK: Duration = Duration::from_millis(250);

fn recorder(fixture: &mut Fixture) -> Arc<RecordingTurnObserver> {
    let observer = Arc::new(RecordingTurnObserver::new(fixture.journal.clone()));
    fixture.executor.observer = Some(observer.clone());
    observer
}

/// Waits until the turn reports that it waits for the settings, naming
/// `KEYS`.
async fn until_held(observer: &RecordingTurnObserver) {
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let held = observer.previews.lock().unwrap().iter().any(|preview| {
                preview.snapshot.phase == TurnPhase::WaitingForSettings
                    && preview.snapshot.settings_keys.as_deref() == Some(KEYS)
            });
            if held {
                break;
            }
            observer.changed.notified().await;
        }
    })
    .await
    .expect("the turn reports the hold");
}

/// Nothing reaches the model while the turn is held.
async fn assert_no_request(model: &mut ScriptedModel) {
    tokio::time::sleep(RECHECK * 2).await;
    assert!(model.incoming.try_recv().is_err(), "no request while held");
}

#[tokio::test]
async fn a_turn_that_cannot_read_its_settings_waits_without_a_slot_or_a_patch() {
    let mut model = ScriptedModel::start(false).await;
    let (mut fixture, ceiling, gate) = queued_fixture(&model, AgentPermissions::FULL);
    let observer = recorder(&mut fixture);
    ceiling.hold(KEYS);
    let script = async {
        until_held(&observer).await;
        assert_no_request(&mut model).await;
        assert!(system_patches(&fixture).is_empty(), "nothing patched");
        assert_eq!(gate.calls.load(Ordering::SeqCst), 0, "never queued");
        assert_eq!(fixture.executor.admission.available_permits(), 1);
        let fixed = std::time::Instant::now();
        ceiling.set(AgentPermissions::FULL);
        let (stream, request) = model.next().await;
        assert!(fixed.elapsed() < Duration::from_secs(1));
        say(stream, "Done.").await;
        request
    };
    let (outcome, request) = tokio::time::timeout(Duration::from_secs(10), async {
        tokio::join!(
            fixture
                .executor
                .execute(fixture.run.lease(), Cancellation::new()),
            script
        )
    })
    .await
    .unwrap();
    assert_eq!(outcome.unwrap(), TurnOutcome::Completed);
    assert!(tool_names(&request).contains("bash"));
    assert_eq!(system_patches(&fixture).len(), 1, "only the first patch");
    observer.assert_ordered(fixture.run.lease());
}

/// Settings that break while the request waits for the slot send it back:
/// it gives the slot up, waits, and queues again with its tools unchanged.
#[tokio::test]
async fn settings_that_break_while_queued_give_the_slot_up_until_they_read() {
    let mut model = ScriptedModel::start(false).await;
    let (mut fixture, ceiling, gate) = queued_fixture(&model, AgentPermissions::RESEARCH);
    let observer = recorder(&mut fixture);
    let slot = fixture
        .executor
        .admission
        .clone()
        .try_acquire_owned()
        .unwrap();
    let script = async {
        gate.acquired.notified().await;
        ceiling.hold(KEYS);
        drop(slot);
        until_held(&observer).await;
        assert_no_request(&mut model).await;
        assert_eq!(gate.active.load(Ordering::SeqCst), 0, "no engine lease");
        assert_eq!(fixture.executor.admission.available_permits(), 1);
        ceiling.set(AgentPermissions::RESEARCH);
        let (stream, request) = model.next().await;
        say(stream, "Done.").await;
        request
    };
    let (outcome, request) = tokio::time::timeout(Duration::from_secs(10), async {
        tokio::join!(
            fixture
                .executor
                .execute(fixture.run.lease(), Cancellation::new()),
            script
        )
    })
    .await
    .unwrap();
    assert_eq!(outcome.unwrap(), TurnOutcome::Completed);
    assert!(!tool_names(&request).contains("write"));
    assert_eq!(gate.calls.load(Ordering::SeqCst), 2, "it queued again");
    assert_eq!(system_patches(&fixture).len(), 1, "only the first patch");
}

/// Settings that break while the request is counted, under its slot: the
/// request gives the slot up where it is, waits, is admitted again, and is
/// prepared and counted again.
#[tokio::test]
async fn settings_that_break_during_token_counting_give_the_slot_up_in_place() {
    let mut model = ScriptedModel::start(true).await;
    let mut fixture = Fixture::new(model.endpoint.clone());
    let gate = Arc::new(InferenceProbe::default());
    fixture.executor.inference_gate = Some(gate.clone());
    let observer = recorder(&mut fixture);
    let ceiling = Ceiling::install(&mut fixture, AgentPermissions::FULL);
    let mut patches = 0;
    let script = async {
        let (stream, first) = model.next().await;
        assert!(is_count(&first));
        patches = system_patches(&fixture).len();
        ceiling.hold(KEYS);
        count(stream).await;
        until_held(&observer).await;
        assert_no_request(&mut model).await;
        assert_eq!(gate.active.load(Ordering::SeqCst), 0, "no engine lease");
        assert_eq!(fixture.executor.admission.available_permits(), 1);
        ceiling.set(AgentPermissions::FULL);
        let (stream, second) = model.next().await;
        assert!(is_count(&second), "the request is counted again");
        count(stream).await;
        let (stream, request) = model.next().await;
        assert!(!is_count(&request));
        say(stream, "Done.").await;
        request
    };
    let (outcome, request) = tokio::time::timeout(Duration::from_secs(10), async {
        tokio::join!(
            fixture
                .executor
                .execute(fixture.run.lease(), Cancellation::new()),
            script
        )
    })
    .await
    .unwrap();
    assert_eq!(outcome.unwrap(), TurnOutcome::Completed);
    assert!(tool_names(&request).contains("bash"));
    assert_eq!(gate.calls.load(Ordering::SeqCst), 2, "admitted again");
    assert_eq!(system_patches(&fixture).len(), patches, "nothing patched");
}

/// Holds the ceiling while one of the run's tools is in `state`, until
/// `released`.
fn hold_while(
    fixture: &mut Fixture,
    state: ToolState,
    released: Arc<AtomicBool>,
) -> Arc<AtomicUsize> {
    let journal = fixture.journal.clone();
    let run = fixture.run.id;
    let holds = Arc::new(AtomicUsize::new(0));
    let counted = holds.clone();
    fixture.executor.permission_ceiling = Some(Arc::new(move || {
        let tools = journal
            .store
            .lock()
            .unwrap()
            .list_run_tools(run, None, 10)
            .unwrap();
        if !released.load(Ordering::SeqCst) && tools.iter().any(|tool| tool.state == state) {
            counted.fetch_add(1, Ordering::SeqCst);
            executor::Ceiling::Held { keys: KEYS.into() }
        } else {
            executor::Ceiling::Ready(AgentPermissions::FULL)
        }
    }));
    holds
}

/// A call prepared when the settings break neither starts nor is refused:
/// it starts once they read, against what they then allow.
#[tokio::test]
async fn a_call_prepared_when_the_settings_break_waits_unstarted() {
    let mut model = ScriptedModel::start(false).await;
    let mut fixture = Fixture::new(model.endpoint.clone());
    let observer = recorder(&mut fixture);
    let released = Arc::new(AtomicBool::new(false));
    let holds = hold_while(&mut fixture, ToolState::Prepared, released.clone());
    let output = fixture.root.path().join("held.txt");
    let script = async {
        let (stream, _) = model.next().await;
        respond(
            stream,
            "text/event-stream",
            &tool_reply(
                "held-write",
                "write",
                json!({"path": "held.txt", "content": "written once readable\n"}),
            )
            .bytes,
        )
        .await;
        until_held(&observer).await;
        assert_no_request(&mut model).await;
        let tools = fixture.tools();
        assert_eq!(tools.len(), 1);
        assert_eq!(tools[0].state, ToolState::Prepared, "not started");
        assert!(!output.exists());
        released.store(true, Ordering::SeqCst);
        let (stream, _) = model.next().await;
        say(stream, "Written.").await;
    };
    let (outcome, ()) = tokio::time::timeout(Duration::from_secs(10), async {
        tokio::join!(
            fixture
                .executor
                .execute(fixture.run.lease(), Cancellation::new()),
            script
        )
    })
    .await
    .unwrap();
    assert_eq!(outcome.unwrap(), TurnOutcome::Completed);
    assert!(holds.load(Ordering::SeqCst) > 0);
    assert_eq!(
        std::fs::read_to_string(&output).unwrap(),
        "written once readable\n"
    );
    let tools = fixture.tools();
    assert!(!tools[0].outcome.as_ref().unwrap().is_error);
}

/// The file breaks in the moment between the check before a call starts and
/// the call itself: the call is refused with the reason.
#[tokio::test]
async fn a_call_that_finds_the_settings_unreadable_as_it_starts_is_refused_with_the_reason() {
    let mut model = ScriptedModel::start(false).await;
    let mut fixture = Fixture::new(model.endpoint.clone());
    let holds = hold_while(
        &mut fixture,
        ToolState::Started,
        Arc::new(AtomicBool::new(false)),
    );
    let script = async {
        let (stream, _) = model.next().await;
        respond(
            stream,
            "text/event-stream",
            &tool_reply("broken", "ls", json!({})).bytes,
        )
        .await;
        let (stream, _) = model.next().await;
        say(stream, "Noted.").await;
    };
    let (outcome, ()) = tokio::time::timeout(Duration::from_secs(10), async {
        tokio::join!(
            fixture
                .executor
                .execute(fixture.run.lease(), Cancellation::new()),
            script
        )
    })
    .await
    .unwrap();
    assert_eq!(outcome.unwrap(), TurnOutcome::Completed);
    assert_eq!(holds.load(Ordering::SeqCst), 1);
    let tools = fixture.tools();
    let outcome = tools[0].outcome.as_ref().unwrap();
    assert!(outcome.is_error);
    assert!(
        format!("{outcome:?}").contains(&executor::settings_unreadable(KEYS)),
        "{outcome:?}"
    );
}

#[tokio::test]
async fn cancelling_a_held_turn_pauses_it() {
    let model = ScriptedModel::start(false).await;
    let (mut fixture, ceiling, _gate) = queued_fixture(&model, AgentPermissions::FULL);
    let observer = recorder(&mut fixture);
    ceiling.hold(KEYS);
    let cancellation = Cancellation::new();
    let script = async {
        until_held(&observer).await;
        cancellation.cancel();
    };
    let (outcome, ()) = tokio::time::timeout(Duration::from_secs(10), async {
        tokio::join!(
            fixture
                .executor
                .execute(fixture.run.lease(), cancellation.clone()),
            script
        )
    })
    .await
    .unwrap();
    assert_eq!(
        outcome.unwrap(),
        TurnOutcome::Paused {
            reason: "turn cancelled while waiting for settings".into()
        }
    );
    assert!(system_patches(&fixture).is_empty());
}
