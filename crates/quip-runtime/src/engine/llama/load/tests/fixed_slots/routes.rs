mod agents;
mod independent;
mod queued;
mod status;

use super::*;
use crate::{
    ExecutionConfig,
    engine::{
        EngineRoutes, SwapCheck,
        llama::{FixedPool, fake_router::KEY},
        omlx::ManagedInference,
    },
    execution::GenerationCapacity,
};
use quip_agent::{
    bridge::ProviderSummarizer,
    compaction::{
        EstimateMethod, SummaryFinish, SummaryProvider, SummaryReasoning, SummaryRequest,
        TokenEstimate,
    },
    executor::{InferenceRoute, PoolAdmission, RouteAdmission},
};
use quip_models::{CompletionRequest, EndpointConfig, ErrorKind, RequestMessage};
use quip_types::{RunId, SessionId};
use tokio::time::timeout;

const A: &str = "Marker A: 123456789. Stop after the fourth code.";
const B: &str = "Marker B: 987654321. Stop after the fourth code.";
const C: &str = "Marker C: 222222222. Stop after the fourth code.";

fn chat(text: &str) -> CompletionRequest {
    CompletionRequest {
        messages: vec![RequestMessage::user(text.to_owned())],
        max_output_tokens: Some(64),
        ..Default::default()
    }
}

fn controller(gate: &Arc<LlamaGate>, fake: &FakeRouter) -> EngineRoutes {
    let (inference, capacity) = generation(gate, fake);
    EngineRoutes::launched(inference, capacity)
}

fn execution(gate: &LlamaGate, fake: &FakeRouter) -> ExecutionConfig {
    let endpoint = EndpointConfig::new(&format!("http://{}/v1/chat/completions", fake.address))
        .unwrap()
        .with_tokenizer_endpoint(&format!(
            "http://{}/v1/chat/completions/input_tokens",
            fake.address
        ))
        .unwrap()
        .with_api_key(KEY);
    ExecutionConfig::llama_with_endpoint(
        endpoint,
        MODEL,
        "/fixture/quip-exec".into(),
        u64::from(gate.loader.context_tokens),
        8192,
    )
    .unwrap()
}

fn generation(
    gate: &Arc<LlamaGate>,
    fake: &FakeRouter,
) -> (ManagedInference, Arc<GenerationCapacity>) {
    let config = execution(gate, fake);
    let inference = ManagedInference::single(config.provider.clone(), gate.clone(), None)
        .with_fixed_pool(FixedPool::new(gate).unwrap())
        .unwrap();
    (inference, Arc::new(GenerationCapacity::new(&config)))
}

async fn route(routes: &EngineRoutes) -> InferenceRoute {
    route_for(routes, SessionId::new(), None).await
}

async fn route_for(
    routes: &EngineRoutes,
    session: SessionId,
    run: Option<RunId>,
) -> InferenceRoute {
    let route = routes
        .route_model(session, run, false, MODEL, None)
        .await
        .unwrap();
    pool(&route).prepare(session, false);
    route
}

fn pool(route: &InferenceRoute) -> &dyn PoolAdmission {
    RouteAdmission::new(&route.permit, route.gate.as_deref())
        .pool()
        .unwrap()
}

async fn admit(route: &InferenceRoute) -> Box<dyn Send> {
    let gate = route.gate.as_ref().unwrap();
    let held = gate.acquire().unwrap();
    assert!(
        RouteAdmission::new(&route.permit, Some(gate.as_ref()))
            .acquire()
            .await
            .unwrap()
            .is_none()
    );
    gate.check_dispatch().await.unwrap();
    held
}

async fn summary(route: &InferenceRoute) {
    let mut summarizer = ProviderSummarizer::new(&route.provider);
    summarizer.pool = Some(pool(route));
    let result = summarizer
        .summarize(SummaryRequest {
            system_prompt: "Return the marker.",
            previous_summary: "",
            transcript_segment: A,
            focus: None,
            max_output_tokens: 64,
            context_window: u64::from(CONTEXT),
            estimated_input_tokens: TokenEstimate::with_method(
                128,
                EstimateMethod::ConservativeUtf8BytesPlusOneEighth,
            ),
            reasoning: SummaryReasoning::Off,
            tools: &[],
        })
        .await
        .unwrap();
    assert_eq!(result.finish, SummaryFinish::Stop);
}

