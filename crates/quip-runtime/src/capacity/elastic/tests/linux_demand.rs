use super::*;
use crate::capacity::host::{
    DetectedGpus, GpuChoice, LLAMA_GPU,
    gpu::tests::{FIRST, SECOND, THIRD, device, indexed},
};

const WINDOW: u64 = plan::INSTANCE_CONTEXT_FLOOR;

fn inventory() -> DetectedGpus {
    let devices = [FIRST, SECOND, THIRD]
        .map(|id| device(id, "NVIDIA GeForce RTX 4090", "8.9", 24_564, "595.91.07"))
        .to_vec();
    let details = [indexed(FIRST, 0), indexed(SECOND, 1), indexed(THIRD, 2)].to_vec();
    DetectedGpus {
        choice: GpuChoice::All,
        selection: LLAMA_GPU.select_all(
            &devices,
            Some(&details),
            Default::default(),
            &GpuChoice::All,
        ),
        devices,
        details: Some(details),
    }
}

fn card(id: &str) -> GpuMemory {
    GpuMemory {
        device_uuid: id.into(),
        held: Some(0),
        available: 24_000 * MIB,
        intercept: 16_384 * MIB,
        per_sequence: 32 * MIB,
        kv_per_token: 8_192,
        compute_per_token: 0,
        compute_per_sequence_token: 0,
        creep: 0,
        kv_cache: KvCache::F16,
    }
}

fn layout(workers: &[(&[&str], u8)]) -> (CapacityPlan, MemoryBudget) {
    let mut spec = plan(1, Memory::SsdPle);
    spec.copies.clear();
    let mut groups = Vec::new();
    for &(devices, slots) in workers {
        let mut copy = plan(slots, Memory::SsdPle).copies.remove(0);
        copy.layout = Layout::Fixed;
        copy.pool_tokens = Some(WINDOW * u64::from(slots));
        spec.copies.push(copy);
        groups.push(devices.iter().map(|id| card(id)).collect::<Vec<_>>());
    }
    let memory = if groups.len() > 1 {
        MemoryBudget::Copies(groups)
    } else if groups[0].len() == 1 {
        MemoryBudget::Gpu(groups.remove(0).remove(0))
    } else {
        MemoryBudget::Split(groups.remove(0))
    };
    (spec, memory)
}

fn stats(spec: &CapacityPlan, memory: &MemoryBudget) -> Measurements {
    let host = profile("llama.cpp");
    let mut data = measurements(&host, spec);
    data.validated_plan = Some(spec.validation_digest(&host, memory));
    data.validated_window = WINDOW;
    data.full_context = None;
    data
}

fn candidate(workers: &[(&[&str], u8)]) -> Candidate {
    let (spec, memory) = layout(workers);
    let data = stats(&spec, &memory);
    Candidate::from_inventory(&profile("llama.cpp"), spec, &memory, &data, &inventory()).unwrap()
}

fn demand(candidates: &[Candidate], roots: usize) -> DemandSelection<'_> {
    select_for_demand(
        &profile("llama.cpp"),
        candidates,
        &CapacityPins::default(),
        None,
        RootDemand::new(roots).at_least(WINDOW),
        &GpuChoice::All,
    )
}

#[test]
fn root_windows_follow_demand_and_leave_spare_cards_free() {
    let primary = candidate(&[(&[FIRST], 1)]);
    let secondary = candidate(&[(&[SECOND], 1)]);
    let pair = candidate(&[(&[FIRST], 1), (&[SECOND], 1)]);
    let three = candidate(&[(&[FIRST], 1), (&[SECOND], 1), (&[THIRD], 1)]);
    let candidates = [three, pair, primary, secondary];
    assert!(demand(&candidates, 0).candidate.is_none());
    for (roots, chosen, queued) in [(1, 3, 0), (2, 1, 0), (3, 0, 0), (4, 0, 1)] {
        let result = demand(&candidates, roots);
        assert_eq!(result.runnable, roots - queued);
        assert_eq!(result.queued, queued);
        assert!(std::ptr::eq(result.candidate.unwrap(), &candidates[chosen]));
    }
    // Lose one worker, then a second. No smaller window and no
    // inference that the remaining singletons can run together.
    assert_eq!(demand(&candidates[1..], 3).queued, 1);
    let one = demand(&candidates[2..], 3);
    assert_eq!(one.queued, 2);
    assert_eq!(one.candidate.unwrap().gpu_groups()[0][0], SECOND);
    assert_eq!(demand(&candidates, 3).queued, 0);
    let same_capacity = [
        candidate(&[(&[FIRST, SECOND], 2)]),
        candidate(&[(&[FIRST], 1), (&[SECOND], 1)]),
        candidate(&[(&[FIRST], 2)]),
    ];
    assert!(std::ptr::eq(
        demand(&same_capacity, 2).candidate.unwrap(),
        &same_capacity[2]
    ));
}

