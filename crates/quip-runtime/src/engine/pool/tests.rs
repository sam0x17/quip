use super::*;
use std::{
    pin::Pin,
    task::{Context, Poll, Waker},
};

impl Ledger {
    /// Advance only the budget timers, without a ten-second sleep in switch tests.
    pub(in crate::engine) fn expire_orphans(&self) {
        self.lock().expire(Instant::now() + ORPHAN_AFTER);
    }
}

fn llama(n: usize, pool: u64) -> Ledger {
    Ledger::new(Plan::Llama {
        devices: vec![pool.saturating_add(4096), pool],
        sequences: n,
        layout: Layout::Unified { margin: 0 },
        host_cache: false,
    })
    .unwrap()
}

fn mac(n: usize) -> MacCopy {
    MacCopy {
        weights: 1_000,
        sequences: n,
        staged_sequences: n,
        bytes_per_token: 10,
        attention_bytes_per_token: 4,
        bytes_per_row: 100,
        window: 65_536,
        store_fixed: Duration::from_secs(1),
        store_per_token: Duration::from_micros(10),
    }
}

fn request(tokens: u64) -> Request {
    let session = SessionId::new();
    Request {
        root: session,
        session,
        tokens,
        copy: 0,
        exclusive: false,
    }
}

fn poll<F: Future>(future: &mut Pin<Box<F>>) -> Poll<F::Output> {
    future
        .as_mut()
        .poll(&mut Context::from_waker(Waker::noop()))
}

fn granted<F: Future<Output = Result<Reservation, Refusal>>>(
    future: &mut Pin<Box<F>>,
) -> Reservation {
    let Poll::Ready(Ok(held)) = poll(future) else {
        panic!("expected a grant")
    };
    held
}

#[tokio::test]
async fn fixed_slots_and_a_split_copy_never_add_the_two_devices_or_slots() {
    for n in [0, 17] {
        assert!(matches!(
            Ledger::new(Plan::Llama {
                devices: vec![1_048_576],
                sequences: n,
                layout: Layout::Fixed,
                host_cache: false,
            }),
            Err(Refusal::InvalidPlan)
        ));
    }
    let fixed = Ledger::new(Plan::Llama {
        devices: vec![2_000_000, 1_048_576],
        sequences: 16,
        layout: Layout::Fixed,
        host_cache: false,
    })
    .unwrap();
    assert!(matches!(
        fixed.acquire(request(65_537)).await,
        Err(Refusal::ContextOverflow)
    ));
    let mut rows = Vec::new();
    for _ in 0..16 {
        rows.push(fixed.acquire(request(65_536)).await.unwrap());
    }
    let mut ids: Vec<_> = rows.iter().map(Reservation::slot).collect();
    ids.sort();
    assert_eq!(ids, (0..16).collect::<Vec<_>>());
    let mut later = Box::pin(fixed.acquire(request(1)));
    assert!(poll(&mut later).is_pending());
    drop(rows);
    drop(granted(&mut later));
    assert!(fixed.activity().drained());

    let split = llama(4, 933_888);
    assert!(matches!(
        split.acquire(request(1_048_576)).await,
        Err(Refusal::ContextOverflow)
    ));
    let row = split.acquire(request(933_888)).await.unwrap();
    let mut next = Box::pin(split.acquire(request(1)));
    assert!(poll(&mut next).is_pending());
    drop(row);
    drop(granted(&mut next));
}

#[tokio::test]
async fn full_context_is_a_barrier_and_cancelling_it_restores_normal_admission() {
    for cancel in [true, false] {
        let domain = llama(4, 1_048_576);
        let earlier = domain.acquire(request(32_768)).await.unwrap();
        let mut large = Box::pin(domain.acquire(Request {
            exclusive: true,
            ..request(1_048_576)
        }));
        let mut small = Box::pin(domain.acquire(request(32_768)));
        assert!(poll(&mut large).is_pending());
        assert!(poll(&mut small).is_pending());
        assert_eq!(domain.activity().queued, 2);
        if cancel {
            drop(large);
            let next = granted(&mut small);
            assert_eq!(domain.activity().in_flight, 2);
            drop((earlier, next));
        } else {
            drop(earlier);
            let mut held = granted(&mut large);
            held.dispatched();
            assert!(poll(&mut small).is_pending());
            held.finish(1_014_927);
            drop(granted(&mut small));
        }
        assert_eq!(domain.activity(), Activity::default());
    }
}

#[tokio::test]
async fn cancellation_before_poll_while_queued_and_after_grant_never_leaks() {
    for n in 1..=16 {
        for point in 0..=3 {
            let ledger = llama(n, 128);
            let first = ledger.acquire(request(128)).await.unwrap();
            let mut waiter = Box::pin(ledger.acquire(request(64)));
            if point == 0 {
                drop(waiter);
                drop(first);
            } else {
                assert!(poll(&mut waiter).is_pending());
                if point == 1 {
                    drop(waiter);
                    drop(first);
                } else {
                    drop(first);
                    if point == 3 {
                        drop(granted(&mut waiter));
                    }
                    drop(waiter);
                }
            }
            assert_eq!(ledger.activity(), Activity::default());
        }
    }
}

#[tokio::test]
async fn resize_reports_the_original_position_and_cancels_an_unpolled_grant() {
    use std::sync::atomic::AtomicU32;
    let ledger = llama(2, 100);
    let active = ledger.acquire(request(40)).await.unwrap();
    let mut earlier = Box::pin(ledger.acquire(request(100)));
    assert!(poll(&mut earlier).is_pending());
    let row = ledger.acquire(request(50)).await.unwrap();
    let mut later = Box::pin(ledger.acquire(request(100)));
    assert!(poll(&mut later).is_pending());
    let ahead = AtomicU32::new(u32::MAX);
    let report = |n, _| ahead.store(n, Ordering::Relaxed);
    let mut larger = Box::pin(row.settle_reporting(90, Some(&report)));
    assert!(poll(&mut larger).is_pending());
    assert_eq!(ahead.load(Ordering::Relaxed), 1);
    assert_eq!(ledger.activity().in_flight, 1);
    drop(active);
    drop(granted(&mut earlier));
    assert!(poll(&mut later).is_pending());
    drop(larger);
    drop(granted(&mut later));
    assert_eq!(ledger.activity(), Activity::default());
}

#[tokio::test]
async fn a_mac_unload_reply_after_closure_cannot_retire_an_orphan() {
    let ledger = Ledger::new(Plan::Mac {
        bytes: 800_000,
        copies: vec![mac(2)],
    })
    .unwrap();
    let mut row = ledger.acquire(request(8_192)).await.unwrap();
    row.dispatched();
    let drain = row.abandon();
    ledger.lock().expire(Instant::now() + ORPHAN_AFTER);
    ledger.close();
    assert!(!ledger.unloaded(0));
    assert_eq!(ledger.activity().orphaned, 1);
    ledger.confirm_idle(drain);
    assert_eq!(ledger.activity(), Activity::default());
}

#[tokio::test]
async fn resize_behind_an_orphan_returns_control_for_an_engine_switch() {
    let ledger = Ledger::new(Plan::Mac {
        bytes: 800_000,
        copies: vec![mac(2)],
    })
    .unwrap();
    let mut active = ledger.acquire(request(8_192)).await.unwrap();
    let row = ledger.acquire(request(8_192)).await.unwrap();
    active.dispatched();
    let drain = active.abandon();
    ledger.lock().expire(Instant::now() + ORPHAN_AFTER);
    let mut larger = Box::pin(row.settle_reporting(65_536, Some(&|_, _| {})));
    assert!(matches!(
        poll(&mut larger),
        Poll::Ready(Err(Refusal::Draining))
    ));
    assert!(ledger.activity().drained());
    assert_eq!(ledger.activity().orphaned, 1);
    assert!(ledger.unloaded(0));
    let replacement = ledger.acquire(request(65_536)).await.unwrap();
    ledger.confirm_idle(drain);
    assert_eq!(ledger.activity().in_flight, 1);
    drop(replacement);
    assert_eq!(ledger.activity(), Activity::default());
}

#[tokio::test]
async fn a_larger_count_requeues_without_holding_tokens_and_keeps_the_original_ticket() {
    let ledger = llama(2, 100);
    let a = ledger.acquire(request(50)).await.unwrap();
    let b = ledger.acquire(request(50)).await.unwrap();
    assert!(!a.overlapped() && !b.overlapped());
    let mut c = Box::pin(ledger.acquire(request(100)));
    assert!(poll(&mut c).is_pending());
    let mut growing = Box::pin(a.settle(90));
    assert!(poll(&mut growing).is_pending());
    assert_eq!(ledger.activity().in_flight, 1);
    let mut second = Box::pin(b.settle(100));
    assert!(poll(&mut second).is_pending());
    let a = granted(&mut growing);
    drop(a);
    drop(granted(&mut second));
    let c = granted(&mut c);
    assert!(matches!(c.settle(101).await, Err(Refusal::ContextOverflow)));
    assert!(ledger.activity().drained());
}

