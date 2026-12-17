mod controller;
mod handoff;
#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
mod owned;

use super::*;
use crate::{
    capacity::{
        elastic::{Candidate, CapacityPins},
        host::GpuChoice,
    },
    engine::{
        llama::{
            slots::group::{Endpoint, Group},
            tests::FIXTURE_GPUS,
        },
        residency::{NoUnload, Residency},
    },
};
use quip_models::OpenAiProvider;
const SLOT: u32 = 131_072;

type Server = (
    FakeRouter,
    Vec<tempfile::TempDir>,
    Option<SseTask>,
    Arc<LlamaGate>,
);
async fn servers() -> (Vec<Endpoint>, Vec<Server>) {
    configured(SLOT, MODEL).await
}

async fn configured(window: u32, model: &str) -> (Vec<Endpoint>, Vec<Server>) {
    let mut endpoints = Vec::new();
    let mut held = Vec::new();
    for (idx, id) in FIXTURE_GPUS.iter().enumerate() {
        let mut memory = full_offload_memory();
        memory["n_ctx"] = json!(SLOT);
        memory["devices"][0]["context"] = json!(3_421_601_792_u64);
        let mut harness = Harness::gpu_sized(
            FULL_RSS_KIB,
            Some(memory),
            timing(),
            private_temp(),
            SLOT,
            Some(ESTIMATE),
        )
        .await;
        let prepared = crate::engine::llama::staging::independent_fixture();
        harness.gate.loader = harness.gate.loader.with_pool(prepared.pool);
        harness.fake.with(|s| {
            s.gpu.uuid = (*id).into();
            s.gpu.index = Some(idx as u32);
            s.properties = properties_for(SLOT);
            s.properties["total_slots"] = json!(1);
            s.slots = json!([{"id":0,"is_processing":false,"n_ctx":SLOT}]);
        });
        harness.gate.loader.context_tokens = window;
        harness.gate.loader.router.model_id = model.into();
        let gate = Arc::new(harness.gate);
        endpoints.push(
            Endpoint::new(
                FixedPool::new(&gate).unwrap(),
                Residency::new(Arc::new(NoUnload), None),
                8192,
            )
            .unwrap(),
        );
        held.push((harness.fake, harness._directories, harness._reports, gate));
    }
    (endpoints, held)
}
pub(super) async fn pair() -> (Group, Vec<Server>) {
    let (profile, candidate) = Candidate::two_card_fixture();
    let (endpoints, held) = servers().await;
    let group = Group::bind(
        endpoints,
        &profile,
        &candidate,
        &CapacityPins::default(),
        None,
        &GpuChoice::All,
    )
    .await
    .unwrap();
    (group, held)
}

async fn acquire(group: &Group) -> (usize, OpenAiProvider, Arc<dyn InferenceGate>, Box<dyn Send>) {
    let req = Request {
        tokens: 512,
        ..request()
    };
    let (i, provider, gate) = group.route(req, u64::from(SLOT)).await.unwrap();
    gate.pool().unwrap().prepare(req.root, false);
    let lease = gate.acquire().unwrap();
    gate.check_dispatch().await.unwrap();
    (i, provider, gate, lease)
}

