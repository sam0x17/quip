use super::*;

#[tokio::test]
async fn a_late_provider_check_cannot_send_on_a_reassigned_slot() {
    let harness = loaded().await;
    let gate = Arc::new(harness.gate);
    let routes = controller(&gate, &harness.fake);
    let worker = FixedSlots::bind(gate.clone()).await.unwrap();
    let a = route(&routes).await;
    let first = admit(&a).await;
    let b = route(&routes).await;
    let sibling = admit(&b).await;
    let c = route(&routes).await;
    let mut grant = Box::pin(admit(&c));
    tokio::select! {
        _ = &mut grant => panic!("both slots are still reserved"),
        () = eventually("third request in queue", || worker.ledger().activity().queued == 1) => {}
    }

    // Let the provider take A's preparation, then pause its last GPU check.
    pool(&a).begin(128, 64).unwrap();
    harness.fake.with(|s| s.gpu.foreign = python(600));
    let mut stale = Box::pin(a.provider.complete(chat(A)));
    tokio::select! {
        result = &mut stale => panic!("expected a compute wait, got {result:?}"),
        () = harness.clock.slept(1) => {}
    }
    assert!(gate.loader.wait_status().is_some());

    // B retains its slot. Dropping A grants its slot to C synchronously,
    // even though C's own GPU check must wait for A to release the mutex.
    drop(first);
    let activity = worker.ledger().activity();
    assert_eq!((activity.queued, activity.in_flight), (0, 2));
    assert!(worker.ledger().admission_status().0);
    harness.fake.with(|s| s.gpu.foreign.clear());
    harness.clock.advance(timing().gpu_poll);
    let error = timeout(Duration::from_secs(5), stale)
        .await
        .unwrap()
        .unwrap_err();
    assert_eq!(error.kind, ErrorKind::Backend);
    assert_eq!(error.message, "llama.cpp slot unavailable");
    assert!(harness.fake.with(|s| s.chats.is_empty()));

    let replacement = timeout(Duration::from_secs(5), grant).await.unwrap();
    pool(&c).begin(128, 64).unwrap();
    let answer = c.provider.complete(chat(C)).await.unwrap();
    pool(&c).end(None);
    assert!(answer.text.contains("222222222"));
    harness.fake.with(|s| {
        assert_eq!(s.chat_markers, ["222222222"]);
        assert_eq!(s.chat_slots, [Some(1)]);
    });
    drop((replacement, sibling, c, b, a));
    assert!(worker.ledger().activity().drained());
    assert!(worker.ledger().drains().is_empty());
    assert!(routes.is_idle());
}

#[tokio::test]
async fn a_queued_request_checks_each_gpu_again_after_grant_and_at_send() {
    let harness = loaded().await;
    let gate = Arc::new(harness.gate);
    let routes = controller(&gate, &harness.fake);
    let a = route(&routes).await;
    let first = admit(&a).await;
    let b = route(&routes).await;
    let _sibling = admit(&b).await;
    let c = route(&routes).await;
    let worker = FixedSlots::bind(gate.clone()).await.unwrap();
    let waiting = c.gate.as_ref().unwrap();
    let _lease = waiting.acquire().unwrap();
    let mut grant = waiting.check_dispatch();
    tokio::select! {
        result = &mut grant => panic!("expected a slot wait, got {result:?}"),
        () = eventually("third request in queue", || worker.ledger().activity().queued == 1) => {}
    }
    harness.fake.with(|s| {
        let gpu = &mut s.more_gpus[0];
        gpu.worker_mib = Some(gpu.idle_free_mib - 1_087);
    });
    drop(first);
    tokio::select! {
        result = &mut grant => panic!("expected a memory wait, got {result:?}"),
        () = harness.clock.slept(1) => {}
    }
    assert!(gate.loader.wait_status().unwrap().contains("1,087 MiB"));
    assert!(harness.fake.with(|s| s.chats.is_empty()));
    harness
        .fake
        .with(|s| s.more_gpus[0].worker_mib = Some(WORKER_MIB));
    harness.clock.advance(timing().gpu_poll);
    timeout(Duration::from_secs(5), grant)
        .await
        .unwrap()
        .unwrap();
    assert!(gate.loader.wait_status().is_none());

    pool(&c).begin(128, 64).unwrap();
    harness.fake.with(|s| s.gpu.foreign = python(600));
    let mut send = Box::pin(c.provider.complete(chat(C)));
    tokio::select! {
        result = &mut send => panic!("expected a compute wait, got {result:?}"),
        () = harness.clock.slept(2) => {}
    }
    assert!(gate.loader.wait_status().is_some());
    assert!(harness.fake.with(|s| s.chats.is_empty()));
    harness.fake.with(|s| s.gpu.foreign.clear());
    harness.clock.advance(timing().gpu_poll);
    timeout(Duration::from_secs(5), send)
        .await
        .unwrap()
        .unwrap();
    pool(&c).end(None);
    assert!(gate.loader.wait_status().is_none());
    assert_eq!(harness.fake.with(|s| s.chat_markers.clone()), ["222222222"]);
    assert_eq!(harness.fake.unload_requests(), 0);
    assert_eq!(harness.fake.load_requests(), 1);
}