#[tokio::test]
async fn shrinking_wakes_waiters_and_cancelling_a_grower_gives_back_its_grant() {
    let ledger = llama(2, 100);
    let a = ledger.acquire(request(100)).await.unwrap();
    let mut b = Box::pin(ledger.acquire(request(25)));
    assert!(poll(&mut b).is_pending());
    let a = a.settle(75).await.unwrap();
    let mut b = Box::pin(granted(&mut b).settle(90));
    assert!(poll(&mut b).is_pending());
    drop(a);
    drop(b);
    assert_eq!(ledger.activity(), Activity::default());
}

#[tokio::test]
async fn a_root_with_no_slot_precedes_a_second_child_and_backfill_has_a_deadline() {
    let ledger = llama(2, 100);
    let parent = request(40);
    let a = ledger.acquire(parent).await.unwrap();
    let b = ledger.acquire(request(60)).await.unwrap();
    let mut child = Box::pin(ledger.acquire(Request {
        root: parent.root,
        ..request(40)
    }));
    let mut another = Box::pin(ledger.acquire(request(40)));
    assert!(poll(&mut child).is_pending());
    assert!(poll(&mut another).is_pending());
    drop(b);
    let other = granted(&mut another);
    assert!(poll(&mut child).is_pending());
    drop(other);
    drop(granted(&mut child));

    let mut long = Box::pin(ledger.acquire(request(100)));
    assert!(poll(&mut long).is_pending());
    let short = ledger.acquire(request(50)).await.unwrap();
    drop(short);
    ledger
        .lock()
        .waiting
        .values_mut()
        .next()
        .unwrap()
        .order
        .since -= MAX_BACKFILL;
    let mut late = Box::pin(ledger.acquire(request(50)));
    assert!(poll(&mut late).is_pending());
    drop(a);
    drop(granted(&mut long));
    drop(granted(&mut late));
}

#[tokio::test]
async fn draining_and_orphaned_slots_are_charged_but_do_not_prevent_restart() {
    let ledger = llama(2, 100);
    let mut a = ledger.acquire(request(100)).await.unwrap();
    a.dispatched();
    drop(a);
    assert_eq!(ledger.activity().draining, 1);
    let drain = ledger.drains()[0];
    assert!(!drain.orphaned);
    let mut b = Box::pin(ledger.acquire(request(100)));
    assert!(poll(&mut b).is_pending());
    let snapshot = || {
        let mut slots = SlotSnapshot::default();
        ledger.snapshot(&mut slots);
        slots.pool
    };
    let held = snapshot().unwrap();
    assert_eq!((held.occupied, held.draining, held.queued), (1, 1, 1));
    assert_eq!(held.reserved_tokens, Some(100));
    ledger.lock().expire(Instant::now() + ORPHAN_AFTER);
    assert!(ledger.drains()[0].orphaned);
    assert_eq!(snapshot(), Some(held));
    assert!(poll(&mut b).is_pending());
    ledger.confirm_idle(drain);
    let mut b = granted(&mut b);
    b.dispatched();
    drop(b);
    ledger.confirm_idle(drain);
    assert_eq!(ledger.activity().draining, 1);
    ledger.lock().expire(Instant::now() + ORPHAN_AFTER);
    let mut waiting = Box::pin(ledger.acquire(request(10)));
    assert!(poll(&mut waiting).is_pending());
    ledger.close();
    assert!(matches!(
        poll(&mut waiting),
        Poll::Ready(Err(Refusal::Draining))
    ));
    assert_eq!(ledger.activity().orphaned, 1);
    assert!(ledger.activity().drained());
    assert_eq!(snapshot(), None);
    assert!(matches!(
        ledger.acquire(request(10)).await,
        Err(Refusal::Draining)
    ));
}

#[test]
fn mac_grants_must_fit_the_staged_row_cap() {
    for staged_sequences in [0, 1, MAX_SEQUENCES + 1] {
        let plan = Plan::Mac {
            bytes: 700_000,
            copies: vec![MacCopy {
                staged_sequences,
                ..mac(2)
            }],
        };
        assert!(matches!(Ledger::new(plan), Err(Refusal::InvalidPlan)));
    }
}

#[tokio::test]
async fn single_sequence_copies_always_release_immediately() {
    for ledger in [
        llama(1, 65_536),
        Ledger::new(Plan::Mac {
            bytes: 700_000,
            copies: vec![mac(1)],
        })
        .unwrap(),
    ] {
        for success in [true, false] {
            let mut held = ledger.acquire(request(65_536)).await.unwrap();
            held.dispatched();
            if success {
                held.finish(65_536);
            } else {
                drop(held);
            }
            assert_eq!(ledger.activity(), Activity::default());
        }
    }
}

#[tokio::test]
async fn a_short_mac_row_is_padded_to_the_longest_rows_growth_rung() {
    let model = mac(4);
    let tokens = 32_769;
    let cost = 1_000 + 2 * (tokens * 6 + 65_536 * 6 + 100);
    for budget in [cost - 1, cost] {
        let ledger = Ledger::new(Plan::Mac {
            bytes: budget,
            copies: vec![model.clone()],
        })
        .unwrap();
        let long = ledger.acquire(request(tokens)).await.unwrap();
        assert_eq!(long.child_room(1), Some((u16::from(budget == cost), 4)));
        let mut tiny = Box::pin(ledger.acquire(request(1)));
        assert_eq!(poll(&mut tiny).is_ready(), budget == cost);
        drop((long, tiny));
        assert!(ledger.activity().drained());
    }
}

#[tokio::test]
async fn only_resident_mac_weights_remain_charged_between_calls() {
    let model = MacCopy {
        weights: 700_000,
        ..mac(1)
    };
    let ledger = Ledger::new(Plan::Mac {
        bytes: 1_360_000,
        copies: vec![model.clone(), model],
    })
    .unwrap();
    let mut a = ledger.acquire(request(65_536)).await.unwrap();
    a.dispatched();
    a.finish(100);
    let mut b = Box::pin(ledger.acquire(Request {
        copy: 1,
        ..request(65_536)
    }));
    assert!(poll(&mut b).is_pending());
    assert!(ledger.unloaded(0));
    drop(granted(&mut b));
    // B never dispatched, so a new A can run without unloading B.
    drop(ledger.acquire(request(65_536)).await.unwrap());
}

#[tokio::test]
async fn confirmed_unload_releases_a_mac_orphan_and_wakes_the_other_alias() {
    let model = MacCopy {
        weights: 700_000,
        ..mac(2)
    };
    let ledger = Ledger::new(Plan::Mac {
        bytes: 1_360_000,
        copies: vec![model.clone(), model],
    })
    .unwrap();
    let mut a = ledger.acquire(request(65_536)).await.unwrap();
    a.dispatched();
    let old = a.abandon();
    let mut b = Box::pin(ledger.acquire(Request {
        copy: 1,
        ..request(65_536)
    }));
    assert!(poll(&mut b).is_pending());
    assert!(!ledger.unloaded(0));
    ledger.lock().expire(Instant::now() + ORPHAN_AFTER);
    assert_eq!(ledger.activity().orphaned, 1);
    assert!(poll(&mut b).is_pending());

    assert!(ledger.unloaded(0));
    drop(granted(&mut b));
    assert_eq!(ledger.activity(), Activity::default());

    let mut later = ledger.acquire(request(65_536)).await.unwrap();
    assert_eq!(old.slot, later.slot());
    later.dispatched();
    let fresh = later.abandon();
    ledger.drain_writing(old);
    ledger.confirm_idle(old);
    assert_eq!(ledger.drains(), [fresh]);
    ledger.confirm_idle(fresh);
}

#[tokio::test]
async fn confirmed_unload_is_atomic_for_live_rows_and_specific_to_one_alias() {
    let ledger = Ledger::new(Plan::Mac {
        bytes: 3_000_000,
        copies: vec![mac(2), mac(1)],
    })
    .unwrap();
    for copy in 0..2 {
        let mut row = ledger
            .acquire(Request {
                copy,
                ..request(16_384)
            })
            .await
            .unwrap();
        row.dispatched();
        drop(row);
    }
    ledger.lock().expire(Instant::now() + ORPHAN_AFTER);
    let mut live = ledger.acquire(request(16_384)).await.unwrap();
    assert!(!ledger.unloaded(0));
    live.dispatched();
    assert!(!ledger.unloaded(0));
    live.stream_ended(None);
    assert!(!ledger.unloaded(0));
    live.writing();
    assert!(!ledger.unloaded(0));
    assert_eq!(ledger.activity().orphaned, 2);
    drop(live);
    assert!(ledger.unloaded(0));
    let drains = ledger.drains();
    assert_eq!(drains.len(), 1);
    assert_eq!(drains[0].copy, 1);
    assert!(drains[0].orphaned);
    assert!(ledger.unloaded(1));
    assert_eq!(ledger.activity(), Activity::default());
}

