use super::*;
use crate::capacity::plan::{
    MINIMUM_CONTEXT, ProjectorPlacement, QWEN4_B13085_OVERHEAD, largest_context,
};
use quip_models::catalog::{MODEL_CATALOG, QuantTier, TierFileRole, find_tier, linux_ladder};

/// `memory.total` of an RTX 4090.
const RTX_4090: u64 = 24_564;
const LIMIT: u64 = 1_048_576;
/// The F16 projector's GPU-resident bytes.
const PROJECTOR: u64 = 899_263_424;

fn tier(id: &str) -> &'static QuantTier {
    find_tier(linux_ladder(&MODEL_CATALOG[0]), id).unwrap()
}

fn layout(id: &str) -> &'static LayerLayout {
    tier(id)
        .file(TierFileRole::Weights)
        .unwrap()
        .layer_layout
        .unwrap()
}

fn gpus(sizes: &[u64]) -> Vec<SplitDevice> {
    sizes
        .iter()
        .enumerate()
        .map(|(index, &memory_total_mib)| SplitDevice {
            uuid: format!("GPU-{index:08x}-0000-4000-8000-000000000000"),
            memory_total_mib,
        })
        .collect()
}

fn plan(id: &str, sizes: &[u64], pipeline: PipelineMode) -> SplitPlan {
    plan_split(
        &gpus(sizes),
        layout(id),
        PROJECTOR,
        &QWEN4_B13085_OVERHEAD,
        pipeline,
        LIMIT,
    )
}

/// MiB to one decimal, as the design's tables print them.
fn mib(bytes: u64) -> f64 {
    (bytes as f64 / MIB as f64 * 10.0).round() / 10.0
}

/// Whole MiB, rounded.
fn whole_mib(bytes: u64) -> u64 {
    (bytes + MIB / 2) / MIB
}

/// The static ceiling of fixed `counts`, and each GPU's prediction there.
fn fixed(id: &str, sizes: &[u64], counts: &[u32], pipeline: PipelineMode) -> (u64, Vec<u64>) {
    let devices = gpus(sizes);
    let planner = Planner::new(
        &devices,
        layout(id),
        PROJECTOR,
        &QWEN4_B13085_OVERHEAD,
        pipeline,
    );
    let runs = runs(counts);
    let fits = |context| {
        runs.iter()
            .enumerate()
            .all(|(device, run)| planner.slack(device, run.clone(), context) >= 0)
    };
    let ceiling = largest_context(LIMIT, fits).unwrap();
    let shares = planner.shares(counts, Some(ceiling));
    (
        ceiling,
        shares
            .iter()
            .map(|share| whole_mib(share.predicted_bytes.unwrap()))
            .collect(),
    )
}

fn runs(counts: &[u32]) -> Vec<Range<usize>> {
    let mut start = 0;
    counts
        .iter()
        .map(|&count| {
            let run = start..start + count as usize;
            start = run.end;
            run
        })
        .collect()
}

/// The GPU llama.cpp b13085 gives layer slot `slot` for a `tensor-split`
/// of `counts` with every layer offloaded: the first cumulative split
/// point, normalized in f32, above `slot / slots` (`std::upper_bound` in
/// `llama_model::load_tensors`).
fn llama_device(counts: &[u32], slot: u32) -> usize {
    let mut sum = 0.0_f32;
    let mut splits: Vec<f32> = counts
        .iter()
        .map(|&count| {
            sum += count as f32;
            sum
        })
        .collect();
    for split in &mut splits {
        *split /= sum;
    }
    let slots: u32 = counts.iter().sum();
    let point = slot as f32 / slots as f32;
    splits.partition_point(|&split| split <= point)
}