#[test]
fn validation_covers_the_entire_grouping_order_and_current_inventory() {
    let host = profile("llama.cpp");
    let (spec, memory) = layout(&[(&[FIRST, SECOND], 1), (&[THIRD], 1)]);
    let other = layout(&[(&[FIRST], 1), (&[SECOND, THIRD], 1)]).1;
    let reversed = layout(&[(&[SECOND, FIRST], 1), (&[THIRD], 1)]).1;
    let data = stats(&spec, &memory);
    let make = |budget: &MemoryBudget, rates: &Measurements, cards: &DetectedGpus| {
        Candidate::from_inventory(&host, spec.clone(), budget, rates, cards)
    };
    let cards = inventory();
    let valid = [make(&memory, &data, &cards).unwrap()];
    assert_eq!(demand(&valid, 2).runnable, 2);
    for budget in [other, reversed] {
        assert_eq!(
            demand(&[make(&budget, &data, &cards).unwrap()], 2).queued,
            2
        );
    }
    for fault in 0..8 {
        let mut missing = data.clone();
        match fault {
            0 => missing.basis = Basis::Predicted,
            1 => missing.basis = Basis::Derived,
            2 => missing.basis = Basis::External,
            3 => missing.validated_plan = None,
            4 => missing.validated_window -= 1,
            5 => {
                missing.aggregate.remove(&2);
            }
            6 => {
                missing.aggregate.insert(2, 1.);
            }
            _ => missing.static_rows = true,
        }
        let bad = make(&memory, &missing, &cards).unwrap();
        assert_eq!(demand(&[bad], 2).queued, 2, "{fault}");
    }
    let raw = Candidate::new(&host, spec.clone(), &memory, &data).unwrap();
    assert_eq!(demand(&[raw], 2).queued, 2);
    let mut changed = cards.clone();
    changed.selection.used[1].unqualified = true;
    assert!(make(&memory, &data, &changed).is_err());
    changed.selection.used.remove(1);
    assert!(make(&memory, &data, &changed).is_err());
    let mut excluded = cards;
    excluded.choice = GpuChoice::listed([FIRST, THIRD]);
    assert!(make(&memory, &data, &excluded).is_err());
    let pins = CapacityPlanSettings {
        copies: vec![CopySettings::default()],
        ..Default::default()
    }
    .into();
    assert_eq!(
        select_for_demand(
            &host,
            &valid,
            &pins,
            None,
            RootDemand::new(2),
            &GpuChoice::All
        )
        .queued,
        2
    );
    assert_eq!(
        select_for_demand(
            &host,
            &valid,
            &CapacityPins::default(),
            Some(WINDOW - 1),
            RootDemand::new(2),
            &GpuChoice::All
        )
        .queued,
        2
    );
}

#[test]
fn a_full_batch_measurement_does_not_cover_missing_intermediate_rates() {
    let host = profile("llama.cpp");
    let (spec, memory) = layout(&[(&[FIRST], 2), (&[SECOND], 2)]);
    let mut data = stats(&spec, &memory);
    let make = |data: &Measurements| {
        Candidate::from_inventory(&host, spec.clone(), &memory, data, &inventory()).unwrap()
    };
    assert_eq!(demand(&[make(&data)], 3).runnable, 3);
    data.aggregate.remove(&3);
    assert_eq!(demand(&[make(&data)], 3).runnable, 0);
}