#[tokio::test]
async fn the_controller_keeps_equal_output_prompts_separate_across_compaction() {
    let harness = loaded().await;
    let gate = Arc::new(harness.gate);
    let routes = controller(&gate, &harness.fake);
    assert_eq!(routes.agent_sequences(), 1);
    let a = route(&routes).await;
    let lease_a = admit(&a).await;
    assert_eq!(routes.agent_sequences(), 2);
    let b = route(&routes).await;
    let lease_b = admit(&b).await;
    assert!(pool(&a).summary_retry().is_some());
    assert_eq!(
        pool(&a).begin(u64::from(CONTEXT), 64).unwrap_err().kind,
        ErrorKind::ContextOverflow
    );
    pool(&b).begin(128, 64).unwrap();
    assert!(pool(&b).begin(128, 64).is_err());
    let ((), answer) = tokio::join!(summary(&a), b.provider.complete(chat(B)));
    assert!(answer.unwrap().text.contains("987654321"));
    pool(&b).end(None);
    pool(&a).begin(128, 64).unwrap();
    assert!(
        a.provider
            .complete(chat(C))
            .await
            .unwrap()
            .text
            .contains("222222222")
    );
    pool(&a).end(None);
    assert!(a.provider.stream(chat(C)).await.is_err());
    harness.fake.with(|s| {
        let mut sent: Vec<_> = s
            .chat_markers
            .iter()
            .zip(&s.chat_slots)
            .map(|(marker, slot)| (marker.as_str(), *slot))
            .collect();
        sent.sort_unstable();
        assert_eq!(
            sent,
            [
                ("123456789", Some(1)),
                ("222222222", Some(1)),
                ("987654321", Some(0))
            ]
        );
        assert!(s.chats.iter().all(|(_, output)| *output == Some(64)));
    });
    drop((lease_a, lease_b, a, b));
    assert!(routes.is_idle());
    assert_eq!(gate.activity.leases(), 0);
}

#[tokio::test]
async fn a_worker_replacement_fences_preparations_and_waiters_but_a_clean_reload_can_bind() {
    let harness = loaded().await;
    let gate = Arc::new(harness.gate);
    let routes = controller(&gate, &harness.fake);
    let a = route(&routes).await;
    assert_eq!(pool(&a).child_room(1), None);
    let lease = admit(&a).await;
    assert_eq!(pool(&a).child_room(1), Some((1, 2)));
    let b = route(&routes).await;
    let other = admit(&b).await;
    assert_eq!(pool(&a).child_room(1), Some((0, 1)));
    pool(&a).begin(128, 64).unwrap();
    let old = FixedSlots::bind(gate.clone()).await.unwrap();
    let c = route(&routes).await;
    let waiting = c.gate.as_ref().unwrap();
    let wait_lease = waiting.acquire().unwrap();
    let mut wait = waiting.check_dispatch();
    tokio::select! {
        result=&mut wait=>panic!("the queue should be full, got {result:?}"),
        ()=eventually("the fixed slot waiter",||old.ledger().activity().queued==1)=>{}
    }
    // Simulate a worker replaced from outside the admission leases.
    harness.fake.control().unload(MODEL).await.unwrap();
    harness.fake.wait_for("unloaded").await;
    gate.check_dispatch().await.unwrap();
    assert!(
        timeout(Duration::from_secs(3), wait)
            .await
            .unwrap()
            .is_err()
    );
    // A changed worker alone is not a scheduled router replacement.
    assert!(c.gate.as_ref().unwrap().reassign_before_send().is_none());
    assert!(FixedSlots::bind(gate.clone()).await.is_err());
    assert_eq!(pool(&a).child_room(1), None);
    assert_eq!(
        b.provider.count_tokens(&chat(B)).await.unwrap_err().kind,
        ErrorKind::Cancelled
    );
    assert_eq!(harness.fake.with(|s| s.tokenizer_requests), 0);
    assert!(a.provider.stream(chat(A)).await.is_err());
    assert!(harness.fake.with(|s| s.chats.is_empty()));
    drop((lease, other, wait_lease, a, b, c));
    let fresh = route(&routes).await;
    let _lease = admit(&fresh).await;
    pool(&fresh).begin(128, 64).unwrap();
    fresh.provider.complete(chat(C)).await.unwrap();
    pool(&fresh).end(None);
    assert_eq!(harness.fake.load_requests(), 2);
    assert_eq!(harness.fake.with(|s| s.chat_slots.clone()), [Some(1)]);
}