#[test]
fn two_rtx_4090s_split_20_and_22_slots_at_933_888_tokens() {
    let split = plan("Q3_K_M", &[RTX_4090, RTX_4090], PipelineMode::Off);
    assert_eq!(split.counts, [20, 22]);
    assert_eq!(split.static_ceiling, Some(933_888));
    let [first, second] = [&split.devices[0], &split.devices[1]];
    assert_eq!((first.slots.clone(), first.blocks.clone()), (0..20, 0..20));
    assert_eq!(
        (second.slots.clone(), second.blocks.clone()),
        (20..42, 20..40)
    );
    // Blocks 0-19 and the projector; blocks 20-39, the prediction block
    // and the output layer. Five attention blocks each.
    assert_eq!(mib(first.load.block_bytes), 8_121.6);
    assert_eq!(mib(second.load.block_bytes), 7_717.6);
    assert_eq!(
        (first.load.attention_blocks, second.load.attention_blocks),
        (5, 5)
    );
    assert!(first.load.projector && !first.load.output);
    assert!(!second.load.projector && second.load.output);
    assert_eq!(first.load.split, Some(PipelineMode::Off));
    // 24,564 MiB less the 512 MiB driver allowance, the reserve and the
    // creep allowance.
    assert_eq!(first.usable_bytes, 22_996 * MIB);
    let predicted: Vec<u64> = split
        .devices
        .iter()
        .map(|share| whole_mib(share.predicted_bytes.unwrap()))
        .collect();
    assert_eq!(predicted, [22_964, 21_962]);

    // The alternatives hold less: proportional 21/21, 22/20 and 19/23.
    assert_eq!(
        fixed(
            "Q3_K_M",
            &[RTX_4090, RTX_4090],
            &[21, 21],
            PipelineMode::Off
        ),
        (909_312, vec![22_990, 21_243])
    );
    assert_eq!(
        fixed(
            "Q3_K_M",
            &[RTX_4090, RTX_4090],
            &[22, 20],
            PipelineMode::Off
        ),
        (880_640, vec![22_959, 20_467])
    );
    assert_eq!(
        fixed(
            "Q3_K_M",
            &[RTX_4090, RTX_4090],
            &[19, 23],
            PipelineMode::Off
        ),
        (835_584, vec![19_169, 22_988])
    );

    // With pipeline parallelism on, the same split holds 880,640 tokens:
    // the qualification validated 765,952 and loaded 831,488 with it.
    let on = plan("Q3_K_M", &[RTX_4090, RTX_4090], PipelineMode::On);
    assert_eq!(on.counts, [20, 22]);
    assert_eq!(on.static_ceiling, Some(880_640));
    assert_eq!(on.devices[0].load.split, Some(PipelineMode::On));
    assert_eq!(
        fixed("Q3_K_M", &[RTX_4090, RTX_4090], &[21, 21], PipelineMode::On).0,
        856_064
    );

    // Q4_K_M takes the same split.
    let q4 = plan("Q4_K_M", &[RTX_4090, RTX_4090], PipelineMode::Off);
    assert_eq!(
        (q4.counts, q4.static_ceiling),
        (vec![20, 22], Some(757_760))
    );
}

