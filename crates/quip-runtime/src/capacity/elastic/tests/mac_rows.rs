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
                mac.copies[0].1.staged_sequences = 7;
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

#[test]
fn a_live_limit_cannot_misrepresent_the_measured_backend_cap() {
    let (mut spec, mut memory) = layout();
    spec.copies[0].sequences = 1;
    let MemoryBudget::Mac(mac) = &mut memory else {
        unreachable!()
    };
    mac.copies[0].1.staged_sequences = 1;
    assert!(evaluate(&spec, &memory).is_err());
}

fn throttled_ledger() -> (Ledger, Request) {
    let (mut spec, memory) = layout();
    spec.copies[0].sequences = 1;
    let limits = evaluate(&spec, &memory).unwrap();
    assert_eq!(limits.agent_sequences, 1);
    let session = SessionId::new();
    (
        Ledger::new(limits.admission).unwrap(),
        Request {
            root: session,
            session,
            copy: 0,
            tokens: ROOT_WINDOW,
            exclusive: false,
        },
    )
}

#[tokio::test]
async fn lowering_the_live_limit_to_one_still_waits_for_the_writer() {
    let (ledger, request) = throttled_ledger();
    let mut first = ledger.acquire(request).await.unwrap();
    first.dispatched();
    first.finish(ROOT_WINDOW);
    assert_eq!(ledger.activity().storing, 1);
    let mut next = std::pin::pin!(ledger.acquire(request));
    assert!(
        next.as_mut()
            .poll(&mut Context::from_waker(Waker::noop()))
            .is_pending()
    );
    assert!(!ledger.unloaded(0));
}

#[tokio::test]
async fn lowering_the_live_limit_to_one_still_drains_a_cancelled_request() {
    let (ledger, request) = throttled_ledger();
    let mut first = ledger.acquire(request).await.unwrap();
    first.dispatched();
    drop(first);
    assert_eq!(ledger.activity().draining, 1);
    let mut next = std::pin::pin!(ledger.acquire(request));
    assert!(
        next.as_mut()
            .poll(&mut Context::from_waker(Waker::noop()))
            .is_pending()
    );
    assert!(!ledger.unloaded(0));
    let drains = ledger.drains();
    assert_eq!(drains.len(), 1);
    ledger.drain_writing(drains[0]);
    assert_eq!(ledger.activity().storing, 1);
    ledger.confirm_idle(drains[0]);
    assert!(matches!(
        next.as_mut().poll(&mut Context::from_waker(Waker::noop())),
        Poll::Ready(Ok(_))
    ));
    assert!(ledger.activity().drained());
}

fn mixed_aliases() -> (CapacityPlan, MemoryBudget) {
    let (mut spec, mut memory) = layout();
    let MemoryBudget::Mac(mac) = &mut memory else {
        unreachable!()
    };
    let MemoryBudget::Mac(second) = mac_memory(1, Memory::Resident, 729_088) else {
        unreachable!()
    };
    mac.budget += second.budget;
    mac.copies.extend(second.copies);
    spec.copies.extend(plan(1, Memory::Resident).copies);
    spec.copies[1].pool_tokens = Some(ROOT_WINDOW);
    (spec, memory)
}

#[test]
fn a_shared_scheduler_requires_a_checked_writer_even_on_the_smaller_alias() {
    let host = profile("omlx");
    let (spec, mut memory) = mixed_aliases();
    assert_eq!(
        evaluate(&spec, &memory).unwrap().largest_routable,
        ROOT_WINDOW
    );
    let data = mac_measurements(&host, &spec, &memory);
    assert!(selected(&host, &spec, &memory, &data));
    let MemoryBudget::Mac(mac) = &mut memory else {
        unreachable!()
    };
    mac.copies[1].1.store_fixed = Duration::ZERO;
    let data = mac_measurements(&host, &spec, &memory);
    assert!(!selected(&host, &spec, &memory, &data));
}

