//! Synthetic inputs exercise the evaluator and ledger only. No launch
//! receipt or real measurement is produced by these tests.

use super::*;
use std::task::{Context, Poll, Waker};

fn layout() -> (CapacityPlan, MemoryBudget) {
    let mut spec = plan(6, Memory::Resident);
    spec.copies[0].pool_tokens = Some(ROOT_WINDOW);
    (spec, mac_memory(6, Memory::Resident, 729_088))
}

fn selected(
    host: &CapacityProfile,
    spec: &CapacityPlan,
    memory: &MemoryBudget,
    data: &Measurements,
) -> bool {
    let candidates = [Candidate::new(host, spec.clone(), memory, data).unwrap()];
    select(host, &candidates, &Default::default(), None)
        .recommended
        .is_some()
}

#[test]
fn rows_need_a_matching_budget_launch_and_long_window_check() {
    let host = profile("omlx");
    let (spec, memory) = layout();
    let data = mac_measurements(&host, &spec, &memory);
    assert_eq!(data.validated_window, ROOT_WINDOW);
    assert!(selected(&host, &spec, &memory, &data));
    for fault in 0..15 {
        let mut host = host.clone();
        let mut spec = spec.clone();
        let mut memory = memory.clone();
        let MemoryBudget::Mac(mac) = &mut memory else {
            unreachable!()
        };
        let mut data = data.clone();
        match fault {
            0 => host.host.push('2'),
            1 => host.model.push('2'),
            2 => host.backend_revision.push('2'),
            3 => spec.copies[0].sequences = 5,
            4 => mac.budget += 1,
            5 => mac.copies[0].1.bytes_per_row += 1,
            6 => mac.copies[0].1.store_per_token += Duration::from_nanos(1),
            7 => data.validated_plan = Some(spec.digest(&host)),
            8 => data.validated_window = AGENT_WINDOW,
            9 => data.static_rows = true,
            10 => data.basis = Basis::Derived,
            11 => data.basis = Basis::Predicted,
            12 => {
                data.aggregate.remove(&6);
            }
            13 => {
                data.aggregate.remove(&3);
            }
            _ => {
                spec.copies[0].staged_sequences = 7;
                mac.copies[0].1.sequences = 7;
            }
        }
        assert!(!selected(&host, &spec, &memory, &data), "fault {fault}");
    }
}

#[test]
fn the_writer_hold_must_cover_short_rows_and_stay_bounded_at_the_root_limit() {
    let host = profile("omlx");
    let (spec, memory) = layout();
    let rate = Duration::from_micros(900);
    let fixed = Duration::from_secs(120) - rate * ROOT_WINDOW as u32;
    let ns = Duration::from_nanos(1);
    for (fixed, rate, accepted) in [
        (fixed, rate, true),
        (fixed + ns, rate, false),
        (Duration::ZERO, rate, false),
        (fixed, Duration::from_nanos(30_517), false),
        (fixed, Duration::MAX, false),
    ] {
        let mut memory = memory.clone();
        let MemoryBudget::Mac(mac) = &mut memory else {
            unreachable!()
        };
        mac.copies[0].1.store_fixed = fixed;
        mac.copies[0].1.store_per_token = rate;
        // Supply the matching digest even for a bad timing.
        let data = mac_measurements(&host, &spec, &memory);
        assert_eq!(selected(&host, &spec, &memory, &data), accepted);
    }
}

#[tokio::test]
async fn waiting_children_and_a_later_root_stay_queued_through_the_long_rows_store() {
    let memory = mac_memory(8, Memory::Resident, 729_088);
    let limits = evaluate(&plan(8, Memory::Resident), &memory).unwrap();
    assert_eq!(limits.child_window, AGENT_WINDOW);
    let ledger = Ledger::new(limits.admission).unwrap();
    let root = SessionId::new();
    let request = Request {
        root,
        session: root,
        copy: 0,
        tokens: ROOT_WINDOW,
        exclusive: false,
    };
    let mut long = ledger.acquire(request).await.unwrap();
    long.dispatched();

    // Four padded rows fit. A fifth would fit at the short row's
    // linear cost, but all five would grow to the root's rung.
    let mut cx = Context::from_waker(Waker::noop());
    let mut active = Vec::new();
    let mut waiting = Vec::new();
    for i in 0..5 {
        let mut next = Box::pin(ledger.acquire(Request {
            session: SessionId::new(),
            tokens: AGENT_WINDOW,
            ..request
        }));
        if i < 3 {
            let Poll::Ready(Ok(grant)) = next.as_mut().poll(&mut cx) else {
                panic!("three short children should fit beside the long root")
            };
            active.push(grant);
        } else {
            assert!(next.as_mut().poll(&mut cx).is_pending());
            waiting.push(next);
        }
    }

    let drain = long.abandon();
    assert_eq!(ledger.activity().draining, 1);
    let late = SessionId::new();
    let mut other = Box::pin(ledger.acquire(Request {
        root: late,
        session: late,
        tokens: AGENT_WINDOW,
        ..request
    }));
    assert!(other.as_mut().poll(&mut cx).is_pending());
    waiting.push(other);
    ledger.drain_writing(drain);
    assert_eq!(ledger.activity().storing, 1);
    assert_eq!(ledger.activity().queued, 3);
    ledger.confirm_idle(drain);
    for mut next in waiting {
        let Poll::Ready(Ok(grant)) = next.as_mut().poll(&mut cx) else {
            panic!("the shorter rows should fit once the writer releases the root")
        };
        active.push(grant);
    }
    assert_eq!(ledger.activity().in_flight, 6);
    drop(active);
    assert!(ledger.activity().drained());
}