#[tokio::test]
async fn retirement_can_retry_only_a_preparation_refused_before_dispatch() {
    for prepared in [false, true] {
        let harness = loaded().await;
        let gate = Arc::new(harness.gate);
        let routes = controller(&gate, &harness.fake);
        let active = route(&routes).await;
        let lease = admit(&active).await;
        pool(&active).begin(128, 64).unwrap();
        let stream = active.provider.stream(chat(A)).await.unwrap();
        let next = route(&routes).await;
        let _held = admit(&next).await;
        let waiting = next.gate.as_ref().unwrap();
        if prepared {
            pool(&next).begin(128, 64).unwrap();
        }
        assert!(waiting.reassign_refused().is_none());
        drop((stream, lease));
        assert!(active.gate.as_ref().unwrap().reassign_refused().is_none());
        // The retirement signal alone never proves the outcome.
        assert!(waiting.reassign_refused().is_none());
        if prepared {
            assert!(next.provider.complete(chat(B)).await.is_err());
        } else {
            assert!(pool(&next).begin(128, 64).is_err());
        }
        assert!(waiting.reassign_refused().is_some());
        assert!(waiting.reassign_refused().is_none());
        assert_eq!(harness.fake.with(|s| s.chat_markers.clone()), ["123456789"]);
    }
}

#[tokio::test]
async fn a_count_refused_by_retirement_reassigns_only_the_unsent_request() {
    for harness in [loaded().await, shared().await] {
        let gate = Arc::new(harness.gate);
        let routes = controller(&gate, &harness.fake);
        let a = route(&routes).await;
        let lease = admit(&a).await;
        pool(&a).begin(128, 64).unwrap();
        let first = a.provider.stream(chat(A)).await.unwrap();
        let b = route(&routes).await;
        let _held = admit(&b).await;
        let waiting = b.gate.as_ref().unwrap();
        pool(&b).begin_count();
        drop((first, lease));
        let mut count = b.provider.count_tokens(&chat(B)).await;
        assert_eq!(count.as_ref().unwrap_err().kind, ErrorKind::Cancelled);
        assert!(waiting.reassign_refused().is_none());
        pool(&b).end_count(count.as_mut().err());
        assert!(waiting.reassign_refused().is_some());
        assert!(waiting.reassign_refused().is_none());
        assert_eq!(harness.fake.with(|s| s.tokenizer_requests), 0);
        assert_eq!(harness.fake.with(|s| s.chat_markers.clone()), ["123456789"]);
    }
}