#[tokio::test]
async fn a_shared_queue_routes_two_independent_128k_workers_and_waits_for_a_real_grant() {
    let (group, held) = pair().await;
    let (i, first, one, hold_one) = acquire(&group).await;
    let (j, second, two, hold_two) = acquire(&group).await;
    assert_eq!((i, j), (1, 0));
    let mut next = Box::pin(acquire(&group));
    tokio::select! {
        biased;
        _ = &mut next => panic!("a third chat must wait for a real slot"),
        () = std::future::ready(()) => {}
    }
    assert_eq!(group.queued(), 1);
    one.pool().unwrap().begin(128, 64).unwrap();
    two.pool().unwrap().begin(128, 64).unwrap();
    let (a, b) = tokio::join!(first.complete(chat(A)), second.complete(chat(B)));
    assert!(a.unwrap().text.contains("123456789"));
    assert!(b.unwrap().text.contains("987654321"));
    one.pool().unwrap().end(None);
    two.pool().unwrap().end(None);
    drop(hold_two);
    let (k, third, three, hold_three) = timeout(Duration::from_secs(3), next).await.unwrap();
    assert_eq!(k, j);
    assert_eq!(group.queued(), 0);
    three.pool().unwrap().begin(128, 64).unwrap();
    assert!(
        third
            .complete(chat(C))
            .await
            .unwrap()
            .text
            .contains("222222222")
    );
    three.pool().unwrap().end(None);
    drop((hold_one, hold_three));
    held[i].0.with(|s| {
        assert_eq!(s.chat_markers, ["123456789"]);
        assert_eq!(s.chat_slots, [Some(0)]);
    });
    held[j].0.with(|s| {
        assert_eq!(s.chat_markers, ["987654321", "222222222"]);
        assert_eq!(s.chat_slots, [Some(0), Some(0)]);
    });
    assert!(held.iter().all(|server| server.3.activity.leases() == 0));
}

#[tokio::test]
async fn a_replaced_worker_cannot_receive_a_prepared_send() {
    let (group, held) = pair().await;
    let (idx, provider, gate, lease) = acquire(&group).await;
    gate.pool().unwrap().begin(128, 64).unwrap();
    let fake = &held[idx].0;
    fake.control().unload(MODEL).await.unwrap();
    fake.wait_for("unloaded").await;
    held[idx].3.check_dispatch().await.unwrap();
    assert_eq!(fake.load_requests(), 2);
    assert!(provider.complete(chat(A)).await.is_err());
    drop((gate, lease));
    assert!(
        held.iter()
            .all(|server| server.0.with(|s| s.chats.is_empty()))
    );
    let (other, provider, gate, _hold) = acquire(&group).await;
    assert_ne!(other, idx);
    gate.pool().unwrap().begin(128, 64).unwrap();
    provider.complete(chat(B)).await.unwrap();
    gate.pool().unwrap().end(None);
    assert_eq!(
        held[other].0.with(|s| s.chat_markers.clone()),
        ["987654321"]
    );
}

#[tokio::test]
async fn pre_send_revocation_prevents_a_send_and_does_not_replay() {
    let (group, held) = pair().await;
    let (idx, provider, gate, lease) = acquire(&group).await;
    gate.pool().unwrap().begin(128, 64).unwrap();
    FixedPool::new(&held[idx].3).unwrap().close();
    assert!(provider.complete(chat(A)).await.is_err());
    assert!(
        held.iter()
            .all(|server| server.0.with(|s| s.chats.is_empty()))
    );
    drop((gate, lease));
    let (other, _, _, _hold) = acquire(&group).await;
    assert_ne!(other, idx);
}

#[tokio::test]
async fn cancelling_an_answer_retires_only_its_own_router() {
    let (group, held) = pair().await;
    let (i, first, one, hold_one) = acquire(&group).await;
    let (j, second, two, hold_two) = acquire(&group).await;
    one.pool().unwrap().begin(128, 64).unwrap();
    two.pool().unwrap().begin(128, 64).unwrap();
    let stream = first.stream(chat(A)).await.unwrap();
    let mut next = Box::pin(acquire(&group));
    tokio::select! {
        biased;
        _=&mut next=>panic!("both workers busy"),
        ()=std::future::ready(())=>{}
    }
    drop((stream, hold_one));
    assert!(FixedPool::new(&held[i].3).unwrap().retiring());
    assert!(!FixedPool::new(&held[j].3).unwrap().retiring());
    assert!(timeout(Duration::from_millis(50), &mut next).await.is_err());
    second.complete(chat(B)).await.unwrap();
    two.pool().unwrap().end(None);
    drop(hold_two);
    let (k, third, three, _hold) = timeout(Duration::from_secs(3), next).await.unwrap();
    assert_eq!(j, k);
    three.pool().unwrap().begin(128, 64).unwrap();
    third.complete(chat(C)).await.unwrap();
    three.pool().unwrap().end(None);
    assert_eq!(held[i].0.with(|s| s.chat_markers.clone()), ["123456789"]);
    assert_eq!(
        held[j].0.with(|s| s.chat_markers.clone()),
        ["987654321", "222222222"]
    );
}