/// The two-GPU qualification of 2026-12-12 loaded the Q3_K_M split on two
/// RTX 4090s seven times, with and without pipeline parallelism, and read
/// each worker's peak memory on each GPU: every prediction lies at most 27
/// MiB above it and never below. Each GPU's KV cache grew by exactly 2,560 bytes per
/// token for each of its five attention blocks.
#[test]
fn the_split_predictions_hold_the_qualifications_loads() {
    let overhead = QWEN4_B13085_OVERHEAD;
    let model = VramModel::for_tier(tier("Q3_K_M"), ProjectorPlacement::Pinned, overhead).unwrap();
    let layout = layout("Q3_K_M");
    let loads: [(PipelineMode, [u32; 2], u64, [u64; 2]); 7] = [
        (PipelineMode::Off, [20, 22], 262_144, [13_500, 12_498]),
        (PipelineMode::Off, [20, 22], 524_288, [17_188, 16_186]),
        (PipelineMode::On, [20, 22], 262_144, [13_768, 12_830]),
        (PipelineMode::On, [20, 22], 524_288, [17_656, 16_718]),
        (PipelineMode::On, [20, 22], 765_952, [21_240, 20_302]),
        (PipelineMode::On, [20, 22], 831_488, [22_214, 21_260]),
        (PipelineMode::On, [21, 21], 262_144, [14_144, 12_456]),
    ];
    let devices = gpus(&[RTX_4090, RTX_4090]);
    for (mode, counts, context, measured) in loads {
        let planner = Planner::new(&devices, layout, PROJECTOR, &overhead, mode);
        for (device, run) in runs(&counts).into_iter().enumerate() {
            let load = planner.load(device, run);
            let predicted = model.predict_device(layout, &load, context) as f64 / MIB as f64;
            assert!(
                (0.0..=27.0).contains(&(predicted - measured[device] as f64)),
                "{mode:?} {counts:?} at {context}, GPU {device}: {predicted:.1} MiB against {}",
                measured[device]
            );
        }
    }
    // The memory reports' context rows: 2,560 bytes per token for each
    // attention block, five on each GPU, above the recurrent state.
    for (low, high) in [
        ((262_144, 3_388_669_952_u64), (524_288, 6_744_113_152_u64)),
        ((524_288, 6_744_113_152), (765_952, 9_837_412_352)),
        ((765_952, 9_837_412_352), (831_488, 10_676_273_152)),
        ((262_144, 3_388_375_040), (524_288, 6_743_818_240)),
    ] {
        assert_eq!(
            high.1 - low.1,
            5 * overhead.kv_bytes_per_attention_block * (high.0 - low.0)
        );
    }
}

#[test]
fn the_counts_are_planned_at_the_models_own_limit() {
    // Every catalog model's own limit is the one the counts are pinned at.
    for entry in MODEL_CATALOG {
        assert_eq!(u64::from(entry.mac_profile.context_tokens), LIMIT);
    }
    let counts = |sizes: &[u64], limit: u64| {
        plan_split(
            &gpus(sizes),
            layout("Q3_K_M"),
            PROJECTOR,
            &QWEN4_B13085_OVERHEAD,
            PipelineMode::Off,
            limit,
        )
        .counts
    };
    assert_eq!(counts(&[RTX_4090; 2], LIMIT), [20, 22]);
    assert_eq!(counts(&[RTX_4090; 3], LIMIT), [15, 13, 14]);
    assert_eq!(
        plan("Q3_K_M", &[RTX_4090; 3], PipelineMode::On).counts,
        [15, 13, 14]
    );
    // The counts leave the most headroom at the static ceiling, which the
    // limit caps, so a lower limit such as a context pin can move them:
    // callers pass the model's own limit, or one GPU set would get several
    // tensor splits and preset digests.
    assert_eq!(counts(&[RTX_4090; 3], 524_288), [13, 15, 14]);
    assert_eq!(counts(&[RTX_4090; 3], 262_144), [12, 15, 15]);
    assert_eq!(counts(&[RTX_4090; 3], 184_320), [12, 15, 15]);
    assert_eq!(counts(&[RTX_4090; 2], 262_144), [20, 22]);
    assert_eq!(counts(&[RTX_4090; 2], 184_320), [19, 23]);
}