#[tokio::test]
async fn a_shared_scheduler_protects_a_one_row_alias_through_storage_and_cancellation() {
    let (spec, memory) = mixed_aliases();
    let session = SessionId::new();
    for completed in [true, false] {
        let ledger = Ledger::new(evaluate(&spec, &memory).unwrap().admission).unwrap();
        let mut held = ledger
            .acquire(Request {
                root: session,
                session,
                copy: 1,
                tokens: ROOT_WINDOW,
                exclusive: false,
            })
            .await
            .unwrap();
        held.dispatched();
        if completed {
            held.finish(ROOT_WINDOW);
            assert_eq!(ledger.activity().storing, 1);
        } else {
            drop(held);
            assert_eq!(ledger.activity().draining, 1);
        }
        assert!(!ledger.unloaded(1));
    }
}

#[tokio::test]
async fn an_explicit_mac_split_prices_the_requested_number_of_child_rows() {
    let mut spec = plan(8, Memory::Resident);
    let memory = mac_memory(8, Memory::Resident, 729_088);
    let host = profile("omlx");
    let original = spec.load_digest(&host);
    for (count, window) in [(1, 524_288), (2, 262_144), (4, 131_072), (8, 65_536)] {
        spec.sub_agents = Some(count);
        let limits = evaluate(&spec, &memory).unwrap();
        assert_eq!(spec.load_digest(&host), original);
        assert_eq!(limits.largest_single, 702_269);
        assert_eq!(limits.child_window, window);
        let ledger = Ledger::new(limits.admission).unwrap();
        let root = SessionId::new();
        let mut rows = Vec::new();
        for _ in 0..count {
            let mut next = std::pin::pin!(ledger.acquire(Request {
                root,
                session: SessionId::new(),
                copy: 0,
                tokens: limits.child_window,
                exclusive: false,
            }));
            let Poll::Ready(Ok(row)) = next.as_mut().poll(&mut Context::from_waker(Waker::noop()))
            else {
                panic!("all {count} children must fit at their default");
            };
            rows.push(row);
        }
    }
}

#[test]
fn the_child_split_follows_only_the_aliases_serving_children() {
    let (mut spec, memory) = mixed_aliases();
    spec.copies[0].role = Role::Main;
    spec.copies[1].role = Role::Agents;
    spec.copies[1].pool_tokens = Some(98_304);
    spec.sub_agents = Some(1);
    let limits = evaluate(&spec, &memory).unwrap();
    assert_eq!(limits.largest_single, ROOT_WINDOW);
    assert_eq!(limits.child_window, AGENT_WINDOW);
    // A root-only limit is not an agent limit either.
    spec.copies[0].pool_tokens = Some(MINIMUM_CONTEXT);
    let limits = evaluate(&spec, &memory).unwrap();
    assert_eq!(limits.largest_single, MINIMUM_CONTEXT);
    assert_eq!(limits.child_window, AGENT_WINDOW);
}

#[test]
fn a_child_split_above_the_live_agent_limit_is_invalid() {
    let (mut spec, memory) = layout();
    spec.copies[0].sequences = 2;
    spec.sub_agents = Some(4);
    assert!(evaluate(&spec, &memory).is_err());

    let (mut spec, memory) = mixed_aliases();
    spec.copies[0].role = Role::Main;
    spec.sub_agents = Some(2);
    assert!(evaluate(&spec, &memory).is_err());
}

#[test]
fn two_children_just_over_the_growth_budget_use_the_next_smaller_rung() {
    // Linear pricing would fit two 262,144-token rows. Overlapping
    // rows also need the old attention caches until growth completes.
    let mut spec = plan(4, Memory::Resident);
    spec.sub_agents = Some(2);
    let memory = mac_memory(4, Memory::Resident, 589_824);
    let limits = evaluate(&spec, &memory).unwrap();
    assert!(limits.largest_single >= 524_288);
    assert_eq!(limits.child_window, ROOT_WINDOW);
}

#[test]
fn a_split_prices_the_most_expensive_agent_rows_in_either_alias_order() {
    let mut spec = plan(2, Memory::Resident);
    spec.copies.push(spec.copies[0].clone());
    spec.sub_agents = Some(2);
    let MemoryBudget::Mac(mut mac) = mac_memory(2, Memory::Resident, 409_600) else {
        unreachable!()
    };
    mac.budget += mac.copies[0].1.weights;
    mac.copies.push(mac.copies[0].clone());
    mac.copies[1].1.bytes_per_token *= 2;
    for _ in 0..2 {
        let limits = evaluate(&spec, &MemoryBudget::Mac(mac.clone())).unwrap();
        // Two 128K rows fit on the cheaper copy only. The measured
        // model windows alone allow 128K on both.
        let pool::Plan::Mac { copies, .. } = limits.admission else {
            unreachable!()
        };
        assert!(copies.iter().all(|copy| copy.window >= ROOT_WINDOW));
        assert_eq!(limits.child_window, AGENT_WINDOW);
        mac.copies.reverse();
    }
}