#[test]
fn a_split_and_an_independent_copy_use_separate_physical_budgets() {
    let (spec, MemoryBudget::Copies(groups)) = layout(&[(&[FIRST, SECOND], 2), (&[THIRD], 1)])
    else {
        unreachable!()
    };
    let check = |groups| evaluate(&spec, &MemoryBudget::Copies(groups));
    let all = check(groups.clone()).unwrap();
    assert_eq!(all.pool_tokens, 3 * WINDOW);
    assert_eq!(all.largest_single, WINDOW);
    assert_eq!(all.root_slots(&spec, WINDOW), 3);
    let shape = LinuxLayout::new(2, Layout::Fixed, KvCache::F16).unwrap();
    let gpu = &groups[0][1];
    let charged = gpu.intercept + 2 * gpu.per_sequence + 2 * WINDOW * gpu.kv_per_token;
    let held = 256 * MIB;
    let at_limit = |limit| {
        let mut limited = groups.clone();
        limited[0][1] = gpu.clone().with_limit(shape, limit, held);
        check(limited)
    };
    // The physical reserve is extra free space, outside the usage cap.
    assert_eq!(
        at_limit(held + charged).unwrap().root_slots(&spec, WINDOW),
        3
    );
    let limited = at_limit(held + charged - 1).unwrap();
    assert_eq!(limited.root_slots(&spec, WINDOW), 1);
    assert_eq!(limited.largest_single, WINDOW);
    assert!(at_limit(0).is_err());
    let mut busy = groups.clone();
    busy[0][1].available = charged + shape.reserve() - 1;
    assert_eq!(check(busy).unwrap().root_slots(&spec, WINDOW), 1);
    for invalid in [
        vec![
            vec![card(FIRST), card(SECOND)],
            vec![card(&SECOND.to_uppercase())],
        ],
        vec![vec![card(FIRST)], vec![]],
        vec![vec![card(FIRST)]],
    ] {
        assert!(check(invalid).is_err());
    }
}

#[test]
fn a_shared_margin_and_agent_only_slots_cannot_be_spent_on_roots() {
    let (mut spec, memory) = layout(&[(&[FIRST], 2), (&[SECOND], 1)]);
    spec.copies[0].layout = Layout::Shared;
    spec.copies[1].role = Role::Agents;
    let shared = evaluate(&spec, &memory).unwrap();
    assert_eq!(shared.root_slots(&spec, WINDOW), 1);
    spec.copies[0].pool_tokens = Some(2 * WINDOW + GRANULARITY);
    assert_eq!(
        evaluate(&spec, &memory).unwrap().root_slots(&spec, WINDOW),
        2
    );
}

#[tokio::test]
async fn a_held_split_takes_one_ledger_and_never_blocks_an_independent_copy() {
    use std::task::{Context, Waker};

    let candidate = candidate(&[(&[FIRST, SECOND], 1), (&[THIRD], 1)]);
    let domains = candidate
        .evaluation()
        .domains()
        .cloned()
        .map(|plan| Ledger::new(plan).unwrap())
        .collect::<Vec<_>>();
    assert_eq!(domains.len(), 2);
    let request = || {
        let session = SessionId::new();
        Request {
            root: session,
            session,
            copy: 0,
            tokens: WINDOW,
            exclusive: false,
        }
    };
    let first = domains[0].acquire(request()).await.unwrap();
    let mut queued = Box::pin(domains[0].acquire(request()));
    assert!(
        queued
            .as_mut()
            .poll(&mut Context::from_waker(Waker::noop()))
            .is_pending()
    );
    let separate = domains[1].acquire(request()).await.unwrap();
    assert_eq!(domains[0].activity().queued, 1);
    assert_eq!(domains[1].activity().in_flight, 1);
    drop(first);
    drop(queued.await.unwrap());
    drop(separate);
    assert!(domains.iter().all(|ledger| ledger.activity().drained()));
}

#[test]
fn current_caps_and_ownership_are_required_for_every_worker() {
    let host = profile("llama.cpp");
    for groups in [
        vec![(&[FIRST, SECOND][..], 2)],
        vec![(&[FIRST][..], 1), (&[SECOND][..], 1)],
    ] {
        let (spec, memory) = layout(&groups);
        let data = stats(&spec, &memory);
        let make = |budget: &MemoryBudget, percent| {
            let mut cards = inventory();
            cards.choice =
                GpuChoice::budgets([(FIRST.to_owned(), 100), (SECOND.to_owned(), percent)].into());
            Candidate::from_inventory(&host, spec.clone(), budget, &data, &cards)
        };
        assert!(make(&memory, 50).is_err());
        assert!(make(&memory, 95).is_ok());
        let mut changed = memory.clone();
        let second = match &mut changed {
            MemoryBudget::Split(cards) => &mut cards[1],
            MemoryBudget::Copies(cards) => &mut cards[1][0],
            _ => unreachable!(),
        };
        second.held = None;
        assert!(make(&changed, 95).is_err());
        let second = match &mut changed {
            MemoryBudget::Split(cards) => &mut cards[1],
            MemoryBudget::Copies(cards) => &mut cards[1][0],
            _ => unreachable!(),
        };
        second.available = 17_000 * MIB;
        second.held = Some(7_000 * MIB);
        assert!(make(&changed, 95).is_err());
    }
}