#[tokio::test]
async fn confirmed_unload_allows_a_residency_switch_after_a_cancelled_stream() {
    use crate::engine::residency::{Residency, Unload, UnloadError, UnloadFuture};

    struct Backend {
        ledger: Ledger,
        freed: AtomicBool,
    }
    impl Unload for Backend {
        fn unload<'a>(&'a self, model: &'a str) -> UnloadFuture<'a> {
            Box::pin(async move {
                if model != "first" || !self.freed.load(Ordering::Acquire) {
                    return Err(UnloadError::Pending("still draining".into()));
                }
                if !self.ledger.unloaded(0) {
                    return Err(UnloadError::Pending("ledger still busy".into()));
                }
                Ok(())
            })
        }
    }

    let ledger = Ledger::new(Plan::Mac {
        bytes: 700_000,
        copies: vec![mac(1), mac(6)],
    })
    .unwrap();
    let backend = Arc::new(Backend {
        ledger: ledger.clone(),
        freed: AtomicBool::new(false),
    });
    let gate = Residency::with_bounds(backend.clone(), Duration::ZERO, Duration::ZERO);
    let a = request(65_536);
    let lease = gate.admit_window("first", a.session, false).await.unwrap();
    let mut row = ledger.acquire(a).await.unwrap();
    row.dispatched();
    drop(row);

    let b = Request {
        copy: 1,
        ..request(65_536)
    };
    let switch = || async {
        let lease = gate.admit_window("second", b.session, false).await?;
        let slot = ledger.acquire_reporting(b, Some(&|_, _| {})).await.unwrap();
        Ok::<_, String>((lease, slot))
    };
    let mut waiting = Box::pin(switch());
    assert!(poll(&mut waiting).is_pending());
    assert_eq!(
        ledger.activity(),
        Activity {
            draining: 1,
            ..Default::default()
        }
    );
    ledger.lock().expire(Instant::now() + ORPHAN_AFTER);
    drop(lease);
    assert!(waiting.await.is_err());
    assert_eq!(gate.resident().as_deref(), Some("first"));
    assert_eq!(
        ledger.activity(),
        Activity {
            orphaned: 1,
            ..Default::default()
        }
    );

    backend.freed.store(true, Ordering::Release);
    let held = switch().await.unwrap();
    assert_eq!(gate.resident().as_deref(), Some("second"));
    assert_eq!(
        ledger.activity(),
        Activity {
            in_flight: 1,
            ..Default::default()
        }
    );
    drop(held);
}

#[tokio::test]
async fn confirmed_unload_does_not_replace_a_llama_slot_idle_reply() {
    let ledger = llama(2, 65_536);
    let mut row = ledger.acquire(request(65_536)).await.unwrap();
    row.dispatched();
    let old = row.abandon();
    ledger.lock().expire(Instant::now() + ORPHAN_AFTER);
    assert!(!ledger.unloaded(0));
    assert_eq!(ledger.activity().orphaned, 1);
    ledger.confirm_idle(old);
    assert_eq!(ledger.activity(), Activity::default());
}

#[tokio::test]
async fn simultaneous_stores_keep_their_tokens_until_the_single_writer_finishes() {
    let ledger = Ledger::new(Plan::Mac {
        bytes: 700_000,
        copies: vec![mac(2)],
    })
    .unwrap();
    let mut first = ledger.acquire(request(16_384)).await.unwrap();
    let mut second = ledger.acquire(request(16_384)).await.unwrap();
    first.dispatched();
    second.dispatched();
    first.finish(16_384);
    second.finish(16_384);
    assert_eq!(ledger.activity().storing, 2);
    let mut big = Box::pin(ledger.acquire(request(65_536)));
    assert!(poll(&mut big).is_pending());
    let now = Instant::now();
    ledger.lock().expire(now + Duration::from_millis(1500));
    assert_eq!(ledger.activity().storing, 1);
    assert!(poll(&mut big).is_pending());
    ledger.lock().expire(now + Duration::from_secs(3));
    drop(granted(&mut big));
    assert!(ledger.activity().drained());
}

#[tokio::test]
async fn root_and_child_slot_order_protects_the_roots_cache() {
    let ledger = llama(3, 100);
    let parent = request(20);
    let child = Request {
        root: parent.root,
        ..request(20)
    };
    let mut a = ledger.acquire(parent).await.unwrap();
    let mut b = ledger.acquire(child).await.unwrap();
    assert_eq!((a.slot(), b.slot()), (2, 0));
    a.dispatched();
    b.dispatched();
    a.finish(20);
    b.finish(20);
    let same = ledger.acquire(child).await.unwrap();
    assert_eq!(same.slot(), 0);
    drop(same);
    ledger.cached(0, child.session, 0);
    let next = ledger.acquire(request(1)).await.unwrap();
    assert_ne!(next.slot(), 2);
}

#[tokio::test]
async fn a_timed_out_sibling_stops_backfill_even_for_a_root_with_no_active_requests() {
    let ledger = llama(2, 100);
    let root = request(20);
    let a = ledger.acquire(root).await.unwrap();
    let mut old = Box::pin(ledger.acquire(Request {
        root: root.root,
        ..request(100)
    }));
    assert!(poll(&mut old).is_pending());
    ledger
        .lock()
        .waiting
        .values_mut()
        .next()
        .unwrap()
        .order
        .since -= MAX_BACKFILL;
    let mut later = Box::pin(ledger.acquire(request(10)));
    assert!(poll(&mut later).is_pending());
    drop(a);
    let first = granted(&mut old);
    assert!(poll(&mut later).is_pending());
    drop(first);
    drop(granted(&mut later));
}

#[tokio::test]
async fn only_live_backend_work_sets_overlap_and_a_finished_neighbor_still_counts() {
    let ledger = llama(2, 100);
    let mut a = ledger.acquire(request(50)).await.unwrap();
    let b = ledger.acquire(request(50)).await.unwrap();
    a.dispatched();
    assert!(!a.overlapped());
    drop(b);
    assert!(!a.overlapped());
    let mut c = ledger.acquire(request(50)).await.unwrap();
    assert!(!a.overlapped());
    c.dispatched();
    assert!(c.overlapped());
    c.finish(0);
    assert!(a.overlapped());
    a.finish(0);
    assert!(ledger.activity().drained());
}

#[tokio::test]
async fn a_pressure_retry_keeps_its_ticket_runs_alone_and_can_be_cancelled() {
    for cancel in [false, true] {
        let ledger = llama(2, 100);
        let mut a = ledger.acquire(request(50)).await.unwrap();
        let mut b = ledger.acquire(request(50)).await.unwrap();
        a.dispatched();
        b.dispatched();
        let mut late = Box::pin(ledger.acquire(request(50)));
        assert!(poll(&mut late).is_pending());
        let mut retry = Box::pin(a.retry(true));
        assert!(poll(&mut retry).is_pending());
        assert!(poll(&mut late).is_pending());
        if cancel {
            drop(retry);
            drop(granted(&mut late));
            b.finish(0);
        } else {
            b.finish(0);
            let mut exclusive = granted(&mut retry);
            exclusive.dispatched();
            assert!(!exclusive.overlapped());
            assert!(poll(&mut late).is_pending());
            exclusive.finish(0);
            drop(granted(&mut late));
        }
        assert_eq!(ledger.activity(), Activity::default());
    }
}

#[tokio::test]
async fn a_parent_waiting_for_a_full_child_never_needs_a_second_slot() {
    let ledger = llama(1, 1_048_576);
    let parent = request(65_536);
    let mut first = ledger.acquire(parent).await.unwrap();
    first.dispatched();
    let child = Request {
        root: parent.root,
        exclusive: true,
        ..request(1_048_576)
    };
    let mut waiting = Box::pin(ledger.acquire(child));
    assert!(poll(&mut waiting).is_pending());
    first.finish(65_536);
    let mut active = granted(&mut waiting);
    active.dispatched();
    let mut continuation = Box::pin(ledger.acquire(parent));
    assert!(poll(&mut continuation).is_pending());
    active.finish(1_048_576);
    drop(granted(&mut continuation));
    assert!(ledger.activity().drained());
}

