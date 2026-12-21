use super::*;
use crate::engine::pool::{Ledger, Request};
use quip_types::SessionId;
use std::time::Duration;

fn profile(backend: &str) -> CapacityProfile {
    CapacityProfile {
        host: "fixture".into(),
        backend: backend.into(),
        backend_revision: "one".into(),
        model: "local-qwen4".into(),
        weights: "test-tier".into(),
        instances: 1,
        ple_ssd_offload: false,
    }
}

fn plan(n: u8, mode: Memory) -> CapacityPlan {
    CapacityPlan {
        copies: vec![CopySpec {
            memory: mode,
            sequences: n,
            staged_sequences: n,
            layout: Layout::Shared,
            kv_cache: KvCache::F16,
            devices: None,
            role: Role::Any,
            on_demand: false,
            pool_tokens: None,
        }],
        sub_agents: None,
    }
}

fn gpu_memory(n: u8) -> MemoryBudget {
    MemoryBudget::Gpu(GpuMemory {
        device_uuid: "GPU-A".into(),
        held: Some(0),
        available: 24_066 * MIB,
        intercept: 17_157_376_512 + 1_562 * MIB + 57_491_072,
        per_sequence: 66_158_592,
        kv_per_token: 25_600,
        compute_per_token: 1044,
        compute_per_sequence_token: 911,
        creep: (if n == 1 { 80 } else { 122 }) * MIB,
        kv_cache: KvCache::F16,
    })
}

fn mac_memory(n: u8, mode: Memory, pool: u64) -> MemoryBudget {
    let model = MacCopy {
        weights: 58 * 1024 * MIB,
        sequences: usize::from(n),
        staged_sequences: usize::from(n),
        bytes_per_token: 47_207,
        attention_bytes_per_token: 20_480,
        bytes_per_row: 66_165_146,
        window: FULL_CONTEXT_TOKENS,
        store_fixed: Duration::from_secs(2),
        store_per_token: Duration::from_micros(31),
    };
    MemoryBudget::Mac(MacMemory {
        budget: model.weights + model.bytes_per_token * pool,
        copies: vec![(mode, model)],
    })
}

fn measurements(profile: &CapacityProfile, plan: &CapacityPlan) -> Measurements {
    Measurements {
        basis: Basis::Measured,
        validated_plan: Some(plan.digest(profile)),
        validated_window: FULL_CONTEXT_TOKENS,
        full_context: Some(FullContextCheck {
            validation_digest: plan.digest(profile),
            counted_input: 1_014_927,
            backend_input: 1_014_927,
            output_limit: 32_768,
            recalled_all_markers: true,
            cold_start: true,
        }),
        static_rows: false,
        single_decode: 120.,
        baseline_decode: 120.,
        baseline_window: 729_088,
        prefill: 6000.,
        aggregate: (2..=16).map(|n| (n, 120. + f64::from(n) * 20.)).collect(),
    }
}

fn mac_measurements(
    host: &CapacityProfile,
    spec: &CapacityPlan,
    memory: &MemoryBudget,
) -> Measurements {
    let mut data = measurements(host, spec);
    data.validated_plan = Some(spec.validation_digest(host, memory));
    data.validated_window = evaluate(spec, memory).unwrap().largest_routable;
    data.full_context = None;
    data
}

#[test]
fn a_gpu_keeps_the_memory_reserve_and_never_multiplies_fixed_slots() {
    for (n, tokens) in [(1, 184_320), (2, 172_032), (4, 159_744)] {
        let mut plan = plan(n, Memory::SsdPle);
        let evaluation = evaluate(&plan, &gpu_memory(n)).unwrap();
        assert_eq!(evaluation.pool_tokens, tokens);
        assert!(evaluation.free_mib.unwrap() >= if n == 1 { 1024 } else { 1088 });
        assert!(evaluation.largest_single < FULL_CONTEXT_TOKENS);
        plan.copies[0].layout = Layout::Fixed;
        let fixed = evaluate(&plan, &gpu_memory(n)).unwrap();
        assert_eq!(fixed.largest_single, fixed.window_each);
        assert_eq!(fixed.largest_single * u64::from(n), fixed.pool_tokens);
    }
}