#[test]
fn single_row_mac_copies_use_the_child_role_in_either_order() {
    let mut spec = plan(1, Memory::Resident);
    spec.copies.push(spec.copies[0].clone());
    let MemoryBudget::Mac(mut memory) = mac_memory(1, Memory::Resident, 729_088) else {
        unreachable!()
    };
    memory.budget += memory.copies[0].1.weights;
    memory.copies.push(memory.copies[0].clone());
    let memory = MemoryBudget::Mac(memory);

    for (main, agents) in [(0, 1), (1, 0)] {
        spec.copies[main].role = Role::Main;
        spec.copies[agents].role = Role::Agents;
        for (parent, child) in [(ROOT_WINDOW, AGENT_WINDOW), (AGENT_WINDOW, ROOT_WINDOW)] {
            spec.copies[main].pool_tokens = Some(parent);
            spec.copies[agents].pool_tokens = Some(child);
            spec.sub_agents = Some(1);
            let limits = evaluate(&spec, &memory).unwrap();
            assert_eq!(limits.largest_single, parent);
            assert_eq!(limits.child_window, child);
            assert_eq!(limits.agent_sequences, 1);
            spec.sub_agents = Some(2);
            assert!(evaluate(&spec, &memory).is_err());
        }
    }
}

#[test]
fn a_single_mac_copy_cannot_offer_more_child_rows_than_it_stages() {
    let mut spec = plan(1, Memory::Resident);
    let memory = mac_memory(1, Memory::Resident, 729_088);
    spec.sub_agents = Some(2);
    assert!(evaluate(&spec, &memory).is_err());
}

#[test]
fn throttling_a_mac_launch_never_increases_the_measured_window() {
    let memory = mac_memory(8, Memory::Resident, 729_088);
    let mut spec = plan(8, Memory::Resident);
    let original = evaluate(&spec, &memory).unwrap();
    let pool::Plan::Mac { bytes: budget, .. } = original.admission else {
        unreachable!()
    };
    assert_eq!(original.largest_single, 702_269);
    for limit in 1..=8 {
        spec.copies[0].sequences = limit;
        let limits = evaluate(&spec, &memory).unwrap();
        assert_eq!(limits.agent_sequences, limit);
        assert_eq!(limits.largest_single, original.largest_single);
        assert!(limits.window_each >= original.window_each);
        let pool::Plan::Mac { bytes, copies } = limits.admission else {
            unreachable!()
        };
        assert_eq!(bytes, budget);
        assert_eq!(copies[0].sequences, usize::from(limit));
        assert_eq!(copies[0].staged_sequences, 8);
    }
}

// Make the window and single-stream ratios one. The remaining factor
// uses twice the baseline decode at two streams and four times at four.
fn reference_score(spec: &CapacityPlan, memory: &MemoryBudget) -> Candidate {
    let host = profile("omlx");
    let mut data = mac_measurements(&host, spec, memory);
    data.baseline_window = evaluate(spec, memory).unwrap().largest_single;
    for (count, rate) in &mut data.aggregate {
        *rate = data.baseline_decode * f64::from(*count);
    }
    Candidate::new(&host, spec.clone(), memory, &data).unwrap()
}

fn admits_together(limits: &Evaluation, windows: &[u64]) -> bool {
    let ledger = Ledger::new(limits.admission.clone()).unwrap();
    let root = SessionId::new();
    let mut held = Vec::new();
    for &tokens in windows {
        let mut next = std::pin::pin!(ledger.acquire(Request {
            root,
            session: SessionId::new(),
            copy: 0,
            tokens,
            exclusive: false,
        }));
        let Poll::Ready(Ok(row)) = next.as_mut().poll(&mut Context::from_waker(Waker::noop()))
        else {
            return false;
        };
        held.push(row);
    }
    true
}