/// Check the accounting from the live rows independently of admission.
fn check_budget(state: &State) {
    let mut slots = std::collections::BTreeSet::new();
    let mut sum = 0u128;
    for (&ticket, row) in &state.rows {
        let request = row.order.request;
        assert_eq!(ticket, row.order.ticket);
        assert!(!state.waiting.contains_key(&ticket));
        assert!(row.slot < state.copies[request.copy].slots.len());
        assert!(slots.insert((request.copy, row.slot)));
        assert!(!request.exclusive || state.rows.len() == 1);
        sum += u128::from(request.tokens);
    }
    match &state.plan {
        Plan::Llama {
            devices,
            layout,
            sequences,
            ..
        } => {
            let pool = *devices.iter().min().unwrap();
            match layout {
                Layout::Fixed => assert!(
                    state
                        .rows
                        .values()
                        .all(|row| row.order.request.tokens <= pool / *sequences as u64)
                ),
                Layout::Unified { margin } => {
                    assert!(sum + u128::from(*margin) <= u128::from(pool))
                }
            }
        }
        Plan::Mac { copies, bytes } => {
            let mut used = 0u128;
            for (index, model) in copies.iter().enumerate() {
                let mut longest = 0;
                let mut count = 0;
                let mut growth = false;
                let mut loaded = state.copies[index].resident;
                for row in state
                    .rows
                    .values()
                    .filter(|row| row.order.request.copy == index)
                {
                    loaded = true;
                    let tokens = row.order.request.tokens;
                    if matches!(row.phase, Phase::Storing(_)) {
                        used += u128::from(tokens * model.bytes_per_token);
                    } else {
                        count += 1;
                        longest = longest.max(tokens);
                        growth |= row.growth;
                    }
                }
                if loaded {
                    used += u128::from(model.weights);
                }
                let padded = if growth {
                    longest.max(8192).next_power_of_two() * 3 / 2
                } else {
                    longest
                };
                let cost = model.bytes_per_row
                    + (model.bytes_per_token - model.attention_bytes_per_token) * longest
                    + model.attention_bytes_per_token * padded;
                used += u128::from(cost) * count;
            }
            assert!(used <= u128::from(*bytes), "{used} exceeds {bytes}");
        }
    }
}

#[tokio::test]
async fn mixed_arrivals_counts_cancellations_and_completions_never_leak_or_overbook() {
    for ledger in [
        llama(8, 147_456),
        Ledger::new(Plan::Llama {
            devices: vec![262_144],
            layout: Layout::Fixed,
            sequences: 4,
            host_cache: true,
        })
        .unwrap(),
        Ledger::new(Plan::Mac {
            bytes: 870_000,
            copies: vec![mac(4), mac(2)],
        })
        .unwrap(),
    ] {
        let copies = ledger.lock().copies.len();
        let roots = [SessionId::new(), SessionId::new(), SessionId::new()];
        let mut seed = 0xABCD_1234_u64;
        let mut sample = |limit: usize| {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            (seed as usize) % limit
        };
        type Pending<'a> = Pin<Box<dyn Future<Output = Result<Reservation, Refusal>> + 'a>>;
        let mut waiting: Vec<Pending<'_>> = Vec::new();
        let mut live: Vec<Reservation> = Vec::new();
        for _ in 0..2000 {
            let tokens = (1 + sample(64) as u64) * 1024;
            match sample(9) {
                0..=2 if waiting.len() < 12 => {
                    waiting.push(Box::pin(ledger.acquire(Request {
                        copy: sample(copies),
                        root: roots[sample(3)],
                        exclusive: sample(12) == 0,
                        ..request(tokens)
                    })));
                }
                3 if !waiting.is_empty() => drop(waiting.swap_remove(sample(waiting.len()))),
                4 if !live.is_empty() => {
                    let call = live.swap_remove(sample(live.len()));
                    waiting.push(Box::pin(call.settle(tokens)));
                }
                5..=7 if !live.is_empty() => {
                    let mut call = live.swap_remove(sample(live.len()));
                    if sample(4) != 0 {
                        call.dispatched();
                        if sample(3) != 0 {
                            call.finish(512);
                        }
                    }
                }
                _ => {
                    for drain in ledger.drains() {
                        ledger.confirm_idle(drain);
                    }
                    ledger
                        .lock()
                        .expire(Instant::now() + Duration::from_secs(60));
                }
            }
            for i in (0..waiting.len()).rev() {
                if let Poll::Ready(result) = waiting[i]
                    .as_mut()
                    .poll(&mut Context::from_waker(Waker::noop()))
                {
                    drop(waiting.swap_remove(i));
                    live.push(result.unwrap());
                }
            }
            check_budget(&ledger.lock());
        }
        drop(waiting);
        drop(live);
        for drain in ledger.drains() {
            ledger.confirm_idle(drain);
        }
        ledger
            .lock()
            .expire(Instant::now() + Duration::from_secs(60));
        assert_eq!(ledger.activity(), Activity::default());
    }
}

#[tokio::test]
async fn a_shared_row_restarts_overlap_tracking_for_each_stream() {
    let ledger = Ledger::new(Plan::Mac {
        bytes: 10_000_000,
        copies: vec![mac(2)],
    })
    .unwrap();
    let mut a = ledger.acquire(request(65_536)).await.unwrap();
    let mut b = ledger.acquire(request(65_536)).await.unwrap();
    a.dispatched();
    assert!(
        !a.stream_ended(None),
        "a reserved sibling is not generating"
    );
    b.dispatched();
    a.dispatched();
    assert!(a.stream_ended(None));
    assert!(b.stream_ended(None), "the earlier completion is remembered");
    b.dispatched();
    assert!(
        b.stream_ended(None),
        "the earlier summary still owes a store"
    );
    assert_eq!(ledger.activity().in_flight, 2);
    a.writing();
    b.dispatched();
    assert!(b.stream_ended(None), "storing rows still occupy memory");
    assert_eq!(ledger.activity().storing, 1);
    drop(a);
    b.dispatched();
    assert!(!b.stream_ended(None), "a row cannot overlap its own store");
    drop(b);
    assert!(ledger.activity().drained());
}

#[tokio::test]
async fn pooled_counts_observe_siblings_without_causing_overlap_or_drain() {
    let ledger = Ledger::new(Plan::Mac {
        bytes: 10_000_000,
        copies: vec![mac(2)],
    })
    .unwrap();
    let mut a = ledger.acquire(request(65_536)).await.unwrap();
    let mut b = ledger.acquire(request(65_536)).await.unwrap();
    a.begin_count();
    b.begin_count();
    assert!(!b.end_count(true), "counts do not pressure one another");
    assert_eq!(ledger.lock().row_cap, None);
    b.dispatched();
    assert!(!b.stream_ended(None), "a count cannot pressure a stream");
    b.writing();
    drop(b);
    assert!(a.end_count(true), "the sibling finished during the count");
    assert_eq!(ledger.lock().row_cap, Some(1));
    a.begin_count();
    assert!(!a.end_count(true), "a fresh count forgets earlier overlap");
    a.begin_count();
    drop(a);
    assert_eq!(ledger.activity(), Activity::default());
}

#[tokio::test]
async fn pooled_counts_and_generations_see_a_pending_sibling_store() {
    let ledger = Ledger::new(Plan::Mac {
        bytes: 10_000_000,
        copies: vec![mac(2)],
    })
    .unwrap();
    let mut a = ledger.acquire(request(65_536)).await.unwrap();
    let mut b = ledger.acquire(request(65_536)).await.unwrap();
    a.dispatched();
    assert!(!a.stream_ended(None));
    a.begin_count();
    b.begin_count();
    assert!(
        !a.end_count(true),
        "the earlier store belongs to the caller"
    );
    assert!(b.end_count(false), "a sibling still owes its writer hold");
    b.dispatched();
    assert!(b.stream_ended(Some(ErrorKind::MemoryAdmission)));
    assert_eq!(ledger.lock().row_cap, Some(1));
    a.begin_count();
    a.writing();
    assert_eq!(
        ledger.activity().storing,
        1,
        "cancelling a count preserves the earlier store"
    );
    drop((a, b));
    assert!(ledger.activity().drained());
}

#[tokio::test]
async fn a_cancelled_stream_keeps_its_row_through_a_long_serial_store() {
    let ledger = Ledger::new(Plan::Mac {
        bytes: 10_000_000,
        copies: vec![mac(2)],
    })
    .unwrap();
    let mut a = ledger.acquire(request(65_536)).await.unwrap();
    a.dispatched();
    let drain = a.abandon();
    assert_eq!(ledger.activity().draining, 1);
    let mut next = Box::pin(ledger.acquire(Request {
        exclusive: true,
        ..request(65_536)
    }));
    assert!(poll(&mut next).is_pending());
    ledger.drain_writing(drain);
    ledger.lock().expire(Instant::now() + ORPHAN_AFTER);
    assert_eq!(ledger.activity().storing, 1);
    assert!(!ledger.activity().drained());
    assert!(poll(&mut next).is_pending());
    ledger.confirm_idle(drain);
    drop(granted(&mut next));
    assert!(ledger.activity().drained());
}