#[test]
fn a_mac_prices_the_longest_row_and_caps_the_window_at_the_model_limit() {
    for (budget, n, each) in [
        (729_088, 8, 65_536),
        (729_088, 4, 131_072),
        (1_310_720, 15, 65_536),
        (1_069_056, 12, 65_536),
    ] {
        let plan = plan(n, Memory::Resident);
        let evaluation = evaluate(&plan, &mac_memory(n, Memory::Resident, budget)).unwrap();
        assert_eq!(evaluation.pool_tokens, budget);
        assert_eq!(evaluation.child_window, each);
        assert!(evaluation.largest_single <= FULL_CONTEXT_TOKENS);
        if n == 8 {
            assert_eq!(evaluation.largest_single, 702_269);
        }
        if n == 4 {
            // Byte accounting rounds the per-row charge up.
            assert_eq!(evaluation.largest_single, 707_875);
        }
        Ledger::new(evaluation.admission).unwrap();
    }
}

#[test]
fn only_a_measured_gain_at_the_larger_count_earns_priority() {
    let host = profile("omlx");
    let make = |n: u8, slower: bool| {
        let spec = plan(n, Memory::Resident);
        let memory = mac_memory(n, Memory::Resident, 729_088);
        let mut data = mac_measurements(&host, &spec, &memory);
        if slower {
            data.aggregate.insert(n, 100.);
        }
        Candidate::new(&host, spec, &memory, &data).unwrap()
    };
    let candidates = [
        make(1, false),
        make(4, false),
        make(8, false),
        make(16, false),
    ];
    let default = CapacityPins::default();
    let best = select(&host, &candidates, &default, None)
        .recommended
        .unwrap();
    assert_eq!(best.evaluation().agent_sequences, 8);
    assert!(best.reason().contains("8 simultaneous"));
    let candidates = [make(4, false), make(8, true)];
    assert_eq!(
        select(&host, &candidates, &default, None)
            .recommended
            .unwrap()
            .evaluation()
            .agent_sequences,
        4
    );
    let pins = CapacityPlanSettings {
        copies: vec![CopySettings {
            sequences: Some(8),
            ..Default::default()
        }],
        ..Default::default()
    }
    .into();
    assert_eq!(
        select(&host, &candidates, &pins, None)
            .recommended
            .unwrap()
            .evaluation()
            .agent_sequences,
        8
    );
}

#[test]
fn automatic_ssd_accepts_different_copy_counts_but_requires_ssd_on_each() {
    let pins = CapacityPins::AutomaticSsd;
    let mut spec = plan(1, Memory::SsdPle);
    assert!(pins.matches(&spec));
    spec.copies.resize(4, spec.copies[0].clone());
    assert!(pins.matches(&spec));
    assert!(pins.ssd_pinned(3));
    spec.copies[3].memory = Memory::Resident;
    assert!(!pins.matches(&spec));
}