#[test]
fn a_budget_change_invalidates_candidates_even_on_the_same_cards() {
    let host = profile("llama.cpp");
    let mut cards = inventory();
    cards.choice = GpuChoice::budgets([(FIRST.to_owned(), 90), (SECOND.to_owned(), 90)].into());
    let candidates = [FIRST, SECOND].map(|id| {
        let (spec, memory) = layout(&[(&[id], 1)]);
        let data = stats(&spec, &memory);
        Candidate::from_inventory(&host, spec, &memory, &data, &cards).unwrap()
    });
    let pick = |current| {
        select_for_demand(
            &host,
            &candidates,
            &CapacityPins::default(),
            None,
            RootDemand::new(1),
            current,
        )
    };
    assert_eq!(
        pick(&cards.choice).candidate.unwrap().gpu_groups()[0][0],
        SECOND
    );
    let tighter = GpuChoice::budgets([(FIRST.to_owned(), 90), (SECOND.to_owned(), 50)].into());
    assert_eq!(pick(&tighter).queued, 1);
}

#[test]
fn identical_largest_window_does_not_certify_a_different_second_pool() {
    let host = profile("llama.cpp");
    let (spec, memory) = layout(&[(&[FIRST], 1), (&[SECOND], 1)]);
    let mut smaller = memory.clone();
    let MemoryBudget::Copies(groups) = &mut smaller else {
        unreachable!()
    };
    let second = &mut groups[1][0];
    let shape = LinuxLayout::new(1, Layout::Fixed, KvCache::F16).unwrap();
    second.available =
        second.intercept + second.per_sequence + WINDOW / 2 * second.kv_per_token + shape.reserve();
    let check = evaluate(&spec, &smaller).unwrap();
    assert_eq!(check.largest_routable, WINDOW);
    assert_eq!(check.pool_tokens, WINDOW + WINDOW / 2);
    let swapped = |measured: &MemoryBudget, now: &MemoryBudget| {
        let data = stats(&spec, measured);
        let candidate =
            Candidate::from_inventory(&host, spec.clone(), now, &data, &inventory()).unwrap();
        demand(&[candidate], 2).runnable
    };
    assert_eq!(swapped(&memory, &memory), 2);
    assert_eq!(swapped(&memory, &smaller), 0);
    assert_eq!(swapped(&smaller, &memory), 0);
    let mut changed = memory.clone();
    let MemoryBudget::Copies(groups) = &mut changed else {
        unreachable!()
    };
    groups[0][0].available -= MIB;
    assert_eq!(swapped(&memory, &changed), 2);
    let MemoryBudget::Copies(groups) = &mut changed else {
        unreachable!()
    };
    groups[0][0].kv_per_token += 1;
    assert_eq!(swapped(&memory, &changed), 0);
}

#[test]
fn main_capacity_cannot_enlarge_an_agent_only_worker() {
    let (mut spec, memory) = layout(&[(&[FIRST], 1), (&[SECOND], 1)]);
    spec.copies[0].role = Role::Main;
    spec.copies[1].role = Role::Agents;
    spec.copies[1].pool_tokens = Some(WINDOW / 4);
    spec.sub_agents = Some(1);
    let check = evaluate(&spec, &memory).unwrap();
    assert_eq!(check.largest_single, WINDOW);
    assert_eq!(check.child_window, WINDOW / 4);
}

#[test]
fn an_unusable_limit_leaves_only_the_independently_verified_subset() {
    let host = profile("llama.cpp");
    let mut cards = inventory();
    cards.choice = GpuChoice::budgets([(FIRST.to_owned(), 1), (SECOND.to_owned(), 100)].into());
    let prepare = |id| {
        let (spec, memory) = layout(&[(&[id], 1)]);
        let data = stats(&spec, &memory);
        Candidate::from_inventory(&host, spec, &memory, &data, &cards)
    };
    assert!(prepare(FIRST).is_err());
    let viable = [prepare(SECOND).unwrap()];
    let selected = select_for_demand(
        &host,
        &viable,
        &Default::default(),
        None,
        RootDemand::new(3),
        &cards.choice,
    );
    assert_eq!((selected.runnable, selected.queued), (1, 2));
    assert_eq!(selected.candidate.unwrap().gpu_groups()[0][0], SECOND);
}

