mod child_load;
mod fixed;
mod orphan;

use super::*;
use crate::engine::pool::Activity;
use std::task::{Context, Poll, Waker};

const MODEL: &str = "qwen4-abliterated";

fn model() -> MacCopy {
    MacCopy {
        sequences: 2,
        staged_sequences: 2,
        weights: 1_000,
        bytes_per_token: 10,
        attention_bytes_per_token: 4,
        bytes_per_row: 100,
        window: 65_536,
        store_fixed: Duration::from_millis(1),
        store_per_token: Duration::ZERO,
    }
}

fn routes() -> ManagedInference {
    ManagedInference::variable_row_fixture(8901)
}

fn variable_plan(model_id: &str) -> switching::VariablePlan {
    let entry = catalog_entry(model_id).unwrap();
    switching::VariablePlan {
        pid: 1,
        bytes: 800_000,
        copies: vec![switching::VariableCopy {
            model_id: entry.id.into(),
            alias: entry.mac_profile.model_alias.into(),
            capacity: model(),
        }],
    }
}

impl ManagedInference {
    pub(crate) fn variable_row_fixture(port: u16) -> Self {
        let (admission, provider) = super::super::tests::row_fixture_at(port);
        let plan = variable_plan(MODEL);
        Self::with_layout(admission, provider, None, None, Some(plan)).unwrap()
    }
}

#[test]
fn a_shared_default_alias_cannot_transfer_a_pool_between_qwen_models() {
    let (admission, provider) = super::super::tests::row_fixture();
    let plan = variable_plan("qwen4-standard");
    assert_eq!(plan.copies[0].alias, admission.aliases()[0]);
    assert_ne!(plan.copies[0].model_id, admission.models()[0]);
    assert!(
        ManagedInference::with_layout(admission.clone(), provider.clone(), None, None, Some(plan))
            .is_err()
    );
    assert!(
        ManagedInference::with_layout(admission, provider, None, None, Some(variable_plan(MODEL)))
            .is_ok()
    );
}

fn poll<F: Future + ?Sized>(future: &mut Pin<Box<F>>) -> Poll<F::Output> {
    future
        .as_mut()
        .poll(&mut Context::from_waker(Waker::noop()))
}

async fn enter(route: &ManagedRoute) -> Box<dyn Send> {
    let lease = route.gate.acquire().unwrap();
    route.gate.check_dispatch().await.unwrap();
    lease
}

async fn small(pool: &dyn PoolAdmission) {
    pool.settle(4_096, 4_032).unwrap().await.unwrap();
    pool.begin(4_096, 4_032).unwrap();
    pool.dispatched().unwrap();
    pool.end(None);
}

#[tokio::test]
async fn child_room_tracks_the_live_mac_charge_and_ends_with_the_lease() {
    let routes = routes();
    let first = routes.route_model(SessionId::new(), MODEL).unwrap();
    let pool = first.gate.pool().unwrap();
    assert_eq!(pool.child_room(8_192), None);
    let lease = enter(&first).await;
    assert_eq!(pool.child_room(8_192), Some((0, 2)));
    assert_eq!(pool.child_room(65_536), Some((0, 1)));
    // After counting, the provisional full window costs only 8,192 tokens.
    pool.settle(4_096, 4_032).unwrap().await.unwrap();
    assert_eq!(pool.child_room(8_192), Some((1, 2)));
    drop(lease);
    assert_eq!(pool.child_room(8_192), None);
}