#[tokio::test]
async fn a_separately_validated_full_window_keeps_the_normal_plan_and_admits_one_request() {
    let profile = profile("omlx");
    let resident = plan(8, Memory::Resident);
    let ssd = plan(1, Memory::SsdPle);
    let memory = mac_memory(8, Memory::Resident, 729_088);
    let normal = Candidate::new(
        &profile,
        resident.clone(),
        &memory,
        &mac_measurements(&profile, &resident, &memory),
    )
    .unwrap();
    let alternative = Candidate::new(
        &profile,
        ssd.clone(),
        &mac_memory(1, Memory::SsdPle, 1_310_720),
        &measurements(&profile, &ssd),
    )
    .unwrap();
    let plans = [normal, alternative];
    let pins = CapacityPins::default();
    let choice = select(&profile, &plans, &pins, None);
    assert_eq!(choice.recommended.unwrap().plan(), &resident);
    let rows = select(
        &profile,
        &plans,
        &CapacityPlanSettings::rows(8, 65_536).into(),
        None,
    );
    assert!(rows.recommended.is_none());
    assert_eq!(rows.full_context.unwrap().plan(), &ssd);
    let full = choice.full_context.unwrap();
    assert_eq!(full.plan(), &ssd);
    let domain = Ledger::new(full.evaluation().admission.clone()).unwrap();
    let root = SessionId::new();
    let mut call = domain
        .acquire(Request {
            root,
            session: root,
            copy: 0,
            tokens: FULL_CONTEXT_TOKENS,
            exclusive: true,
        })
        .await
        .unwrap()
        .settle(1_014_927 + 32_768 + 64)
        .await
        .unwrap();
    call.dispatched();
    call.finish(1_014_927);
    assert!(domain.activity().drained());
    assert!(
        select(&profile, &plans, &pins, Some(933_888))
            .full_context
            .is_none()
    );
    let mut wrong = profile.clone();
    wrong.host = "other".into();
    assert!(select(&wrong, &plans, &pins, None).full_context.is_none());
    let pins = CapacityPlanSettings {
        copies: vec![CopySettings {
            pool_tokens: Some(184_320),
            ..Default::default()
        }],
        ..Default::default()
    }
    .into();
    assert!(select(&profile, &plans, &pins, None).full_context.is_none());
}

#[test]
fn forecasts_old_receipts_static_rows_and_short_validations_cannot_authorize_a_full_window() {
    let host = profile("omlx");
    let spec = plan(1, Memory::SsdPle);
    for fault in 0..5 {
        let mut data = measurements(&host, &spec);
        match fault {
            0 => data.basis = Basis::Predicted,
            1 => data.validated_plan = Some(plan(1, Memory::Resident).digest(&host)),
            2 => data.validated_window = 1_048_575,
            3 => data.static_rows = true,
            _ => data.validated_plan = None,
        }
        let candidates = [Candidate::new(
            &host,
            spec.clone(),
            &mac_memory(1, Memory::SsdPle, 1_310_720),
            &data,
        )
        .unwrap()];
        assert!(
            select(&host, &candidates, &Default::default(), None)
                .full_context
                .is_none()
        );
    }
}

#[test]
fn cache_type_and_staged_row_count_change_the_load_but_a_lower_live_count_does_not() {
    let host = profile("omlx");
    let spec = plan(8, Memory::Resident);
    let mut next = spec.clone();
    next.copies[0].sequences = 4;
    assert_eq!(spec.load_digest(&host), next.load_digest(&host));
    assert_ne!(spec.digest(&host), next.digest(&host));
    next.copies[0].staged_sequences = 4;
    assert_ne!(spec.load_digest(&host), next.load_digest(&host));
    let linux = profile("llama.cpp");
    let spec = plan(1, Memory::SsdPle);
    let mut next = spec.clone();
    next.copies[0].kv_cache = KvCache::Q8;
    assert_ne!(spec.load_digest(&linux), next.load_digest(&linux));
    assert!(evaluate(&next, &gpu_memory(1)).is_err());
}

#[test]
fn invalid_or_overflowing_inputs_cannot_gain_capacity() {
    for n in [0, 17, u8::MAX] {
        assert!(evaluate(&plan(n, Memory::SsdPle), &gpu_memory(n)).is_err());
    }
    let MemoryBudget::Gpu(mut gpu) = gpu_memory(4) else {
        unreachable!()
    };
    gpu.compute_per_token = u64::MAX;
    assert!(evaluate(&plan(4, Memory::SsdPle), &MemoryBudget::Gpu(gpu)).is_err());
    let mut spec = plan(1, Memory::SsdPle);
    spec.copies[0].pool_tokens = Some(MINIMUM_CONTEXT);
    assert_eq!(
        evaluate(&spec, &gpu_memory(1)).unwrap().largest_single,
        MINIMUM_CONTEXT
    );
    spec.copies[0].pool_tokens = Some(1);
    assert!(evaluate(&spec, &gpu_memory(1)).is_err());
}