#[test]
fn the_chosen_split_has_the_largest_smallest_headroom_and_the_smallest_counts() {
    // Every two- and three-way split at the static ceiling, by brute force,
    // in either pipeline mode.
    for (sizes, pipeline) in [
        &[RTX_4090, RTX_4090][..],
        &[RTX_4090, 49_140],
        &[RTX_4090, 16_384, RTX_4090],
    ]
    .into_iter()
    .flat_map(|sizes| [(sizes, PipelineMode::On), (sizes, PipelineMode::Off)])
    {
        let split = plan("Q3_K_M", sizes, pipeline);
        let ceiling = split.static_ceiling.unwrap();
        let devices = gpus(sizes);
        let planner = Planner::new(
            &devices,
            layout("Q3_K_M"),
            PROJECTOR,
            &QWEN4_B13085_OVERHEAD,
            pipeline,
        );
        let slots = 42_u32;
        let mut candidates: Vec<Vec<u32>> = Vec::new();
        for first in 1..slots {
            if sizes.len() == 2 {
                candidates.push(vec![first, slots - first]);
                continue;
            }
            for second in 1..slots - first {
                candidates.push(vec![first, second, slots - first - second]);
            }
        }
        let headroom = |counts: &Vec<u32>, context| {
            let runs = runs(counts);
            runs.iter()
                .all(|run| planner.holds_block(run.start))
                .then(|| {
                    runs.iter()
                        .enumerate()
                        .map(|(device, run)| planner.slack(device, run.clone(), context))
                        .min()
                        .unwrap()
                })
        };
        let best = candidates
            .iter()
            .filter_map(|counts| Some((headroom(counts, ceiling)?, counts)))
            .max_by(|a, b| a.0.cmp(&b.0).then_with(|| b.1.cmp(a.1)))
            .unwrap();
        assert!(best.0 >= 0, "{sizes:?}");
        assert_eq!(&split.counts, best.1, "{sizes:?}");
        // Nothing fits one step higher.
        if ceiling < LIMIT {
            assert!(
                candidates
                    .iter()
                    .filter_map(|counts| headroom(counts, ceiling + 4_096))
                    .all(|slack| slack < 0),
                "{sizes:?}"
            );
        }
    }
}

#[test]
fn three_rtx_4090s_reach_the_model_limit() {
    let split = plan("Q3_K_M", &[RTX_4090; 3], PipelineMode::On);
    assert_eq!(split.static_ceiling, Some(LIMIT));
    assert_eq!(split.counts.iter().sum::<u32>(), 42);
    for share in &split.devices {
        assert!(share.predicted_bytes.unwrap() <= share.usable_bytes);
    }
}

#[test]
fn a_larger_gpu_takes_more_slots() {
    let pair = plan("Q3_K_M", &[RTX_4090, RTX_4090], PipelineMode::On);
    let mixed = plan("Q3_K_M", &[RTX_4090, 49_140], PipelineMode::On);
    assert!(mixed.counts[1] > mixed.counts[0], "{:?}", mixed.counts);
    assert!(mixed.static_ceiling > pair.static_ceiling);
    let reversed = plan("Q3_K_M", &[49_140, RTX_4090], PipelineMode::On);
    assert!(
        reversed.counts[0] > reversed.counts[1],
        "{:?}",
        reversed.counts
    );
}

#[test]
fn llama_cpp_puts_every_slot_on_the_planned_gpu() {
    let allocated = layout("Q3_K_M").allocated_blocks;
    for devices in 1..=16_usize {
        for sizes in [
            vec![RTX_4090; devices],
            (0..devices)
                .map(|index| if index % 2 == 0 { RTX_4090 } else { 49_140 })
                .collect(),
            vec![8_192; devices],
            (0..devices)
                .map(|index| 4_096 * (index as u64 + 1))
                .collect(),
        ] {
            for pipeline in [PipelineMode::On, PipelineMode::Off] {
                let split = plan("Q3_K_M", &sizes, pipeline);
                let counts = if devices == 1 {
                    assert!(split.counts.is_empty());
                    vec![42]
                } else {
                    split.counts.clone()
                };
                assert_eq!(counts.len(), devices);
                assert_eq!(counts.iter().sum::<u32>(), 42, "{sizes:?}");
                for (device, share) in split.devices.iter().enumerate() {
                    assert!(
                        share.blocks.start < share.blocks.end && share.blocks.end <= allocated,
                        "every GPU holds an allocated block: {sizes:?} {counts:?}"
                    );
                    for slot in share.slots.clone() {
                        assert_eq!(
                            llama_device(&counts, slot),
                            device,
                            "slot {slot} of {counts:?}"
                        );
                    }
                }
                assert_eq!(split.devices.last().unwrap().slots.end, 42);
            }
        }
    }
}