#[tokio::test]
async fn evaluated_mac_windows_keep_children_queued_through_the_root_store() {
    use crate::capacity::elastic::{
        CapacityPlan, CopySpec, MacMemory, Memory, MemoryBudget, evaluate,
    };
    use crate::engine::pool::{Plan, SlotSnapshot};
    use quip_types::PoolWait;

    // Synthetic costs leave room for one long root or two short children.
    let spec = CapacityPlan {
        copies: vec![CopySpec {
            memory: Memory::Resident,
            sequences: 2,
            staged_sequences: 2,
            layout: Default::default(),
            kv_cache: Default::default(),
            devices: None,
            role: Default::default(),
            on_demand: false,
            pool_tokens: None,
        }],
        sub_agents: None,
    };
    let memory = MemoryBudget::Mac(MacMemory {
        budget: 830_000,
        copies: vec![(Memory::Resident, model())],
    });
    let limits = evaluate(&spec, &memory).unwrap();
    let (long, short) = (limits.largest_single, limits.child_window);
    assert_eq!((long, short), (65_536, 32_768));
    let Plan::Mac { bytes, copies } = limits.admission else {
        panic!("expected a Mac allocation");
    };

    let (admission, provider) = super::super::tests::row_fixture();
    let bind = |id| {
        let mut plan = variable_plan(id);
        plan.bytes = bytes;
        plan.copies[0].capacity = copies[0].clone();
        ManagedInference::with_layout(admission.clone(), provider.clone(), None, None, Some(plan))
    };
    assert!(bind("qwen4-standard").is_err());
    let routes = bind(MODEL).unwrap();
    // A fixed check at the child window cannot cover this staged root.
    let fixed = (Rows::new(2, short).unwrap(), Duration::ZERO, 1);
    assert!(ManagedInference::new(admission, provider, None, Some(fixed)).is_err());

    let session = SessionId::new();
    let root = routes
        .route_context(session, MODEL, false, Some(long))
        .unwrap();
    let lease = enter(&root).await;
    let pool = root.gate.pool().unwrap();
    pool.settle(long - 4_096, 4_096).unwrap().await.unwrap();
    pool.begin(long - 4_096, 4_096).unwrap();
    pool.dispatched().unwrap();
    pool.end(None);
    assert_eq!(pool.child_room(short), Some((0, 2)));

    let child = || {
        let route = routes
            .route_context(SessionId::new(), MODEL, false, Some(short))
            .unwrap();
        route.gate.pool().unwrap().prepare(session, false);
        route
    };
    let (first, second) = (child(), child());
    let mut waiting = Box::pin(async { tokio::join!(enter(&first), enter(&second)) });
    let snapshot = || {
        let mut slots = SlotSnapshot::default();
        routes.snapshot(&mut slots);
        (slots.pool.unwrap(), slots.owners)
    };
    assert!(poll(&mut waiting).is_pending());
    let (busy, owners) = snapshot();
    assert_eq!(busy.waiting_for, Some(PoolWait::BatchMemory));
    assert_eq!(owners[0].reserved_tokens, long);
    let gate = routes.checked_pool(MODEL).unwrap();
    let writer = gate.writer.acquire().await.unwrap();
    drop(lease);
    tokio::task::yield_now().await;
    assert!(poll(&mut waiting).is_pending());
    let (held, _) = snapshot();
    assert_eq!((held.storing, held.queued), (1, 2));
    assert_eq!(held.waiting_for, Some(PoolWait::BatchMemory));

    drop(writer);
    let children = tokio::time::timeout(Duration::from_secs(2), waiting)
        .await
        .unwrap();
    let (active, owners) = snapshot();
    assert_eq!(owners.len(), 2);
    assert!(owners.iter().all(|owner| owner.reserved_tokens == short));
    assert_eq!((active.occupied, active.storing, active.queued), (2, 0, 0));
    drop(children);
    assert_eq!(gate.ledger.activity(), Activity::default());
}