#[test]
fn a_load_short_recall_or_changed_token_count_cannot_authorize_a_full_plan() {
    let host = profile("omlx");
    let spec = plan(1, Memory::SsdPle);
    let memory = mac_memory(1, Memory::SsdPle, 1_310_720);
    for fault in 0..10 {
        let mut data = measurements(&host, &spec);
        let check = data.full_context.as_mut().unwrap();
        match fault {
            0 => data.full_context = None,
            1 => check.cold_start = false,
            2 => check.recalled_all_markers = false,
            3 => check.validation_digest = plan(1, Memory::Resident).digest(&host),
            4 => check.backend_input -= 1,
            5 => {
                check.counted_input = 32_768;
                check.backend_input = check.counted_input;
            }
            6 => check.output_limit -= 1,
            7 => check.output_limit = u64::MAX,
            8 => check.output_limit = 33_650,
            _ => data.validated_window += 1,
        }
        let options = [Candidate::new(&host, spec.clone(), &memory, &data).unwrap()];
        let selection = select(&host, &options, &Default::default(), None);
        assert!(selection.full_context.is_none(), "fault {fault}");
    }
}

#[test]
fn a_device_pin_and_an_automatic_validation_follow_the_measured_card() {
    let host = profile("llama.cpp");
    let spec = plan(1, Memory::SsdPle);
    let memory = gpu_memory(1);
    let mut other = memory.clone();
    let MemoryBudget::Gpu(card) = &mut other else {
        unreachable!()
    };
    card.device_uuid = "GPU-B".into();
    let mut data = measurements(&host, &spec);
    data.validated_plan = Some(spec.validation_digest(&host, &memory));
    let first = Candidate::new(&host, spec.clone(), &memory, &data).unwrap();
    let second = Candidate::new(&host, spec.clone(), &other, &data).unwrap();
    let pins = CapacityPins::default();
    assert!(select(&host, &[first], &pins, None).recommended.is_some());
    assert!(select(&host, &[second], &pins, None).recommended.is_none());
    let mut pinned = spec;
    pinned.copies[0].devices = Some(vec!["GPU-B".to_owned()]);
    assert!(evaluate(&pinned, &memory).is_err());
    assert!(evaluate(&pinned, &other).is_ok());
}

#[test]
fn equal_automatic_single_gpu_plans_prefer_the_higher_driver_index() {
    use crate::capacity::host::{
        DetectedGpus, GpuChoice, LLAMA_GPU,
        gpu::tests::{FIRST, SECOND, THIRD, device, indexed},
    };
    let host = profile("llama.cpp");
    let devices = [FIRST, SECOND, THIRD]
        .map(|id| device(id, "NVIDIA GeForce RTX 4090", "8.9", 24_564, "595.91.07"))
        .to_vec();
    let details = vec![indexed(SECOND, 0), indexed(FIRST, 1), indexed(THIRD, 3)];
    let mut inventory = DetectedGpus {
        choice: GpuChoice::All,
        selection: LLAMA_GPU.select_all(
            &devices,
            Some(&details),
            Default::default(),
            &GpuChoice::All,
        ),
        devices,
        details: Some(details),
    };
    let card = |inventory: &DetectedGpus, uuid: &str, pinned: bool, prefill, validated: bool| {
        let mut spec = plan(1, Memory::SsdPle);
        spec.copies[0].devices = pinned.then(|| vec![uuid.to_owned()]);
        let mut memory = gpu_memory(1);
        let MemoryBudget::Gpu(gpu) = &mut memory else {
            unreachable!()
        };
        gpu.device_uuid = uuid.into();
        let mut data = measurements(&host, &spec);
        data.prefill = prefill;
        data.validated_plan = validated.then(|| spec.validation_digest(&host, &memory));
        Candidate::from_inventory(&host, spec, &memory, &data, inventory).unwrap()
    };
    let second_wins = |pair: [Candidate; 2]| {
        let selected = select(&host, &pair, &CapacityPins::default(), None);
        std::ptr::eq(selected.recommended.unwrap(), &pair[1])
    };
    // UUID order, input order and the current driver indexes disagree.
    let zero = card(&inventory, SECOND, false, 6000., true);
    let one = card(&inventory, FIRST, false, 6000., true);
    assert!(second_wins([zero.clone(), one.clone()]));
    assert!(!second_wins([one.clone(), zero.clone()]));
    assert!(second_wins([
        one,
        card(&inventory, THIRD, false, 6000., true)
    ]));
    // A slower prefill changes the score even inside the 1% band.
    for other in [
        card(&inventory, FIRST, true, 6000., true),
        card(&inventory, FIRST, false, 5950., true),
        card(&inventory, FIRST, false, 6000., false),
    ] {
        assert!(!second_wins([zero.clone(), other]));
    }
    assert!(second_wins([
        card(&inventory, FIRST, false, 5950., true),
        zero.clone()
    ]));
    // Without both indexes, keep the original order.
    inventory.selection.used[0].details = None;
    let unknown = card(&inventory, FIRST, false, 6000., true);
    assert!(!second_wins([unknown, zero]));
}