#[tokio::test]
async fn repeated_router_rejected_before_a_single_load() {
    let (profile, candidate) = Candidate::two_card_fixture();
    let (mut endpoints, held) = servers().await;
    endpoints[1] = Endpoint::new(
        FixedPool::new(&held[0].3).unwrap(),
        Residency::new(Arc::new(NoUnload), None),
        8192,
    )
    .unwrap();
    assert!(
        Group::bind(
            endpoints,
            &profile,
            &candidate,
            &CapacityPins::default(),
            None,
            &GpuChoice::All
        )
        .await
        .is_err()
    );
    assert!(held.iter().all(|server| server.0.load_requests() == 0));
}

#[tokio::test]
async fn only_a_fresh_approved_copy_can_restore_a_drained_card_while_a_sibling_answers() {
    let (group, held) = pair().await;
    let (i, _, _, lease) = acquire(&group).await;
    let (j, provider, gate, hold_other) = acquire(&group).await;
    let retired = FixedPool::new(&held[i].3).unwrap();
    retired.close();
    drop(lease);
    gate.pool().unwrap().begin(128, 64).unwrap();
    provider.complete(chat(A)).await.unwrap();
    gate.pool().unwrap().end(None);
    drop(hold_other);
    let (k, live, ongoing, keep) = acquire(&group).await;
    assert_eq!(k, j);
    ongoing.pool().unwrap().begin(128, 64).unwrap();
    let mut waiting = Box::pin(acquire(&group));
    assert!(
        timeout(Duration::from_millis(20), &mut waiting)
            .await
            .is_err()
    );
    assert_eq!(group.queued(), 1);
    let (mut early, early_servers) = servers().await;
    assert!(
        group
            .rejoin(i, &retired, early.remove(i), || true)
            .await
            .is_err()
    );
    assert_eq!(early_servers[i].0.load_requests(), 0);
    held[i].3.slots.confirm_exit();
    let (mut mismatch, invalid) = configured(SLOT / 2, MODEL).await;
    assert!(
        group
            .rejoin(i, &retired, mismatch.remove(i), || true)
            .await
            .is_err()
    );
    assert_eq!(invalid[i].0.load_requests(), 0);
    let (mut stale, stale_servers) = servers().await;
    let observed = std::cell::Cell::new(0);
    assert!(
        group
            .rejoin(i, &retired, stale.remove(i), || observed
                .replace(observed.get() + 1)
                < 2)
            .await
            .is_err()
    );
    assert_eq!(stale_servers[i].0.load_requests(), 1);
    assert_eq!(group.queued(), 1);
    let (mut wrong, wrong_servers) = servers().await;
    assert!(
        group
            .rejoin(i, &retired, wrong.remove(j), || true)
            .await
            .is_err()
    );
    assert_eq!(wrong_servers[j].0.load_requests(), 0);
    assert_eq!(group.queued(), 1);
    let (mut fresh, replacements) = servers().await;
    group
        .rejoin(i, &retired, fresh.remove(i), || true)
        .await
        .unwrap();
    let (restored, provider, gate, _lease) =
        timeout(Duration::from_secs(3), waiting).await.unwrap();
    assert_eq!(restored, i);
    assert_eq!(group.queued(), 0);
    gate.pool().unwrap().begin(128, 64).unwrap();
    let (left, right) = tokio::join!(live.complete(chat(B)), provider.complete(chat(C)));
    left.unwrap();
    right.unwrap();
    ongoing.pool().unwrap().end(None);
    gate.pool().unwrap().end(None);
    drop(keep);
    assert_eq!(
        held[j].0.with(|s| s.chat_markers.clone()),
        ["123456789", "987654321"]
    );
    assert_eq!(
        replacements[i].0.with(|s| s.chat_markers.clone()),
        ["222222222"]
    );
    assert!(held[i].0.with(|s| s.chats.is_empty()));
    assert!(stale_servers[i].0.with(|s| s.chats.is_empty()));
}