#[tokio::test]
async fn mac_score_prices_the_reference_batches_at_their_actual_occupancy() {
    let spec = plan(8, Memory::Resident);
    for (pool, each) in [(729_088, 65_536), (360_448, 32_768)] {
        let candidate = reference_score(&spec, &mac_memory(8, Memory::Resident, pool));
        let limits = candidate.evaluation();
        assert_eq!(limits.window_each, each);
        // A root and one child, then four children without a root.
        assert!(admits_together(limits, &[66_048, 33_280]));
        assert!(admits_together(limits, &[33_280; 4]));
        assert!(!admits_together(limits, &[66_048; 8]));
        assert!((candidate.score() - 1.9).abs() < 1e-12);
    }
}

#[tokio::test]
async fn mac_score_respects_padding_growth_row_cost_and_the_window_pin() {
    for (pool, extra, cap, pair, four, expected) in [
        (253_952, 0, None, false, false, 1.0),
        (258_048, 4 * MIB, None, true, false, 1.5),
        (258_048, 0, None, true, true, 1.9),
        (729_088, 0, Some(65_536), false, true, 1.6),
        (729_088, 0, Some(32_768), false, false, 1.0),
    ] {
        let mut spec = plan(4, Memory::Resident);
        spec.copies[0].pool_tokens = cap;
        let MemoryBudget::Mac(mut mac) = mac_memory(4, Memory::Resident, pool) else {
            unreachable!()
        };
        mac.copies[0].1.bytes_per_row += extra;
        let candidate = reference_score(&spec, &MemoryBudget::Mac(mac));
        let limits = candidate.evaluation();
        assert_eq!(admits_together(limits, &[66_048, 33_280]), pair);
        assert_eq!(admits_together(limits, &[33_280; 4]), four);
        assert!(
            (candidate.score() - expected).abs() < 1e-12,
            "{pool} {extra} {cap:?}"
        );
    }
}

#[test]
fn mac_score_uses_the_live_stream_limit_and_keeps_multi_alias_bounds() {
    // Three children fit, four would not. The rate is for three streams.
    let mut spec = plan(8, Memory::Resident);
    spec.copies[0].sequences = 3;
    let memory = mac_memory(8, Memory::Resident, 253_952);
    assert!((reference_score(&spec, &memory).score() - 1.4).abs() < 1e-12);

    let (mut spec, memory) = mixed_aliases();
    spec.copies[0].role = Role::Agents;
    spec.copies[1].role = Role::Main;
    spec.copies[1].pool_tokens = Some(65_536);
    assert!((reference_score(&spec, &memory).score() - 1.6).abs() < 1e-12);
}

#[tokio::test]
async fn mac_score_reserves_the_same_token_slack_as_a_settled_request() {
    let spec = plan(4, Memory::Resident);
    let MemoryBudget::Mac(mut mac) = mac_memory(4, Memory::Resident, 258_048) else {
        unreachable!()
    };
    mac.copies[0].1.bytes_per_row += 2 * MIB;
    let candidate = reference_score(&spec, &MemoryBudget::Mac(mac));
    let limits = candidate.evaluation();
    // Four children would fit if we priced only input and output.
    assert!(admits_together(limits, &[33_280; 4]));
    assert!(!admits_together(limits, &[33_344; 4]));
    assert!(admits_together(limits, &[66_112, 33_344]));
    assert!((candidate.score() - 1.5).abs() < 1e-12);
}

#[test]
fn mac_prefers_faster_pairs_when_the_eight_row_windows_are_equal() {
    let host = profile("omlx");
    let memory = mac_memory(8, Memory::Resident, 729_088);
    let candidate = |limit, pair_rate| {
        let mut spec = plan(8, Memory::Resident);
        spec.copies[0].pool_tokens = Some(limit);
        let mut data = mac_measurements(&host, &spec, &memory);
        data.aggregate.insert(2, pair_rate);
        Candidate::new(&host, spec, &memory, &data).unwrap()
    };
    let mut choices = [candidate(524_288, 200.), candidate(557_056, 140.)];
    for _ in 0..2 {
        for choice in &choices {
            assert_eq!(choice.evaluation().window_each, 65_536);
        }
        let best = select(&host, &choices, &Default::default(), None)
            .recommended
            .unwrap();
        assert_eq!(best.evaluation().largest_single, 524_288);
        choices.reverse();
    }
}