#[test]
fn an_agent_only_copy_cannot_evade_the_validation_or_health_limit() {
    let host = profile("omlx");
    let mut spec = plan(1, Memory::Resident);
    spec.copies.push(CopySpec {
        role: Role::Agents,
        ..spec.copies[0].clone()
    });
    spec.copies[0].role = Role::Main;
    spec.copies[0].pool_tokens = Some(131_072);
    let mut memory = mac_memory(1, Memory::Resident, 3_000_000);
    let MemoryBudget::Mac(mac) = &mut memory else {
        unreachable!()
    };
    mac.copies.push(mac.copies[0].clone());
    let mut data = measurements(&host, &spec);
    let check = |stats: &Measurements, cap| {
        let candidate = Candidate::new(&host, spec.clone(), &memory, stats).unwrap();
        assert_eq!(candidate.evaluation().largest_single, 131_072);
        assert_eq!(candidate.evaluation().largest_routable, FULL_CONTEXT_TOKENS);
        let candidates = [candidate];
        let selected = select(&host, &candidates, &Default::default(), cap);
        assert!(selected.full_context.is_none());
        selected.recommended.is_some()
    };
    assert!(check(&data, None));
    assert!(!check(&data, Some(131_072)));
    data.full_context = None;
    assert!(!check(&data, None));
    data.validated_window = 131_072;
    assert!(!check(&data, None));
}

/// The design's arithmetic examples. These are projection inputs only.
/// The base intercept includes the first recurrent state. Of the
/// additional 90 MiB, the mixed reserve already accounts for 64 MiB.
fn split_projection(
    n: u8,
    layout: Layout,
    q4: bool,
    cache: KvCache,
) -> (CapacityPlan, MemoryBudget) {
    let mut spec = plan(n, Memory::SsdPle);
    spec.copies[0].layout = layout;
    spec.copies[0].kv_cache = cache;
    let state = (631 * MIB).div_ceil(10);
    let card = |uuid: &str, base: u64, delta: u64| GpuMemory {
        device_uuid: uuid.into(),
        held: Some(0),
        available: (22_996 + 1_024) * MIB,
        intercept: (base + if q4 { delta } else { 0 }) * MIB - state,
        per_sequence: state,
        // Conversion scales with the whole pool, including on fixed slots.
        kv_per_token: if cache == KvCache::Q8 {
            6_800 + 2_048
        } else {
            12_800
        },
        compute_per_token: 1_044,
        compute_per_sequence_token: 911,
        creep: if n > 1 { 26 * MIB } else { 0 },
        kv_cache: cache,
    };
    (
        spec,
        MemoryBudget::Split(vec![
            card("GPU-A", 9_812, 2_476),
            card("GPU-B", 8_810, 2_323),
        ]),
    )
}