#[test]
fn llama_cpp_puts_every_slot_of_any_split_of_up_to_four_gpus_where_the_shares_do() {
    // Every split of the 42 slots among 2, 3 or 4 GPUs with at least one
    // slot each, not only the planned ones.
    fn splits(gpus: usize, slots: u32) -> Vec<Vec<u32>> {
        if gpus == 1 {
            return vec![vec![slots]];
        }
        (1..=slots - (gpus as u32 - 1))
            .flat_map(|first| {
                splits(gpus - 1, slots - first)
                    .into_iter()
                    .map(move |mut rest| {
                        rest.insert(0, first);
                        rest
                    })
            })
            .collect()
    }
    for gpus_used in 2..=4 {
        let devices = gpus(&vec![RTX_4090; gpus_used]);
        let planner = Planner::new(
            &devices,
            layout("Q3_K_M"),
            PROJECTOR,
            &QWEN4_B13085_OVERHEAD,
            PipelineMode::On,
        );
        let all = splits(gpus_used, 42);
        // C(41, n - 1) splits.
        assert_eq!(all.len(), [41, 820, 10_660][gpus_used - 2]);
        for counts in all {
            for (device, share) in planner.shares(&counts, None).iter().enumerate() {
                for slot in share.slots.clone() {
                    assert_eq!(
                        llama_device(&counts, slot),
                        device,
                        "slot {slot} of {counts:?}"
                    );
                }
            }
        }
    }
}

#[test]
fn without_room_for_32_768_tokens_the_counts_follow_the_memory() {
    let small = plan("Q3_K_M", &[8_192, 8_192], PipelineMode::On);
    assert_eq!(small.static_ceiling, None);
    assert_eq!(small.counts, [21, 21]);
    assert!(
        small
            .devices
            .iter()
            .all(|share| share.predicted_bytes.is_none())
    );
    // 6,624 and 10,720 MiB usable: 16.04 and 25.96 slots, rounded by
    // largest remainder.
    assert_eq!(
        plan("Q3_K_M", &[8_192, 12_288], PipelineMode::On).counts,
        [16, 26]
    );
    // A card with almost nothing usable still gets an allocated block.
    let tiny = plan("Q3_K_M", &[RTX_4090, 1_600], PipelineMode::On);
    assert_eq!(tiny.static_ceiling, None);
    assert_eq!(tiny.counts, [39, 3]);
    assert_eq!(tiny.devices[1].blocks, 39..40);
    // Nothing usable anywhere: an even split.
    assert_eq!(
        plan("Q3_K_M", &[1_000, 1_000, 1_000], PipelineMode::On).counts,
        [14, 14, 14]
    );
    assert_eq!(plan("Q3_K_M", &[], PipelineMode::On).devices, []);
}

#[test]
fn one_gpu_predicts_exactly_the_single_gpu_model() {
    for id in ["Q3_K_M", "Q4_K_M"] {
        let model =
            VramModel::for_tier(tier(id), ProjectorPlacement::Pinned, QWEN4_B13085_OVERHEAD)
                .unwrap();
        let split = plan(id, &[RTX_4090], PipelineMode::On);
        assert!(split.counts.is_empty());
        let share = &split.devices[0];
        assert_eq!((share.slots.clone(), share.blocks.clone()), (0..42, 0..40));
        assert!(share.load.projector && share.load.output);
        assert_eq!(share.load.split, None);
        assert_eq!(share.load.attention_blocks, 10);
        assert_eq!(
            share.load.block_bytes + layout(id).output_bytes,
            model.weights_bytes
        );
        // At every measured point, below the first, and three linear
        // contexts.
        for context in [
            4_096, 8_192, 12_288, 16_384, 32_768, 65_536, 184_320, 524_288, LIMIT,
        ] {
            assert_eq!(
                model.predict_device(layout(id), &share.load, context),
                model.predict(context),
                "{id} at {context}"
            );
        }
        // The one-GPU static ceiling is the model's own at the usable size.
        assert_eq!(
            split.static_ceiling,
            model
                .ceiling(share.usable_bytes, LIMIT)
                .filter(|context| *context >= MINIMUM_CONTEXT)
        );
    }
    // The 22,996 MiB a split plans on each 4090 hold the 184,320 tokens of
    // the whole model the one-GPU qualification measured. A launch on one
    // GPU never plans a split.
    assert_eq!(
        plan("Q3_K_M", &[RTX_4090], PipelineMode::Off).static_ceiling,
        Some(184_320)
    );
}