#[tokio::test]
async fn a_growing_summary_finishes_its_store_then_requeues_without_its_old_charge() {
    let routes = routes();
    assert!(routes.checked_rows(MODEL).is_none());
    assert_eq!(routes.checked_sequences(MODEL), Some(2));
    let gate = routes.checked_pool(MODEL).unwrap();
    let first = routes.route_model(SessionId::new(), MODEL).unwrap();
    let second = routes
        .route_context(SessionId::new(), MODEL, false, Some(8_192))
        .unwrap();
    let initial = enter(&first).await;
    let pool = first.gate.pool().unwrap();
    let mut other = second.gate.check_dispatch();
    let other_lease = second.gate.acquire().unwrap();
    assert!(poll(&mut other).is_pending());
    small(pool).await;
    other.await.unwrap();
    let writer = gate.writer.acquire().await.unwrap();
    let mut growing = pool.settle(61_440, 4_096).unwrap();
    assert!(poll(&mut growing).is_pending());
    assert_eq!(gate.ledger.activity().in_flight, 2);
    drop(writer);
    assert!(
        tokio::time::timeout(Duration::from_millis(60), &mut growing)
            .await
            .is_err()
    );
    let waiting = gate.ledger.activity();
    assert_eq!((waiting.queued, waiting.in_flight), (1, 1));
    drop(other_lease);
    growing.await.unwrap();
    pool.begin(61_440, 4_096).unwrap();
    pool.dispatched().unwrap();
    pool.end(None);
    drop(initial);
    tokio::time::timeout(Duration::from_secs(2), async {
        while gate.ledger.activity() != Activity::default() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn cancelling_a_store_wait_keeps_the_writer_and_residency_until_release() {
    let routes = routes();
    let gate = routes.checked_pool(MODEL).unwrap();
    let first = routes.route_model(SessionId::new(), MODEL).unwrap();
    let initial = enter(&first).await;
    let pool = first.gate.pool().unwrap();
    small(pool).await;
    let writer = gate.writer.acquire().await.unwrap();
    let mut next = pool.settle(16_384, 8_192).unwrap();
    assert!(poll(&mut next).is_pending());
    drop((next, initial));
    assert_eq!(gate.ledger.activity().storing, 1);
    assert!(gate.admission.0.transition.try_write().is_err());
    drop(writer);
    tokio::time::timeout(Duration::from_secs(2), async {
        while gate.ledger.activity().storing > 0 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    assert_eq!(gate.ledger.activity(), Activity::default());
    assert!(gate.admission.0.transition.try_write().is_ok());
}

#[tokio::test]
async fn a_late_writer_cannot_resize_the_next_admission_on_this_route() {
    let routes = routes();
    let gate = routes.checked_pool(MODEL).unwrap();
    // Both charges fit, so the new lease can start before the
    // abandoned wait gets another poll of the shared writer.
    let first = routes
        .route_context(SessionId::new(), MODEL, false, Some(16_384))
        .unwrap();
    let initial = enter(&first).await;
    let pool = first.gate.pool().unwrap();
    small(pool).await;
    let writer = gate.writer.acquire().await.unwrap();
    let mut next = pool.settle(8_192, 8_192).unwrap();
    assert!(poll(&mut next).is_pending());
    drop(initial);
    drop(writer);
    let new = tokio::time::timeout(Duration::from_secs(2), enter(&first))
        .await
        .unwrap();
    assert!(next.await.is_err());
    assert!(pool.begin(8_192, 8_192).is_err());
    pool.settle(8_192, 8_192).unwrap().await.unwrap();
    assert!(pool.begin(8_192, 8_193).is_err());
    assert!(pool.dispatched().is_err());
    drop(new);
    tokio::time::timeout(Duration::from_secs(2), async {
        while gate.ledger.activity() != Activity::default() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn invalid_sizes_and_generation_closure_cannot_dispatch() {
    let routes = routes();
    let gate = routes.checked_pool(MODEL).unwrap();
    let first = routes
        .route_context(SessionId::new(), MODEL, false, Some(32_768))
        .unwrap();
    let lease = enter(&first).await;
    let pool = first.gate.pool().unwrap();
    for (prompt, output) in [(1, 0), (32_768, 1), (u64::MAX, 2)] {
        let error = pool.settle(prompt, output).unwrap().await.unwrap_err();
        assert_eq!(error.kind, ErrorKind::ContextOverflow);
    }
    pool.settle(31_744, 1_024).unwrap().await.unwrap();
    pool.begin(31_744, 1_024).unwrap();
    assert_eq!(
        routes.child_load(MODEL).unwrap().request_plan(),
        Some(quip_types::RequestPlan::Limit { requests: 2 })
    );
    gate.ledger.close();
    assert_eq!(routes.checked_sequences(MODEL), Some(1));
    let load = routes.child_load(MODEL).unwrap();
    assert_eq!(load.chats_at_once, 1);
    assert_eq!(load.request_plan(), None);
    assert!(pool.dispatched().is_err());
    drop(lease);
    assert_eq!(gate.ledger.activity(), Activity::default());
}

fn two_aliases() -> ManagedInference {
    let (mut admission, _) = super::super::tests::row_fixture();
    let state = Arc::get_mut(&mut admission.0).unwrap();
    state.aliases.push("other".into());
    state.limits.windows.push(32_768);
    state.models.push("second".into());
    state.directories.push("second-instance".into());
    let lease = admission.try_acquire(0).unwrap();
    let provider = OpenAiProvider::new(
        lease.endpoint_config().unwrap(),
        ProviderProfile::qwen_omlx(lease.alias()),
        StreamLimits::default(),
    )
    .unwrap();
    drop(lease);
    let mut plan = variable_plan(MODEL);
    plan.copies.push(switching::VariableCopy {
        model_id: "second".into(),
        alias: "other".into(),
        capacity: MacCopy {
            sequences: 1,
            staged_sequences: 1,
            window: 32_768,
            ..model()
        },
    });
    ManagedInference::with_layout(admission, provider, None, None, Some(plan)).unwrap()
}

#[tokio::test]
async fn a_second_alias_waits_for_residency_without_consuming_the_first_alias_pool() {
    let routes = two_aliases();
    assert_eq!(routes.checked_sequences(MODEL), Some(2));
    assert_eq!(routes.checked_sequences("second"), Some(1));
    let snapshot = || {
        let mut slots = crate::engine::pool::SlotSnapshot::default();
        routes.snapshot(&mut slots);
        let pool = slots.pool.unwrap();
        (pool.slots, pool.limit, pool.occupied)
    };
    // Only one alias can be resident at a time.
    assert_eq!(snapshot(), (2, 2, 0));
    let first = routes.route_model(SessionId::new(), "second").unwrap();
    let initial = enter(&first).await;
    let pool = first.gate.pool().unwrap();
    let error = pool.settle(32_768, 1).unwrap().await.unwrap_err();
    assert_eq!(error.kind, ErrorKind::ContextOverflow);
    small(pool).await;
    let next = routes.route_model(SessionId::new(), MODEL).unwrap();
    let queued = next.gate.acquire().unwrap();
    let mut waiting = next.gate.check_dispatch();
    assert!(poll(&mut waiting).is_pending());
    let gate = routes.checked_pool(MODEL).unwrap();
    assert!(std::ptr::eq(gate, routes.checked_pool("second").unwrap()));
    assert_eq!(gate.ledger.activity().queued, 0);
    assert_eq!(routes.activity(), (1, 1));
    assert_eq!(snapshot(), (1, 1, 1));
    let a = routes.child_load(MODEL).unwrap();
    let b = routes.child_load("second").unwrap();
    assert_eq!((a.running, a.waiting), (0, 1));
    assert_eq!((b.running, b.waiting), (1, 0));
    drop((waiting, queued, initial));
    tokio::time::timeout(Duration::from_secs(2), async {
        while gate.ledger.activity() != Activity::default() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn resized_retry_runs_before_a_younger_waiter() {
    let routes = routes();
    let gate = routes.checked_pool(MODEL).unwrap();
    let session = SessionId::new();
    let first = routes.route_model(session, MODEL).unwrap();
    let lease = enter(&first).await;
    let pool = first.gate.pool().unwrap();
    small(pool).await;
    let position = pool.retry_position();
    // Hold the completed write so both tickets queue before a slot is free.
    let writer = gate.writer.acquire().await.unwrap();
    drop(lease);
    let younger = routes.route_model(SessionId::new(), MODEL).unwrap();
    let mut waiter = Box::pin(enter(&younger));
    assert!(poll(&mut waiter).is_pending());
    pool.prepare_retry(session, &position);
    let mut retry = Box::pin(enter(&first));
    assert!(poll(&mut retry).is_pending());
    assert_eq!(gate.ledger.activity().queued, 2);
    drop(writer);
    let winner = tokio::time::timeout(Duration::from_secs(2), async {
        tokio::select! {
            held = &mut retry => held,
            _ = &mut waiter => panic!("the exclusive retry lost its queue position"),
        }
    })
    .await
    .unwrap();
    assert!(poll(&mut waiter).is_pending());
    drop(winner);
    drop(
        tokio::time::timeout(Duration::from_secs(2), waiter)
            .await
            .unwrap(),
    );
}

#[tokio::test]
async fn resized_retry_restores_a_branch_summary_only_for_the_original_window() {
    use quip_agent::compaction::{
        Cancellation, CompactionError, CompactionPolicy, SummaryFailure, SummaryProvider,
        SummaryRequest, SummaryResponse, SummaryRetry, summarize_abandoned_branch,
    };
    use quip_store::BlobStore;
    use quip_types::{BranchId, ConversationNode, Message, NodeId, NodePayload, Role};
    use std::os::unix::fs::PermissionsExt;

    struct Summarizer<'a> {
        pool: &'a dyn PoolAdmission,
        previous: Vec<String>,
    }

    impl SummaryProvider for Summarizer<'_> {
        fn summary_retry(&self) -> Option<SummaryRetry> {
            self.pool.summary_retry()
        }

        async fn summarize(
            &mut self,
            request: SummaryRequest<'_>,
        ) -> Result<SummaryResponse, SummaryFailure> {
            self.previous.push(request.previous_summary.to_owned());
            small(self.pool).await;
            if self.previous.len() == 2 {
                return Err(SummaryFailure::PoolExhausted {
                    message: "shared memory refusal".into(),
                    retry_after_ms: None,
                });
            }
            Ok(SummaryResponse::text("first chunk"))
        }
    }

    let routes = routes();
    let session = SessionId::new();
    let first = routes.route_model(session, MODEL).unwrap();
    let lease = enter(&first).await;
    let pool = first.gate.pool().unwrap();
    let nodes = [ConversationNode {
        id: NodeId::new(),
        session_id: session,
        branch_id: BranchId::new(),
        parent: None,
        payload: NodePayload::Message(Message::text(Role::User, "x".repeat(6_000))),
        created_at: 1,
        step_ms: None,
    }];
    let dir = tempfile::Builder::new()
        .permissions(std::fs::Permissions::from_mode(0o700))
        .tempdir()
        .unwrap();
    let blobs = BlobStore::open(dir.path().join("blobs")).unwrap();
    let mut policy = CompactionPolicy::mac_qwen();
    policy.chunk_bytes = 4096;
    policy.minimum_chunk_bytes = 512;
    let cancel = Cancellation::default();
    let mut model = Summarizer {
        pool,
        previous: Vec::new(),
    };
    let error = summarize_abandoned_branch(&nodes, &blobs, policy, None, &mut model, &cancel)
        .await
        .unwrap_err();
    assert!(matches!(
        error,
        CompactionError::Provider(SummaryFailure::PoolExhausted { .. })
    ));
    assert_eq!(model.previous, ["", "first chunk"]);
    let position = pool.retry_position();
    drop(lease);

    // The charge after settling is 8K. Using that as a new window must
    // neither inherit nor consume the 64K continuation.
    for (window, expected) in [(8_192, ""), (65_536, "first chunk")] {
        let route = routes
            .route_context(session, MODEL, false, Some(window))
            .unwrap();
        let pool = route.gate.pool().unwrap();
        pool.prepare_retry(session, &position);
        let _lease = tokio::time::timeout(Duration::from_secs(2), enter(&route))
            .await
            .unwrap();
        let mut model = Summarizer {
            pool,
            previous: Vec::new(),
        };
        let result =
            summarize_abandoned_branch(&nodes, &blobs, policy, None, &mut model, &cancel).await;
        assert_eq!(model.previous[0], expected, "window {window}");
        if window == 65_536 {
            assert!(result.unwrap().is_some());
            assert_eq!(model.previous.len(), 1);
        }
    }
}

#[test]
fn a_mac_pool_cannot_change_the_process_scheduler_or_context_after_staging() {
    let (admission, provider) = super::super::tests::row_fixture();
    let bind = |plan| {
        ManagedInference::with_layout(admission.clone(), provider.clone(), None, None, Some(plan))
    };
    assert!(bind(variable_plan(MODEL)).is_ok());
    let mut wrong = variable_plan(MODEL);
    wrong.pid += 1;
    assert!(bind(wrong).is_err(), "a different process");
    let mut wrong = variable_plan(MODEL);
    wrong.copies[0].capacity.staged_sequences += 1;
    assert!(bind(wrong).is_err(), "a different scheduler cap");
    let mut wrong = variable_plan(MODEL);
    wrong.copies[0].capacity.window += 1;
    assert!(bind(wrong).is_err(), "a larger context");
}

#[test]
fn a_multi_request_scheduler_cannot_run_without_a_row_ledger() {
    let (admission, provider) = super::super::tests::row_fixture();
    assert!(ManagedInference::new(admission, provider, None, None).is_err());
}

#[test]
fn fixed_rows_use_the_same_launch_limits_as_the_ledger() {
    let (admission, provider) = super::super::tests::row_fixture();
    let bind = |count, window, pid| {
        ManagedInference::new(
            admission.clone(),
            provider.clone(),
            None,
            Some((Rows::new(count, window).unwrap(), Duration::ZERO, pid)),
        )
    };
    assert!(bind(2, 65_536, 1).is_ok());
    assert!(bind(4, 65_536, 1).is_err());
    assert!(bind(2, 32_768, 1).is_err());
    assert!(bind(2, 65_536, 2).is_err());
}
