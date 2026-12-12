use super::*;
use crate::capacity::plan::{ProjectorPlacement, QWEN4_B13085_OVERHEAD};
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
fn two_rtx_4090s_split_20_and_22_slots_at_765_952_tokens() {
    let split = plan("Q3_K_M", &[RTX_4090, RTX_4090], PipelineMode::On);
    assert_eq!(split.counts, [20, 22]);
    assert_eq!(split.static_ceiling, Some(765_952));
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
    assert_eq!(first.load.split, Some(PipelineMode::On));
    assert_eq!(first.usable_bytes, 22_996 * MIB);
    let predicted: Vec<u64> = split
        .devices
        .iter()
        .map(|share| whole_mib(share.predicted_bytes.unwrap()))
        .collect();
    assert_eq!(predicted, [22_952, 22_214]);

    // The design's alternatives hold less: proportional 21/21, and 22/20.
    assert_eq!(
        fixed("Q3_K_M", &[RTX_4090, RTX_4090], &[21, 21], PipelineMode::On),
        (745_472, vec![22_976, 21_493])
    );
    assert_eq!(
        fixed("Q3_K_M", &[RTX_4090, RTX_4090], &[22, 20], PipelineMode::On),
        (720_896, vec![22_931, 20_702])
    );
    assert_eq!(
        fixed("Q3_K_M", &[RTX_4090, RTX_4090], &[20, 22], PipelineMode::On).0,
        765_952
    );

    // Without pipeline parallelism the same split holds about 929,792.
    let off = plan("Q3_K_M", &[RTX_4090, RTX_4090], PipelineMode::Off);
    assert_eq!(off.counts, [20, 22]);
    assert_eq!(off.static_ceiling, Some(929_792));
    assert_eq!(off.devices[0].load.split, Some(PipelineMode::Off));

    // Q4_K_M takes the same split.
    assert_eq!(
        plan("Q4_K_M", &[RTX_4090, RTX_4090], PipelineMode::On).counts,
        [20, 22]
    );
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
            PipelineMode::On,
            limit,
        )
        .counts
    };
    assert_eq!(counts(&[RTX_4090; 2], LIMIT), [20, 22]);
    assert_eq!(counts(&[RTX_4090; 3], LIMIT), [15, 13, 14]);
    assert_eq!(
        plan("Q3_K_M", &[RTX_4090; 3], PipelineMode::Off).counts,
        [15, 13, 14]
    );
    // The counts leave the most headroom at the static ceiling, which the
    // limit caps, so a lower limit such as a context pin can move them:
    // callers pass the model's own limit, or one GPU set would get several
    // tensor splits and preset digests.
    assert_eq!(counts(&[RTX_4090; 3], 524_288), [14, 14, 14]);
    assert_eq!(counts(&[RTX_4090; 3], 262_144), [12, 15, 15]);
    assert_eq!(counts(&[RTX_4090; 3], 184_320), [12, 15, 15]);
    assert_eq!(counts(&[RTX_4090; 2], 184_320), [20, 22]);
    assert_eq!(counts(&[RTX_4090; 2], 131_072), [19, 23]);
}

#[test]
fn the_chosen_split_has_the_largest_smallest_headroom_and_the_smallest_counts() {
    // Every two- and three-way split at the static ceiling, by brute force.
    for sizes in [
        &[RTX_4090, RTX_4090][..],
        &[RTX_4090, 49_140],
        &[RTX_4090, 16_384, RTX_4090],
    ] {
        let split = plan("Q3_K_M", sizes, PipelineMode::On);
        let ceiling = split.static_ceiling.unwrap();
        let devices = gpus(sizes);
        let planner = Planner::new(
            &devices,
            layout("Q3_K_M"),
            PROJECTOR,
            &QWEN4_B13085_OVERHEAD,
            PipelineMode::On,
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
    // The 22,996 MiB a 4090 may plan on hold the 184,320 tokens the
    // qualification measured.
    assert_eq!(
        plan("Q3_K_M", &[RTX_4090], PipelineMode::On).static_ceiling,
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
    // Three more copies of the 1,024-byte mask per token and four of the
    // 16 MiB residual on each GPU: about 2.2 GiB at 765,952 tokens.
    assert_eq!(
        PipelineMode::On.device_bytes(765_952),
        3 * 1_024 * 765_952 + 64 * MIB
    );
    assert_eq!(mib(PipelineMode::On.device_bytes(765_952)), 2_308.0);
    assert_eq!(PipelineMode::Off.device_bytes(765_952), 0);
    // Pinned host copies of the mask: about 3.1 GB at 765,952 tokens with
    // four, 0.78 GB with one.
    assert_eq!(PipelineMode::On.host_bytes(765_952), 3_137_339_392);
    assert_eq!(PipelineMode::Off.host_bytes(765_952), 784_334_848);
    assert_eq!(
        [PipelineMode::On.as_str(), PipelineMode::Off.as_str()],
        ["on", "off"]
    );
    assert_eq!(PIPELINE_MODE, PipelineMode::On);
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