#[tokio::test]
async fn a_sent_sibling_cannot_claim_a_refusal_when_the_router_retires() {
    let harness = loaded().await;
    let gate = Arc::new(harness.gate);
    let routes = controller(&gate, &harness.fake);
    let a = route(&routes).await;
    let lease = admit(&a).await;
    pool(&a).begin(128, 64).unwrap();
    let first = a.provider.stream(chat(A)).await.unwrap();
    let b = route(&routes).await;
    let _held = admit(&b).await;
    pool(&b).begin(128, 64).unwrap();
    let second = b.provider.stream(chat(B)).await.unwrap();
    drop((first, lease));
    drop(second);
    // A retained provider can still attempt a count. It cannot authorize
    // replay of the completion that was already sent.
    assert!(b.provider.count_tokens(&chat(B)).await.is_err());
    let gate = b.gate.as_ref().unwrap();
    assert!(gate.reassign_refused().is_none());
    assert!(gate.reassign_before_send().is_none());
    assert_eq!(harness.fake.with(|s| s.chats.len()), 2);
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn a_probe_yields_the_controller_to_a_turn_waiting_for_a_replacement() {
    use quip_types::CapacityStart;
    for policy in [
        CapacityStart::Idle,
        CapacityStart::TurnBoundary,
        CapacityStart::RequestBoundary,
    ] {
        let harness = loaded().await;
        let gate = Arc::new(harness.gate);
        let routes = controller(&gate, &harness.fake);
        let a = route(&routes).await;
        let lease = admit(&a).await;
        pool(&a).begin(128, 64).unwrap();
        let stream = a.provider.stream(chat(A)).await.unwrap();
        drop((stream, lease, a));
        let (inference, capacity) = generation(&gate, &harness.fake);
        EngineRoutes::check_retiring_probe(inference, capacity, policy).await;
        assert_eq!(harness.fake.load_requests(), 1);
    }
}

#[tokio::test]
async fn sustained_shortage_or_cancellation_releases_an_unsent_grant() {
    for at_send in [false, true] {
        for cancel in [false, true] {
            let harness = loaded().await;
            let gate = Arc::new(harness.gate);
            let routes = controller(&gate, &harness.fake);
            let worker = FixedSlots::bind(gate.clone()).await.unwrap();
            let next = route(&routes).await;
            let lease = if at_send {
                let lease = admit(&next).await;
                pool(&next).begin(128, 64).unwrap();
                Some(lease)
            } else {
                None
            };
            harness.fake.with(|s| {
                let gpu = &mut s.more_gpus[0];
                gpu.worker_mib = Some(gpu.idle_free_mib - 1_087);
            });
            let mut waiting = Box::pin(async {
                if at_send {
                    next.provider
                        .complete(chat(C))
                        .await
                        .err()
                        .map(|err| err.to_string())
                } else {
                    worker
                        .reserve(request())
                        .await
                        .err()
                        .map(|err| err.to_string())
                }
            });
            for tick in 1..LOW_RESERVE_READINGS {
                tokio::select! {
                    result = &mut waiting => panic!("expected reserve wait, got {result:?}"),
                    () = harness.clock.slept(usize::from(tick)) => {}
                }
                assert!(gate.loader.wait_status().unwrap().contains("1,087 MiB"));
                assert_eq!(worker.ledger().activity().in_flight, 1);
                if cancel {
                    break;
                }
                harness.clock.advance(timing().gpu_poll);
            }
            if !cancel {
                let error = timeout(Duration::from_secs(5), &mut waiting)
                    .await
                    .unwrap()
                    .unwrap();
                assert!(error.contains("1,087 MiB"), "{error}");
            }
            drop((waiting, lease));
            assert!(worker.ledger().activity().drained());
            assert!(gate.loader.wait_status().is_none());
            assert!(harness.fake.with(|s| s.chats.is_empty()));
            harness
                .fake
                .with(|s| s.more_gpus[0].worker_mib = Some(WORKER_MIB));
            let _next = timeout(Duration::from_secs(5), worker.reserve(request()))
                .await
                .unwrap()
                .unwrap();
            assert_eq!(harness.fake.load_requests(), 1);
            assert_eq!(harness.fake.unload_requests(), 0);
        }
    }
}

#[tokio::test]
async fn returning_chats_keep_their_slots_after_the_lease_ends() {
    let harness = loaded().await;
    let gate = Arc::new(harness.gate);
    let routes = controller(&gate, &harness.fake);
    let (a, b, c) = (SessionId::new(), SessionId::new(), SessionId::new());
    for (session, marker) in [(a, A), (b, B), (b, B), (a, A), (c, C)] {
        let turn = route_for(&routes, session, Some(RunId::new())).await;
        let _lease = admit(&turn).await;
        pool(&turn).begin(128, 64).unwrap();
        turn.provider.complete(chat(marker)).await.unwrap();
        pool(&turn).end(None);
    }
    // A cold root takes the highest empty slot. B leaves A's prefix
    // alone. Both return to their own slots. C replaces the older B.
    assert_eq!(
        harness.fake.with(|s| s.chat_slots.clone()),
        [Some(1), Some(0), Some(0), Some(1), Some(0)]
    );
    assert!(routes.is_idle());
}

#[tokio::test]
async fn a_confirmed_empty_prefix_changes_the_next_slot_choice() {
    let harness = loaded().await;
    let gate = Arc::new(harness.gate);
    let routes = controller(&gate, &harness.fake);
    let first = SessionId::new();
    for (session, marker) in [(first, A), (SessionId::new(), B)] {
        let turn = route_for(&routes, session, None).await;
        let _lease = admit(&turn).await;
        pool(&turn).begin(128, 64).unwrap();
        turn.provider.complete(chat(marker)).await.unwrap();
        pool(&turn).end(None);
    }
    // Slot 1 was used first. A fresh reading confirms it still has a
    // prefix, while slot 0 has been purged.
    harness.fake.with(|state| {
        state.slots[0]["n_prompt_tokens"] = json!(0);
        state.slots[1]["n_prompt_tokens"] = json!(128);
    });
    let third = route(&routes).await;
    let lease = admit(&third).await;
    pool(&third).begin(128, 64).unwrap();
    third.provider.complete(chat(C)).await.unwrap();
    pool(&third).end(None);
    assert_eq!(
        harness.fake.with(|s| s.chat_slots.clone()),
        [Some(1), Some(0), Some(0)]
    );
    drop((lease, third));
    assert!(routes.is_idle());
}

const LARGE: u32 = 262_144;
const SMALL: u32 = 131_072;
const TOTAL: u32 = 2 * LARGE + 4096;

async fn shared() -> Harness {
    let harness = staged_shared().await;
    timeout(Duration::from_secs(5), harness.dispatch())
        .await
        .unwrap()
        .unwrap();
    harness
}

async fn staged_shared() -> Harness {
    use crate::capacity::plan::LinuxLayout;
    use crate::engine::llama::{
        staging::{Inventory, Section},
        tests::{fixture, two_gpus, unreadable_gpu},
    };

    let root = private_temp();
    let mut model = fixture(root.path());
    model.context_tokens = LARGE;
    let devices = two_gpus(unreadable_gpu());
    let layout = LinuxLayout::shared(4, KvCache::F16, TOTAL).unwrap();
    let prepared = Inventory::default()
        .add_section(
            &model,
            Some(&devices),
            &model.validated_layout(Some(&devices)).unwrap(),
            Section::for_model(layout, true),
        )
        .unwrap();
    let mut harness = Harness::split(LARGE).await;
    harness.gate.loader.offload.as_mut().unwrap().split = prepared.split;
    let mut memory = split_memory(&[20, 22], u64::from(TOTAL), 1);
    for (i, bytes) in prepared
        .pool
        .as_ref()
        .unwrap()
        .context_bytes
        .iter()
        .enumerate()
    {
        memory["devices"][i]["context"] = json!(bytes);
    }
    harness.gate.loader = harness.gate.loader.with_pool(prepared.pool);
    harness.fake.with(|state| {
        state.memory = Some(memory);
        state.properties = properties_for(TOTAL);
        state.properties["total_slots"] = json!(4);
        state.slots = Value::Array(
            (0..4)
                .map(|id| json!({"id":id, "is_processing":false, "n_ctx":TOTAL}))
                .collect(),
        );
    });
    harness
}

#[tokio::test]
async fn lost_status_during_a_shared_load_does_not_queue_an_unverifiable_swap() {
    let harness = staged_shared().await;
    harness.fake.with(|s| s.load = LoadScript::Stuck);
    let gate = Arc::new(harness.gate);
    let routes = controller(&gate, &harness.fake);
    let failed = Arc::new(AtomicBool::new(false));
    FixedPool::new(&gate)
        .unwrap()
        .recover_on_failure(failed.clone());
    let turn = route(&routes).await;
    let request = turn.gate.as_ref().unwrap();
    let _lease = request.acquire().unwrap();
    let mut dispatch = request.check_dispatch();
    tokio::select! {
        result = &mut dispatch => panic!("expected a loading worker, got {result:?}"),
        () = harness.fake.wait_for("loading") => {}
    }
    harness.fake.with(|s| s.drop_status = true);
    let reason = timeout(Duration::from_secs(5), dispatch)
        .await
        .unwrap()
        .unwrap_err();
    assert!(reason.contains("stopped responding"), "{reason}");
    assert!(reason.contains("/run-resume"), "{reason}");
    assert!(!failed.load(Ordering::Acquire));
    assert!(request.reassign_before_send().is_none());
    assert!(harness.fake.with(|s| s.chats.is_empty()));
    assert_eq!(harness.fake.unload_requests(), 0);
}

#[tokio::test]
async fn cancelling_a_timed_out_unload_keeps_the_next_request_off_that_worker() {
    let mut harness = staged_shared().await;
    harness.gate.loader.timing.stall = Duration::from_secs(1);
    harness.fake.with(|s| {
        s.load = LoadScript::Stuck;
        s.ignore_unload = true;
    });
    {
        let dispatch = harness.dispatch();
        tokio::select! {
            result = dispatch => panic!("expected to be unloading, got {result:?}"),
            () = eventually("unload started", || harness.fake.unload_requests() == 1) => {}
        }
    }
    let reason = timeout(Duration::from_secs(3), harness.dispatch())
        .await
        .unwrap()
        .unwrap_err();
    assert!(reason.contains("could not confirm"), "{reason}");
    assert_eq!(harness.fake.load_requests(), 1);
    assert_eq!(harness.fake.unload_requests(), 1);
}

#[tokio::test]
async fn an_unconfirmed_unload_blocks_the_turn_instead_of_waiting_for_a_replacement() {
    let mut harness = staged_shared().await;
    harness.gate.loader.timing.stall = Duration::from_secs(1);
    harness.gate.loader.timing.unload_timeout = Duration::ZERO;
    harness.fake.with(|state| {
        state.load = LoadScript::Stuck;
        state.ignore_unload = true;
    });
    let gate = Arc::new(harness.gate);
    let routes = controller(&gate, &harness.fake);
    let failed = Arc::new(AtomicBool::new(false));
    FixedPool::new(&gate)
        .unwrap()
        .recover_on_failure(failed.clone());

    // A second request can arrive during the first load. Neither one
    // can be redirected to a generation waiting on this same worker.
    let first = route(&routes).await;
    let second = route(&routes).await;
    let blocked = async |route: &InferenceRoute| {
        let request = route.gate.as_ref().unwrap();
        let _lease = request.acquire().unwrap();
        let reason = request.check_dispatch().await.unwrap_err();
        assert!(reason.contains("no progress loading"), "{reason}");
        assert!(reason.contains("quip engine restart --force"), "{reason}");
        assert!(reason.contains("/run-resume"), "{reason}");
        assert!(request.reassign_before_send().is_none());
    };
    timeout(Duration::from_secs(5), async {
        tokio::join!(blocked(&first), blocked(&second));
    })
    .await
    .unwrap();
    assert!(!failed.load(Ordering::Acquire));
    assert_eq!(harness.fake.load_requests(), 1);
    assert_eq!(harness.fake.unload_requests(), 1);
    assert_eq!(harness.fake.status(), "loading");
    drop((first, second));

    // A late ready status and an unreadable status do not confirm exit.
    for unreadable in [false, true] {
        harness.fake.with(|state| {
            state.status = "loaded";
            state.drop_status = unreadable;
        });
        let next = route(&routes).await;
        blocked(&next).await;
    }
    assert_eq!(harness.fake.unload_requests(), 1);
    assert!(harness.fake.with(|state| state.chats.is_empty()));
    assert!(routes.is_idle());

    // Once the router confirms exit, the same generation can load again.
    harness.fake.with(|state| {
        state.drop_status = false;
        state.status = "unloaded";
        state.ignore_unload = false;
        state.load = LoadScript::Succeed;
    });
    let resumed = route(&routes).await;
    let _lease = admit(&resumed).await;
    assert_eq!(harness.fake.load_requests(), 2);
    assert!(!failed.load(Ordering::Acquire));
}

fn automatic_pool(gate: &Arc<LlamaGate>, fake: &FakeRouter) -> EngineRoutes {
    let mut config = execution(gate, fake);
    let (inference, _) = generation(gate, fake);
    config.managed_inference = Some(inference.clone());
    config.capacity.automatic = true;
    config.capacity.configured = quip_types::FULL_CONTEXT_TOKENS;
    config.capacity.model_limit = Some(quip_types::FULL_CONTEXT_TOKENS);
    config.policy = quip_agent::compaction::CompactionPolicy::for_capacity(
        quip_types::FULL_CONTEXT_TOKENS,
        8192,
    )
    .unwrap();
    let capacity = Arc::new(GenerationCapacity::new(&config));
    let routes = EngineRoutes::launched(inference, capacity);
    routes
        .health()
        .launched_other(None, MODEL, &config.capacity);
    routes
}

#[tokio::test]
async fn a_retained_tokenizer_cannot_redirect_a_sent_completion_after_pressure() {
    let harness = shared().await;
    let gate = Arc::new(harness.gate);
    let routes = automatic_pool(&gate, &harness.fake);
    let a = route(&routes).await;
    let retained = a.provider.clone();
    let _lease = admit(&a).await;
    pool(&a).begin(128, 64).unwrap();
    let stream = a.provider.stream(chat(A)).await.unwrap();
    let admission = a.gate.as_ref().unwrap();
    for _ in 0..2 {
        admission.capacity_error(
            220_000,
            &quip_models::ModelError::new(ErrorKind::ContextOverflow, "fixture"),
        );
    }
    assert!(routes.health().cap().unwrap() < u64::from(LARGE));
    assert!(retained.count_tokens(&chat(B)).await.is_err());
    assert!(admission.reassign_refused().is_none());
    assert!(admission.reassign_before_send().is_none());
    drop(stream);
    let mut lost = quip_models::ModelError::new(ErrorKind::Transport, "reply lost");
    pool(&a).end(Some(&mut lost));
    assert!(retained.count_tokens(&chat(B)).await.is_err());
    assert!(admission.reassign_refused().is_none());
    assert!(admission.reassign_before_send().is_none());
    // Only the executor can start a fresh operation on the same lease.
    pool(&a).begin_count();
    let mut count = a.provider.count_tokens(&chat(B)).await;
    assert_eq!(count.as_ref().unwrap_err().kind, ErrorKind::Cancelled);
    pool(&a).end_count(count.as_mut().err());
    assert!(admission.reassign_refused().is_some());
    assert!(admission.reassign_refused().is_none());
    assert_eq!(harness.fake.with(|s| s.chats.len()), 1);
    assert_eq!(harness.fake.with(|s| s.tokenizer_requests), 0);
}

#[tokio::test]
async fn one_chat_can_reserve_the_exact_unified_maximum_and_auto_stays_smaller() {
    use crate::capacity::plan::LinuxLayout;
    let layout = LinuxLayout::shared(4, KvCache::F16, TOTAL).unwrap();
    let usable = u64::from(TOTAL) - layout.margin();
    let harness = shared().await;
    let gate = Arc::new(harness.gate);
    let routes = automatic_pool(&gate, &harness.fake);
    let worker = FixedSlots::bind(gate.clone()).await.unwrap();
    let reserved = || {
        let mut snapshot = Default::default();
        worker.ledger().snapshot(&mut snapshot);
        snapshot.pool.unwrap().reserved_tokens
    };
    assert_eq!(routes.choices_of(MODEL).effective(None), u64::from(LARGE));
    let session = SessionId::new();
    let widest = routes
        .route_model(session, None, false, MODEL, Some(usable))
        .await
        .unwrap();
    assert_eq!(widest.context_limit, Some(usable));
    assert_eq!(widest.context_tokens, Some(usable));
    pool(&widest).prepare(session, false);
    let hold = admit(&widest).await;
    assert_eq!(reserved(), Some(usable));
    pool(&widest).begin(usable - 64, 64).unwrap();
    let sibling = route(&routes).await;
    assert_eq!(sibling.context_tokens, Some(u64::from(LARGE)));
    let mut next = Box::pin(admit(&sibling));
    tokio::select! {
        _ = &mut next => panic!("no space until the large request finishes"),
        () = eventually("waiting for the cache", || worker.ledger().activity().queued == 1) => {}
    }
    let reply = widest.provider.complete(chat(A)).await.unwrap();
    pool(&widest).end(None);
    assert!(reply.text.contains("123456789"));
    drop((hold, widest));
    let granted = timeout(Duration::from_secs(5), next).await.unwrap();
    assert_eq!(reserved(), Some(u64::from(LARGE)));
    drop((granted, sibling));
    assert_eq!(reserved(), Some(0));

    // A pressure cap can arrive after the large window has been
    // prepared. Refuse it before any further completion reaches the worker.
    let stale = routes
        .route_model(session, None, false, MODEL, Some(usable))
        .await
        .unwrap();
    pool(&stale).prepare(session, false);
    let held = admit(&stale).await;
    pool(&stale).begin(128, 64).unwrap();
    let admission = stale.gate.as_ref().unwrap();
    for _ in 0..2 {
        admission.capacity_error(
            400_000,
            &quip_models::ModelError::new(ErrorKind::ContextOverflow, "fixture"),
        );
    }
    assert_eq!(routes.health().cap(), Some(360_000));
    assert!(stale.provider.complete(chat(B)).await.is_err());
    let proof = admission.reassign_refused().expect("refused before send");
    assert_eq!(harness.fake.with(|s| s.chats.len()), 1);
    drop((held, stale));
    let resized = routes
        .route_model(session, None, false, MODEL, Some(usable))
        .await
        .unwrap();
    drop(proof);
    assert_eq!(resized.context_tokens, Some(360_000));
    let hold = admit(&resized).await;
    assert_eq!(reserved(), Some(360_000));
    drop((hold, resized));
    assert_eq!(reserved(), Some(0));
    assert_eq!(harness.fake.load_requests(), 1);
}

#[tokio::test]
async fn shared_slots_reserve_each_chat_window_and_queue_the_surplus() {
    use crate::capacity::plan::LinuxLayout;
    let layout = LinuxLayout::shared(4, KvCache::F16, TOTAL).unwrap();
    let harness = shared().await;
    let gate = Arc::new(harness.gate);
    let routes = controller(&gate, &harness.fake);
    let worker = FixedSlots::bind(gate.clone()).await.unwrap();
    assert!(
        worker
            .reserve(Request {
                tokens: u64::from(TOTAL) - layout.margin() + 1,
                ..request()
            })
            .await
            .is_err()
    );
    let window = async |window: u32| {
        let session = SessionId::new();
        let route = routes
            .route_model(session, None, false, MODEL, Some(u64::from(window)))
            .await
            .unwrap();
        assert_eq!(route.context_tokens, Some(u64::from(window)));
        pool(&route).prepare(session, false);
        route
    };
    for batch in [&[LARGE, LARGE][..], &[SMALL; 4], &[LARGE, SMALL, SMALL]] {
        let mut held = Vec::new();
        for &tokens in batch {
            let chat = window(tokens).await;
            let lease = timeout(Duration::from_secs(5), admit(&chat)).await.unwrap();
            let limit = u64::from(tokens);
            assert_eq!(
                pool(&chat).begin(limit, 1).unwrap_err().kind,
                ErrorKind::ContextOverflow
            );
            pool(&chat).begin(limit - 64, 64).unwrap();
            held.push((chat, lease));
        }
        assert_eq!(worker.ledger().activity().in_flight, batch.len());
        let room = || {
            routes
                .child_load_snapshot()
                .unwrap()
                .current(MODEL, Some((SessionId::new(), u64::from(SMALL))))
                .unwrap()
                .1
        };
        assert_eq!(room(), Some(0));
        let surplus = window(SMALL).await;
        for cancel in [true, false] {
            let mut next = Box::pin(admit(&surplus));
            tokio::select! {
                _ = &mut next => panic!("the pool is fully reserved"),
                () = eventually("surplus queued", || worker.ledger().activity().queued == 1) => {}
            }
            let load = routes.child_load(MODEL).unwrap();
            assert_eq!(load.running, batch.len() as u64);
            assert_eq!(load.waiting, 1);
            assert_eq!(room(), None);
            assert_eq!(load.chats_at_once, 4);
            assert_eq!(load.pool_tokens, Some(u64::from(TOTAL) - layout.margin()));
            assert_eq!(
                load.request_plan(),
                Some(quip_types::RequestPlan::Shared {
                    requests: 4,
                    tokens: u64::from(TOTAL) - layout.margin(),
                })
            );
            assert!(routes.child_load("other").is_none());
            assert_eq!(worker.ledger().activity().queued, 1);
            if cancel {
                drop(next);
                assert_eq!(worker.ledger().activity().queued, 0);
            } else {
                // The prepared request never crossed its send marker.
                drop(held.pop().unwrap());
                drop(timeout(Duration::from_secs(5), next).await.unwrap());
            }
        }
        drop((held, surplus));
        assert!(worker.ledger().activity().drained());
        assert!(routes.is_idle());
    }
    harness
        .fake
        .with(|state| state.slots[1]["n_ctx"] = json!(LARGE));
    assert!(worker.active().await.is_err());
    harness.fake.with(|state| {
        state.slots[1]["n_ctx"] = json!(TOTAL);
        state.properties["default_generation_settings"]["n_ctx"] = json!(LARGE);
    });
    assert!(worker.active().await.is_err());
    assert_eq!(harness.fake.load_requests(), 1);
}

#[tokio::test]
async fn abandoning_a_shared_stream_keeps_the_sibling_and_redirects_only_the_waiter() {
    let harness = shared().await;
    let gate = Arc::new(harness.gate);
    let routes = controller(&gate, &harness.fake);
    let worker = FixedSlots::bind(gate.clone()).await.unwrap();
    let ledger = worker.ledger();
    let a = route(&routes).await;
    let first = admit(&a).await;
    pool(&a).begin(128, 64).unwrap();
    let stream = a.provider.stream(chat(A)).await.unwrap();

    // Hold the sibling's response at the router until after cancellation.
    let session = SessionId::new();
    let b = routes
        .route_model(session, None, false, MODEL, Some(u64::from(SMALL)))
        .await
        .unwrap();
    pool(&b).prepare(session, false);
    let other = admit(&b).await;
    pool(&b).begin(128, 64).unwrap();
    let (hold, mut requests) = tokio::sync::mpsc::unbounded_channel();
    harness.fake.with(|s| s.hold_chats = Some(hold));
    let mut sibling = Box::pin(b.provider.complete(chat(B)));
    let pending = tokio::select! {
        _ = &mut sibling => panic!("the router has not replied yet"),
        chat = timeout(Duration::from_secs(5), requests.recv()) => chat.unwrap().unwrap(),
    };
    harness.fake.with(|s| s.hold_chats = None);

    // Two slots are free, but a third window would exceed the shared cache.
    let session = SessionId::new();
    let run = Some(RunId::new());
    let c = route_for(&routes, session, run).await;
    assert_eq!(c.context_tokens, Some(u64::from(LARGE)));
    let waiting = c.gate.as_ref().unwrap();
    let lease = waiting.acquire().unwrap();
    let mut grant = waiting.check_dispatch();
    tokio::select! {
        result = &mut grant => panic!("expected a cache wait, got {result:?}"),
        () = eventually("third request queued", || ledger.activity().queued == 1) => {}
    }
    let mut snapshot = Default::default();
    ledger.snapshot(&mut snapshot);
    let usage = snapshot.pool.unwrap();
    assert_eq!((usage.slots, usage.occupied), (4, 2));
    assert_eq!(usage.reserved_tokens, Some(u64::from(LARGE + SMALL)));

    drop((stream, first));
    assert!(!ledger.admission_status().0);
    assert_eq!(ledger.activity().queued, 0);
    timeout(Duration::from_secs(3), grant)
        .await
        .unwrap()
        .unwrap_err();
    let ticket = waiting.reassign_before_send().unwrap();
    for sent in [&a, &b] {
        let admission = sent.gate.as_ref().unwrap();
        assert!(admission.reassign_before_send().is_none());
        assert!(admission.reassign_refused().is_none());
    }
    drop((lease, c));

    // Even with the sibling still at the router, priority reads look idle.
    let control = harness.fake.control();
    for _ in 0..2 {
        let bytes = control
            .get(&format!("/slots?model={MODEL}&autoload=false"))
            .await
            .unwrap();
        let slots: Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(slots[3]["is_processing"], false);
        assert_eq!(control.requests(MODEL).await.unwrap(), (0, 0));
        assert_eq!(ledger.drains()[0].slot, 3);
    }
    ledger.expire_orphans();
    let activity = ledger.activity();
    assert_eq!((activity.orphaned, activity.in_flight), (1, 1));
    assert_eq!(routes.swap_check(), SwapCheck::Waiting);
    pending.respond.send(None).unwrap();
    let reply = timeout(Duration::from_secs(5), sibling)
        .await
        .unwrap()
        .unwrap();
    assert!(reply.text.contains("987654321"));
    pool(&b).end(None);
    drop((other, b, a));
    assert_eq!(ledger.activity().orphaned, 1);
    assert!(worker.reserve(request()).await.is_err());
    assert!(FixedSlots::bind(gate.clone()).await.is_err());

    gate.slots.confirm_exit();
    eventually("released drain lease", || gate.activity.leases() == 0).await;
    assert_eq!(routes.swap_check(), SwapCheck::Due);
    assert!(ledger.activity().drained());
    assert_eq!(ledger.activity().orphaned, 0);
    let replacement = shared().await;
    let fresh_gate = Arc::new(replacement.gate);
    let (inference, capacity) = generation(&fresh_gate, &replacement.fake);
    routes.relaunch(inference, capacity);
    let fresh = timeout(Duration::from_secs(5), route_for(&routes, session, run))
        .await
        .unwrap();
    drop(ticket);
    let held = admit(&fresh).await;
    let current = FixedSlots::bind(fresh_gate).await.unwrap();
    // A repeated exit notice for the old generation cannot release this grant.
    gate.slots.confirm_exit();
    let mut snapshot = Default::default();
    current.ledger().snapshot(&mut snapshot);
    assert_eq!(
        snapshot.pool.unwrap().reserved_tokens,
        Some(u64::from(LARGE))
    );
    pool(&fresh).begin(128, 64).unwrap();
    let reply = fresh.provider.complete(chat(C)).await.unwrap();
    assert!(reply.text.contains("222222222"));
    pool(&fresh).end(None);
    drop((held, fresh));
    assert!(routes.is_idle());
    harness.fake.with(|s| {
        assert_eq!(s.chat_markers, ["123456789", "987654321"]);
        assert_eq!(s.chat_slots, [Some(3), Some(2)]);
    });
    replacement
        .fake
        .with(|s| assert_eq!(s.chat_markers, ["222222222"]));
}

#[tokio::test]
async fn a_slot_waiting_on_foreign_compute_yields_only_after_the_last_sibling_goes_idle() {
    for harness in [loaded().await, shared().await] {
        yield_idle(harness).await;
    }
}

async fn yield_idle(harness: Harness) {
    let session = SessionId::new();
    let window = (harness.gate.loader.context_tokens == LARGE).then_some(u64::from(SMALL));
    let _release = idle_release(&harness);
    let gate = Arc::new(harness.gate);
    let routes = controller(&gate, &harness.fake);
    let worker = FixedSlots::bind(gate.clone()).await.unwrap();
    let a = route(&routes).await;
    let first = admit(&a).await;
    let b = route(&routes).await;
    let sibling = admit(&b).await;
    let c = routes
        .route_model(session, None, false, MODEL, window)
        .await
        .unwrap();
    pool(&c).prepare(session, false);
    let waiting = c.gate.as_ref().unwrap();
    let lease = waiting.acquire().unwrap();
    let mut grant = waiting.check_dispatch();
    tokio::select! {
        result = &mut grant => panic!("expected a slot wait, got {result:?}"),
        () = eventually("third request in queue", || worker.ledger().activity().queued == 1) => {}
    }
    harness.fake.with(|s| s.more_gpus[0].foreign = python(600));
    drop(first);
    tokio::select! {
        result = &mut grant => panic!("expected a GPU wait, got {result:?}"),
        () = harness.clock.slept(1) => {}
    }
    sleep(Duration::from_millis(450)).await;
    assert!(worker.ledger().admission_status().0);
    assert_eq!(harness.fake.unload_requests(), 0);

    drop(sibling);
    let started = tokio::time::Instant::now();
    timeout(Duration::from_secs(4), &mut grant)
        .await
        .expect("an idle split stayed pinned behind an unsent GPU wait")
        .unwrap_err();
    assert!(started.elapsed() >= Duration::from_millis(200));
    assert!(!worker.ledger().admission_status().0);
    let ticket = waiting.reassign_before_send().expect("unsent ticket");
    assert!(harness.fake.with(|s| s.chats.is_empty()));
    drop(grant);
    drop((lease, a, b, c));
    assert!(worker.ledger().activity().drained());
    harness.fake.wait_for("unloaded").await;
    assert_eq!(harness.fake.unload_requests(), 1);
    assert_eq!(routes.swap_check(), SwapCheck::Due);
    let replacement = if window.is_some() {
        shared().await
    } else {
        loaded().await
    };
    let gate = Arc::new(replacement.gate);
    let (inference, capacity) = generation(&gate, &replacement.fake);
    routes.relaunch(inference, capacity);
    let retry = routes
        .route_model(session, None, false, MODEL, window)
        .await
        .unwrap();
    drop(ticket);
    pool(&retry).prepare(session, false);
    let _lease = admit(&retry).await;
    pool(&retry).begin(128, 64).unwrap();
    retry.provider.complete(chat(C)).await.unwrap();
    pool(&retry).end(None);
    assert_eq!(
        replacement.fake.with(|s| s.chat_markers.clone()),
        ["222222222"]
    );
    assert!(harness.fake.with(|s| s.chats.is_empty()));
}

#[tokio::test]
async fn a_slot_waiting_at_the_provider_yields_without_sending_or_downgrading_the_pool() {
    let harness = loaded().await;
    let _release = idle_release(&harness);
    let gate = Arc::new(harness.gate);
    let routes = controller(&gate, &harness.fake);
    let failed = Arc::new(AtomicBool::new(false));
    FixedPool::new(&gate)
        .unwrap()
        .recover_on_failure(failed.clone());
    let a = route(&routes).await;
    let lease = admit(&a).await;
    let admission = a.gate.as_ref().unwrap();
    pool(&a).begin(128, 64).unwrap();
    harness.fake.with(|state| state.gpu.foreign = python(600));
    assert!(admission.reassign_refused().is_none());
    timeout(Duration::from_secs(4), a.provider.complete(chat(A)))
        .await
        .expect("a waiting provider must yield the idle router")
        .unwrap_err();
    assert!(admission.reassign_refused().is_some());
    assert!(admission.reassign_refused().is_none());
    assert!(!failed.load(std::sync::atomic::Ordering::Acquire));
    assert!(harness.fake.with(|s| s.chats.is_empty()));
    drop((lease, a));
    assert_eq!(routes.swap_check(), SwapCheck::Due);
}

#[tokio::test]
async fn changed_pressure_cancels_the_idle_redirect_before_the_next_provider_poll() {
    for fault in 0..4 {
        let harness = loaded().await;
        let _release = idle_release(&harness);
        let gate = Arc::new(harness.gate);
        let routes = controller(&gate, &harness.fake);
        let worker = FixedSlots::bind(gate.clone()).await.unwrap();
        let a = route(&routes).await;
        let _lease = admit(&a).await;
        pool(&a).begin(128, 64).unwrap();
        harness.fake.with(|s| s.gpu.foreign = python(600));
        let mut send = Box::pin(a.provider.complete(chat(A)));
        tokio::select! {
            result = &mut send => panic!("expected a compute wait, got {result:?}"),
            () = harness.clock.slept(1) => {}
        }
        let ram = harness.fake.with(|s| {
            let ram = s.gpu.available_ram_kib;
            s.gpu.foreign.clear();
            let other = &mut s.more_gpus[0];
            match fault {
                0 => other.unlisted = true,
                1 => s.gpu.available_ram_kib = 1,
                2 => s.gpu.unreadable = true,
                _ => other.worker_mib = Some(other.idle_free_mib - 1_087),
            }
            ram
        });
        harness.clock.advance(timing().gpu_poll);
        tokio::select! {
            result = &mut send => panic!("expected a new wait, got {result:?}"),
            () = harness.clock.slept(2) => {}
        }
        // None of these readings verifies another compute job. Preserve
        // the existing wait, including its grace and confirmation counts.
        assert!(
            timeout(Duration::from_millis(450), &mut send)
                .await
                .is_err()
        );
        assert!(worker.ledger().admission_status().0);
        assert_eq!(harness.fake.unload_requests(), 0);
        assert!(harness.fake.with(|s| s.chats.is_empty()));
        harness.fake.with(|s| {
            s.gpu.available_ram_kib = ram;
            s.gpu.unreadable = false;
            s.more_gpus[0].unlisted = false;
            s.more_gpus[0].worker_mib = Some(WORKER_MIB);
        });
        harness.clock.advance(timing().gpu_poll);
        timeout(Duration::from_secs(5), send)
            .await
            .unwrap()
            .unwrap();
        pool(&a).end(None);
        assert_eq!(harness.fake.with(|s| s.chat_markers.clone()), ["123456789"]);
    }
}

#[tokio::test]
async fn tokenizer_requires_a_live_route_without_taking_its_next_completion() {
    for harness in [loaded().await, shared().await] {
        let gate = Arc::new(harness.gate);
        let routes = controller(&gate, &harness.fake);
        let first = route(&routes).await;
        let retained = first.provider.clone();
        let hits = || harness.fake.with(|s| s.tokenizer_requests);
        let refused = async |provider: &quip_models::ModelProvider| {
            let before = hits();
            let error = provider.count_tokens(&chat(A)).await.unwrap_err();
            assert_eq!(error.kind, ErrorKind::Cancelled, "{error}");
            assert_eq!(hits(), before);
        };
        refused(&retained).await;
        let lease = admit(&first).await;
        pool(&first).begin_count();
        let count = retained.count_tokens(&chat(A)).await.unwrap();
        pool(&first).end_count(None);
        assert!(count.input_tokens > 0);
        summary(&first).await;
        pool(&first).begin(128, 64).unwrap();
        // A tokenizer check cannot consume the prepared completion.
        assert_eq!(retained.count_tokens(&chat(A)).await.unwrap(), count);
        assert!(
            retained
                .complete(chat(C))
                .await
                .unwrap()
                .text
                .contains("222222222")
        );
        pool(&first).end(None);
        assert_eq!(hits(), 2);
        drop(lease);
        refused(&retained).await;
        let second = route(&routes).await;
        let _lease = admit(&second).await;
        refused(&retained).await;
        drop(first);
        refused(&retained).await;
        assert!(second.provider.count_tokens(&chat(B)).await.is_ok());
        gate.slots.close();
        refused(&second.provider).await;
        assert_eq!(hits(), 3);
    }
}