#[tokio::test]
async fn an_idle_orphan_finishes_its_write_before_exclusive_work() {
    let ledger = Ledger::new(Plan::Mac {
        bytes: 10_000_000,
        copies: vec![mac(2)],
    })
    .unwrap();
    let mut active = ledger.acquire(request(65_536)).await.unwrap();
    active.dispatched();
    let drain = active.abandon();
    ledger.lock().expire(Instant::now() + ORPHAN_AFTER);
    assert_eq!(ledger.activity().orphaned, 1);
    ledger.drain_writing(drain);
    assert_eq!(ledger.activity().orphaned, 0);
    assert_eq!(ledger.activity().storing, 1);
    let mut waiter = Box::pin(ledger.acquire(Request {
        exclusive: true,
        ..request(65_536)
    }));
    assert!(poll(&mut waiter).is_pending());
    ledger.confirm_idle(drain);
    drop(granted(&mut waiter));
    assert!(ledger.activity().drained());
}

#[tokio::test]
async fn reported_positions_exclude_live_rows_and_earlier_cancelled_work() {
    use std::sync::atomic::{AtomicU32, Ordering};
    let ledger = llama(2, 100);
    let active = ledger.acquire(request(100)).await.unwrap();
    let mut waiting = Box::pin(ledger.acquire(request(100)));
    assert!(poll(&mut waiting).is_pending());
    let position = AtomicU32::new(99);
    let report = |ahead, _| position.store(ahead, Ordering::Relaxed);
    let mut next = Box::pin(ledger.acquire_reporting(request(100), Some(&report)));
    assert!(poll(&mut next).is_pending());
    assert_eq!(position.load(Ordering::Relaxed), 1);
    drop((waiting, next));
    let mut replacement = Box::pin(ledger.acquire_reporting(request(100), Some(&report)));
    assert!(poll(&mut replacement).is_pending());
    assert_eq!(position.load(Ordering::Relaxed), 0);
    drop(active);
    drop(granted(&mut replacement));
    assert_eq!(ledger.activity(), Activity::default());
}

#[tokio::test]
async fn repeated_pressure_limits_only_new_grants_and_abandoned_streams_cannot_lower_the_cap() {
    let ledger = Ledger::new(Plan::Mac {
        bytes: 10_000_000,
        copies: vec![mac(4)],
    })
    .unwrap();
    let mut a = ledger.acquire(request(65_536)).await.unwrap();
    let mut b = ledger.acquire(request(65_536)).await.unwrap();
    let mut c = ledger.acquire(request(65_536)).await.unwrap();
    a.dispatched();
    b.dispatched();
    c.dispatched();
    let drain = c.abandon();
    assert!(a.stream_ended(Some(ErrorKind::MemoryAdmission)));
    assert_eq!(ledger.lock().row_cap, None);
    ledger.confirm_idle(drain);
    a.dispatched();
    assert!(a.stream_ended(Some(ErrorKind::MemoryAdmission)));
    assert_eq!(ledger.lock().row_cap, Some(3));
    assert!(b.stream_ended(Some(ErrorKind::MemoryAdmission)));
    assert_eq!(ledger.lock().row_cap, Some(1));
    let mut snapshot = SlotSnapshot::default();
    ledger.snapshot(&mut snapshot);
    let pool = snapshot.pool.unwrap();
    assert_eq!((pool.slots, pool.limit, pool.occupied), (4, 1, 2));
    let mut next = Box::pin(ledger.acquire(request(65_536)));
    drop(a);
    assert!(poll(&mut next).is_pending());
    drop(b);
    drop(granted(&mut next));
    assert!(ledger.activity().drained());
}

#[tokio::test]
async fn a_retry_can_return_before_a_younger_root_without_reusing_its_store_identity() {
    let ledger = Ledger::new(Plan::Mac {
        bytes: 10_000_000,
        copies: vec![mac(2)],
    })
    .unwrap();
    let initial = request(65_536);
    let mut first = ledger.acquire(initial).await.unwrap();
    let second = ledger.acquire(request(65_536)).await.unwrap();
    let mut younger = Box::pin(ledger.acquire(request(65_536)));
    assert!(poll(&mut younger).is_pending());
    let position = first.position();
    first.dispatched();
    first.stream_ended(Some(ErrorKind::MemoryAdmission));
    first.writing();
    let mut retry = Box::pin(ledger.acquire_at(
        Request {
            exclusive: true,
            ..initial
        },
        Some(position.clone()),
        None,
    ));
    assert!(poll(&mut retry).is_pending());
    drop(first);
    assert!(poll(&mut younger).is_pending());
    drop(second);
    let current = granted(&mut retry);
    assert_eq!(current.order.rank, position.order.rank);
    assert_eq!(current.order.since, position.order.since);
    assert_ne!(current.order.ticket, position.order.ticket);
    drop(current);
    drop(granted(&mut younger));
    assert!(ledger.activity().drained());
}

#[tokio::test]
async fn a_queue_position_cannot_move_to_another_chat_or_generation() {
    let ledger = llama(2, 100);
    let initial = request(100);
    let first = ledger.acquire(initial).await.unwrap();
    let position = first.position();
    drop(first);
    let next = llama(2, 100);
    drop(next.acquire(initial).await.unwrap());
    for (target, current) in [(&ledger, request(100)), (&next, initial)] {
        let held = target
            .acquire_at(
                Request {
                    exclusive: true,
                    ..current
                },
                Some(position.clone()),
                None,
            )
            .await
            .unwrap();
        assert_ne!(held.order.rank, position.order.rank);
        assert_eq!(held.order.rank, held.order.ticket);
    }
}

#[tokio::test]
async fn a_fixed_interrupt_fences_the_waiter_before_router_notification() {
    const WINDOW: u64 = 262_144;
    for sent in [false, true] {
        let ledger = Ledger::new(Plan::Llama {
            devices: vec![2 * WINDOW; 2],
            sequences: 2,
            layout: Layout::Fixed,
            host_cache: false,
        })
        .unwrap();
        let retiring = AtomicBool::new(false);
        let mut first = ledger.acquire(request(WINDOW)).await.unwrap();
        let mut sibling = ledger.acquire(request(WINDOW)).await.unwrap();
        let mut waiter = Box::pin(ledger.acquire(request(WINDOW)));
        assert!(poll(&mut waiter).is_pending());
        sibling.dispatched();
        let pending = if sent {
            first.dispatched();
            None
        } else {
            Some(first.prepare_fixed(WINDOW - 64, 64).unwrap())
        };
        let slot = first.slot();
        assert_eq!(first.release_fixed(&retiring), sent);
        // Exercise the old race deterministically: finish the sibling
        // before the router gets a chance to run any further cleanup.
        sibling.stream_ended(None);
        drop(sibling);
        assert_eq!(retiring.load(Ordering::Acquire), sent);
        assert_eq!(ledger.admission_status().0, !sent);
        if sent {
            assert!(matches!(
                poll(&mut waiter),
                Poll::Ready(Err(Refusal::Draining))
            ));
            assert_eq!(ledger.activity().draining, 1);
        } else {
            let next = granted(&mut waiter);
            assert_eq!(next.slot(), slot);
            drop(next);
            assert!(ledger.activity().drained());
        }
        drop(pending);
    }
}

#[tokio::test]
async fn fixed_dispatch_requires_a_valid_layout_and_each_complete_request_to_fit() {
    for (sequences, layout, host_cache) in [
        (1, Layout::Fixed, false),
        (2, Layout::Unified { margin: 0 }, false),
        (2, Layout::Fixed, true),
        (2, Layout::Fixed, false),
    ] {
        let ledger = Ledger::new(Plan::Llama {
            devices: vec![2048],
            sequences,
            layout,
            host_cache,
        })
        .unwrap();
        let mut row = ledger.acquire(request(1024)).await.unwrap();
        if sequences == 2 && matches!(layout, Layout::Fixed) && !host_cache {
            for (prompt, output) in [(512, 0), (1024, 1), (u64::MAX, 64), (1, u64::MAX)] {
                assert!(matches!(
                    row.prepare_fixed(prompt, output),
                    Err(ModelError {
                        kind: ErrorKind::ContextOverflow,
                        ..
                    })
                ));
            }
            row.begin_count();
            assert!(row.prepare_fixed(960, 64).is_err());
            row.end_count(false);
            drop(row.prepare_fixed(960, 64).unwrap());
            drop(row.prepare_fixed(960, 64).unwrap());
        } else {
            assert!(row.prepare_fixed(960, 64).is_err());
        }
        drop(row);
        assert!(ledger.activity().drained());
    }
}