#[test]
fn every_share_grows_with_the_context_from_the_first_measured_point() {
    let overhead = QWEN4_B13085_OVERHEAD;
    let layout = layout("Q3_K_M");
    let model = VramModel::for_tier(tier("Q3_K_M"), ProjectorPlacement::Pinned, overhead).unwrap();
    // From 32,768 to 65,536 tokens the measured overhead grows more slowly
    // than the KV cache, so the plain difference falls by 3,421,389 bytes;
    // a split plans the larger value until the difference passes it again.
    let plain = |context: u64| overhead.bytes(context) - 25_600 * context;
    assert_eq!(plain(32_768) - plain(65_536), 3_421_389);
    assert_eq!(overhead.replicated_bytes(layout, 65_536), plain(32_768));
    assert_eq!(overhead.replicated_bytes(layout, 69_632), plain(69_632));
    assert!(plain(69_632) > plain(32_768) && plain(65_536 + 4_096) > plain(65_536));
    for context in [8_192, 16_384, 32_768, 131_072, LIMIT] {
        assert_eq!(overhead.replicated_bytes(layout, context), plain(context));
    }
    // Below the first measured point it is the plain difference.
    assert_eq!(overhead.replicated_bytes(layout, 4_096), plain(4_096));

    // Every run of slots on each of three GPUs, in both modes, grows step
    // by step from the first measured point to the model limit, so the
    // binary searches over a split are exact.
    let first = overhead.points[0].0;
    let devices = gpus(&[RTX_4090; 3]);
    for pipeline in [PipelineMode::On, PipelineMode::Off] {
        let planner = Planner::new(&devices, layout, PROJECTOR, &overhead, pipeline);
        for start in 0..42 {
            for end in start + 1..=42 {
                for device in 0..3 {
                    let load = planner.load(device, start..end);
                    let mut previous = 0;
                    for context in (first..=LIMIT).step_by(4_096) {
                        let share = model.predict_device(layout, &load, context);
                        assert!(
                            share >= previous,
                            "{pipeline:?} GPU {device} slots {start}..{end} at {context}"
                        );
                        previous = share;
                    }
                }
            }
        }
    }
}