#[test]
fn linux_layout_split_projects_the_pool_and_never_sums_fixed_windows_for_one_chat() {
    use KvCache::{F16, Q8};
    use Layout::{Fixed, Shared};
    for (q4, cache, layout, cases) in [
        (
            false,
            F16,
            Shared,
            &[
                (1, 933_888),
                (2, 868_352),
                (4, 770_048),
                (8, 626_688),
                (9, 598_016),
            ][..],
        ),
        (
            true,
            F16,
            Shared,
            &[
                (1, 757_760),
                (2, 704_512),
                (4, 622_592),
                (7, 528_384),
                (8, 503_808),
            ],
        ),
        (
            true,
            Q8,
            Shared,
            &[(1, 1_036_288), (2, 942_080), (4, 806_912), (8, 618_496)],
        ),
        (
            false,
            Q8,
            Shared,
            &[(1, 1_048_576), (8, 770_048), (10, 688_128)],
        ),
        (false, F16, Fixed, &[(7, 946_176), (14, 917_504)]),
        (true, F16, Fixed, &[(5, 778_240), (11, 720_896)]),
        (true, Q8, Fixed, &[(8, 1_077_248), (15, 983_040)]),
        (false, Q8, Fixed, &[(10, 1_331_200), (16, 1_294_336)]),
    ] {
        for &(n, tokens) in cases {
            let (spec, budget) = split_projection(n, layout, q4, cache);
            let eval = evaluate(&spec, &budget).unwrap();
            assert_eq!(eval.pool_tokens, tokens, "{q4} {cache:?} {layout:?} {n}");
            let n = u64::from(n);
            if layout == Fixed {
                assert!(eval.largest_single.is_multiple_of(256));
                assert_eq!(eval.largest_single * n, tokens);
            } else {
                assert_eq!(
                    eval.largest_single,
                    tokens - if n > 1 { 1_024 + 256 * n } else { 0 }
                );
            }
            assert!(eval.free_mib.unwrap() >= if n > 1 { 1088 } else { 1024 });
            Ledger::new(eval.admission).unwrap();
        }
    }
}

#[test]
fn linux_layout_unqualified_splits_are_forecasts_only_and_rank_by_useful_concurrency() {
    let host = profile("llama.cpp");
    for (q4, cache, shared, fixed, expected) in [
        (true, KvCache::F16, 7, 5, Layout::Shared),
        (true, KvCache::Q8, 8, 8, Layout::Fixed),
        (false, KvCache::F16, 9, 7, Layout::Shared),
        (false, KvCache::Q8, 10, 10, Layout::Fixed),
    ] {
        let forecast = |n, layout, basis| {
            let (spec, memory) = split_projection(n, layout, q4, cache);
            let mut data = measurements(&host, &spec);
            data.validated_plan = Some(spec.validation_digest(&host, &memory));
            data.basis = basis;
            Candidate::new(&host, spec, &memory, &data).unwrap()
        };
        for basis in [Basis::Predicted, Basis::Derived] {
            let candidates = [
                forecast(shared, Layout::Shared, basis),
                forecast(fixed, Layout::Fixed, basis),
            ];
            let selection = select(&host, &candidates, &Default::default(), None);
            assert!(selection.recommended.is_none());
            assert!(selection.full_context.is_none());
            assert_eq!(
                selection.would_suggest.unwrap().plan().copies[0].layout,
                expected
            );
        }
    }
}