#[tokio::test]
async fn fixed_cache_hints_survive_an_unsent_request_but_not_a_failed_send() {
    let ledger = Ledger::new(Plan::Llama {
        devices: vec![2048],
        sequences: 2,
        layout: Layout::Fixed,
        host_cache: false,
    })
    .unwrap();
    let parent = request(1024);
    let mut one = ledger.acquire(parent).await.unwrap();
    let mut two = ledger.acquire(parent).await.unwrap();
    for held in [&mut one, &mut two] {
        held.dispatched();
        assert!(!held.stream_ended(None));
    }
    assert_eq!((one.slot(), two.slot()), (1, 0));
    drop((one, two));
    let unsent = ledger.acquire(parent).await.unwrap();
    assert_eq!(unsent.slot(), 0, "prefer the newest of two prefixes");
    drop(unsent);
    let mut failed = ledger.acquire(parent).await.unwrap();
    assert_eq!(failed.slot(), 0);
    failed.dispatched();
    assert!(!failed.stream_ended(Some(ErrorKind::Backend)));
    drop(failed);
    assert_eq!(ledger.acquire(parent).await.unwrap().slot(), 1);
    let mut replacement = ledger.acquire(request(1024)).await.unwrap();
    assert_eq!(
        replacement.slot(),
        0,
        "prefer the failed slot to a warm slot"
    );
    replacement.dispatched();
    replacement.stream_ended(None);
    drop(replacement);
    ledger.cached(1, parent.session, 0);
    assert_eq!(ledger.acquire(request(1024)).await.unwrap().slot(), 1);
    assert!(ledger.activity().drained());
}

#[tokio::test]
async fn empty_slots_recover_root_and_child_order_after_eviction() {
    let ledger = llama(2, 4096);
    let child = || Request {
        root: SessionId::new(),
        ..request(1024)
    };
    // The worker purges low slots first. Empty slots must regain their
    // ordinary order regardless of which one was most recently used.
    for (first, last) in [(child(), request(1024)), (request(1024), child())] {
        let mut a = ledger.acquire(first).await.unwrap();
        let mut b = ledger.acquire(last).await.unwrap();
        for held in [&mut a, &mut b] {
            held.dispatched();
            held.stream_ended(None);
        }
        drop((a, b));
        let idle = ledger.idle_prefixes();
        assert_eq!(idle.len(), 2);
        ledger.refresh_prefixes(&idle, &[Some(0), Some(0)]);
        assert!(ledger.idle_prefixes().is_empty());
        assert_eq!(ledger.acquire(request(1024)).await.unwrap().slot(), 1);
        assert_eq!(ledger.acquire(child()).await.unwrap().slot(), 0);
    }
}

#[tokio::test]
async fn a_late_empty_slot_sample_cannot_erase_a_newer_prefix_of_the_same_chat() {
    let ledger = Ledger::new(Plan::Llama {
        devices: vec![2048],
        sequences: 2,
        layout: Layout::Fixed,
        host_cache: false,
    })
    .unwrap();
    let child = Request {
        root: SessionId::new(),
        ..request(1024)
    };
    let mut first = ledger.acquire(child).await.unwrap();
    first.dispatched();
    first.stream_ended(None);
    drop(first);
    let old = ledger.idle_prefixes();
    assert_eq!(old.len(), 1);
    let mut next = ledger.acquire(child).await.unwrap();
    assert_eq!(next.slot(), 0);
    ledger.refresh_prefixes(&old, &[Some(0), None]);
    next.dispatched();
    next.stream_ended(None);
    drop(next);
    ledger.refresh_prefixes(&old, &[Some(0), None]);
    let fresh = ledger.idle_prefixes();
    assert_ne!(old, fresh);
    assert_eq!(fresh.len(), 1);
    ledger.refresh_prefixes(&fresh, &[Some(99), None]);
    assert_eq!(ledger.lock().copies[0].slots[0].tokens, Some(99));
    ledger.refresh_prefixes(&fresh, &[Some(0), None]);
    assert!(ledger.idle_prefixes().is_empty());
}

#[tokio::test]
async fn a_checked_pair_recovers_the_spare_slot_only_after_a_clean_request() {
    let pair = Ledger::new(Plan::Llama {
        devices: vec![524_288; 2],
        sequences: 2,
        layout: Layout::Fixed,
        host_cache: false,
    })
    .unwrap();
    let mut first = pair.acquire(request(262_144)).await.unwrap();
    let mut other = pair.acquire(request(262_144)).await.unwrap();
    first.dispatched();
    other.dispatched();
    let mut queued = Box::pin(pair.acquire(request(262_144)));
    assert!(poll(&mut queued).is_pending());
    assert!(first.stream_ended(Some(ErrorKind::MemoryAdmission)));
    assert_eq!(pair.pool_status().max_requests, Some(1));
    drop(first);
    assert!(poll(&mut queued).is_pending());
    assert!(other.stream_ended(None));
    drop(other);
    let mut solo = granted(&mut queued);
    let mut waiting = Box::pin(pair.acquire(request(262_144)));
    assert!(poll(&mut waiting).is_pending());
    let stale = Instant::now();
    pair.checked_slots(stale + Duration::from_secs(600), 0);
    // A pre-existing sibling's successful finish cannot clear pressure.
    assert!(poll(&mut waiting).is_pending());
    solo.dispatched();
    assert!(!solo.stream_ended(Some(ErrorKind::Backend)));
    pair.checked_slots(stale + Duration::from_secs(600), 0);
    assert!(poll(&mut waiting).is_pending());
    solo.dispatched();
    assert!(!solo.stream_ended(None));
    pair.checked_slots(stale, 0);
    pair.checked_slots(Instant::now() + Duration::from_secs(5), 0);
    assert!(poll(&mut waiting).is_pending());
    pair.checked_slots(Instant::now() + Duration::from_secs(16), 0);
    let mut fresh = granted(&mut waiting);
    assert_ne!(fresh.slot(), solo.slot());
    assert_eq!(pair.pool_status().max_requests, None);
    // A second miss doubles the quiet period. Even a healthy solo
    // result cannot bring a closed ledger back to life.
    solo.dispatched();
    fresh.begin_count();
    assert!(fresh.end_count(true));
    assert_eq!(pair.pool_status().max_requests, Some(1));
    drop(fresh);
    solo.stream_ended(None);
    drop(solo);
    let mut next = pair.acquire(request(262_144)).await.unwrap();
    next.dispatched();
    next.stream_ended(None);
    pair.checked_slots(Instant::now() + Duration::from_secs(16), 0);
    assert_eq!(pair.pool_status().max_requests, Some(1));
    pair.close();
    pair.checked_slots(Instant::now() + Duration::from_secs(600), 0);
    assert_eq!(pair.admission_status().1.max_requests, Some(1));
    assert!(!pair.admission_status().0);
}

#[tokio::test]
async fn a_solo_memory_refusal_restarts_pair_recovery_without_claiming_overlap() {
    for counting in [true, false] {
        let pair = Ledger::new(Plan::Llama {
            devices: vec![524_288; 2],
            sequences: 2,
            layout: Layout::Fixed,
            host_cache: false,
        })
        .unwrap();
        let mut a = pair.acquire(request(262_144)).await.unwrap();
        let mut b = pair.acquire(request(262_144)).await.unwrap();
        a.dispatched();
        b.dispatched();
        assert!(a.stream_ended(Some(ErrorKind::MemoryAdmission)));
        b.stream_ended(None);
        drop((a, b));
        let mut solo = pair.acquire(request(262_144)).await.unwrap();
        pair.lock().slot_pressure.as_mut().unwrap().after = Instant::now();
        if counting {
            solo.begin_count();
            assert!(!solo.end_count(true));
        } else {
            solo.dispatched();
            assert!(!solo.stream_ended(Some(ErrorKind::MemoryAdmission)));
        }
        drop(solo);
        let mut next = pair.acquire(request(262_144)).await.unwrap();
        next.dispatched();
        next.stream_ended(None);
        let mut waiting = Box::pin(pair.acquire(request(262_144)));
        assert!(poll(&mut waiting).is_pending());
        pair.checked_slots(Instant::now(), 0);
        assert!(poll(&mut waiting).is_pending());
        pair.checked_slots(Instant::now() + Duration::from_secs(31), 0);
        drop(granted(&mut waiting));
    }
}

#[tokio::test]
async fn display_observes_granted_slots_without_granting_the_queue() {
    let pool = llama(1, 4096);
    let first = request(2048);
    let second = request(2048);
    let row = pool.acquire(first).await.unwrap();
    let mut next = Box::pin(pool.acquire(second));
    assert!(poll(&mut next).is_pending());
    let snapshot = || {
        let mut rows = SlotSnapshot::default();
        pool.snapshot(&mut rows);
        rows.owners
    };
    let owner = |req: Request, slot| SlotOwner {
        session: req.session,
        slot,
        reserved_tokens: req.tokens,
    };
    assert_eq!(snapshot(), [owner(first, row.slot())]);
    assert!(poll(&mut next).is_pending());
    drop(row);
    let replacement = granted(&mut next);
    assert_eq!(snapshot(), [owner(second, replacement.slot())]);
    drop(replacement);
    assert!(snapshot().is_empty());
}