#[test]
fn the_pipeline_copies_grow_with_the_context() {
    // Three more copies of 267 bytes per token on each GPU, and a fixed
    // part 64 MiB larger on every GPU after the first, as the two-GPU
    // qualification measured the compute rows with and without pipeline
    // parallelism at 262,144 and 524,288 tokens.
    for (context, first, other) in [
        (262_144, 281_081_984, 348_178_944),
        (524_288, 491_063_424, 558_160_384),
    ] {
        // Within 16 bytes per thousand tokens of the measured difference.
        let within = |predicted: u64, measured: u64| measured - predicted <= context / 64;
        assert!(within(PipelineMode::On.device_bytes(true, context), first));
        assert!(within(PipelineMode::On.device_bytes(false, context), other));
    }
    assert_eq!(
        PipelineMode::On.device_bytes(true, 765_952),
        3 * 267 * 765_952 + 71_100_544
    );
    assert_eq!(mib(PipelineMode::On.device_bytes(true, 765_952)), 652.9);
    assert_eq!(mib(PipelineMode::On.device_bytes(false, 765_952)), 716.9);
    assert_eq!(
        PipelineMode::On.device_bytes(false, 0) - PipelineMode::On.device_bytes(true, 0),
        64 * MIB - 11_904
    );
    assert_eq!(PipelineMode::Off.device_bytes(true, 765_952), 0);
    assert_eq!(PipelineMode::Off.device_bytes(false, 765_952), 0);
    // Pinned host copies of the graph inputs: the Host compute rows the
    // qualification read, four copies with pipeline parallelism and one
    // without it, exactly at the contexts it measured.
    for (context, bytes) in [
        (262_144, 330_839_296),
        (524_288, 615_003_392),
        (765_952, 876_967_168),
        (831_488, 948_008_192),
    ] {
        assert_eq!(PipelineMode::On.host_bytes(context), bytes, "{context}");
    }
    for (context, bytes) in [(262_144, 92_147_008), (524_288, 163_188_032)] {
        assert_eq!(PipelineMode::Off.host_bytes(context), bytes, "{context}");
    }
    // Earlier one-GPU loads, which keep one copy, read the same.
    assert_eq!(PipelineMode::Off.host_bytes(184_320), 71_056_704);
    assert_eq!(PipelineMode::Off.host_bytes(765_952), 228_678_976);
    assert_eq!(
        [PipelineMode::On.copies(), PipelineMode::Off.copies()],
        [4, 1]
    );
    assert_eq!(
        [PipelineMode::On.as_str(), PipelineMode::Off.as_str()],
        ["on", "off"]
    );
    // The qualification kept pipeline parallelism off: 1.018 times as fast
    // at a 120K-token prefill, below the 1.15 it needs.
    assert_eq!(PIPELINE_MODE, PipelineMode::Off);
}

/// Each GPU's part of a split as the plan, setup and the doctor name it.
#[test]
fn a_split_names_each_gpus_layers_projector_and_output() {
    let two = plan("Q3_K_M", &[RTX_4090, RTX_4090], PipelineMode::On);
    let texts: Vec<String> = two
        .devices
        .iter()
        .map(|share| GpuHolding::of(share).text())
        .collect();
    assert_eq!(
        texts,
        [
            "layers 0–19 and the vision projector",
            "layers 20–39 and the output layer"
        ]
    );
    assert_eq!(GpuHolding::of(&two.devices[0]).layers(), Some([0, 19]));
    assert_eq!(GpuHolding::of(&two.devices[1]).layers(), Some([20, 39]));

    // A middle GPU holds layers alone.
    let three = plan("Q3_K_M", &[RTX_4090, RTX_4090, RTX_4090], PipelineMode::On);
    let middle = GpuHolding::of(&three.devices[1]);
    assert!(!middle.projector && !middle.output);
    let [first, last] = middle.layers().unwrap();
    assert_eq!(middle.text(), format!("layers {first}–{last}"));

    assert_eq!(
        GpuHolding::whole().text(),
        "every layer, the vision projector and the output layer"
    );
    assert_eq!(GpuHolding::whole().layers(), None);
    let load = two.devices[0].load;
    assert_eq!(
        GpuHolding::split(7..8, &load).text(),
        "layer 7 and the vision projector"
    );
    let both = DeviceLoad {
        output: true,
        ..load
    };
    assert_eq!(
        GpuHolding::split(0..40, &both).text(),
        "layers 0–39, the vision projector and the output layer"
    );
}

