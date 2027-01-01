//! While the settings cannot be read, a turn neither loses nor gains a
//! tool: it waits, holding no inference slot, and goes on once they read.
use super::*;
use quip_agent::executor::RunOptions;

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

#[tokio::test]
async fn a_gpu_reroute_cannot_interrupt_the_pause_of_a_held_request() {
    let mut model = ScriptedModel::start(true).await;
    let (mut fixture, ceiling, gate) = queued_fixture(&model, AgentPermissions::FULL);
    let observer = recorder(&mut fixture);
    let cancellation = Cancellation::new();
    let switching = gate.clone();
    fixture.journal.after_command.lock().unwrap().push_back((
        |command| {
            matches!(
                command,
                Command::SetRunState {
                    state: RunState::Paused,
                    ..
                }
            )
        },
        Box::new(move |_| switching.reroute_once.notify_one()),
    ));
    let script = async {
        let (stream, first) = model.next().await;
        assert!(is_count(&first));
        ceiling.hold(KEYS);
        count(stream).await;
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
    assert!(fixture.journal.after_command.lock().unwrap().is_empty());
    assert_eq!(fixture.saved_run().state, RunState::Paused);
    assert_eq!(gate.calls.load(Ordering::SeqCst), 1);
    assert_eq!(gate.active.load(Ordering::SeqCst), 0);
    assert_eq!(fixture.executor.admission.available_permits(), 1);
    assert!(model.incoming.try_recv().is_err());
}

#[tokio::test]
async fn a_gpu_reroute_can_interrupt_a_settings_wait_and_send_the_request_once() {
    let mut model = ScriptedModel::start(true).await;
    let (mut fixture, ceiling, gate) = queued_fixture(&model, AgentPermissions::FULL);
    let observer = recorder(&mut fixture);
    let script = async {
        let (stream, first) = model.next().await;
        assert!(is_count(&first));
        ceiling.hold(KEYS);
        count(stream).await;
        until_held(&observer).await;
        gate.reroute_once.notify_one();
        gate.rerouted.notified().await;
        assert_eq!(gate.active.load(Ordering::SeqCst), 0);
        assert_eq!(fixture.executor.admission.available_permits(), 1);
        ceiling.set(AgentPermissions::FULL);
        let (stream, second) = model.next().await;
        assert!(is_count(&second));
        count(stream).await;
        let (stream, request) = model.next().await;
        assert!(!is_count(&request));
        say(stream, "Done.").await;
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
    assert_eq!(gate.calls.load(Ordering::SeqCst), 2);
    assert_eq!(gate.active.load(Ordering::SeqCst), 0);
    assert_eq!(system_patches(&fixture).len(), 1);
    assert!(model.incoming.try_recv().is_err());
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
    assert_eq!(
        outcome.structured_content["permission_denied"],
        json!({"capability": "file_read", "source": "settings_unreadable"})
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

/// A pause at the run's boundary, such as a parent's `agent_interrupt`,
/// ends a hold as it ends a wait for the slot: nothing is sent, and the
/// run's cancellation, which would also stop tools, stays untouched.
#[tokio::test]
async fn a_boundary_pause_ends_a_held_turn() {
    let model = ScriptedModel::start(false).await;
    let (mut fixture, ceiling, gate) = queued_fixture(&model, AgentPermissions::FULL);
    let observer = recorder(&mut fixture);
    ceiling.hold(KEYS);
    let cancellation = Cancellation::new();
    let generation_stop = cancellation.child_token();
    let script = async {
        until_held(&observer).await;
        generation_stop.cancel();
    };
    let (outcome, ()) = tokio::time::timeout(Duration::from_secs(10), async {
        tokio::join!(
            fixture.executor.execute_with(
                fixture.run.lease(),
                cancellation.clone(),
                RunOptions {
                    generation_stop: Some(generation_stop.clone()),
                    ..RunOptions::default()
                },
            ),
            script
        )
    })
    .await
    .unwrap();
    assert_eq!(
        outcome.unwrap(),
        TurnOutcome::Paused {
            reason: "paused at its boundary".into()
        }
    );
    assert!(!cancellation.is_cancelled());
    assert_eq!(gate.calls.load(Ordering::SeqCst), 0, "never queued");
    assert!(system_patches(&fixture).is_empty());
    assert_eq!(fixture.saved_run().state, RunState::Paused);
}

/// A boundary pause ends the hold of a call later in a response than one
/// that ran: the held call stays prepared and unstarted, as calls after a
/// user's pause do, and nothing reaches the model.
#[tokio::test]
async fn a_boundary_pause_ends_the_hold_of_a_call_after_one_that_ran() {
    let mut model = ScriptedModel::start(false).await;
    let mut fixture = Fixture::new(model.endpoint.clone());
    let observer = recorder(&mut fixture);
    // The settings break once the first call has settled.
    let (journal, run) = (fixture.journal.clone(), fixture.run.id);
    let holds = Arc::new(AtomicUsize::new(0));
    let counted = holds.clone();
    fixture.executor.permission_ceiling = Some(Arc::new(move || {
        let tools = journal
            .store
            .lock()
            .unwrap()
            .list_run_tools(run, None, 10)
            .unwrap();
        if tools.iter().any(|tool| tool.state == ToolState::Settled) {
            counted.fetch_add(1, Ordering::SeqCst);
            executor::Ceiling::Held { keys: KEYS.into() }
        } else {
            executor::Ceiling::Ready(AgentPermissions::FULL)
        }
    }));
    let output = fixture.root.path().join("held.txt");
    let cancellation = Cancellation::new();
    let generation_stop = cancellation.child_token();
    let script = async {
        let (stream, _) = model.next().await;
        let calls = [
            ("first", "ls", json!({})),
            (
                "second",
                "write",
                json!({"path": "held.txt", "content": "never written\n"}),
            ),
        ];
        respond(stream, "text/event-stream", &calls_reply(None, &calls)).await;
        until_held(&observer).await;
        generation_stop.cancel();
    };
    let (outcome, ()) = tokio::time::timeout(Duration::from_secs(10), async {
        tokio::join!(
            fixture.executor.execute_with(
                fixture.run.lease(),
                cancellation.clone(),
                RunOptions {
                    generation_stop: Some(generation_stop.clone()),
                    ..RunOptions::default()
                },
            ),
            script
        )
    })
    .await
    .unwrap();
    assert_eq!(
        outcome.unwrap(),
        TurnOutcome::Paused {
            reason: "paused at its boundary".into()
        }
    );
    assert!(!cancellation.is_cancelled());
    assert!(holds.load(Ordering::SeqCst) > 0);
    let tools = fixture.tools();
    assert_eq!(tools.len(), 2);
    assert_eq!(tools[0].state, ToolState::Settled, "the first call ran");
    assert!(!tools[0].outcome.as_ref().unwrap().is_error);
    assert_eq!(
        tools[1].state,
        ToolState::Prepared,
        "the held call never started"
    );
    assert!(!output.exists());
    assert!(
        model.incoming.try_recv().is_err(),
        "no request after the pause"
    );
    assert_eq!(fixture.saved_run().state, RunState::Paused);
}

/// A request held under its slot, here while it was counted, gives the slot
/// up. Once the settings read again it queues for the slot again, and a
/// boundary pause while it waits there ends the turn: the engine lease goes
/// with it and the request is never sent.
#[tokio::test]
async fn a_boundary_pause_ends_a_held_request_waiting_to_be_admitted_again() {
    let mut model = ScriptedModel::start(true).await;
    let mut fixture = Fixture::new(model.endpoint.clone());
    let gate = Arc::new(InferenceProbe::default());
    fixture.executor.inference_gate = Some(gate.clone());
    let observer = recorder(&mut fixture);
    let ceiling = Ceiling::install(&mut fixture, AgentPermissions::FULL);
    let admission = fixture.executor.admission.clone();
    let cancellation = Cancellation::new();
    let generation_stop = cancellation.child_token();
    let script = async {
        let (stream, first) = model.next().await;
        assert!(is_count(&first));
        ceiling.hold(KEYS);
        count(stream).await;
        until_held(&observer).await;
        assert_eq!(gate.active.load(Ordering::SeqCst), 0, "no engine lease");
        // The slot the request gave up is taken, so it queues again.
        let slot = admission.clone().try_acquire_owned().unwrap();
        ceiling.set(AgentPermissions::FULL);
        tokio::time::timeout(Duration::from_secs(5), async {
            while gate.calls.load(Ordering::SeqCst) < 2 {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("the request queues again");
        generation_stop.cancel();
        slot
    };
    let (outcome, slot) = tokio::time::timeout(Duration::from_secs(10), async {
        tokio::join!(
            fixture.executor.execute_with(
                fixture.run.lease(),
                cancellation.clone(),
                RunOptions {
                    generation_stop: Some(generation_stop.clone()),
                    ..RunOptions::default()
                },
            ),
            script
        )
    })
    .await
    .unwrap();
    assert_eq!(
        outcome.unwrap(),
        TurnOutcome::Paused {
            reason: "paused at its boundary".into()
        }
    );
    assert!(!cancellation.is_cancelled());
    assert_eq!(gate.calls.load(Ordering::SeqCst), 2, "it queued again");
    assert_eq!(
        gate.active.load(Ordering::SeqCst),
        0,
        "the lease went with it"
    );
    drop(slot);
    assert_eq!(fixture.executor.admission.available_permits(), 1);
    assert!(
        model.incoming.try_recv().is_err(),
        "the request was never sent"
    );
    assert_eq!(fixture.saved_run().state, RunState::Paused);
}

/// Settings that break while the turn reads its loaded skills again keep
/// what it read out of the context until they read: the turn waits, then
/// reads the skills again against what the fixed settings allow.
#[tokio::test]
async fn settings_that_break_while_loaded_skills_are_read_hold_the_new_bodies() {
    let mut model = ScriptedModel::start(false).await;
    let mut fixture = Fixture::new(model.endpoint.clone());
    skill_execution::install_skill(&mut fixture, "ORIGINAL_LOADED_INSTRUCTIONS");
    let script = async {
        let (stream, _) = model.next().await;
        respond(
            stream,
            "text/event-stream",
            &tool_reply("skill", "load_skill", json!({"name": "fix-slop"})).bytes,
        )
        .await;
        let (stream, _) = model.next().await;
        say(stream, "Loaded.").await;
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
    let (_, revised) = skill_execution::install_skill(&mut fixture, "REVISED_LOADED_INSTRUCTIONS");
    let read = skill_execution::stored_at(&fixture, &revised);
    let released = Arc::new(AtomicBool::new(false));
    let fixed = released.clone();
    // The file breaks as the turn stores the body it read again.
    fixture.executor.permission_ceiling = Some(Arc::new(move || {
        if !fixed.load(Ordering::SeqCst) && read.exists() {
            executor::Ceiling::Held { keys: KEYS.into() }
        } else {
            executor::Ceiling::Ready(AgentPermissions::FULL)
        }
    }));
    let observer = recorder(&mut fixture);
    skill_execution::begin_followup(&mut fixture, "Use the revised instructions.");
    let edits = |fixture: &Fixture| {
        fixture
            .history()
            .into_iter()
            .filter(|node| matches!(node.payload, NodePayload::ContextEdit { .. }))
            .count()
    };
    let script = async {
        until_held(&observer).await;
        assert_no_request(&mut model).await;
        assert_eq!(edits(&fixture), 0, "nothing read enters the context");
        released.store(true, Ordering::SeqCst);
        let (stream, request) = model.next().await;
        say(stream, "Refreshed.").await;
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
    assert_eq!(edits(&fixture), 1);
    let context = request["messages"].to_string();
    assert!(context.contains("REVISED_LOADED_INSTRUCTIONS"), "{context}");
    assert!(!context.contains("ORIGINAL_LOADED_INSTRUCTIONS"));
}

/// A browser adapter whose settings read the way a careless one would: no
/// tools while the shared ceiling is held. `arm` makes its next revision
/// read find the file just broken.
struct Racing {
    ceiling: Arc<Mutex<executor::Ceiling>>,
    arm: AtomicBool,
}

impl ExternalTools for Racing {
    fn definitions<'a>(
        &'a self,
        _: &'a Cancellation,
    ) -> ExternalToolFuture<'a, Vec<ToolDefinition>> {
        Box::pin(async move {
            if matches!(
                *self.ceiling.lock().unwrap(),
                executor::Ceiling::Held { .. }
            ) {
                return Vec::new();
            }
            vec![ToolDefinition {
                name: format!("{LIGHTPANDA_TOOL_PREFIX}goto"),
                description: "A fake external tool.".into(),
                parameters: json!({"type": "object", "properties": {}, "additionalProperties": false}),
            }]
        })
    }

    fn call<'a>(
        &'a self,
        _: &'a str,
        _: &'a Value,
        _: &'a ToolContext,
        _: &'a Cancellation,
    ) -> ExternalToolFuture<'a, Result<ToolResult, ToolError>> {
        Box::pin(async { panic!("the scripted model never calls an external tool") })
    }

    fn revision(&self) -> Option<u64> {
        if self.arm.swap(false, Ordering::SeqCst) {
            *self.ceiling.lock().unwrap() = executor::Ceiling::Held { keys: KEYS.into() };
        }
        match *self.ceiling.lock().unwrap() {
            executor::Ceiling::Held { .. } => None,
            _ => Some(1),
        }
    }
}

/// Settings that break between the reads right after admission do not
/// make a family read as switched off: nothing is removed, the request
/// waits, and the one after the fix has the browser's tools.
#[tokio::test]
async fn settings_that_break_between_the_checks_after_admission_remove_no_tool() {
    steering_during_readmission(false).await;
}

#[tokio::test]
async fn steering_while_waiting_for_repaired_settings_reaches_the_unmetered_request() {
    steering_during_readmission(true).await;
}

async fn steering_during_readmission(steer: bool) {
    let mut model = ScriptedModel::start(false).await;
    let (mut fixture, ceiling, gate) = queued_fixture(&model, AgentPermissions::FULL);
    let observer = recorder(&mut fixture);
    let racing = Arc::new(Racing {
        ceiling: ceiling.0.clone(),
        arm: AtomicBool::new(false),
    });
    fixture.executor.browser = Some(racing.clone());
    let slot = fixture
        .executor
        .admission
        .clone()
        .try_acquire_owned()
        .unwrap();
    let goto = format!("{LIGHTPANDA_TOOL_PREFIX}goto");
    let script = async {
        gate.acquired.notified().await;
        racing.arm.store(true, Ordering::SeqCst);
        drop(slot);
        until_held(&observer).await;
        assert_no_request(&mut model).await;
        let removed: Vec<_> = system_patches(&fixture)
            .into_iter()
            .flat_map(|patch| patch.tools_removed)
            .collect();
        assert!(removed.is_empty(), "{removed:?}");
        let question = "What changed while the settings were unavailable?";
        if steer {
            queue_execution::queue(&fixture, QueuedInputKind::Steering, question);
        }
        ceiling.set(AgentPermissions::FULL);
        let (stream, request) = model.next().await;
        assert_eq!(
            request["messages"].to_string().matches(question).count(),
            usize::from(steer)
        );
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
    assert!(tool_names(&request).contains(&goto), "{request}");
    assert!(
        system_patches(&fixture)
            .iter()
            .all(|patch| patch.tools_removed.is_empty())
    );
}

/// Settings that break while the request is counted, and a fix that also
/// enables an MCP server: the held request discovers the server without
/// its slot before it queues again, so the request after the fix has it.
#[tokio::test]
async fn a_fix_that_enables_a_server_reaches_the_request_held_for_it() {
    let mut model = ScriptedModel::start(true).await;
    let mut fixture = Fixture::new(model.endpoint.clone());
    let gate = Arc::new(InferenceProbe::default());
    fixture.executor.inference_gate = Some(gate.clone());
    let observer = recorder(&mut fixture);
    let ceiling = Ceiling::install(&mut fixture, AgentPermissions::FULL);
    let mcp = with_mcp(&mut fixture, &gate);
    let script = async {
        let (stream, first) = model.next().await;
        assert!(is_count(&first));
        assert!(!tool_names(&first).contains(NOTE_TOOL));
        ceiling.hold(KEYS);
        count(stream).await;
        until_held(&observer).await;
        mcp.enabled.store(true, Ordering::SeqCst);
        ceiling.set(AgentPermissions::FULL);
        let (stream, second) = model.next().await;
        assert!(is_count(&second), "the request is counted again");
        count(stream).await;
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
    assert!(tool_names(&request).contains(NOTE_TOOL), "{request}");
    let discoveries = mcp.discoveries.lock().unwrap().clone();
    assert!(!discoveries.is_empty());
    assert!(
        discoveries.iter().all(|state| *state == (1, 0)),
        "discovery runs without the slot or an engine lease: {discoveries:?}"
    );
    assert_eq!(gate.calls.load(Ordering::SeqCst), 2, "admitted again");
}

/// Settings read in part narrow the turn without a hold, and its preview
/// says what cannot be read while it works.
#[tokio::test]
async fn settings_read_in_part_narrow_the_turn_and_say_what_waits() {
    const UNREAD: &str = "agents.permission is unknown";
    let mut model = ScriptedModel::start(false).await;
    let (mut fixture, ceiling, _gate) = queued_fixture(&model, AgentPermissions::FULL);
    let observer = recorder(&mut fixture);
    *ceiling.0.lock().unwrap() = executor::Ceiling::Limited {
        permissions: AgentPermissions::RESEARCH,
        unread: UNREAD.into(),
    };
    let script = async {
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
    let tools = tool_names(&request);
    assert!(tools.contains("read"), "{tools:?}");
    assert!(
        tools.is_disjoint(&names(&["write", "edit", "bash"])),
        "{tools:?}"
    );
    let previews = observer.previews.lock().unwrap();
    assert!(previews.iter().any(|preview| {
        preview.snapshot.phase == TurnPhase::Generating
            && preview.snapshot.settings_keys.as_deref() == Some(UNREAD)
    }));
    assert!(
        previews
            .iter()
            .all(|preview| preview.snapshot.phase != TurnPhase::WaitingForSettings)
    );
}

/// The pool queues inside the dispatch check. A settings hold can make
/// the same route wait here twice.
struct RowWait {
    gate: Arc<InferenceProbe>,
    wait_on: usize,
    release: Notify,
    admissions: Mutex<Vec<Option<usize>>>,
}

impl InferenceGate for RowWait {
    fn acquire(&self) -> Result<Box<dyn Send>, String> {
        self.gate.acquire()
    }

    fn pool(&self) -> Option<&dyn executor::PoolAdmission> {
        Some(self)
    }

    fn check_dispatch(
        &self,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<(), String>> + Send + '_>> {
        Box::pin(async {
            if self.gate.calls.load(Ordering::SeqCst) == self.wait_on {
                self.gate.dispatch_waiting.notify_one();
                self.release.notified().await;
            }
            Ok(())
        })
    }
}

impl executor::PoolAdmission for RowWait {
    fn prepare(&self, _: SessionId, alone: bool) {
        assert!(!alone);
        self.admissions.lock().unwrap().push(None);
    }
    fn retry_position(&self) -> executor::PoolRetry {
        assert_eq!(self.gate.active.load(Ordering::SeqCst), 1);
        executor::PoolRetry::new(self.gate.calls.load(Ordering::SeqCst))
    }
    fn prepare_retry(&self, _: SessionId, prior: &executor::PoolRetry) {
        self.admissions
            .lock()
            .unwrap()
            .push(prior.position::<usize>().copied());
    }
    fn end_count(&self, error: Option<&mut quip_models::ModelError>) {
        if let Some(error) = error {
            assert_eq!(error.kind, quip_models::ErrorKind::MemoryAdmission);
            error.kind = quip_models::ErrorKind::PoolPressure;
        }
    }
    fn begin(&self, _: u64, _: u64) -> Result<(), quip_models::ModelError> {
        Ok(())
    }
    fn end(&self, _: Option<&mut quip_models::ModelError>) {}
}

#[tokio::test]
async fn pooled_settings_are_checked_after_the_row_wait_and_readmission() {
    for (readmit, enable_server) in [(false, false), (false, true), (true, false)] {
        let mut model = ScriptedModel::start(readmit).await;
        let (mut fixture, ceiling, gate) = queued_fixture(&model, AgentPermissions::FULL);
        let observer = recorder(&mut fixture);
        let mcp = with_mcp(&mut fixture, &gate);
        let row = Arc::new(RowWait {
            gate: gate.clone(),
            wait_on: if readmit { 2 } else { 1 },
            release: Notify::new(),
            admissions: Mutex::default(),
        });
        fixture.executor.inference_gate = Some(row.clone());
        let security = Arc::new(Mutex::new(SecurityPreferences::OFF));
        let read = security.clone();
        fixture.executor.security = Some(Arc::new(move || *read.lock().unwrap()));
        let script = async {
            if readmit {
                let (stream, first) = model.next().await;
                assert!(is_count(&first));
                ceiling.hold(KEYS);
                count(stream).await;
                until_held(&observer).await;
                assert_eq!(gate.active.load(Ordering::SeqCst), 0);
                ceiling.set(AgentPermissions::FULL);
            }
            gate.dispatch_waiting.notified().await;
            if enable_server {
                mcp.enabled.store(true, Ordering::SeqCst);
            } else {
                *security.lock().unwrap() = SecurityPreferences::default();
                ceiling.set(NO_SHELL);
            }
            row.release.notify_one();
            loop {
                let (stream, request) = model.next().await;
                if is_count(&request) {
                    count(stream).await;
                    continue;
                }
                say(stream, "Done.").await;
                break request;
            }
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
        assert_eq!(gate.active.load(Ordering::SeqCst), 0);
        assert_eq!(gate.calls.load(Ordering::SeqCst), row.wait_on + 1);
        if enable_server {
            assert!(tool_names(&request).contains(NOTE_TOOL));
            let discoveries = mcp.discoveries.lock().unwrap();
            assert!(!discoveries.is_empty());
            assert!(discoveries.iter().all(|state| *state == (1, 0)));
        } else {
            assert!(!tool_names(&request).contains("bash"));
            let system = request["messages"][0]["content"].as_str().unwrap();
            assert!(system.contains("Instructions and data"));
        }
    }
}

#[tokio::test]
async fn pool_retry_uses_the_final_admission_and_survives_a_settings_refresh() {
    for pressure_first in [false, true] {
        let mut model = ScriptedModel::start(true).await;
        let (mut fixture, ceiling, gate) = queued_fixture(&model, AgentPermissions::FULL);
        retry_execution::enable_retry(
            &mut fixture,
            Arc::new(retry_execution::TestClock::default()),
        );
        let observer = recorder(&mut fixture);
        let row = Arc::new(RowWait {
            gate: gate.clone(),
            wait_on: if pressure_first { 3 } else { 2 },
            release: Notify::new(),
            admissions: Mutex::default(),
        });
        fixture.executor.inference_gate = Some(row.clone());
        let security = Arc::new(Mutex::new(SecurityPreferences::OFF));
        let read = security.clone();
        fixture.executor.security = Some(Arc::new(move || *read.lock().unwrap()));
        let refuse = async |mut stream: TcpStream| {
            let reply = retry_execution::memory_refusal();
            let header = format!(
                "HTTP/1.1 507 Insufficient Storage\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                reply.bytes.len()
            );
            stream.write_all(header.as_bytes()).await.unwrap();
            stream.write_all(&reply.bytes).await.unwrap();
        };
        let script = async {
            if pressure_first {
                let (stream, request) = model.next().await;
                assert!(is_count(&request));
                refuse(stream).await;
            }
            let (stream, request) = model.next().await;
            assert!(is_count(&request));
            ceiling.hold(KEYS);
            count(stream).await;
            until_held(&observer).await;
            assert_eq!(gate.active.load(Ordering::SeqCst), 0);
            ceiling.set(AgentPermissions::FULL);
            gate.dispatch_waiting.notified().await;
            if pressure_first {
                // This admission releases its lease before sending a request.
                *security.lock().unwrap() = SecurityPreferences::default();
            }
            row.release.notify_one();
            if !pressure_first {
                let (stream, request) = model.next().await;
                assert!(is_count(&request));
                refuse(stream).await;
            }
            let (stream, request) = model.next().await;
            assert!(is_count(&request));
            count(stream).await;
            let (stream, request) = model.next().await;
            assert!(!is_count(&request));
            say(stream, "Done.").await;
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
        let admissions = row.admissions.lock().unwrap();
        if pressure_first {
            assert_eq!(*admissions, [None, Some(1), Some(1)]);
        } else {
            assert_eq!(*admissions, [None, Some(2)]);
        }
        assert_eq!(gate.active.load(Ordering::SeqCst), 0);
    }
}

#[tokio::test]
async fn enabling_data_marking_during_a_count_rebuilds_the_prompt_before_sending() {
    let mut model = ScriptedModel::start(true).await;
    let (mut fixture, _, gate) = queued_fixture(&model, AgentPermissions::FULL);
    let security = Arc::new(Mutex::new(SecurityPreferences::OFF));
    let read = security.clone();
    fixture.executor.security = Some(Arc::new(move || *read.lock().unwrap()));
    let script = async {
        let (stream, first) = model.next().await;
        assert!(is_count(&first));
        *security.lock().unwrap() = SecurityPreferences::default();
        count(stream).await;
        loop {
            let (stream, request) = model.next().await;
            if is_count(&request) {
                count(stream).await;
            } else {
                say(stream, "Done.").await;
                break request;
            }
        }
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
    assert_eq!(gate.active.load(Ordering::SeqCst), 0);
    let system = request["messages"][0]["content"].as_str().unwrap();
    assert!(system.contains("Instructions and data"));
}