#[tokio::test]
async fn display_tracks_live_charges_across_settlement_and_drain() {
    let pool = llama(2, 524_288);
    let small = request(131_072);
    let large = request(262_144);
    let mut first = pool.acquire(small).await.unwrap();
    let second = pool.acquire(large).await.unwrap();
    let snapshot = || {
        let mut rows = SlotSnapshot::default();
        pool.snapshot(&mut rows);
        (rows.pool.unwrap(), rows.owners)
    };
    let small_row = SlotOwner {
        session: small.session,
        slot: first.slot(),
        reserved_tokens: small.tokens,
    };
    let mut large_row = SlotOwner {
        session: large.session,
        slot: second.slot(),
        reserved_tokens: large.tokens,
    };
    assert_eq!(snapshot().1, [small_row, large_row]);
    let second = second.settle(135_791).await.unwrap();
    large_row.reserved_tokens = 135_791;
    first.dispatched();
    assert_eq!(snapshot().1, [small_row, large_row]);

    // The aggregate still counts a draining slot, but the chat has lost it.
    drop(first);
    let (summary, owners) = snapshot();
    assert_eq!(owners, [large_row]);
    assert_eq!(summary.draining, 1);
    assert_eq!(summary.reserved_tokens, Some(small.tokens + 135_791));
    drop(second);
    assert!(snapshot().1.is_empty());
}

#[tokio::test]
async fn display_does_not_attribute_or_expire_an_old_writer_for_the_same_chat() {
    let ledger = Ledger::new(Plan::Mac {
        bytes: 10_000_000,
        copies: vec![mac(2)],
    })
    .unwrap();
    let current = request(65_536);
    let mut first = ledger.acquire(current).await.unwrap();
    first.dispatched();
    first.stream_ended(None);
    let mut slots = SlotSnapshot::default();
    assert_eq!(ledger.snapshot(&mut slots).in_flight, 1);
    assert_eq!(
        slots.owners,
        [SlotOwner {
            session: current.session,
            slot: first.slot(),
            reserved_tokens: current.tokens,
        }]
    );
    first.writing();
    slots.owners.clear();
    assert_eq!(ledger.snapshot(&mut slots).storing, 1);
    assert!(slots.owners.is_empty());
    let ticket = first.order.ticket;
    first.finish(65_536);
    let mut next = Box::pin(ledger.acquire(Request {
        exclusive: true,
        ..current
    }));
    assert!(poll(&mut next).is_pending());
    ledger.lock().rows.get_mut(&ticket).unwrap().phase = Phase::Storing(Instant::now());
    for _ in 0..2 {
        let seen = ledger.snapshot(&mut slots);
        assert_eq!((seen.storing, seen.in_flight, seen.queued), (1, 0, 1));
        assert!(slots.owners.is_empty());
        let pool = slots.pool.unwrap();
        assert_eq!(
            (pool.slots, pool.occupied, pool.queued, pool.storing),
            (2, 1, 1, 1)
        );
        assert_eq!(
            pool.waiting_for,
            Some(quip_types::PoolWait::ExclusiveAccess)
        );
        assert_eq!((pool.shared_tokens, pool.reserved_tokens), (None, None));
    }
    assert_eq!(ledger.activity().in_flight, 1);
    drop(granted(&mut next));
}

#[tokio::test]
async fn child_room_matches_the_snapshot_when_an_earlier_waiter_is_cancelled() {
    let ledger = llama(4, 524_288);
    let parent = ledger.acquire(request(262_144)).await.unwrap();
    let child = request(131_072);
    let check = |expected: Option<(u16, u16)>| {
        let mut rows = SlotSnapshot {
            child: Some(child),
            ..Default::default()
        };
        ledger.snapshot(&mut rows);
        assert_eq!(parent.child_room(child.tokens), expected);
        assert_eq!(rows.parallel_now, expected.map(|(now, _)| now));
    };
    check(Some((2, 4)));
    // An exclusive request bars new arrivals. A larger request might
    // allow backfill, but the estimate cannot assume it will.
    for waiter in [
        Request {
            exclusive: true,
            ..request(1)
        },
        request(393_216),
    ] {
        let mut waiting = Box::pin(ledger.acquire(waiter));
        assert!(poll(&mut waiting).is_pending());
        check(None);
        assert!(poll(&mut waiting).is_pending());
        drop(waiting);
        check(Some((2, 4)));
    }
}

#[tokio::test]
async fn child_room_releases_only_its_ticket_and_preserves_a_siblings_charge_through_drain() {
    let ledger = Ledger::new(Plan::shared_llama(2, 4, 528_384).unwrap()).unwrap();
    let original = request(262_144);
    let parent = ledger.acquire(original).await.unwrap();
    // Another request for the same chat, with the same original window.
    let other = ledger.acquire(original).await.unwrap();
    assert_eq!(parent.child_room(131_072), Some((0, 2)));
    let mut other = other.settle(131_072).await.unwrap();
    assert_eq!(parent.child_room(131_072), Some((1, 3)));
    assert_eq!(parent.child_room(1), Some((2, 3)));
    // The 2,048-token margin and the second device give no extra room.
    assert_eq!(parent.child_room(133_121), Some((0, 2)));
    assert_eq!(parent.child_room(526_337), None);
    assert_eq!(parent.child_room(0), None);
    other.dispatched();
    let drain = other.abandon();
    assert_eq!(parent.child_room(131_072), Some((1, 3)));
    ledger.expire_orphans();
    assert_eq!(parent.child_room(131_072), None);
    let mut slots = SlotSnapshot {
        child: Some(request(131_072)),
        ..Default::default()
    };
    assert_eq!(ledger.snapshot(&mut slots).orphaned, 1);
    assert_eq!(slots.parallel_now, None);
    assert_eq!(slots.pool.unwrap().reserved_tokens, Some(393_216));
    ledger.confirm_idle(drain);
    assert_eq!(parent.child_room(131_072), Some((2, 4)));
    ledger.close();
    assert_eq!(parent.child_room(131_072), None);
}

#[tokio::test]
async fn shared_admission_keeps_the_margin_and_the_exact_window_on_retry() {
    let ledger = Ledger::new(Plan::shared_llama(2, 4, 528_384).unwrap()).unwrap();
    let usable = 528_384 - 2_048;
    assert_eq!(ledger.lock().plan.window(0), Some(usable));
    let mut original = request(131_072);
    let mut held = ledger.acquire(original).await.unwrap();
    let sibling = ledger
        .acquire(request(usable - original.tokens))
        .await
        .unwrap();
    let mut surplus = Box::pin(ledger.acquire(request(1)));
    assert!(poll(&mut surplus).is_pending());
    let mut slots = SlotSnapshot::default();
    ledger.snapshot(&mut slots);
    let pool = slots.pool.unwrap();
    assert_eq!(
        (pool.slots, pool.limit, pool.occupied, pool.queued),
        (4, 4, 2, 1)
    );
    assert_eq!(pool.shared_tokens, Some(usable));
    assert_eq!(pool.reserved_tokens, Some(usable));
    drop(held.prepare_fixed(130_048, 1024).unwrap());
    assert!(held.prepare_fixed(130_049, 1024).is_err());
    let position = held.position();
    original.exclusive = true;
    assert!(position.matches(&ledger, original));
    assert!(!position.matches(
        &ledger,
        Request {
            tokens: 262_144,
            ..original
        }
    ));
    drop(held);
    let other = granted(&mut surplus);
    let mut retry = Box::pin(ledger.acquire_at(original, Some(position), None));
    assert!(poll(&mut retry).is_pending());
    let mut later = Box::pin(ledger.acquire(request(1)));
    assert!(poll(&mut later).is_pending());
    drop((sibling, other));
    let mut alone = granted(&mut retry);
    assert_eq!(alone.child_room(131_072), None);
    assert!(poll(&mut later).is_pending());
    assert!(alone.prepare_fixed(original.tokens, 1).is_err());
    drop(alone);
    drop(granted(&mut later));
    assert!(ledger.activity().drained());
}