#[test]
fn shared_split_keeps_physical_reserve_outside_the_cap_and_growth_inside() {
    use crate::capacity::{elastic::KvCache, plan::LinuxLayout};
    let worker = LinuxLayout::shared(4, KvCache::F16, 528_384).unwrap();
    let cost = SplitEstimate::new(worker, 64 * MIB, 1_000, 58 * MIB, None).unwrap();
    let mut devices = gpus(&[RTX_4090, RTX_4090]);
    devices[0] = devices[0].clone().with_limit_for(Some(RTX_4090), cost);
    devices[1] = devices[1].clone().with_limit_for(Some(14_012), cost);
    let plan = plan_split_for(
        &devices,
        layout("Q3_K_M"),
        PROJECTOR,
        &QWEN4_B13085_OVERHEAD,
        PipelineMode::Off,
        LIMIT,
        cost,
    );
    assert_eq!(
        plan.devices[0].usable_bytes,
        (RTX_4090 - 512 - 1088 - 90) * MIB
    );
    assert_eq!(plan.devices[1].usable_bytes, (14_012 - 90) * MIB);
}

#[test]
fn linux_layout_split_charges_compute_per_window_and_kv_per_pool() {
    use crate::capacity::{
        elastic::{KvCache, Layout},
        plan::{LinuxLayout, Q8Estimate, plan_linux_instances_for},
    };
    let devices = gpus(&[RTX_4090, RTX_4090]);
    let layers = layout("Q3_K_M");
    let estimate = |layout, cache| {
        let worker = LinuxLayout::new(4, layout, cache).unwrap();
        let q8 = (cache == KvCache::Q8).then_some(Q8Estimate {
            kv_per_block_token: 1_360,
            conversion_per_token: 2_048,
        });
        SplitEstimate::new(worker, 64 * MIB, 1_000, 26 * MIB, q8).unwrap()
    };
    let forecast = |cost| {
        plan_split_for(
            &devices,
            layers,
            PROJECTOR,
            &QWEN4_B13085_OVERHEAD,
            PipelineMode::Off,
            LIMIT,
            cost,
        )
    };
    assert_eq!(
        forecast(SplitEstimate::single()),
        plan("Q3_K_M", &[RTX_4090, RTX_4090], PipelineMode::Off)
    );
    let fixed = estimate(Layout::Fixed, KvCache::F16);
    let shared = estimate(Layout::Shared, KvCache::F16);
    let q8 = estimate(Layout::Fixed, KvCache::Q8);
    let pool = forecast(fixed).static_ceiling.unwrap();
    assert!(pool > forecast(shared).static_ceiling.unwrap());
    assert!(forecast(q8).static_ceiling.unwrap() > LIMIT);
    let model = VramModel::for_tier(
        tier("Q3_K_M"),
        ProjectorPlacement::Pinned,
        QWEN4_B13085_OVERHEAD,
    )
    .unwrap();
    for card in &forecast(fixed).devices {
        assert_eq!(card.usable_bytes, devices[0].usable_bytes() - 90 * MIB);
        let base = model.predict_device(layers, &card.load, pool / 4);
        let extra = 3 * (64 * MIB + 1_000 * (pool / 4));
        let blocks = u64::from(card.load.attention_blocks);
        let remaining_kv = (pool - pool / 4) * 2_560 * blocks;
        assert_eq!(card.predicted_bytes, Some(base + extra + remaining_kv));
        assert!(card.predicted_bytes.unwrap() <= card.usable_bytes);
        let q8_bytes = model.predict_device_for(layers, &card.load, pool, q8);
        assert_eq!(
            q8_bytes + pool * (2_560 - 1_360) * blocks,
            card.predicted_bytes.unwrap() + pool * 2_048
        );
    }
    for cost in [fixed, shared] {
        let plan = plan_linux_instances_for(None, None, Some(131_072), 2, cost.shape);
        assert_eq!((plan.instances, plan.parallel), (1, 4));
        assert_eq!(plan.alternatives[0].context_tokens, Some(131_072));
        assert!(!plan.reasons[2].contains("--parallel 1"));
    }
    assert!(LinuxLayout::new(0, Layout::Fixed, KvCache::F16).is_err());
    assert!(LinuxLayout::new(17, Layout::Fixed, KvCache::F16).is_err());
    assert!(SplitEstimate::new(q8.shape, 1, 1, 0, None).is_err());
    assert!(SplitEstimate::new(shared.shape, 0, 0, 0, None).is_err());
}