mod workers;

fn resident(workers: &[(&[&str], u8)], rate: f64) -> Candidate {
    let (mut spec, mut memory) = layout(workers);
    let measured = |gpu: &mut GpuMemory| {
        let MemoryBudget::Gpu(mut sample) = gpu_memory(1) else {
            unreachable!()
        };
        sample.device_uuid = gpu.device_uuid.clone();
        *gpu = sample;
    };
    for copy in &mut spec.copies {
        copy.pool_tokens = Some(ROOT_WINDOW);
    }
    match &mut memory {
        MemoryBudget::Gpu(gpu) => measured(gpu),
        MemoryBudget::Copies(groups) => groups.iter_mut().flatten().for_each(measured),
        _ => unreachable!(),
    }
    let mut data = stats(&spec, &memory);
    data.validated_window = ROOT_WINDOW;
    data.aggregate.insert(2, rate);
    Candidate::from_inventory(&profile("llama.cpp"), spec, &memory, &data, &inventory()).unwrap()
}

#[test]
fn ordinary_chats_choose_verified_independent_cards_and_preserve_larger_windows() {
    let options = [
        resident(&[(&[FIRST], 1)], 0.),
        resident(&[(&[SECOND], 1)], 0.),
        resident(&[(&[FIRST], 1), (&[SECOND], 1)], 225.),
        candidate(&[(&[FIRST, SECOND], 2)]),
    ];
    let choose = |demand, n| {
        select_for_demand(
            &profile("llama.cpp"),
            &options[..n],
            &Default::default(),
            None,
            demand,
            &GpuChoice::All,
        )
    };
    for (count, index, queued) in [(1, 1, 0), (2, 2, 0), (3, 2, 1)] {
        let result = choose(RootDemand::new(count), 4);
        assert_eq!((result.runnable, result.queued), (count - queued, queued));
        assert!(std::ptr::eq(result.candidate.unwrap(), &options[index]));
    }
    assert_eq!(choose(RootDemand::new(3), 2).queued, 2);
    assert_eq!(
        choose(RootDemand::new(2).at_least(ROOT_WINDOW + 1), 3).queued,
        2
    );
    let saved = choose(RootDemand::new(2).at_least(WINDOW), 4);
    assert!(std::ptr::eq(saved.candidate.unwrap(), &options[3]));
    assert_eq!(choose(RootDemand::new(1).at_least(WINDOW + 1), 4).queued, 1);
    // The measured split wins when it actually serves both chats faster.
    let slower = [
        resident(&[(&[FIRST], 1), (&[SECOND], 1)], 125.),
        options[3].clone(),
    ];
    let fast = select_for_demand(
        &profile("llama.cpp"),
        &slower,
        &Default::default(),
        None,
        RootDemand::new(2),
        &GpuChoice::All,
    );
    assert!(std::ptr::eq(fast.candidate.unwrap(), &slower[1]));
}

#[test]
fn two_small_windows_cannot_replace_one_large_window_or_reuse_its_proof() {
    let (mut spec, memory) = layout(&[(&[FIRST], 1), (&[SECOND], 1)]);
    let old = stats(&spec, &memory);
    for copy in &mut spec.copies {
        copy.pool_tokens = Some(ROOT_WINDOW);
    }
    let choose = |data: &Measurements| {
        let c = Candidate::from_inventory(
            &profile("llama.cpp"),
            spec.clone(),
            &memory,
            data,
            &inventory(),
        )
        .unwrap();
        select_for_demand(
            &profile("llama.cpp"),
            &[c],
            &Default::default(),
            None,
            RootDemand::new(2),
            &GpuChoice::All,
        )
        .runnable
    };
    assert_eq!(choose(&old), 0);
    let mut data = stats(&spec, &memory);
    data.validated_window = ROOT_WINDOW - 1;
    assert_eq!(choose(&data), 0);
    data.validated_window = ROOT_WINDOW;
    assert_eq!(choose(&data), 2);
    data.aggregate.remove(&2);
    assert_eq!(choose(&data), 0);
}

impl Candidate {
    pub(crate) fn two_card_fixture() -> (CapacityProfile, Self) {
        (
            profile("llama.cpp"),
            resident(&[(&[FIRST], 1), (&[SECOND], 1)], 220.),
        )
    }
}