#[tokio::test]
async fn shared_pressure_reduces_new_grants_and_recovers_one_slot_per_clean_check() {
    let ledger = Ledger::new(Plan::shared_llama(2, 4, 528_384).unwrap()).unwrap();
    let mut a = ledger.acquire(request(262_144)).await.unwrap();
    let mut b = ledger.acquire(request(262_144)).await.unwrap();
    a.dispatched();
    b.dispatched();
    assert!(a.stream_ended(Some(ErrorKind::MemoryAdmission)));
    assert_eq!(ledger.pool_status().max_requests, Some(1));
    assert_eq!(a.child_room(1), Some((0, 0)));
    assert!(b.stream_ended(None));
    drop(b);
    assert_eq!(a.child_room(1), Some((0, 1)));
    drop(a);
    let mut now = Instant::now() + Duration::from_secs(60);
    for expected in [Some(2), Some(3), None] {
        // Neither a prior sibling's completion nor the preceding level's
        // successful request can recover another slot.
        let before = ledger.pool_status().max_requests;
        ledger.checked_slots(now, 0);
        assert_eq!(ledger.pool_status().max_requests, before);
        let mut clean = ledger.acquire(request(131_072)).await.unwrap();
        clean.dispatched();
        assert!(!clean.stream_ended(None));
        drop(clean);
        ledger.checked_slots(now, 0);
        assert_eq!(ledger.pool_status().max_requests, expected);
        now += Duration::from_secs(60);
    }
}

#[tokio::test]
async fn shared_cancellation_drains_sent_work_until_confirmed_exit() {
    let ledger = Ledger::new(Plan::shared_llama(2, 4, 528_384).unwrap()).unwrap();
    let mut sent = ledger.acquire(request(262_144)).await.unwrap();
    let sibling = ledger.acquire(request(262_144)).await.unwrap();
    sent.dispatched();
    let mut waiting = Box::pin(ledger.acquire(request(131_072)));
    assert!(poll(&mut waiting).is_pending());
    let retiring = AtomicBool::new(false);
    assert!(sent.release_fixed(&retiring));
    assert!(retiring.load(Ordering::Acquire));
    assert!(matches!(
        poll(&mut waiting),
        Poll::Ready(Err(Refusal::Draining))
    ));
    assert_eq!(ledger.activity().draining, 1);
    drop(sibling);
    assert!(!ledger.activity().drained());
    ledger.confirm_idle(ledger.drains()[0]);
    assert!(ledger.activity().drained());
}

#[tokio::test]
async fn five_ready_chats_rotate_through_one_window_without_holding_it_between_calls() {
    let window = 262_144;
    let ledger = Ledger::new(Plan::shared_llama(2, 2, 266_240).unwrap()).unwrap();
    let chats = std::array::from_fn::<_, 5, _>(|_| request(window));
    let mut queue = std::collections::VecDeque::new();
    let mut active = ledger.acquire(chats[0]).await.unwrap();
    for chat in &chats[1..] {
        let mut wait = Box::pin(ledger.acquire(*chat));
        assert!(poll(&mut wait).is_pending());
        queue.push_back(wait);
    }
    for turn in 0..10 {
        assert_eq!(active.order.request.session, chats[turn % 5].session);
        assert_eq!(ledger.activity().in_flight, 1);
        if turn < 5 {
            let mut again = Box::pin(ledger.acquire(chats[turn]));
            assert!(poll(&mut again).is_pending());
            queue.push_back(again);
        }
        drop(active);
        let Some(mut next) = queue.pop_front() else {
            assert_eq!(turn, 9);
            break;
        };
        active = granted(&mut next);
        assert!(queue.iter_mut().all(|wait| poll(wait).is_pending()));
    }
    assert!(ledger.activity().drained());
}

#[tokio::test]
async fn checked_streams_allow_a_busy_shared_pool_to_recover() {
    let ledger = Ledger::new(Plan::shared_llama(2, 4, 528_384).unwrap()).unwrap();
    let mut failed = ledger.acquire(request(131_072)).await.unwrap();
    let mut active = ledger.acquire(request(131_072)).await.unwrap();
    let mut old = ledger.acquire(request(131_072)).await.unwrap();
    failed.dispatched();
    active.dispatched();
    old.dispatched();
    assert!(failed.stream_ended(Some(ErrorKind::MemoryAdmission)));
    assert_eq!(ledger.pool_status().max_requests, Some(2));
    drop(failed);
    old.stream_ended(None);
    drop(old);
    let mut clean = ledger.acquire(request(131_072)).await.unwrap();
    clean.dispatched();
    clean.stream_ended(None);
    drop(clean);
    let now = Instant::now() + Duration::from_secs(60);
    let known = 1 << active.slot();
    ledger.checked_slots(now, known | 1 << 15);
    assert_eq!(ledger.pool_status().max_requests, Some(2));
    ledger.checked_slots(now, known);
    assert_eq!(ledger.pool_status().max_requests, Some(3));
    active.stream_ended(None);
}

#[tokio::test]
async fn queue_reports_the_first_constraint_without_predicting_backfill() {
    use quip_types::PoolWait;
    let reason = |ledger: &Ledger| {
        let mut slots = SlotSnapshot::default();
        ledger.snapshot(&mut slots);
        slots.pool.unwrap().waiting_for
    };
    let shared = llama(3, 100);
    let a = shared.acquire(request(80)).await.unwrap();
    let mut large = Box::pin(shared.acquire(request(60)));
    assert!(poll(&mut large).is_pending());
    // The later ticket sees its own wait, even though the first ranked
    // request is waiting for a different reason.
    let observation = std::sync::Mutex::new(None);
    let report = |ahead, why| *observation.lock().unwrap() = Some((ahead, why));
    let mut exclusive = Box::pin(shared.acquire_reporting(
        Request {
            exclusive: true,
            ..request(20)
        },
        Some(&report),
    ));
    assert!(poll(&mut exclusive).is_pending());
    assert_eq!(
        *observation.lock().unwrap(),
        Some((1, Some(PoolWait::ExclusiveAccess)))
    );
    for _ in 0..2 {
        assert_eq!(reason(&shared), Some(PoolWait::SharedContext));
    }
    drop(large);
    assert_eq!(reason(&shared), Some(PoolWait::ExclusiveAccess));
    drop(a);
    let solo = granted(&mut exclusive);
    let mut small = Box::pin(shared.acquire(request(1)));
    assert!(poll(&mut small).is_pending());
    assert_eq!(reason(&shared), Some(PoolWait::ExclusiveRequest));
    drop(solo);
    drop(granted(&mut small));
    assert_eq!(reason(&shared), None);

    let single = llama(1, 100);
    let _one = single.acquire(request(1)).await.unwrap();
    let mut blocked = Box::pin(single.acquire(request(1)));
    assert!(poll(&mut blocked).is_pending());
    assert_eq!(reason(&single), Some(PoolWait::FreeSlot));

    let padded = Ledger::new(Plan::Mac {
        bytes: 800_000,
        copies: vec![mac(2)],
    })
    .unwrap();
    let _short = padded.acquire(request(8_192)).await.unwrap();
    let mut long = Box::pin(padded.acquire(request(65_536)));
    assert!(poll(&mut long).is_pending());
    assert_eq!(reason(&padded), Some(PoolWait::BatchMemory));
}

#[tokio::test]
async fn snapshot_prices_default_children_against_the_live_pool_without_reserving_slots() {
    let ledger = llama(5, 726_784);
    let price = |tokens| {
        let mut rows = SlotSnapshot {
            child: Some(request(tokens)),
            ..Default::default()
        };
        ledger.snapshot(&mut rows);
        rows.parallel_now
    };
    assert_eq!(price(262_144), Some(2));
    assert_eq!(price(726_785), None);
    assert_eq!(ledger.activity(), Activity::default());
    let first = ledger.acquire(request(262_144)).await.unwrap();
    assert_eq!(price(262_144), Some(1));
    let mut second = ledger.acquire(request(262_144)).await.unwrap();
    assert_eq!(price(262_144), Some(0));
    assert_eq!(price(131_072), Some(1));
    second.dispatched();
    let drain = second.abandon();
    assert_eq!(price(262_144), Some(0));
    let mut waiting = Box::pin(ledger.acquire(request(262_144)));
    assert!(poll(&mut waiting).is_pending());
    assert_eq!(price(131_072), None);
    assert!(poll(&mut waiting).is_pending());
    drop(waiting);
    ledger.confirm_idle(drain);
    assert_eq!(price(262_144), Some(1));
    ledger.lock().row_cap = Some(1);
    let mut blocked = Box::pin(ledger.acquire(request(1)));
    assert!(poll(&mut blocked).is_pending());
    let mut rows = SlotSnapshot::default();
    ledger.snapshot(&mut rows);
    assert_eq!(
        rows.pool.unwrap().waiting_for,
        Some(quip_types::PoolWait::AdmissionLimit)
    );
    drop(blocked);
    assert_eq!(price(1), Some(0));
    drop(first);
    assert_eq!(price(1), Some(1));
    ledger.close();
    assert_eq!(price(1), None);
}