#[tokio::test]
async fn a_stale_budget_profile_or_worker_rejects_the_group_before_a_load() {
    for (choice, cap, window, model) in [
        (GpuChoice::Budgets(Default::default()), None, SLOT, MODEL),
        (GpuChoice::All, Some(u64::from(SLOT - 1)), SLOT, MODEL),
        (GpuChoice::All, None, SLOT / 2, MODEL),
        (GpuChoice::All, None, SLOT, "different-model"),
    ] {
        let (profile, candidate) = Candidate::two_card_fixture();
        let (endpoints, held) = configured(window, model).await;
        assert!(
            Group::bind(
                endpoints,
                &profile,
                &candidate,
                &CapacityPins::default(),
                cap,
                &choice
            )
            .await
            .is_err()
        );
        assert!(held.iter().all(|server| server.0.load_requests() == 0));
    }
}

#[tokio::test]
async fn swapped_gpu_assignments_are_rejected_before_loading_either_member() {
    let (profile, candidate) = Candidate::two_card_fixture();
    let (mut endpoints, held) = servers().await;
    endpoints.swap(0, 1);
    assert!(
        Group::bind(
            endpoints,
            &profile,
            &candidate,
            &CapacityPins::default(),
            None,
            &GpuChoice::All
        )
        .await
        .is_err()
    );
    assert!(held.iter().all(|s| s.0.load_requests() == 0));
}

#[tokio::test]
async fn cancelled_member_rejoins_only_after_exit_and_does_not_replay_its_stream() {
    let (group, held) = pair().await;
    let (i, first, one, hold_one) = acquire(&group).await;
    let (j, second, two, hold_two) = acquire(&group).await;
    one.pool().unwrap().begin(128, 64).unwrap();
    two.pool().unwrap().begin(128, 64).unwrap();
    let stream = first.stream(chat(A)).await.unwrap();
    drop((stream, hold_one));
    let retired = FixedPool::new(&held[i].3).unwrap();
    let mut next = Box::pin(acquire(&group));
    assert!(timeout(Duration::from_millis(20), &mut next).await.is_err());
    assert_eq!(group.queued(), 1);
    assert_eq!(retired.activity(None).0, 1);
    let (mut early, cold) = servers().await;
    assert!(
        group
            .rejoin(i, &retired, early.remove(i), || true)
            .await
            .is_err()
    );
    assert_eq!(cold[i].0.load_requests(), 0);
    assert_eq!(retired.activity(None).0, 1);
    held[i].3.slots.confirm_exit();
    timeout(Duration::from_secs(2), async {
        while held[i].3.activity.leases() != 0 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    assert_eq!(retired.activity(None).0, 0);
    assert_eq!(group.queued(), 1);
    let (mut fresh, replacements) = servers().await;
    group
        .rejoin(i, &retired, fresh.remove(i), || true)
        .await
        .unwrap();
    let (k, third, three, _hold) = timeout(Duration::from_secs(2), next).await.unwrap();
    assert_eq!(k, i);
    assert_eq!(group.queued(), 0);
    three.pool().unwrap().begin(128, 64).unwrap();
    let (left, right) = tokio::join!(second.complete(chat(B)), third.complete(chat(C)));
    left.unwrap();
    right.unwrap();
    two.pool().unwrap().end(None);
    three.pool().unwrap().end(None);
    drop(hold_two);
    assert_eq!(held[i].0.with(|s| s.chat_markers.clone()), ["123456789"]);
    assert_eq!(held[j].0.with(|s| s.chat_markers.clone()), ["987654321"]);
    assert_eq!(
        replacements[i].0.with(|s| s.chat_markers.clone()),
        ["222222222"]
    );
}