#[tokio::test]
async fn idle_priority_reads_cannot_release_a_late_dispatch() {
    const WINDOW: u32 = 262_144;
    async fn pair() -> Harness {
        // Two F16 slots. Each card has five attention blocks and
        // two recurrent states, one per sequence.
        let harness = staged_for(WINDOW, KvCache::F16, [6_777_339_904, 6_776_750_080]).await;
        harness.dispatch().await.unwrap();
        harness
    }
    let full_slot = || Request {
        tokens: u64::from(WINDOW),
        ..request()
    };
    let harness = pair().await;
    let gate = Arc::new(harness.gate);
    let routes = controller(&gate, &harness.fake);
    let a = route(&routes).await;
    let lease = admit(&a).await;
    let b = route(&routes).await;
    let other = admit(&b).await;
    pool(&a).begin(128, 64).unwrap();
    let stream = a.provider.stream(chat(A)).await.unwrap();
    pool(&b).begin(128, 64).unwrap();
    let mut sibling = b.provider.stream(chat(B)).await.unwrap();
    let old = FixedSlots::bind(gate.clone()).await.unwrap();
    let session = SessionId::new();
    let run = Some(RunId::new());
    let c = route_for(&routes, session, run).await;
    for route in [&a, &b, &c] {
        assert_eq!(route.context_tokens, Some(u64::from(WINDOW)));
    }
    let waiting = c.gate.as_ref().unwrap();
    let wait_lease = waiting.acquire().unwrap();
    let mut wait = waiting.check_dispatch();
    tokio::select! {
        result=&mut wait=>panic!("the queue should be full, got {result:?}"),
        ()=eventually("the fixed slot waiter",||old.ledger().activity().queued==1)=>{}
    }
    drop((stream, lease));
    assert!(!old.ledger().admission_status().0);
    assert_eq!(old.ledger().activity().queued, 0);
    assert!(
        timeout(Duration::from_secs(3), wait)
            .await
            .unwrap()
            .is_err()
    );
    // The waiting request was never sent. It can drop this route and
    // wait for the replacement without keeping the old generation busy.
    let ticket = waiting.reassign_before_send().unwrap();
    assert!(b.gate.as_ref().unwrap().reassign_before_send().is_none());
    drop((wait_lease, c));
    harness.fake.with(|s| {
        s.processing = 1;
        s.slots[0]["is_processing"] = json!(true);
        s.slots[0]["id_task"] = json!(11);
    });
    // Priority reads and the deferred gauge can miss a delivered
    // request behind another slot's decode, even after two samples.
    let control = harness.fake.control();
    for _ in 0..2 {
        let bytes = control
            .get(&format!("/slots?model={MODEL}&autoload=false"))
            .await
            .unwrap();
        let slots: Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(slots[1]["is_processing"], false);
        assert_eq!(control.requests(MODEL).await.unwrap(), (1, 0));
        assert_eq!(old.ledger().drains().len(), 1);
        assert!(old.reserve(full_slot()).await.is_err());
    }
    harness.fake.with(|s| {
        s.processing = 2;
        s.slots[1]["is_processing"] = json!(true);
        s.slots[1]["id_task"] = json!(12);
    });
    assert_eq!(old.ledger().drains()[0].slot, 1);
    assert!(FixedSlots::bind(gate.clone()).await.is_err());
    while sibling.next_event().await.unwrap().is_some() {}
    assert!(sibling.into_result().unwrap().text.contains("987654321"));
    pool(&b).end(None);
    assert_eq!(old.ledger().drains().len(), 1);
    drop((other, b, a));
    assert_eq!(gate.activity.leases(), 1);
    assert_eq!(routes.swap_check(), SwapCheck::Waiting);
    assert!(!routes.is_idle());
    let mut next = Box::pin(route_for(&routes, session, run));
    assert!(timeout(Duration::from_millis(25), &mut next).await.is_err());
    // After the drain deadline the controller can retire the router,
    // but this ticket must never be recycled on the old endpoint.
    timeout(
        crate::engine::pool::ORPHAN_AFTER + Duration::from_secs(3),
        async {
            while routes.swap_check() != SwapCheck::Due || gate.activity.leases() != 0 {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        },
    )
    .await
    .unwrap();
    assert!(old.ledger().drains()[0].orphaned);
    assert!(old.reserve(full_slot()).await.is_err());
    let replacement = pair().await;
    let fresh_gate = Arc::new(replacement.gate);
    let (inference, capacity) = generation(&fresh_gate, &replacement.fake);
    routes.relaunch(inference, capacity);
    let fresh = timeout(Duration::from_secs(3), next).await.unwrap();
    drop(ticket);
    assert_eq!(fresh.context_tokens, Some(u64::from(WINDOW)));
    let held = admit(&fresh).await;
    pool(&fresh).begin(128, 64).unwrap();
    let answer = fresh.provider.complete(chat(C)).await.unwrap();
    pool(&fresh).end(None);
    assert!(answer.text.contains("222222222"));
    // The single preparation was consumed. No replay on either endpoint.
    assert!(fresh.provider.stream(chat(C)).await.is_err());
    drop((held, fresh));
    assert!(routes.is_idle());
    assert_eq!(
        harness.fake.with(|s| s.chat_markers.clone()),
        ["123456789", "987654321"]
    );
    assert_eq!(
        harness.fake.with(|s| s.chat_slots.clone()),
        [Some(1), Some(0)]
    );
    assert_eq!(
        replacement.fake.with(|s| s.chat_markers.clone()),
        ["222222222"]
    );
    assert_eq!(replacement.fake.with(|s| s.chat_slots.clone()), [Some(1)]);
}

#[tokio::test]
async fn withdrawal_prevents_a_prepared_summary_or_generation_from_sending() {
    let harness = loaded().await;
    let gate = Arc::new(harness.gate);
    let routes = controller(&gate, &harness.fake);
    let a = route(&routes).await;
    let _lease = admit(&a).await;
    summary(&a).await;
    pool(&a).begin(128, 64).unwrap();
    routes.stopped();
    assert!(a.provider.stream(chat(C)).await.is_err());
    assert_eq!(harness.fake.with(|s| s.chat_slots.clone()), [Some(1)]);
}

#[tokio::test]
async fn retirement_releases_a_dispatch_asleep_on_gpu_memory_before_admission() {
    let harness = loaded().await;
    let gate = Arc::new(harness.gate);
    let routes = controller(&gate, &harness.fake);
    let a = route(&routes).await;
    let active = admit(&a).await;
    pool(&a).begin(128, 64).unwrap();
    let stream = a.provider.stream(chat(A)).await.unwrap();

    let held = route(&routes).await;
    let settings = held.gate.as_ref().unwrap();
    let mut redirect = settings.reroute();
    assert!(
        timeout(Duration::from_millis(25), &mut redirect)
            .await
            .is_err()
    );
    let b = route(&routes).await;
    let waiting = b.gate.as_ref().unwrap();
    let lease = waiting.acquire().unwrap();
    harness.fake.with(|s| s.gpu.foreign = python(600));
    let mut check = waiting.check_dispatch();
    tokio::select! {
        result = &mut check => panic!("expected a GPU wait, got {result:?}"),
        () = harness.clock.slept(1) => {}
    }
    assert!(gate.loader.wait_status().is_some());
    // The sibling can still verify its worker while the new request
    // sleeps. It must not wait for the GPU poller's clock to advance.
    let checked = FixedSlots::bind(gate.clone()).await.unwrap();
    assert_eq!(checked.ledger().activity().in_flight, 1);
    // Cancellation retires the router. The GPU stays busy and the
    // loader's manual clock never advances to the next poll.
    drop((stream, active));
    assert!(
        timeout(Duration::from_secs(3), check)
            .await
            .unwrap()
            .is_err()
    );
    assert!(gate.loader.wait_status().is_none());
    // A settings hold has no engine lease or ledger entry. Both a
    // pending and a late observer must still release their assignment.
    drop(timeout(Duration::from_secs(3), redirect).await.unwrap());
    drop(
        timeout(Duration::from_secs(3), settings.reroute())
            .await
            .unwrap(),
    );
    drop(held);
    assert!(waiting.reassign_before_send().is_some());
    // A second check after the wakeup must see the closed flag.
    assert!(waiting.check_dispatch().await.is_err());
    drop((lease, b));
    assert_eq!(gate.activity.leases(), 1);
    assert_eq!(harness.fake.with(|s| s.chats.len()), 1);
}

#[tokio::test]
async fn a_sibling_activity_change_only_retries_the_observation() {
    let harness = loaded().await;
    let gate = Arc::new(harness.gate);
    let checked = FixedSlots::bind(gate).await.unwrap();
    let before = harness.fake.with(|s| {
        let mut active = idle();
        active[1]["is_processing"] = json!(true);
        s.after_slots = Some((active, 1));
        s.slot_reads
    });
    assert_eq!(checked.active().await.unwrap(), 2);
    harness.fake.with(|s| {
        assert_eq!(s.slot_reads, before + 2);
        s.after_slots = Some((idle(), 0));
    });
    assert_eq!(checked.active().await.unwrap(), 0);
    harness.fake.with(|s| {
        assert_eq!(s.slot_reads, before + 4);
        s.deferred = 1;
    });
    assert!(checked.active().await.is_err());
    harness.fake.with(|s| {
        assert_eq!(s.slot_reads, before + 5);
        s.deferred = 0;
        s.processing = 1;
    });
    assert!(checked.active().await.is_err());
    harness.fake.with(|s| {
        assert_eq!(s.slot_reads, before + 8);
        assert!(s.chats.is_empty());
    });
}