#[test]
fn a_single_card_q8_layout_requires_measured_overlap_at_its_own_capacity() {
    let host = profile("llama.cpp");
    let mut spec = plan(4, Memory::SsdPle);
    let mut memory = gpu_memory(4);
    let MemoryBudget::Gpu(card) = &mut memory else {
        unreachable!()
    };
    card.kv_cache = KvCache::Q8;
    card.kv_per_token = 17_696;
    spec.copies[0].kv_cache = KvCache::Q8;
    let mut data = measurements(&host, &spec);
    data.validated_window = evaluate(&spec, &memory).unwrap().largest_routable;
    data.validated_plan = Some(spec.validation_digest(&host, &memory));
    data.full_context = None;
    let check = |data: &Measurements, eligible| {
        let candidates = [Candidate::new(&host, spec.clone(), &memory, data).unwrap()];
        let selected = select(&host, &candidates, &Default::default(), None);
        assert_eq!(selected.recommended.is_some(), eligible);
        assert_eq!(selected.would_suggest.is_none(), eligible);
    };
    check(&data, true);
    data.basis = Basis::Derived;
    check(&data, false);
    data.basis = Basis::Measured;
    let three = data.aggregate.remove(&3).unwrap();
    check(&data, false);
    data.aggregate.insert(3, f64::NAN);
    check(&data, false);
    data.aggregate.insert(3, 119.);
    check(&data, true);
    data.aggregate.insert(3, three);
    data.validated_window -= 1;
    check(&data, false);
    data.validated_window += 1;
    data.validated_plan = Some(plan(4, Memory::SsdPle).validation_digest(&host, &gpu_memory(4)));
    check(&data, false);
}

#[test]
fn a_dedicated_q8_window_still_uses_its_measured_full_context_check() {
    let host = profile("llama.cpp");
    let mut spec = plan(1, Memory::SsdPle);
    spec.copies[0].kv_cache = KvCache::Q8;
    let mut memory = gpu_memory(1);
    let MemoryBudget::Gpu(card) = &mut memory else {
        unreachable!()
    };
    card.available = 48 * 1024 * MIB;
    card.kv_cache = KvCache::Q8;
    card.kv_per_token = 17_696;
    let digest = spec.validation_digest(&host, &memory);
    let mut data = measurements(&host, &spec);
    data.validated_plan = Some(digest.clone());
    data.full_context.as_mut().unwrap().validation_digest = digest;
    data.aggregate.clear();
    for basis in [Basis::Derived, Basis::Measured] {
        data.basis = basis;
        let candidates = [Candidate::new(&host, spec.clone(), &memory, &data).unwrap()];
        let selected = select(&host, &candidates, &Default::default(), None);
        assert_eq!(selected.recommended.is_some(), basis == Basis::Measured);
        assert_eq!(selected.full_context.is_some(), basis == Basis::Measured);
    }
}

#[test]
fn linux_layout_limits_the_split_to_its_weakest_member_and_binds_device_order() {
    let host = profile("llama.cpp");
    let (mut spec, budget) = split_projection(4, Layout::Shared, false, KvCache::F16);
    let digest = spec.validation_digest(&host, &budget);
    let MemoryBudget::Split(mut cards) = budget else {
        unreachable!()
    };
    cards[1].available -= 3_000 * MIB;
    let result = evaluate(&spec, &MemoryBudget::Split(cards.clone())).unwrap();
    let pool::Plan::Llama { devices, .. } = result.admission else {
        unreachable!()
    };
    assert!(devices[0] > devices[1]);
    assert_eq!(result.pool_tokens, devices[1]);
    cards.reverse();
    let reversed = MemoryBudget::Split(cards.clone());
    assert_ne!(spec.validation_digest(&host, &reversed), digest);
    spec.copies[0].devices = Some(vec!["GPU-A".into(), "GPU-B".into()]);
    assert!(evaluate(&spec, &reversed).is_err());
    spec.copies[0].devices = None;
    spec.copies[0].pool_tokens = Some(184_320);
    assert_eq!(evaluate(&spec, &reversed).unwrap().pool_tokens, 184_320);
    for bad in 0..6 {
        let mut invalid = cards.clone();
        match bad {
            0 => invalid.truncate(1),
            1 => invalid[1].device_uuid = "gpu-b".into(),
            2 => invalid[0].kv_cache = KvCache::Q8,
            3 => invalid[0].available = 0,
            4 => invalid[0].compute_per_sequence_token = u64::MAX,
            _ => invalid[1].kv_per_token = 0,
        }
        assert!(
            evaluate(&spec, &MemoryBudget::Split(invalid)).is_err(),
            "{bad}"
        );
    }
}

mod linux_demand;
mod mac_rows;
