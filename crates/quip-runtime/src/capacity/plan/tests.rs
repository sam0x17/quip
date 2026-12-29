use super::*;
use crate::{
    capacity::{
        CapacityProbeReport, CapacityProfile, CapacityReceipt, CapacityTarget, HostFact,
        fingerprint,
        host::{
            EligibilityOptions, HostFacts, LinuxFacts, MacFacts, PlatformFacts,
            gpu::{
                GpuComputeApp, GpuDetails, GpuFreeMemory,
                tests::{FIRST, FakeGpus, device},
            },
            linux::KernelGpu,
        },
        write_receipt, write_report,
    },
    settings::{
        ExecutionSettings, ExternalQwenSettings, ManagedLlamaSettings, ManagedOmlxSettings,
        Settings,
    },
};
use quip_models::catalog::{
    MODEL_CATALOG, QuantFormat, QuantTier, TierFile, TierFileRole, linux_ladder, linux_setup_tier,
    mac_ladder,
};
use std::num::NonZeroU32;

/// `memory.free` of the idle RTX 4090 in the qualification.
const QUALIFIED_FREE: u64 = 24_066 * MIB;

fn mib(bytes: u64) -> f64 {
    (bytes as f64 / MIB as f64 * 10.0).round() / 10.0
}

fn ladder() -> &'static [QuantTier] {
    linux_ladder(&MODEL_CATALOG[0])
}

fn tier(id: &str) -> QuantTier {
    *ladder().iter().find(|tier| tier.id == id).unwrap()
}

fn model(id: &str, projector: ProjectorPlacement) -> VramModel {
    VramModel::for_tier(&tier(id), projector, QWEN4_B13085_OVERHEAD).unwrap()
}

/// GPU `index` of a host, an RTX 4090 with `free_bytes` free.
fn gpu_free(index: u32, free_bytes: u64) -> DeviceFree {
    let uuid = format!("GPU-{index:08x}-0000-4000-8000-000000000000");
    DeviceFree {
        label: HostFact::gpu_label(Some(index), &uuid),
        uuid,
        memory_total_mib: Some(24_564),
        free_bytes,
    }
}

fn inputs(free_bytes: u64) -> QuantizationInputs {
    gpus_inputs(vec![gpu_free(0, free_bytes)])
}

fn gpus_inputs(devices: Vec<DeviceFree>) -> QuantizationInputs {
    QuantizationInputs {
        devices,
        model_limit: 1_048_576,
        projector: ProjectorPlacement::Pinned,
        overhead: QWEN4_B13085_OVERHEAD,
        pipeline: PIPELINE_MODE,
    }
}

/// An older pin without the per-layer layout needed for splitting.
fn pinned_ladder() -> Vec<QuantTier> {
    ladder()
        .iter()
        .map(|tier| QuantTier {
            pins: linux_setup_tier(&MODEL_CATALOG[0]).pins,
            files: if tier.id == "Q4_K_M" {
                &PINNED_Q4_FILES
            } else {
                tier.files
            },
            ..*tier
        })
        .collect()
}

static PINNED_Q4_FILES: [TierFile; 2] = {
    let files = Q4_FILES;
    [
        TierFile {
            sha256: Some("00"),
            ..files[0]
        },
        files[1],
    ]
};
const Q4_FILES: [TierFile; 2] = [
    TierFile {
        role: TierFileRole::Weights,
        path: "q4.gguf",
        size: 37_308_182_816,
        gpu_resident_bytes: Some(22_676_516_352),
        mtp_bytes: 486_792_192,
        layer_layout: None,
        sha256: None,
    },
    TierFile {
        role: TierFileRole::Projector,
        path: "mmproj.gguf",
        size: 899_283_168,
        gpu_resident_bytes: Some(899_263_424),
        mtp_bytes: 0,
        layer_layout: None,
        sha256: Some("00"),
    },
];

#[test]
fn the_overhead_estimate_interpolates_its_measured_points() {
    let overhead = QWEN4_B13085_OVERHEAD;
    let mtp = 486_792_192;
    assert_eq!(overhead.bytes(4_096), 672 * MIB + mtp, "flat below 8,192");
    assert_eq!(overhead.bytes(8_192), 672 * MIB + mtp);
    assert_eq!(overhead.bytes(12_288), (672 + 895) * MIB / 2 + mtp);
    assert_eq!(overhead.bytes(32_768), 1_340 * MIB + mtp);
    // From 65,536 up: 413.8 MiB plus 0.02629 MiB per token, plus the block.
    assert_eq!(overhead.bytes(65_536), 433_900_339 + mtp + 65_536 * 27_567);
    assert_eq!(
        overhead.bytes(1_048_576),
        433_900_339 + mtp + 1_048_576 * 27_567
    );
    let mut previous = 0;
    for context in (4_096..=1_048_576).step_by(4_096) {
        let bytes = overhead.bytes(context);
        assert!(bytes >= previous, "monotonic at {context}");
        previous = bytes;
    }
    assert_eq!(
        OverheadEstimate::find("qwen4exp", overhead.backend_revision),
        Some(overhead)
    );
    assert_eq!(OverheadEstimate::find("qwen4exp", "another-build"), None);
    assert_eq!(
        OverheadEstimate::find("llama", overhead.backend_revision),
        None
    );
}

#[test]
fn the_vram_model_reproduces_the_rtx_4090_qualification() {
    let q3 = model("Q3_K_M", ProjectorPlacement::Pinned);
    // Weights as allocated, without the 464.2 MiB prediction block.
    assert_eq!(q3.weights_bytes, 17_157_345_792);
    assert_eq!(mib(q3.projector_bytes), 857.6);
    let available = available_vram(QUALIFIED_FREE);
    assert_eq!(available, 23_010 * MIB);
    // The measured ceiling.
    assert_eq!(q3.ceiling(available, 1_048_576), Some(184_320));
    assert!(q3.predict(184_320) <= available);
    // 188,416 predicts the 23,052 MiB the qualification measured, which
    // left 1,014 MiB free: below the reserve.
    assert_eq!(q3.predict(188_416).div_ceil(MIB), 23_052);
    assert!(q3.predict(188_416) > available);
    assert_eq!((QUALIFIED_FREE - q3.predict(188_416)) / MIB, 1_014);
    // The linear form of the design: V = 18,098.2 MiB + 0.02629 MiB/token.
    let linear = q3.resident_bytes() + QWEN4_B13085_OVERHEAD.base_bytes;
    assert_eq!(mib(linear), 18_098.2);
    // The model limit caps the ceiling.
    assert_eq!(q3.ceiling(available, 131_072), Some(131_072));
    assert_eq!(q3.ceiling(q3.predict(4_096) - 1, 1_048_576), None);

    let fit = q3.fit();
    assert_eq!(fit.weights_gpu_bytes, q3.weights_bytes);
    assert_eq!(fit.overhead_points.len(), 4);
    assert_eq!(fit.bytes_per_token, 27_567);
}

#[test]
fn q4_k_m_does_not_fit_the_rtx_4090_with_any_projector() {
    let available = available_vram(QUALIFIED_FREE);
    let q4 = model("Q4_K_M", ProjectorPlacement::Pinned);
    // V(8,192) = 21,626 + 858 + 672 MiB in the design's terms.
    assert_eq!(q4.predict(8_192).div_ceil(MIB), 23_156);
    assert!(q4.predict(8_192) > available);
    assert_eq!(q4.ceiling(available, 1_048_576), None);

    // A Q8 projector of about 430 MiB leaves room for about 18K tokens,
    // below the 32,768-token minimum.
    let q8 = model("Q4_K_M", ProjectorPlacement::Gpu(430 * MIB));
    assert_eq!(q8.ceiling(available, 1_048_576), Some(16_384));
    assert!(q8.predict(MINIMUM_CONTEXT) > available);

    // On the CPU the projector leaves about 34K tokens: eligible at the
    // minimum but far below the quality floor, so Q3_K_M stays the choice
    // when both tiers have pins.
    let cpu = model("Q4_K_M", ProjectorPlacement::Cpu);
    assert_eq!(cpu.ceiling(available, 1_048_576), Some(32_768));
    for projector in [ProjectorPlacement::Gpu(430 * MIB), ProjectorPlacement::Cpu] {
        let plan = plan_quantization(
            &pinned_ladder(),
            &QuantizationInputs {
                projector,
                ..inputs(QUALIFIED_FREE)
            },
        );
        assert_eq!(
            plan.chosen.as_ref().unwrap().tier,
            "Q3_K_M",
            "{projector:?}"
        );
    }
}

#[test]
fn the_qualified_gpu_plans_q3_k_m_at_its_measured_ceiling() {
    let plan = plan_quantization(ladder(), &inputs(QUALIFIED_FREE));
    assert_eq!(plan.available_bytes, 23_010 * MIB);
    let choice = plan.chosen.as_ref().unwrap();
    assert_eq!(choice.tier, "Q3_K_M");
    assert_eq!(choice.context_tokens, 184_320);
    assert_eq!(plan.candidates.len(), 2);
    let [q4, q3] = [&plan.candidates[0], &plan.candidates[1]];
    assert_eq!((q4.tier.as_str(), q4.quality_rank), ("Q4_K_M", 2));
    assert!(q4.downloadable && !q4.eligible);
    assert_eq!(q4.predicted_context_tokens, None);
    assert_eq!(
        q4.reason.as_deref(),
        Some(
            "needs 24,880 MiB of free GPU memory for a 32,768-token context with Q4_K_M \
             (weights 21,162 + projector 858 + context 1,804 + reserve 1,056); this GPU has \
             24,066 MiB free and only 24,564 MiB in total"
        )
    );
    assert!(q3.downloadable && q3.eligible);
    assert_eq!(q3.predicted_context_tokens, Some(184_320));
    assert_eq!(q3.reason, None);

    // The same for the other variant, whose files have the same layout.
    let standard = plan_quantization(linux_ladder(&MODEL_CATALOG[1]), &inputs(QUALIFIED_FREE));
    assert_eq!(standard.chosen, plan.chosen);
}

#[test]
fn a_larger_gpu_chooses_quality_where_it_fits() {
    // A hypothetical 32 GiB card with 32,000 MiB free and the same
    // coefficients: Q4_K_M at about 310K tokens and Q3_K_M at about 490K.
    let free = 32_000 * MIB;
    let plan = plan_quantization(&pinned_ladder(), &inputs(free));
    let choice = plan.chosen.as_ref().unwrap();
    assert_eq!(choice.tier, "Q4_K_M");
    assert_eq!(choice.context_tokens, 303_104);
    assert_eq!(plan.candidates[1].predicted_context_tokens, Some(487_424));
    assert_eq!(
        plan.candidates[1].reason.as_deref(),
        Some("Q3_K_M fits 487,424 tokens; Q4_K_M has higher quality and fits")
    );

    // Simulate a catalog without Q4_K_M pins. It still reports that tier.
    let mut unpinned = ladder().to_vec();
    unpinned[0].pins = None;
    let plan = plan_quantization(&unpinned, &inputs(free));
    assert_eq!(plan.chosen.as_ref().unwrap().tier, "Q3_K_M");
    assert_eq!(plan.chosen.as_ref().unwrap().context_tokens, 487_424);
    assert_eq!(
        plan.candidates[0].reason.as_deref(),
        Some("Q4_K_M would fit 303,104 tokens but is not available for download in this release")
    );

    // With room for Q4_K_M only below the floor after the margin, the
    // smaller tier wins.
    let free = 25_300 * MIB;
    let plan = plan_quantization(&pinned_ladder(), &inputs(free));
    assert_eq!(plan.chosen.as_ref().unwrap().tier, "Q3_K_M");
    let reason = plan.candidates[0].reason.clone().unwrap();
    assert!(
        reason.starts_with("Q4_K_M fits ")
            && reason.ends_with("after a 10% margin, below the 131,072-token quality floor"),
        "{reason}"
    );
}

#[test]
fn a_better_tier_must_keep_half_the_smallest_tiers_ceiling_after_the_margin() {
    let choose = |free_mib: u64| {
        let plan = plan_quantization(&pinned_ladder(), &inputs(free_mib * MIB));
        let choice = plan.chosen.as_ref().unwrap();
        (
            choice.tier.clone(),
            choice.context_tokens,
            plan.candidates[0].reason.clone(),
        )
    };
    // Q4_K_M keeps more than the 131,072-token floor after the margin, but
    // less than half of Q3_K_M's 303,104: the smaller tier holds twice the
    // context, so it wins.
    assert_eq!(
        choose(28_141),
        (
            "Q3_K_M".into(),
            339_968,
            Some(
                "Q4_K_M fits 155,648 tokens, 139,264 after a 10% margin, below half of the \
                 303,104 tokens the smallest tier keeps"
                    .into()
            )
        )
    );
    // Without the margin Q4_K_M's 184,320 tokens would be half of Q3_K_M's
    // 364,544; the 10% margin leaves 159,744, below half of 323,584.
    assert_eq!(
        choose(28_800),
        (
            "Q3_K_M".into(),
            364_544,
            Some(
                "Q4_K_M fits 184,320 tokens, 159,744 after a 10% margin, below half of the \
                 323,584 tokens the smallest tier keeps"
                    .into()
            )
        )
    );
    let q4 = model("Q4_K_M", ProjectorPlacement::Pinned);
    let available = available_vram(28_800 * MIB);
    assert_eq!(q4.ceiling(available, 1_048_576), Some(184_320));
    assert_eq!(q4.ceiling_with_margin(available, 1_048_576), Some(159_744));
    // With exactly half after the margin, the better tier wins.
    assert_eq!(choose(28_850), ("Q4_K_M".into(), 184_320, None));
}

#[test]
fn too_little_vram_fails_with_the_exact_requirement_before_any_download() {
    let plan = plan_quantization(ladder(), &inputs(14_950 * MIB));
    assert_eq!(
        plan.chosen,
        Err(NoTier::Busy {
            tier: "Q3_K_M".into(),
            requirement: "needs 20,081 MiB of free GPU memory for a 32,768-token context with \
                          Q3_K_M (weights 16,363 + projector 858 + context 1,804 + reserve \
                          1,056); this GPU has 14,950 MiB free"
                .into()
        })
    );
    assert!(plan.candidates.iter().all(|candidate| !candidate.eligible));
    // One MiB short of the requirement still fails; the requirement fits.
    let needed = 20_081 * MIB;
    assert!(
        plan_quantization(ladder(), &inputs(needed - MIB))
            .chosen
            .is_err()
    );
    let plan = plan_quantization(ladder(), &inputs(needed));
    assert_eq!(plan.chosen.unwrap().context_tokens, MINIMUM_CONTEXT);
}

#[test]
fn only_pinned_llama_tiers_are_offered_and_others_sort_without_being_chosen() {
    const MIXED_FILES: [TierFile; 2] = [
        TierFile {
            path: "mixed.gguf",
            gpu_resident_bytes: Some(14_000 * MIB),
            mtp_bytes: 0,
            ..Q4_FILES[0]
        },
        Q4_FILES[1],
    ];
    let mixed = QuantTier {
        id: "LAMQ-3.6",
        format: QuantFormat::GgufMixed {
            recipe: "sensitivity-3.6bpw",
        },
        quality_rank: 3,
        files: &MIXED_FILES,
        pins: None,
    };
    let mlx = QuantTier {
        quality_rank: 4,
        ..mac_ladder(&MODEL_CATALOG[0])[0]
    };
    // Written worst first; the plan walks them best first.
    let mut tiers = ladder().to_vec();
    tiers.reverse();
    tiers.extend([mixed, mlx]);
    let plan = plan_quantization(&tiers, &inputs(QUALIFIED_FREE));
    let order: Vec<&str> = plan
        .candidates
        .iter()
        .map(|tier| tier.tier.as_str())
        .collect();
    assert_eq!(order, ["oQ8e", "LAMQ-3.6", "Q4_K_M", "Q3_K_M"]);
    assert_eq!(plan.chosen.as_ref().unwrap().tier, "Q3_K_M");
    let mlx = &plan.candidates[0];
    assert!(
        mlx.downloadable && !mlx.eligible,
        "pinned, but not for llama.cpp"
    );
    assert_eq!(
        mlx.reason.as_deref(),
        Some("oQ8e is not a llama.cpp tier with GPU-resident byte facts")
    );
    let mixed = &plan.candidates[1];
    assert!(mixed.eligible && !mixed.downloadable);
    assert!(
        mixed
            .reason
            .as_deref()
            .unwrap()
            .ends_with("but is not available for download in this release")
    );

    // Without any pinned llama.cpp tier nothing is chosen.
    let unpinned: Vec<QuantTier> = ladder()
        .iter()
        .map(|tier| QuantTier {
            pins: None,
            ..*tier
        })
        .collect();
    let plan = plan_quantization(&unpinned, &inputs(QUALIFIED_FREE));
    assert_eq!(plan.chosen, Err(NoTier::Unpinned));
    assert_eq!(
        NoTier::Unpinned.to_string(),
        "no quantization tier of this model has download pins for llama.cpp"
    );
}

/// Synthetic `R` and `s` close to the Mac estimates.
const COST: InstanceCost = InstanceCost {
    resident_bytes: 58 * GIB,
    bytes_per_token: 45 * 1024,
    measured: true,
};

fn mac(memory_gib: u64, pinned: Option<u32>) -> InstancePlan {
    plan_mac_instances(&MacInstanceInputs {
        memory_bytes: memory_gib * GIB,
        cost: COST,
        model_limit: 1_048_576,
        pinned,
    })
}

#[test]
fn mac_instances_follow_the_memory_table() {
    assert_eq!(mac_budget(128 * GIB), 96 * GIB);
    // 128 GiB: the 64 GiB-per-instance bound allows one.
    let plan = mac(128, None);
    assert_eq!((plan.recommended, plan.instances, plan.maximum), (1, 1, 1));
    assert_eq!(plan.alternatives.len(), 2);
    assert_eq!(plan.alternatives[0].context_tokens, Some(884_736));
    assert!(!plan.alternatives[1].available);
    assert_eq!(
        plan.alternatives[1].reason.as_deref(),
        Some("this Mac's 128 GiB allow at most 1 (25% OS reserve and 64 GiB per instance)")
    );
    // 192 GiB: two copies retain the 256K window even below half the single-copy ceiling.
    let plan = mac(192, None);
    assert_eq!((plan.recommended, plan.maximum), (2, 2));
    let two = instance_context(2, mac_budget(192 * GIB), COST, 1_048_576).unwrap();
    assert_eq!(two, 323_584);
    assert_eq!(plan.alternatives[1].context_tokens, Some(two));
    // 256 GiB: a third resident copy would bring each window below 256K.
    let plan = mac(256, None);
    assert_eq!((plan.recommended, plan.maximum), (2, 3));
    assert_eq!(plan.alternatives[1].context_tokens, Some(884_736));
    let three = plan.alternatives[2].context_tokens.unwrap();
    assert_eq!(three, 139_264);
    assert!(
        plan.alternatives[2]
            .reason
            .as_deref()
            .unwrap()
            .contains("below 262,144")
    );
}

#[test]
fn the_heuristic_caps_and_pins_are_reported_not_changed() {
    // A tiny per-instance cost would allow many, but the 64 GiB-per-instance
    // bound caps the count: one at 128 GiB, sixteen at 2 TiB.
    let cheap = InstanceCost {
        resident_bytes: GIB,
        bytes_per_token: 1024,
        measured: true,
    };
    let plan = |memory_gib: u64| {
        plan_mac_instances(&MacInstanceInputs {
            memory_bytes: memory_gib * GIB,
            cost: cheap,
            model_limit: 1_048_576,
            pinned: None,
        })
    };
    assert_eq!(plan(128).recommended, 1);
    assert_eq!(plan(2_048).maximum, 16);
    assert_eq!(plan(2_048).recommended, 16);
    assert_eq!(plan(2_048).alternatives.len(), 16);
    // Below 96 GiB the profile cannot run.
    let small = plan(64);
    assert_eq!(
        (small.recommended, small.instances, small.maximum),
        (0, 0, 0)
    );
    assert!(small.reasons[0].contains("at least 96 GiB"));
    assert_eq!(
        instance_context(0, mac_budget(64 * GIB), cheap, 1_048_576),
        None
    );

    // A pin is the count the profile runs; the plan only recommends.
    let pinned = mac(256, Some(1));
    assert_eq!((pinned.recommended, pinned.instances), (2, 1));
    assert!(pinned.reasons.iter().any(|reason| reason
        == "Instances are pinned to 1, so the probe measures 1; the plan recommends 2."));
    let matching = mac(256, Some(2));
    assert_eq!(matching.instances, 2);
    assert_eq!(matching.reasons.len(), 1);

    // The default estimate is labeled as one.
    let estimated = plan_mac_instances(&MacInstanceInputs {
        memory_bytes: 128 * GIB,
        cost: QWEN4_MAC_INSTANCE_ESTIMATE,
        model_limit: 1_048_576,
        pinned: None,
    });
    assert!(estimated.reasons.iter().any(|reason| reason
        == "R (58.4 GiB) and s (45 KiB per token) are planning estimates until a probe \
            measures them."));
    assert!(!estimated.alternatives[0].measured);
}

#[test]
fn linux_runs_one_instance_with_one_slot_and_says_why() {
    let q3 = model("Q3_K_M", ProjectorPlacement::Pinned);
    let plan = plan_linux_instances(Some(&q3), Some(QUALIFIED_FREE), Some(184_320), 1);
    assert_eq!(
        (
            plan.recommended,
            plan.instances,
            plan.parallel,
            plan.maximum
        ),
        (1, 1, 1, 1)
    );
    assert_eq!(plan.reasons.len(), 3);
    assert!(plan.reasons[0].contains("One model copy uses one GPU"));
    // linux-engine measured the worker at 19,024 MiB with 5,042 MiB free.
    assert_eq!(
        plan.reasons[1],
        "A second resident copy needs 17,220 MiB of GPU memory for its weights and projector \
         alone; 5,041 MiB would remain after one copy at 32,768 tokens."
    );
    assert!(plan.reasons[2].contains("probe measures one request at a time (--parallel 1)"));
    assert!(plan.reasons[2].contains("chats can share a model copy"));
    assert_eq!(plan.alternatives[0].context_tokens, Some(184_320));
    assert!(!plan.alternatives[1].available);
    assert_eq!(
        plan.alternatives[1].reason.as_deref(),
        Some(plan.reasons[1].as_str())
    );

    let unknown = plan_linux_instances(None, None, None, 1);
    assert_eq!(unknown.instances, 1);
    assert!(!unknown.alternatives[0].available);
}

/// One copy split by layers across several GPUs is still one instance with
/// one slot, and the plan says how the copy is shaped.
#[test]
fn linux_names_one_copy_split_across_several_gpus() {
    let q3 = model("Q3_K_M", ProjectorPlacement::Pinned);
    let plan = plan_linux_instances(Some(&q3), Some(2 * QUALIFIED_FREE), Some(765_952), 2);
    assert_eq!((plan.instances, plan.parallel), (1, 1));
    assert_eq!(
        plan.reasons[0],
        "One model copy is split by layers across 2 GPUs."
    );
    assert_eq!(plan.alternatives[0].context_tokens, Some(765_952));
    assert!(plan.reasons[2].contains("probe measures one request at a time (--parallel 1)"));
    assert!(plan.reasons[2].contains("chats can share a model copy"));
}

/// A probe of one copy split across several GPUs takes longer, as its
/// ceiling is several times one GPU's; one GPU and the Mac keep their
/// texts.
#[test]
fn a_probe_split_across_several_gpus_says_it_takes_longer() {
    assert_eq!(
        probe_duration_on("llama.cpp", 2),
        "about 5 minutes, 80 seconds more if the weights are read from disk, at most 40 minutes"
    );
    assert_eq!(
        probe_duration("llama.cpp"),
        "about 2 minutes, 80 seconds more if the weights are read from disk, at most 20 minutes"
    );
    assert_eq!(
        probe_duration_on("llama.cpp", 1),
        probe_duration("llama.cpp")
    );
    assert_eq!(
        probe_duration("omlx"),
        "about 8 minutes, limit 15 minutes or 45 on a slow retry"
    );
    assert_eq!(probe_duration_on("omlx", 2), probe_duration("omlx"));
}

#[test]
fn fallback_ceilings_follow_the_host_class() {
    let mac = |gib: u64| FallbackHost::Mac {
        memory_bytes: Some(gib * GIB),
    };
    assert_eq!(conservative_fallback(mac(256), 1_048_576), 262_144);
    assert_eq!(conservative_fallback(mac(128), 1_048_576), 262_144);
    assert_eq!(conservative_fallback(mac(127), 1_048_576), 262_144);
    assert_eq!(conservative_fallback(mac(96), 1_048_576), 262_144);
    assert_eq!(
        conservative_fallback(FallbackHost::Mac { memory_bytes: None }, 1_048_576),
        131_072
    );
    assert_eq!(conservative_fallback(FallbackHost::Linux, 184_320), 32_768);
    assert_eq!(
        conservative_fallback(FallbackHost::External, 65_536),
        65_536
    );
}

#[test]
fn contexts_round_down_to_whole_steps() {
    assert_eq!(round_down(184_319), 180_224);
    assert_eq!(largest_context(1_048_576, |_| true), Some(1_048_576));
    assert_eq!(largest_context(1_048_576, |_| false), None);
    assert_eq!(largest_context(10_000, |_| true), Some(8_192));
    assert_eq!(
        largest_context(1_048_576, |context| context <= 100_000),
        Some(98_304)
    );
}

fn linux_facts() -> HostFacts {
    HostFacts {
        os: "linux".into(),
        arch: "x86_64".into(),
        platform: PlatformFacts::Linux(LinuxFacts {
            memory_total_kib: Some(64 * 1024 * 1024),
            cpu: Some("AMD Ryzen 9 7950X".into()),
            gpus: Vec::new(),
            driver: Some("595.91.07".into()),
        }),
    }
}

/// The qualification host's facts with its GPU's whole UUID, as the NVIDIA
/// kernel module lists it.
const KERNEL_UUID: &str = "GPU-0b3c56a1-8d2e-4f7a-9c11-2e5d6f708192";

fn linux_facts_with_gpu() -> HostFacts {
    let mut facts = linux_facts();
    if let PlatformFacts::Linux(linux) = &mut facts.platform {
        linux.gpus = vec![KernelGpu {
            model: "NVIDIA GeForce RTX 4090".into(),
            uuid: Some(KERNEL_UUID.into()),
        }];
    }
    facts
}

fn qualified_gpu(free_mib: u64) -> FakeGpus {
    FakeGpus {
        devices: vec![device(
            FIRST,
            "NVIDIA GeForce RTX 4090",
            "8.9",
            24_564,
            "595.91.07",
        )],
        free: vec![GpuFreeMemory {
            uuid: FIRST.into(),
            free_mib: Some(free_mib),
        }],
        ..FakeGpus::default()
    }
}

fn build(
    settings: &Settings,
    facts: &HostFacts,
    gpus: &FakeGpus,
    state: &std::path::Path,
) -> ProbePlan {
    build_beside(settings, facts, gpus, state, &|_| false)
}

/// [`build`] with `quip_process` naming Quip's own llama.cpp processes.
fn build_beside(
    settings: &Settings,
    facts: &HostFacts,
    gpus: &FakeGpus,
    state: &std::path::Path,
    quip_process: &dyn Fn(u32) -> bool,
) -> ProbePlan {
    ProbePlan::build(&PlanContext {
        settings,
        state_dir: state,
        config_dir: state,
        facts,
        gpus,
        options: EligibilityOptions::default(),
        quip_process,
    })
}

#[test]
fn the_linux_plan_limits_allocations_without_relabeling_physical_memory() {
    use crate::capacity::host::{GpuChoice, gpu::tests::SECOND};
    let directory = tempfile::tempdir().unwrap();
    let mut settings = llama_settings();
    settings.capacity.gpus = GpuChoice::budgets([(FIRST.into(), 90)].into());
    let one = build(
        &settings,
        &linux_facts(),
        &qualified_gpu(24_066),
        directory.path(),
    );
    let vram = one.prediction.vram.as_ref().unwrap();
    assert_eq!(vram.free_bytes, QUALIFIED_FREE);
    let available = (24_564 * 90 / 100 - 32) * MIB;
    assert_eq!(vram.available_bytes, available);
    let model = model("Q3_K_M", ProjectorPlacement::Pinned);
    assert_eq!(
        one.prediction.context_tokens,
        model.ceiling(available, 1_048_576)
    );
    assert!(one.prediction.context_tokens.unwrap() < 184_320);
    let busy = build(
        &settings,
        &linux_facts(),
        &qualified_gpu(20_500),
        directory.path(),
    );
    assert_eq!(
        busy.prediction.vram.unwrap().available_bytes,
        available_vram(20_500 * MIB)
    );
    settings.capacity.gpus = GpuChoice::budgets([(FIRST.into(), 100), (SECOND.into(), 75)].into());
    let pair = build(
        &settings,
        &linux_facts(),
        &listed_4090s(false),
        directory.path(),
    );
    let second = &pair.prediction.devices[1];
    assert_eq!(second.free_bytes, 24_210 * MIB);
    assert_eq!(second.available_bytes, (24_564 * 75 / 100 - 32) * MIB);
    assert!(second.predicted_bytes <= second.available_bytes);
    assert_ne!(pair.prediction.tensor_split, [20, 22]);
    assert!(pair.prediction.context_tokens.unwrap() < 933_888);
    assert!(pair.render().contains("24,564 MiB total"));
}

#[test]
fn the_linux_plan_predicts_the_qualified_decision_without_an_engine() {
    let directory = tempfile::tempdir().unwrap();
    let settings = Settings {
        execution: ExecutionSettings::ManagedLlamaCpp(ManagedLlamaSettings::default()),
        ..Settings::default()
    };
    let facts = linux_facts();
    let plan = build(&settings, &facts, &qualified_gpu(24_066), directory.path());
    assert_eq!(plan.schema, PROBE_PLAN_SCHEMA);
    assert_eq!(plan.profile, "saved");
    assert_eq!(plan.backend.as_deref(), Some("llama.cpp"));
    assert_eq!(plan.model.as_deref(), Some("qwen4-abliterated"));
    assert!(plan.eligibility.eligible, "{:?}", plan.eligibility.unmet);
    assert_eq!(
        plan.eligibility.gpu.as_ref().unwrap().free_mib,
        Some(24_066)
    );
    assert_eq!(plan.receipt.state, "missing");
    assert_eq!(plan.receipt.effective_context_tokens, Some(131_072));
    let prediction = &plan.prediction;
    assert_eq!(prediction.quantization.as_deref(), Some("Q3_K_M"));
    assert_eq!(prediction.context_tokens, Some(184_320));
    assert_eq!(
        prediction.limited_by.as_deref(),
        Some("predicted GPU memory at full offload")
    );
    assert_eq!((prediction.instances, prediction.parallel), (1, 1));
    // Unpinned, the output limit is an eighth of the predicted ceiling.
    assert_eq!(prediction.output_tokens, Some(23_040));
    assert_eq!(prediction.error, None);
    assert_eq!(prediction.quantizations.len(), 2);
    assert_eq!(prediction.instance_options.len(), 2);
    assert_eq!(plan.fallback.current, 131_072);
    assert_eq!(plan.fallback.planned, 131_072);
    assert!(plan.fallback.applies);
    assert_eq!(plan.duration.expected_seconds, 120);
    let text = plan.render();
    for expected in [
        "Capacity plan (no daemon or engine was started)",
        "Profile: llama.cpp, qwen4-abliterated (saved settings)",
        "  Eligible.",
        "  Quantization: Q3_K_M",
        "  Context: 184,320 tokens, limited by predicted GPU memory at full offload",
        "  - Q4_K_M (rank 2): needs 24,880 MiB",
        "  - Q3_K_M (rank 1): chosen, 184,320 tokens",
        "  - 2: unavailable: A second resident copy needs 17,220 MiB",
        "Duration: a probe stops the model for about 2 minutes, 80 seconds more if the \
         weights are read from disk, at most 20 minutes; --plan stops nothing",
        "Fallback without a matching receipt: 131,072 tokens, which sets this profile's ceiling \
         until a probe measures it.",
        "  An engine start with these settings uses 131,072 tokens (conservative automatic \
         limit; not measured on this host); the daemon applies changed settings when it starts.",
    ] {
        assert!(
            text.contains(expected),
            "{expected:?} missing from:\n{text}"
        );
    }

    // A context pin below the prediction limits it; one above it warns.
    let pinned = |tokens: u32| Settings {
        execution: ExecutionSettings::ManagedLlamaCpp(ManagedLlamaSettings {
            context_tokens: Some(tokens),
            ..ManagedLlamaSettings::default()
        }),
        ..Settings::default()
    };
    let plan = build(
        &pinned(65_536),
        &facts,
        &qualified_gpu(24_066),
        directory.path(),
    );
    assert_eq!(plan.prediction.context_tokens, Some(65_536));
    assert_eq!(
        plan.prediction.limited_by.as_deref(),
        Some("the context pin")
    );
    assert_eq!(plan.pins.context_tokens, Some(65_536));
    assert!(!plan.fallback.applies);
    let plan = build(
        &pinned(262_144),
        &facts,
        &qualified_gpu(24_066),
        directory.path(),
    );
    assert_eq!(plan.prediction.context_tokens, Some(184_320));
    assert!(!plan.render().contains("Estimated fit:"));
    assert!(
        plan.notes
            .iter()
            .any(|note| note.contains("above the predicted ceiling"))
    );

    // Another process holding memory lowers the prediction and is named.
    let mut busy = qualified_gpu(14_950);
    busy.apps = vec![GpuComputeApp {
        gpu_uuid: FIRST.into(),
        pid: 4_242,
        used_mib: Some(9_000),
    }];
    let plan = build(&settings, &facts, &busy, directory.path());
    assert_eq!(plan.prediction.quantization, None);
    assert!(
        plan.prediction
            .error
            .as_deref()
            .unwrap()
            .starts_with("needs 20,081 MiB of free GPU memory")
    );
    assert_eq!(
        plan.notes[0],
        "1 compute process outside Quip uses 9,000 MiB of GPU memory; the prediction uses the \
         memory free beside it."
    );
    assert!(plan.render().contains("  Cannot run: needs 20,081 MiB"));
}

/// Quip's worker in the 900-second idle window after a chat: 19,025 MiB at
/// 32,768 tokens, with 5,041 MiB left free.
const QUIP_WORKER: u32 = 31_337;

fn gpu_with_quip_worker(free_mib: u64, used_mib: Option<u64>) -> FakeGpus {
    let mut gpus = qualified_gpu(free_mib);
    gpus.apps = vec![GpuComputeApp {
        gpu_uuid: FIRST.into(),
        pid: QUIP_WORKER,
        used_mib,
    }];
    gpus
}

#[test]
fn quips_own_loaded_worker_counts_as_free_gpu_memory() {
    let directory = tempfile::tempdir().unwrap();
    let settings = Settings {
        execution: ExecutionSettings::ManagedLlamaCpp(ManagedLlamaSettings::default()),
        ..Settings::default()
    };
    let facts = linux_facts();
    let quip = |pid: u32| pid == QUIP_WORKER;
    let plan = build_beside(
        &settings,
        &facts,
        &gpu_with_quip_worker(5_041, Some(19_025)),
        directory.path(),
        &quip,
    );
    // The same decision as on the idle GPU.
    let prediction = &plan.prediction;
    assert_eq!(prediction.error, None);
    assert_eq!(prediction.quantization.as_deref(), Some("Q3_K_M"));
    assert_eq!(prediction.context_tokens, Some(184_320));
    let vram = prediction.vram.as_ref().unwrap();
    assert_eq!(vram.free_bytes, QUALIFIED_FREE);
    assert_eq!(vram.quip_worker_bytes, 19_025 * MIB);
    assert_eq!(vram.available_bytes, 23_010 * MIB);
    // Eligibility shows the GPU as it is now.
    assert_eq!(plan.eligibility.gpu.as_ref().unwrap().free_mib, Some(5_041));
    assert_eq!(
        plan.notes,
        [
            "Quip's own llama.cpp worker uses 19,025 MiB of GPU memory. A probe stops it before \
          measuring, so the prediction counts that memory as free.",
            "Estimated fit: 1 × 128K. Other GPU use, limited system RAM or a lower run limit can \
             reduce the number of concurrent chats."
        ]
    );
    let text = plan.render();
    assert!(
        text.contains(
            "  GPU memory: 24,066 MiB free with Quip's worker unloaded (5,041 MiB free now), \
             23,010 MiB available to the worker, 22,944 MiB predicted\n"
        ),
        "{text}"
    );
    assert!(!text.contains("Cannot run"), "{text}");

    // However little is free beside the worker, the GPU is not short.
    for free in [0, 1_000, 20_080] {
        let plan = build_beside(
            &settings,
            &facts,
            &gpu_with_quip_worker(free, Some(24_066 - free)),
            directory.path(),
            &quip,
        );
        assert_eq!(plan.prediction.context_tokens, Some(184_320), "{free}");
        assert!(!plan.render().contains("Cannot run"), "{free}");
    }

    // Another process beside the worker still lowers the prediction.
    let mut shared = gpu_with_quip_worker(1_000, Some(19_025));
    shared.apps.push(GpuComputeApp {
        gpu_uuid: FIRST.into(),
        pid: 4_242,
        used_mib: Some(4_041),
    });
    let plan = build_beside(&settings, &facts, &shared, directory.path(), &quip);
    assert_eq!(
        plan.prediction.vram.as_ref().unwrap().free_bytes,
        20_025 * MIB
    );
    assert!(
        plan.prediction
            .error
            .as_deref()
            .unwrap()
            .starts_with("needs 20,081 MiB of free GPU memory")
    );
    assert_eq!(
        plan.notes[1],
        "1 compute process outside Quip uses 4,041 MiB of GPU memory; the prediction uses the \
         memory free beside it."
    );

    // Without the worker's memory the plan uses what is free now and says so.
    let plan = build_beside(
        &settings,
        &facts,
        &gpu_with_quip_worker(5_041, None),
        directory.path(),
        &quip,
    );
    assert_eq!(plan.prediction.vram.as_ref().unwrap().quip_worker_bytes, 0);
    assert!(plan.prediction.error.is_some());
    assert!(plan.notes[0].starts_with(
        "Quip's own llama.cpp worker is on the GPU, but the driver does not report its memory"
    ));
}

#[test]
fn a_plan_reads_one_inventory_for_both_the_receipt_and_the_prediction() {
    use crate::capacity::host::{
        GpuInventory,
        gpu::{GpuDevice, GpuUsage},
    };
    use std::{
        io,
        sync::atomic::{AtomicUsize, Ordering},
    };
    #[derive(Default)]
    struct Inventory {
        devices: AtomicUsize,
        details: AtomicUsize,
    }
    impl GpuInventory for Inventory {
        fn devices(&self) -> io::Result<Vec<GpuDevice>> {
            assert_eq!(self.devices.fetch_add(1, Ordering::Relaxed), 0);
            Ok(qualified_gpu(24_066).devices)
        }
        fn details(&self) -> io::Result<Vec<GpuDetails>> {
            assert_eq!(self.details.fetch_add(1, Ordering::Relaxed), 0);
            Ok(Vec::new())
        }
        fn free_memory(&self) -> io::Result<Vec<GpuFreeMemory>> {
            Ok(qualified_gpu(24_066).free)
        }
        fn usage(&self) -> io::Result<Vec<GpuUsage>> {
            unreachable!()
        }
        fn compute_apps(&self) -> io::Result<Vec<GpuComputeApp>> {
            Ok(Vec::new())
        }
    }
    let state = tempfile::tempdir().unwrap();
    let facts = facts_listing(&[FIRST]);
    let settings = llama_settings();
    let receipt = receipt_on(&settings, &facts, &qualified_gpu(24_066), 180_224);
    write_receipt(state.path(), &receipt).unwrap();
    let inventory = Inventory::default();
    let plan = ProbePlan::build(&PlanContext {
        settings: &settings,
        state_dir: state.path(),
        config_dir: state.path(),
        facts: &facts,
        gpus: &inventory,
        options: EligibilityOptions::default(),
        quip_process: &|_| false,
    });
    assert_eq!(inventory.devices.load(Ordering::Relaxed), 1);
    assert_eq!(inventory.details.load(Ordering::Relaxed), 1);
    assert_eq!(plan.receipt.state, "matched");
    assert!(plan.eligibility.eligible);
    assert!(plan.prediction.error.is_none());
}

#[test]
fn a_matched_or_stale_receipt_is_explained() {
    let directory = tempfile::tempdir().unwrap();
    let settings = Settings {
        execution: ExecutionSettings::ManagedLlamaCpp(ManagedLlamaSettings::default()),
        ..Settings::default()
    };
    // Measure the same card the plan sees, independent of the test host.
    let facts = facts_listing(&[FIRST]);
    let receipt = receipt_on(&settings, &facts, &qualified_gpu(24_066), 180_224);
    assert_ne!(receipt.profile.host, crate::capacity::host_fingerprint());
    write_receipt(directory.path(), &receipt).unwrap();
    let plan = build(&settings, &facts, &qualified_gpu(24_066), directory.path());
    assert_eq!(plan.receipt.state, "matched");
    assert_eq!(plan.receipt.context_tokens, Some(180_224));
    assert_eq!(plan.receipt.measured_on.as_deref(), Some("2025-12-10"));
    assert_eq!(
        plan.receipt.explanation,
        "Measured 180,224 tokens with 1 instance on 2025-12-10."
    );
    assert!(!plan.fallback.applies);

    let stale = CapacityReceipt::new(
        CapacityProfile {
            backend_revision: "an earlier build".into(),
            ..receipt.profile.clone()
        },
        180_224,
        1_765_324_800_000,
        "test",
    );
    write_receipt(directory.path(), &stale).unwrap();
    let plan = build(&settings, &facts, &qualified_gpu(24_066), directory.path());
    assert_eq!(plan.receipt.state, "stale");
    assert_eq!(plan.receipt.changes.len(), 1);
    assert!(plan.receipt.changes[0].starts_with("backend revision an earlier build → "));
    assert!(
        plan.receipt
            .explanation
            .contains("is for another host or profile: backend revision")
    );

    // A receipt measured on this host under an earlier driver names the
    // driver as the change from the plan's facts.
    let earlier = HostFacts {
        platform: PlatformFacts::Linux(LinuxFacts {
            driver: Some("590.48.01".into()),
            ..facts.linux().unwrap().clone()
        }),
        ..facts.clone()
    };
    let measured = CapacityReceipt::new(
        CapacityProfile {
            host: fingerprint(&earlier.fingerprint_facts()),
            ..receipt.profile.clone()
        },
        180_224,
        1_765_324_800_000,
        "test",
    );
    write_receipt(directory.path(), &measured).unwrap();
    write_report(directory.path(), &report_for(&measured, &earlier)).unwrap();
    let plan = build(&settings, &facts, &qualified_gpu(24_066), directory.path());
    assert_eq!(plan.receipt.state, "stale");
    assert_eq!(plan.receipt.changes, ["driver 590.48.01 → 595.91.07"]);
    // And a receipt for this test machine's own facts is for another host.
    let local = CapacityReceipt::new(
        CapacityProfile {
            host: crate::capacity::host_fingerprint(),
            ..receipt.profile.clone()
        },
        180_224,
        1_765_324_800_000,
        "test",
    );
    write_receipt(directory.path(), &local).unwrap();
    let plan = build(&settings, &facts, &qualified_gpu(24_066), directory.path());
    assert_eq!(plan.receipt.state, "stale");
    assert_eq!(plan.receipt.changes.len(), 1);
    assert!(
        plan.receipt.changes[0].starts_with("host sha256:"),
        "{:?}",
        plan.receipt.changes
    );
}

/// The report a probe writes with `receipt`, measured on `facts`.
fn report_for(receipt: &CapacityReceipt, facts: &HostFacts) -> CapacityProbeReport {
    CapacityProbeReport {
        rows: None,
        schema_version: crate::capacity::CAPACITY_RECORD_SCHEMA_VERSION,
        run_id: "01run".into(),
        probe_version: 1,
        build: "quip 0.1.0 (0123456789ab)".into(),
        measured_at_ms: receipt.measured_at_ms,
        duration_ms: 1,
        profile: receipt.profile.clone(),
        host_facts: facts.fingerprint_facts(),
        conditions: Default::default(),
        steps: Vec::new(),
        memory_model: None,
        vram_model: None,
        decision: crate::capacity::ProbeDecision {
            context_tokens: receipt.context_tokens,
            output_tokens: 1_024,
            instances: 1,
            parallel: 1,
            quantization: Some("Q3_K_M".into()),
            ple_ssd_offload: false,
            limited_by: "free VRAM reserve".into(),
            reasons: Vec::new(),
        },
        alternatives: Vec::new(),
        quantizations: Vec::new(),
        devices: Vec::new(),
        tensor_split: Vec::new(),
        pipeline: None,
    }
}

fn mac_host(memory_gib: u64) -> HostFacts {
    HostFacts {
        os: "macos".into(),
        arch: "aarch64".into(),
        platform: PlatformFacts::Mac(MacFacts {
            model: Some("Mac17,1".into()),
            chip: Some("Apple M5 Max".into()),
            memory_bytes: Some(memory_gib * GIB),
            os_version: Some("26.2".into()),
            wired_limit_mb: Some(0),
            translated: false,
        }),
    }
}

#[test]
fn mac_automatic_alias_count_uses_the_selected_window_and_custom_reserve() {
    let host = mac_host(384);
    let mut managed = ManagedOmlxSettings::new("/opt/python".into());
    let unmeasured = |settings: &ManagedOmlxSettings| {
        CapacityTarget::omlx(settings, &host)
            .unwrap()
            .resolve_lookup(crate::capacity::ReceiptLookup::Missing)
    };
    let automatic = unmeasured(&managed);
    assert_eq!((automatic.instances, automatic.limit), (4, 262_144));
    managed.context_tokens = Some(524_288);
    assert_eq!(unmeasured(&managed).instances, 3);
    let state = tempfile::tempdir().unwrap();
    let preview = build(
        &Settings {
            execution: ExecutionSettings::ManagedOmlx(managed.clone()),
            ..Default::default()
        },
        &host,
        &FakeGpus::default(),
        state.path(),
    );
    assert_eq!(preview.prediction.instances, 3);
    assert_eq!(preview.prediction.context_tokens, Some(524_288));
    let original = CapacityTarget::omlx(&managed, &host).unwrap();
    managed.os_reserve_percent = 50;
    let smaller = CapacityTarget::omlx(&managed, &host).unwrap();
    assert_ne!(
        original.profile.backend_revision,
        smaller.profile.backend_revision
    );
    assert_eq!(unmeasured(&managed).instances, 2);
    managed.instances = NonZeroU32::new(1);
    assert_eq!(unmeasured(&managed).instances, 1);
}

#[test]
fn mac_planning_prices_each_muse_and_nano_snapshot_without_qwen_offload() {
    use quip_models::catalog::{MUSE_FAMILY, NANO_FAMILY};

    let host = mac_host(256);
    let state = tempfile::tempdir().unwrap();
    for entry in MODEL_CATALOG {
        let (kv_kib, predicted) = match entry.family {
            MUSE_FAMILY => (26, 1_048_576),
            NANO_FAMILY => (24, 303_104),
            _ => continue,
        };
        let mut managed = ManagedOmlxSettings::new("/opt/python".into());
        managed.model = entry.id.into();
        managed.qwen4_ple_ssd_offload = true;
        let target = CapacityTarget::omlx(&managed, &host).unwrap();
        assert_eq!(target.profile.instances, 3);
        assert!(!target.profile.ple_ssd_offload);
        assert_eq!(target.fallback, 262_144);
        let cost = InstanceCost::for_mac(&target, target.instances, 256 * GIB, None);
        assert!(!cost.measured);
        assert_eq!(cost.bytes_per_token, kv_kib * 1024);
        assert_eq!(
            cost.resident_bytes,
            (u64::from(entry.mac_profile.estimated_resident_memory_gib) + 2) * GIB
        );
        let preview = build(
            &Settings {
                execution: ExecutionSettings::ManagedOmlx(managed.clone()),
                ..Default::default()
            },
            &host,
            &FakeGpus::default(),
            state.path(),
        );
        assert_eq!(preview.prediction.instances, 3);
        assert_eq!(preview.prediction.context_tokens, Some(predicted));
        assert!(preview.render().contains(mac_ladder(entry)[0].id));
        assert!(!preview.render().contains("PLE SSD offload"));
        managed.instances = NonZeroU32::new(3);
        managed.context_tokens = Some(1_048_576);
        assert_eq!(
            CapacityTarget::omlx(&managed, &host).unwrap().fallback,
            predicted
        );
    }
}

#[test]
fn mac_legacy_instance_pins_keep_the_setting_but_use_the_new_limit() {
    for (gib, saved, limit, window) in [(512, 7, 6, 65_536), (384, 5, 4, 262_144)] {
        let host = mac_host(gib);
        let mut managed = ManagedOmlxSettings::new("/opt/python".into());
        managed.instances = NonZeroU32::new(saved);
        let target = CapacityTarget::omlx(&managed, &host).unwrap();
        assert_eq!(
            target.instances,
            crate::capacity::InstancePolicy::Pinned(limit)
        );
        assert_eq!(target.profile.instances, limit);
        let state = tempfile::tempdir().unwrap();
        let settings = Settings {
            execution: ExecutionSettings::ManagedOmlx(managed.clone()),
            ..Default::default()
        };
        let plan = build(&settings, &host, &FakeGpus::default(), state.path());
        assert_eq!(plan.prediction.instances, limit);
        assert_eq!(plan.pins.instances, Some(saved));
        assert_eq!(plan.fallback.current, window);
        assert_eq!(plan.fallback.planned, window);
        assert!(
            plan.prediction
                .reasons
                .iter()
                .any(|reason| reason.contains("keeps the saved count"))
        );

        let mut profile = target.profile.clone();
        profile.instances = saved;
        write_receipt(
            state.path(),
            &CapacityReceipt::new(profile, 524_288, 1_765_324_800_000, "old"),
        )
        .unwrap();
        let resolved = target.resolve(state.path());
        assert_eq!((resolved.instances, resolved.limit), (limit, window));
        assert!(resolved.ignored.is_some());
        write_receipt(
            state.path(),
            &CapacityReceipt::new(target.profile.clone(), 65_536, 1_765_324_800_001, "new"),
        )
        .unwrap();
        let resolved = target.resolve(state.path());
        assert_eq!(resolved.instances, limit);
        assert_eq!(resolved.measured.unwrap().tokens, 65_536);

        managed.os_reserve_percent = 10;
        assert_eq!(
            CapacityTarget::omlx(&managed, &host)
                .unwrap()
                .profile
                .instances,
            saved
        );
    }
}

#[test]
fn mac_plan_reports_the_memory_limit_when_a_saved_pin_is_too_large() {
    let directory = tempfile::tempdir().unwrap();
    let mut managed = ManagedOmlxSettings::new("/opt/python".into());
    managed.context_tokens = Some(786_432);
    let settings = Settings {
        execution: ExecutionSettings::ManagedOmlx(managed),
        ..Settings::default()
    };
    let plan = build(
        &settings,
        &mac_host(96),
        &FakeGpus::default(),
        directory.path(),
    );
    assert_eq!(plan.pins.context_tokens, Some(786_432));
    assert_eq!(plan.receipt.effective_context_tokens, Some(315_392));
    assert_eq!(plan.fallback.current, 315_392);
    assert_lines(
        &plan.render(),
        &[
            "Fallback without a matching receipt: 262,144 tokens for an automatic context. \
           The memory estimate limits the saved context to 315,392 tokens.",
        ],
    );
}

#[test]
fn mac_plan_prices_a_possible_resume_only_for_recent_matching_bounds() {
    use crate::capacity::{ProbeStep, ProbeStepKind, ProbeStepOutcome};
    let directory = tempfile::tempdir().unwrap();
    let host = mac_host(128);
    let managed = ManagedOmlxSettings::new("/opt/python".into());
    let target = CapacityTarget::omlx(&managed, &host).unwrap();
    let settings = Settings {
        execution: ExecutionSettings::ManagedOmlx(managed),
        ..Settings::default()
    };
    let receipt = CapacityReceipt::new(target.profile, 765_952, crate::now_ms(), "test");
    let mut report = report_for(&receipt, &host);
    report.conditions.os_reserve_percent = Some(25);
    report.conditions.others_bytes = Some(0);
    let mut pass = ProbeStep::new(ProbeStepKind::Validate, ProbeStepOutcome::Passed);
    pass.context_tokens = Some(765_952);
    pass.prompt_tokens = Some(764_928);
    pass.duration_ms = Some(546_000);
    let mut miss = ProbeStep::new(ProbeStepKind::Validate, ProbeStepOutcome::ReserveShort);
    miss.context_tokens = Some(819_200);
    miss.peak_bytes = Some(97 * GIB);
    report.steps = vec![pass, miss];
    let plan = |r: &CapacityProbeReport| {
        write_report(directory.path(), r).unwrap();
        build(&settings, &host, &FakeGpus::default(), directory.path())
    };
    let resumed = plan(&report);
    assert_eq!(resumed.duration.expected_seconds, 2 * 546);
    assert_eq!(resumed.duration.worst_seconds, 45 * 60);
    assert!(resumed.render().contains("45 minutes total"));
    report.measured_at_ms -= crate::capacity::RESUME_LIFETIME_MS;
    assert_eq!(plan(&report).duration.worst_seconds, 15 * 60);
    report.measured_at_ms = receipt.measured_at_ms;
    report.steps.pop();
    assert_eq!(plan(&report).duration.worst_seconds, 15 * 60);
}

#[test]
fn mac_external_and_unsupported_plans() {
    let directory = tempfile::tempdir().unwrap();
    let mac_facts = mac_host(128);
    let gpus = FakeGpus::default();
    // A fresh install plans the profile setup would install.
    let plan = build(&Settings::default(), &mac_facts, &gpus, directory.path());
    assert_eq!(plan.profile, "setup");
    assert_eq!(plan.backend.as_deref(), Some("omlx"));
    assert!(plan.eligibility.eligible);
    assert_eq!(plan.prediction.instances, 1);
    assert_eq!(plan.prediction.output_tokens, Some(32_768));
    // With 25% of memory withheld, the estimate is below the model limit.
    assert_eq!(plan.prediction.context_tokens, Some(872_448));
    assert_eq!(
        plan.prediction.limited_by.as_deref(),
        Some(
            "the memory budget at the estimated cost per token; the probe's 12% host reserve can lower it"
        )
    );
    assert!(!plan.prediction.upper_bound);
    assert!(
        plan.render()
            .contains("reserves 25% of unified memory for macOS")
    );
    assert!(
        plan.prediction
            .reasons
            .iter()
            .any(|reason| reason.contains("keeps 12% of memory free beside what other")),
        "{:?}",
        plan.prediction.reasons
    );
    assert!(plan.prediction.estimate.is_some());
    assert_eq!(plan.fallback.planned, 262_144);
    assert_eq!(plan.fallback.current, 262_144);
    assert!(plan.fallback.applies);
    assert_eq!(plan.duration.expected_seconds, 480);
    assert!(plan.notes[0].contains("quip setup would install"));
    let text = plan.render();
    assert!(text.contains("(the profile quip setup would install)"));
    assert!(text.contains(
        "Fallback without a matching receipt: 262,144 tokens, which sets this profile's \
         ceiling until a probe measures it.\n"
    ));
    assert_eq!(plan.duration.worst_seconds, 900);
    let json = serde_json::to_value(&plan).unwrap();
    assert_eq!(json["duration"]["expected_seconds"], 480);
    assert_eq!(json["duration"]["worst_seconds"], 900);
    assert!(text.contains(
        "Duration: about 8 minutes, 15-minute measurement limit including retries. Allow extra \
         time for running work to finish and for model shutdown and restart. --plan stops nothing.\n"
    ));
    assert!(text.contains("The probe may test a smaller context than predicted"));
    assert!(!text.contains("45 minutes"));

    let mut parallel = Settings {
        execution: ExecutionSettings::ManagedOmlx(ManagedOmlxSettings::new("/opt/python".into())),
        ..Settings::default()
    };
    parallel.capacity.plan = Some(crate::capacity::elastic::CapacityPlanSettings::rows(
        4, 131_072,
    ));
    let plan = build(&parallel, &mac_facts, &gpus, directory.path());
    assert!(
        plan.render()
            .contains("45 minutes each for capacity and concurrent requests")
    );

    assert!(!plan.render().contains("15-minute measurement limit"));
    let json = serde_json::to_value(&plan).unwrap();
    assert_eq!(json["duration"]["expected_seconds"], 2 * 20 * 60);
    assert_eq!(json["duration"]["worst_seconds"], 2 * 45 * 60);

    // A pinned count is what runs.
    let mut managed = ManagedOmlxSettings::new("/opt/python".into());
    managed.instances = NonZeroU32::new(1);
    managed.context_tokens = Some(65_536);
    let settings = Settings {
        execution: ExecutionSettings::ManagedOmlx(managed),
        ..Settings::default()
    };
    let plan = build(&settings, &mac_facts, &gpus, directory.path());
    assert_eq!(plan.pins.instances, Some(1));
    assert_eq!(plan.prediction.context_tokens, Some(65_536));
    assert!(
        plan.render()
            .contains("the saved context pin sets this profile's ceiling")
    );
    // A launch at that context stages an eighth of it for output.
    assert_eq!(plan.prediction.output_tokens, Some(8_192));
    assert_eq!(
        plan.prediction.limited_by.as_deref(),
        Some("the context pin")
    );
    assert!(!plan.prediction.upper_bound);
    assert!(
        plan.render()
            .contains("\n  Context: 65,536 tokens, limited by the context pin\n")
    );

    // Below the model limit at the estimated cost per token the context is
    // an estimate, which a measured cost can raise.
    let smaller = mac_host(96);
    let plan = build(&Settings::default(), &smaller, &gpus, directory.path());
    let tokens = plan.prediction.context_tokens.unwrap();
    assert_eq!(tokens, 315_392);
    assert_eq!(
        plan.prediction.limited_by.as_deref(),
        Some(
            "the memory budget at the estimated cost per token; the probe's 12% host reserve \
             can lower it"
        )
    );
    assert!(!plan.prediction.upper_bound);

    // External endpoints are not probed.
    let external = ExternalQwenSettings {
        context_tokens: 65_536,
        ..ExternalQwenSettings::default()
    };
    let settings = Settings {
        execution: ExecutionSettings::ExternalQwen(external),
        ..Settings::default()
    };
    let plan = build(&settings, &mac_facts, &gpus, directory.path());
    assert_eq!(plan.backend.as_deref(), Some("external"));
    assert_eq!(plan.prediction.context_tokens, Some(65_536));
    assert_eq!(plan.fallback.planned, 65_536);
    assert!(plan.render().contains(
        "\n  The next daemon start uses 65,536 tokens (configured backend limit; not measured \
         on this host).\n"
    ));

    // A Mac below the 96 GiB floor, or one whose memory is unknown, runs no
    // instance: the plan says so instead of predicting a context.
    for memory_bytes in [Some(64 * GIB), None] {
        let small = HostFacts {
            platform: PlatformFacts::Mac(MacFacts {
                memory_bytes,
                ..mac_facts.mac().unwrap().clone()
            }),
            ..mac_facts.clone()
        };
        let plan = build(&Settings::default(), &small, &gpus, directory.path());
        assert!(!plan.eligibility.eligible);
        assert_eq!(plan.prediction.instances, 0);
        assert_eq!(plan.prediction.context_tokens, None);
        assert_eq!(
            plan.prediction.error.as_deref(),
            Some("no instance of the model fits this Mac's memory")
        );
        let text = plan.render();
        assert!(text.contains("  Cannot run: no instance of the model fits this Mac's memory\n"));
        assert!(text.contains("  Managed oMLX needs at least 96 GiB of unified memory"));
    }

    // Another platform has nothing to plan.
    let other = HostFacts {
        os: "freebsd".into(),
        arch: "x86_64".into(),
        platform: PlatformFacts::Other,
    };
    let plan = build(&Settings::default(), &other, &gpus, directory.path());
    assert_eq!(plan.profile, "none");
    assert_eq!(plan.backend, None);
    assert!(!plan.eligibility.eligible);
}

#[test]
fn the_plan_never_shows_a_whole_gpu_uuid_or_host_fingerprint() {
    let directory = tempfile::tempdir().unwrap();
    let settings = Settings {
        execution: ExecutionSettings::ManagedLlamaCpp(ManagedLlamaSettings::default()),
        ..Settings::default()
    };
    let facts = linux_facts_with_gpu();
    let whole = fingerprint(&facts.fingerprint_facts());
    let plan = build(&settings, &facts, &qualified_gpu(24_066), directory.path());
    assert_eq!(plan.host.fingerprint, format!("{}…", &whole[..15]));
    let uuid = plan
        .host
        .facts
        .iter()
        .find(|fact| fact.name == "gpu.0.uuid")
        .unwrap();
    assert_eq!(
        (uuid.label.as_str(), uuid.value.as_str()),
        ("GPU UUID", "GPU-0b3c56a1…")
    );
    let json = serde_json::to_string(&plan).unwrap();
    let text = plan.render();
    for output in [&json, &text] {
        assert!(!output.contains(KERNEL_UUID), "{output}");
        assert!(!output.contains(&whole), "{output}");
        assert!(!output.contains(&whole["sha256:".len()..]), "{output}");
    }
    assert!(json.contains(r#""value":"GPU-0b3c56a1…""#), "{json}");
    assert!(text.contains("\n  GPU UUID: GPU-0b3c56a1…\n"), "{text}");
    assert!(text.contains("\n  memory: 64 GiB\n"), "{text}");
}

#[test]
fn the_json_plan_has_a_stable_shape() {
    let directory = tempfile::tempdir().unwrap();
    let settings = Settings {
        execution: ExecutionSettings::ManagedLlamaCpp(ManagedLlamaSettings::default()),
        ..Settings::default()
    };
    let plan = build(
        &settings,
        &linux_facts(),
        &qualified_gpu(24_066),
        directory.path(),
    );
    let json = serde_json::to_value(&plan).unwrap();
    let keys = |value: &serde_json::Value| -> Vec<String> {
        let mut keys: Vec<String> = value.as_object().unwrap().keys().cloned().collect();
        keys.sort();
        keys
    };
    assert_eq!(
        keys(&json),
        [
            "backend",
            "duration",
            "eligibility",
            "fallback",
            "host",
            "model",
            "notes",
            "pins",
            "prediction",
            "profile",
            "receipt",
            "schema"
        ]
    );
    assert_eq!(json["schema"], "quip-probe-plan-v1");
    assert_eq!(
        keys(&json["prediction"]),
        [
            "context_tokens",
            "error",
            "estimate",
            "instance_options",
            "instances",
            "limited_by",
            "output_tokens",
            "parallel",
            "quantization",
            "quantizations",
            "reasons",
            "upper_bound",
            "vram"
        ]
    );
    assert_eq!(
        keys(&json["receipt"]),
        [
            "changes",
            "context_tokens",
            "effective_cause",
            "effective_context_tokens",
            "explanation",
            "instances",
            "measured_on",
            "state"
        ]
    );
    assert_eq!(keys(&json["host"]), ["arch", "facts", "fingerprint", "os"]);
    assert_eq!(keys(&json["host"]["facts"][0]), ["label", "name", "value"]);
    assert_eq!(
        json["host"]["facts"][0],
        serde_json::json!({"name": "os", "label": "operating system", "value": "linux"})
    );
    assert_eq!(
        keys(&json["eligibility"]),
        ["eligible", "gpu", "notices", "unmet"]
    );
    assert_eq!(
        keys(&json["pins"]),
        [
            "context_tokens",
            "gpus",
            "instances",
            "output_tokens",
            "ple_ssd_offload",
            "quantization"
        ]
    );
    assert_eq!(json["pins"]["gpus"], "all");
    assert_eq!(
        keys(&json["prediction"]["vram"]),
        [
            "available_bytes",
            "fit",
            "free_bytes",
            "predicted_bytes",
            "quip_worker_bytes"
        ]
    );
    assert_eq!(keys(&json["fallback"]), ["applies", "current", "planned"]);
    assert_eq!(
        keys(&json["duration"]),
        ["disruption", "expected_seconds", "worst_seconds"]
    );
    assert_eq!(json["prediction"]["context_tokens"], 184_320);
    assert_eq!(json["prediction"]["quantizations"][1]["tier"], "Q3_K_M");
    assert_eq!(json["prediction"]["vram"]["fit"]["bytes_per_token"], 27_567);
}

/// The pins name `capacity.gpus` for managed llama.cpp on Linux: `all`, or
/// each chosen GPU by its index and UUID, or by UUID alone when the driver
/// does not list it. Other backends and hosts leave it out.
#[test]
fn the_linux_plan_pins_the_gpu_choice() {
    use crate::capacity::host::{
        GpuChoice,
        gpu::{
            GpuFreeMemory,
            tests::{SECOND, indexed},
        },
    };
    let directory = tempfile::tempdir().unwrap();
    let mut settings = Settings {
        execution: ExecutionSettings::ManagedLlamaCpp(ManagedLlamaSettings::default()),
        ..Settings::default()
    };
    let plan = build(
        &settings,
        &linux_facts(),
        &qualified_gpu(24_066),
        directory.path(),
    );
    assert_eq!(plan.pins.gpus, Some(PlanGpus::All));
    assert!(
        plan.render().contains("\n  GPUs: all\n"),
        "{}",
        plan.render()
    );

    let absent = "GPU-0b3c56a1-8d2e-4f7a-9c11-2e5d6f708192";
    settings.capacity.gpus = GpuChoice::listed([SECOND, absent]);
    let rtx_4090 = |uuid| device(uuid, "NVIDIA GeForce RTX 4090", "8.9", 24_564, "595.91.07");
    let gpus = FakeGpus {
        devices: vec![rtx_4090(FIRST), rtx_4090(SECOND)],
        details: Some(vec![indexed(FIRST, 0), indexed(SECOND, 1)]),
        free: vec![GpuFreeMemory {
            uuid: SECOND.into(),
            free_mib: Some(24_066),
        }],
        ..FakeGpus::default()
    };
    let plan = build(&settings, &linux_facts(), &gpus, directory.path());
    assert_eq!(
        plan.pins.gpus,
        Some(PlanGpus::Chosen(vec![
            "GPU 1 (GPU-00000002…)".into(),
            "GPU-0b3c56a1…".into(),
        ]))
    );
    assert!(
        plan.render()
            .contains("\n  GPUs: GPU 1 (GPU-00000002…) and GPU-0b3c56a1…\n"),
        "{}",
        plan.render()
    );
    let json = serde_json::to_value(&plan).unwrap();
    assert_eq!(
        json["pins"]["gpus"],
        serde_json::json!(["GPU 1 (GPU-00000002…)", "GPU-0b3c56a1…"])
    );

    // A Mac running the managed llama.cpp settings, and an external
    // endpoint, leave it out.
    let mac = HostFacts {
        os: "macos".into(),
        arch: "aarch64".into(),
        platform: PlatformFacts::Other,
    };
    let plan = build(&settings, &mac, &FakeGpus::default(), directory.path());
    assert_eq!(plan.pins.gpus, None);
    assert!(!plan.render().contains("GPUs:"));
    settings.execution = ExecutionSettings::ExternalQwen(ExternalQwenSettings::default());
    let plan = build(&settings, &linux_facts(), &gpus, directory.path());
    assert_eq!(plan.pins.gpus, None);
    assert!(
        serde_json::to_value(&plan).unwrap()["pins"]
            .get("gpus")
            .is_none()
    );
}

/// Two idle RTX 4090s, the first driving a display.
fn two_gpus() -> QuantizationInputs {
    gpus_inputs(vec![gpu_free(0, 24_066 * MIB), gpu_free(1, 24_210 * MIB)])
}

#[test]
fn cascade_prices_text_only_weights_and_six_attention_blocks_without_qwen_overhead() {
    use quip_models::catalog::{CASCADE_ID, catalog_entry};
    let entry = catalog_entry(CASCADE_ID).unwrap();
    let overhead = OverheadEstimate::find(
        entry.linux_candidate.gguf_architecture,
        entry.linux_candidate.backend_source_revision,
    )
    .unwrap();
    assert!(overhead.points.is_empty());
    assert_eq!(overhead.kv_bytes_per_attention_block * 6, 6144);
    let inputs = QuantizationInputs {
        overhead,
        ..two_gpus()
    };
    for tier in linux_ladder(entry) {
        let model = VramModel::for_tier(tier, ProjectorPlacement::Pinned, overhead).unwrap();
        assert_eq!(model.projector_bytes, 0);
        assert!(!quantization::requirement(tier, &model, 0).contains("projector"));
        assert_eq!(
            model.weights_bytes,
            match tier.id {
                "Q3_K_M" => 19_643_158_272,
                "Q4_K_M" => 24_265_012_992,
                _ => panic!("unknown Cascade tier"),
            }
        );
        let split =
            quantization::plan_for_tier(linux_ladder(entry), &inputs, &[None, None], tier.id)
                .chosen
                .unwrap()
                .split
                .unwrap();
        assert_eq!(split.devices.len(), 2);
        assert!(
            split
                .plan
                .devices
                .iter()
                .all(|device| !device.load.projector)
        );
        assert_eq!(
            split
                .plan
                .devices
                .iter()
                .map(|device| device.load.attention_blocks)
                .sum::<u32>(),
            6
        );
    }
    let mac = InstanceCost::mac_estimate(CASCADE_ID);
    assert!(!mac.measured);
    assert_eq!(mac.resident_bytes, 34 * GIB);
    assert_eq!(mac.bytes_per_token, 12 * 1024);
    assert_eq!(
        InstanceCost::mac_estimate(MODEL_CATALOG[0].id),
        QWEN4_MAC_INSTANCE_ESTIMATE
    );
}

#[test]
fn two_rtx_4090s_plan_q3_k_m_split_by_layers_at_933_888_tokens() {
    let plan = quantization::plan_for_tier(
        ladder(),
        &two_gpus(),
        &[None, None],
        linux_setup_tier(&MODEL_CATALOG[0]).id,
    );
    assert_eq!(plan.free_bytes, (24_066 + 24_210) * MIB);
    assert_eq!(plan.available_bytes, (23_010 + 23_154) * MIB);
    let choice = plan.chosen.as_ref().unwrap();
    assert_eq!(
        (choice.tier.as_str(), choice.context_tokens),
        ("Q3_K_M", 933_888)
    );
    let split = choice.split.as_ref().unwrap();
    assert_eq!(split.plan.counts, [20, 22]);
    // The split is planned on each GPU's total memory less the driver
    // allowance, 22,996 MiB, which holds the same context as the 23,010
    // MiB GPU 0 has free.
    assert_eq!(split.plan.static_ceiling, Some(933_888));
    // GPU 0 binds: one more step would need 23,021 MiB of its 23,010.
    assert_eq!(split.limited_by, Some(0));
    let devices: Vec<(&str, u64, u64, u64)> = split
        .devices
        .iter()
        .map(|device| {
            (
                device.label.as_str(),
                device.free_bytes / MIB,
                device.available_bytes / MIB,
                mib(device.predicted_bytes).round() as u64,
            )
        })
        .collect();
    assert_eq!(
        devices,
        [
            ("GPU 0 (GPU-00000000…)", 24_066, 23_010, 22_964),
            ("GPU 1 (GPU-00000001…)", 24_210, 23_154, 21_962),
        ]
    );
    assert_eq!(
        choice.predicted_bytes,
        split
            .devices
            .iter()
            .map(|device| device.predicted_bytes)
            .sum::<u64>()
    );
    let next = split.plan.devices[0].load;
    assert_eq!(
        (choice.model.predict_device(
            linux_setup_tier(&MODEL_CATALOG[0])
                .file(TierFileRole::Weights)
                .unwrap()
                .layer_layout
                .unwrap(),
            &next,
            937_984
        ) as f64
            / MIB as f64)
            .round(),
        23_021.0
    );

    let q4 = &plan.candidates[0];
    assert!(q4.eligible && q4.downloadable);
    assert_eq!(q4.predicted_context_tokens, Some(757_760));
    assert_eq!(
        q4.reason.as_deref(),
        Some("Q4_K_M fits 757,760 tokens on 2 GPUs. This plan uses Q3_K_M")
    );
    assert_eq!(plan.candidates[1].reason, None);

    // An unrestricted comparison prefers Q4 on the pair. Setup remains Q3.
    for entry in MODEL_CATALOG
        .iter()
        .filter(|entry| entry.family == quip_models::catalog::QWEN4_FAMILY)
    {
        let best = plan_quantization(linux_ladder(entry), &two_gpus())
            .chosen
            .unwrap();
        assert_eq!(
            (best.tier.as_str(), best.context_tokens),
            ("Q4_K_M", 757_760)
        );
        assert_eq!(linux_setup_tier(entry).id, "Q3_K_M");
        let fixed = quantization::plan_for_tier(
            linux_ladder(entry),
            &inputs(QUALIFIED_FREE),
            &[None],
            "Q4_K_M",
        );
        assert!(matches!(fixed.chosen, Err(NoTier::Unfit{tier,..}) if tier=="Q4_K_M"));
        assert!(fixed.candidates[1].eligible);
    }

    // With pipeline parallelism the same split holds less.
    let on = quantization::plan_for_tier(
        ladder(),
        &QuantizationInputs {
            pipeline: PipelineMode::On,
            ..two_gpus()
        },
        &[None, None],
        "Q3_K_M",
    );
    let on = on.chosen.unwrap();
    assert_eq!(on.split.unwrap().plan.counts, [20, 22]);
    assert_eq!(on.context_tokens, 880_640);
}

#[test]
fn the_fixed_tier_distinguishes_a_busy_card_from_an_impossible_allocation() {
    let mut one = inputs(QUALIFIED_FREE);
    let check = |inputs: &QuantizationInputs, limit| {
        quantization::plan_for_tier(ladder(), inputs, &[limit], "Q4_K_M")
            .chosen
            .unwrap_err()
    };
    assert!(matches!(check(&one, None), NoTier::Unfit { .. }));
    one.devices[0].memory_total_mib = Some(32_768);
    assert!(matches!(check(&one, None), NoTier::Busy { .. }));
    assert!(matches!(check(&one, Some(20_000)), NoTier::Unfit { .. }));
    one.devices[0].memory_total_mib = None;
    assert!(matches!(check(&one, None), NoTier::Busy { .. }));
}

#[test]
fn a_split_needs_each_tiers_layer_layout() {
    // The fixture's pinned Q4_K_M records no layer layout, so it cannot be
    // split; with the catalog's layout it wins on two GPUs.
    let plan = plan_quantization(&pinned_ladder(), &two_gpus());
    assert_eq!(plan.chosen.as_ref().unwrap().tier, "Q3_K_M");
    let q4 = &plan.candidates[0];
    assert!(q4.downloadable && !q4.eligible);
    assert_eq!(
        q4.reason.as_deref(),
        Some("Q4_K_M has no per-layer sizes for a split")
    );
    // One GPU needs no layout.
    let one = plan_quantization(&pinned_ladder(), &inputs(32_000 * MIB));
    assert_eq!(one.chosen.unwrap().tier, "Q4_K_M");
    // When the only pinned tier has no layout, no free memory helps, and
    // the refusal reads like the other requirements, after the tier.
    let only_q4: Vec<QuantTier> = pinned_ladder()
        .into_iter()
        .filter(|tier| tier.id == "Q4_K_M")
        .collect();
    assert_eq!(
        plan_quantization(&only_q4, &two_gpus()).chosen,
        Err(NoTier::Unfit {
            tier: "Q4_K_M".into(),
            requirement: "needs per-layer sizes for a split across 2 GPUs with Q4_K_M, which \
                          this release does not have"
                .into()
        })
    );

    let laid_out: Vec<QuantTier> = pinned_ladder()
        .into_iter()
        .map(|tier| {
            if tier.id != "Q4_K_M" {
                return tier;
            }
            let files: Vec<TierFile> = tier
                .files
                .iter()
                .map(|file| TierFile {
                    layer_layout: self::tier("Q4_K_M")
                        .file(file.role)
                        .and_then(|file| file.layer_layout),
                    ..*file
                })
                .collect();
            QuantTier {
                files: Box::leak(files.into_boxed_slice()),
                ..tier
            }
        })
        .collect();
    let plan = plan_quantization(&laid_out, &two_gpus());
    let choice = plan.chosen.as_ref().unwrap();
    assert_eq!(
        (choice.tier.as_str(), choice.context_tokens),
        ("Q4_K_M", 757_760)
    );
    assert_eq!(choice.split.as_ref().unwrap().plan.counts, [20, 22]);
    assert_eq!(
        plan.candidates[1].reason.as_deref(),
        Some("Q3_K_M fits 933,888 tokens on 2 GPUs; Q4_K_M has higher quality and fits")
    );
}

#[test]
fn a_split_that_cannot_hold_the_minimum_names_the_gpu_that_misses_it_most() {
    // GPU 1 is busy: its share needs its free memory.
    let busy = plan_quantization(
        ladder(),
        &gpus_inputs(vec![gpu_free(0, 24_066 * MIB), gpu_free(1, 9_872 * MIB)]),
    );
    assert_eq!(
        busy.chosen,
        Err(NoTier::BusyShare {
            tier: "Q3_K_M".into(),
            gpu: "GPU 1 (GPU-00000001…)".into(),
            need_mib: 10_393,
            requirement: "needs 10,393 MiB of free memory on GPU 1 (GPU-00000001…) for its \
                          share of a 32,768-token context with Q3_K_M; it has 9,872 MiB free"
                .into()
        })
    );
    assert!(busy.candidates.iter().all(|candidate| !candidate.eligible));
    // With 10,393 MiB free it holds the minimum.
    let enough = plan_quantization(
        ladder(),
        &gpus_inputs(vec![gpu_free(0, 24_066 * MIB), gpu_free(1, 10_393 * MIB)]),
    );
    assert_eq!(
        enough.chosen.unwrap().context_tokens,
        MINIMUM_CONTEXT,
        "the busy GPU binds"
    );

    // Two 8 GiB cards cannot hold the model by size, so no split fits.
    let mut small = gpus_inputs(vec![gpu_free(0, 8_000 * MIB), gpu_free(1, 8_000 * MIB)]);
    for device in &mut small.devices {
        device.memory_total_mib = Some(8_192);
    }
    let small = plan_quantization(ladder(), &small);
    // No free memory would help, so the refusal is not one to wait out.
    assert_eq!(
        small.chosen,
        Err(NoTier::Unfit {
            tier: "Q3_K_M".into(),
            requirement: "needs 12,279 MiB of memory on GPU 0 (GPU-00000000…) for its share of \
                          a 32,768-token context with Q3_K_M, more than its 8,192 MiB in total"
                .into()
        })
    );
}

#[test]
fn a_split_needs_every_gpus_total_memory() {
    // nvidia-smi reports `[N/A]` for GPU 1's total: the split it would be
    // planned from is unknown, never a 0 MiB card.
    let mut unknown = two_gpus();
    unknown.devices[1].memory_total_mib = None;
    let plan = plan_quantization(ladder(), &unknown);
    let requirement = |tier: &str| {
        format!(
            "needs the total memory of GPU 1 (GPU-00000001…) to plan a split across 2 GPUs \
             with {tier}, which nvidia-smi does not report"
        )
    };
    assert_eq!(
        plan.chosen,
        Err(NoTier::Unfit {
            tier: "Q3_K_M".into(),
            requirement: requirement("Q3_K_M"),
        })
    );
    for candidate in &plan.candidates {
        assert!(!candidate.eligible);
        assert_eq!(
            candidate.reason.as_deref(),
            Some(requirement(&candidate.tier).as_str())
        );
    }
    // A tier without a layout still says that first.
    let plan = plan_quantization(&pinned_ladder(), &unknown);
    assert_eq!(
        plan.candidates[0].reason.as_deref(),
        Some("Q4_K_M has no per-layer sizes for a split")
    );

    // One GPU does not read its total.
    let mut one = inputs(QUALIFIED_FREE);
    one.devices[0].memory_total_mib = None;
    assert_eq!(
        plan_quantization(ladder(), &one).chosen,
        plan_quantization(ladder(), &inputs(QUALIFIED_FREE)).chosen
    );
}

#[test]
fn three_rtx_4090s_reach_the_model_limit_without_a_binding_gpu() {
    let three = gpus_inputs(vec![
        gpu_free(0, 24_066 * MIB),
        gpu_free(1, 24_210 * MIB),
        gpu_free(2, 24_210 * MIB),
    ]);
    let choice = plan_quantization(ladder(), &three).chosen.unwrap();
    assert_eq!(choice.context_tokens, 1_048_576);
    let split = choice.split.unwrap();
    assert_eq!(split.plan.counts.iter().sum::<u32>(), 42);
    assert_eq!(split.limited_by, None, "the model limit stops it");
    assert!(
        split
            .devices
            .iter()
            .all(|device| device.predicted_bytes <= device.available_bytes)
    );
}

/// Two idle RTX 4090s as `nvidia-smi` lists them, GPU 0 driving a display,
/// and with `third` a GTX 1080 that cannot run the model.
fn listed_4090s(third: bool) -> FakeGpus {
    use crate::capacity::host::gpu::{
        ComputeMode,
        tests::{SECOND, THIRD, indexed},
    };
    let rtx_4090 = |uuid| device(uuid, "NVIDIA GeForce RTX 4090", "8.9", 24_564, "595.91.07");
    let free = |uuid: &str, mib| GpuFreeMemory {
        uuid: uuid.into(),
        free_mib: Some(mib),
    };
    let mut gpus = FakeGpus {
        devices: vec![rtx_4090(FIRST), rtx_4090(SECOND)],
        details: Some(vec![
            GpuDetails {
                display_active: Some(true),
                compute_mode: Some(ComputeMode::Default),
                ..indexed(FIRST, 0)
            },
            indexed(SECOND, 1),
        ]),
        free: vec![free(FIRST, 24_066), free(SECOND, 24_210)],
        ..FakeGpus::default()
    };
    if third {
        gpus.devices.push(device(
            THIRD,
            "NVIDIA GeForce GTX 1080",
            "6.1",
            8_192,
            "595.91.07",
        ));
        gpus.details.as_mut().unwrap().push(indexed(THIRD, 2));
        gpus.free.push(free(THIRD, 8_000));
    }
    gpus
}

fn llama_settings() -> Settings {
    Settings {
        execution: ExecutionSettings::ManagedLlamaCpp(ManagedLlamaSettings::default()),
        ..Settings::default()
    }
}

/// Asserts that `text` holds every line of `expected`.
fn assert_lines(text: &str, expected: &[&str]) {
    for line in expected {
        assert!(
            text.contains(&format!("\n{line}\n")),
            "{line:?} missing from:\n{text}"
        );
    }
}

#[test]
fn ordinary_chat_estimates_follow_gpu_caps_and_the_effective_window() {
    use crate::capacity::host::{GpuChoice, gpu::tests::SECOND};

    let directory = tempfile::tempdir().unwrap();
    let cards = listed_4090s(false);
    for (percent, pin, mix) in [
        (100, None, "2 × 256K + 1 × 128K or 5 × 128K"),
        (75, None, "2 × 256K or 3 × 128K"),
        (100, Some(131_072), "5 × 128K"),
    ] {
        let mut settings = llama_settings();
        settings.capacity.gpus =
            GpuChoice::budgets([(FIRST.into(), percent), (SECOND.into(), percent)].into());
        let ExecutionSettings::ManagedLlamaCpp(managed) = &mut settings.execution else {
            unreachable!()
        };
        managed.context_tokens = pin;
        let plan = build(&settings, &linux_facts(), &cards, directory.path());
        assert_eq!(
            (plan.prediction.instances, plan.prediction.parallel),
            (1, 1)
        );
        let note = format!(
            "Estimated fit: {mix}. Other GPU use, limited system RAM or a lower run limit can reduce the number of concurrent chats."
        );
        let text = plan.render();
        assert_eq!(text.matches("Estimated fit:").count(), 1, "{text}");
        assert!(text.contains(&note), "{text}");
        let json = serde_json::to_value(&plan).unwrap();
        assert!(json["notes"].as_array().unwrap().iter().any(|n| n == &note));
    }
    // A plan may cache GPU inventory but must not manufacture a measurement.
    let files = std::fs::read_dir(directory.path().join("capacity"))
        .unwrap()
        .map(|entry| entry.unwrap().file_name())
        .collect::<Vec<_>>();
    assert_eq!(files, ["gpus.json"]);
}

#[test]
fn the_packing_estimate_uses_the_measured_limit_below_a_context_pin() {
    use crate::capacity::{host::gpu::tests::SECOND, receipt_path};

    let directory = tempfile::tempdir().unwrap();
    let facts = facts_listing(&[FIRST, SECOND]);
    let cards = listed_4090s(false);
    let mut settings = llama_settings();
    let ExecutionSettings::ManagedLlamaCpp(managed) = &mut settings.execution else {
        unreachable!()
    };
    managed.context_tokens = Some(262_144);
    let receipt = receipt_on(&settings, &facts, &cards, 131_072);
    write_receipt(directory.path(), &receipt).unwrap();
    let path = receipt_path(directory.path(), &receipt.profile);
    let before = std::fs::read(&path).unwrap();

    let plan = build(&settings, &facts, &cards, directory.path());
    assert_eq!(plan.receipt.state, "matched");
    assert_eq!(plan.receipt.effective_context_tokens, Some(131_072));
    assert_eq!(plan.prediction.context_tokens, Some(262_144));
    let text = plan.render();
    assert_eq!(text.matches("Estimated fit:").count(), 1, "{text}");
    assert!(
        text.contains("Estimated fit: 2 × 256K + 1 × 128K or 5 × 128K."),
        "{text}"
    );
    assert_eq!(std::fs::read(path).unwrap(), before);
}

#[test]
fn unqualified_and_partially_offloaded_plans_omit_chat_estimates() {
    let directory = tempfile::tempdir().unwrap();
    let mut settings = llama_settings();
    settings.capacity.allow_partial_offload = true;
    let partial = build(
        &settings,
        &linux_facts(),
        &listed_4090s(false),
        directory.path(),
    );
    assert!(partial.eligibility.eligible);
    assert!(!partial.render().contains("Estimated fit:"));

    let mut mixed = listed_4090s(false);
    mixed.devices[1].driver = Some("600.12.01".into());
    let mismatch = build(&llama_settings(), &linux_facts(), &mixed, directory.path());
    assert!(!mismatch.render().contains("Estimated fit:"));

    let mut cards = qualified_gpu(24_066);
    cards.devices[0].name = "NVIDIA GeForce RTX 4090 Custom".into();
    let plan = ProbePlan::build(&PlanContext {
        settings: &llama_settings(),
        state_dir: directory.path(),
        config_dir: directory.path(),
        facts: &linux_facts(),
        gpus: &cards,
        options: EligibilityOptions {
            allow_unqualified_gpu: true,
        },
        quip_process: &|_| false,
    });
    assert!(plan.eligibility.gpu.as_ref().unwrap().unqualified);
    assert!(!plan.render().contains("Estimated fit:"));
}

/// Two RTX 4090s split the model by layers: the plan names each GPU's
/// layers, the GPU whose memory binds, each GPU's memory, the tensor split
/// and the longer probe, and its JSON carries the same per GPU.
#[test]
fn a_plan_on_two_rtx_4090s_names_each_gpus_share() {
    let directory = tempfile::tempdir().unwrap();
    let plan = build(
        &llama_settings(),
        &linux_facts(),
        &listed_4090s(false),
        directory.path(),
    );
    assert_eq!(plan.prediction.context_tokens, Some(933_888));
    assert_eq!(
        plan.prediction.limited_by.as_deref(),
        Some("GPU 0's memory")
    );
    assert_eq!(
        (plan.duration.expected_seconds, plan.duration.worst_seconds),
        (300, 2_400)
    );
    let text = plan.render();
    assert_lines(
        &text,
        &[
            "  GPU 0 (GPU-00000001…): NVIDIA GeForce RTX 4090, 24,564 MiB total, 24,066 MiB \
             free; CUDA0, layers 0–19 and the vision projector",
            "  GPU 1 (GPU-00000002…): NVIDIA GeForce RTX 4090, 24,564 MiB total, 24,210 MiB \
             free; CUDA1, layers 20–39 and the output layer",
            "  Notice: Quip splits the model across 2 GPUs: GPU 0 (GPU-00000001…) and GPU 1 \
             (GPU-00000002…).",
            "  GPUs: all",
            "  Context: 933,888 tokens, limited by GPU 0's memory",
            "  Probe setup: 1 model copy, 1 request at a time",
            "  GPU memory per GPU, at 933,888 tokens:",
            "  - GPU 0: 24,066 MiB free, 23,010 MiB available to the worker, 22,964 MiB \
             predicted",
            "  - GPU 1: 24,210 MiB free, 23,154 MiB available to the worker, 21,962 MiB \
             predicted",
            "  Tensor split: 20, 22 of 42 llama.cpp layer slots; pipeline parallelism off",
            "  - Q3_K_M (rank 1): chosen, 933,888 tokens",
            "  One model copy is split by layers across 2 GPUs.",
            "  Coefficients: planning estimate from the RTX 4090 qualification of 2026-12-09, \
             with per-GPU shares from the GGUF layer sizes and the two-GPU qualification of \
             2026-12-12; a probe measures them.",
            "Duration: a probe stops the model for about 5 minutes, 80 seconds more if the \
             weights are read from disk, at most 40 minutes; --plan stops nothing",
        ],
    );
    // The one-GPU lines give way to the per-GPU ones.
    assert!(!text.contains("\n  GPU: "), "{text}");
    assert!(!text.contains("\n  GPU memory: "), "{text}");

    let json = serde_json::to_value(&plan).unwrap();
    assert_eq!(json["duration"]["expected_seconds"], 300);
    assert_eq!(json["duration"]["worst_seconds"], 2_400);
    assert_eq!(
        json["eligibility"]["gpus"][0],
        serde_json::json!({
            "index": 0,
            "label": "GPU 0 (GPU-00000001…)",
            "name": "NVIDIA GeForce RTX 4090",
            "memory_total_mib": 24_564,
            "free_mib": 24_066,
            "eligible": true,
            "reason": null,
            "used": true,
            "cuda_index": 0,
            "layers": [0, 19],
            "projector": true,
            "output": false,
        })
    );
    assert_eq!(
        json["eligibility"]["gpus"][1]["layers"],
        serde_json::json!([20, 39])
    );
    assert_eq!(json["eligibility"]["gpus"][1]["output"], true);
    let prediction = &json["prediction"];
    assert_eq!(prediction["tensor_split"], serde_json::json!([20, 22]));
    assert_eq!(prediction["pipeline"], "off");
    assert_eq!(
        prediction["devices"][1],
        serde_json::json!({
            "cuda_index": 1,
            "label": "GPU 1 (GPU-00000002…)",
            "free_bytes": 24_210 * MIB,
            "available_bytes": 23_154 * MIB,
            "predicted_bytes": plan.prediction.devices[1].predicted_bytes,
        })
    );
    assert_eq!(
        plan.prediction.vram.as_ref().unwrap().predicted_bytes,
        Some(
            plan.prediction
                .devices
                .iter()
                .map(|device| device.predicted_bytes)
                .sum()
        )
    );

    // A context pin below the ceiling predicts each GPU's share there.
    let mut pinned = llama_settings();
    if let ExecutionSettings::ManagedLlamaCpp(managed) = &mut pinned.execution {
        managed.context_tokens = Some(262_144);
    }
    let plan = build(
        &pinned,
        &linux_facts(),
        &listed_4090s(false),
        directory.path(),
    );
    assert_eq!(
        plan.prediction.limited_by.as_deref(),
        Some("the context pin")
    );
    assert!(
        plan.render()
            .contains("\n  GPU memory per GPU, at 262,144 tokens:\n")
    );
    assert!(
        plan.prediction
            .devices
            .iter()
            .all(|device| device.predicted_bytes < device.available_bytes - 4_000 * MIB)
    );
}

/// Under partial offload a start leaves the split to llama.cpp's fit, so
/// the plan says its per-GPU layers are the full-offload split a probe
/// measures; one GPU has no split to qualify.
#[test]
fn a_split_plan_under_partial_offload_says_its_layers_are_what_a_probe_measures() {
    let directory = tempfile::tempdir().unwrap();
    let note = "Note: With allow_partial_offload, an engine start leaves each GPU's layers to \
                llama.cpp's fit, which can put part of the model on the CPU; the layers and \
                tensor split above are the full-offload split a probe measures.";
    let mut settings = llama_settings();
    let plan = build(
        &settings,
        &linux_facts(),
        &listed_4090s(false),
        directory.path(),
    );
    assert!(!plan.render().contains(note));
    settings.capacity.allow_partial_offload = true;
    let plan = build(
        &settings,
        &linux_facts(),
        &listed_4090s(false),
        directory.path(),
    );
    assert_eq!(plan.prediction.tensor_split, [20, 22]);
    assert_lines(&plan.render(), &[note]);
    let plan = build(
        &settings,
        &linux_facts_with_gpu(),
        &qualified_gpu(24_066),
        directory.path(),
    );
    assert!(!plan.render().contains(note));
}

/// A third GPU that cannot run the model is listed with its reason; one
/// left out of `capacity.gpus` is listed as not chosen, and the GPU the
/// model uses alone holds every layer in the one-GPU prediction.
#[test]
fn a_plan_lists_every_gpu_and_why_each_unused_one_is_not_used() {
    use crate::capacity::host::{GpuChoice, gpu::tests::SECOND};
    let directory = tempfile::tempdir().unwrap();
    let plan = build(
        &llama_settings(),
        &linux_facts(),
        &listed_4090s(true),
        directory.path(),
    );
    assert_eq!(plan.prediction.context_tokens, Some(933_888));
    assert_lines(
        &plan.render(),
        &[
            "  GPU 2 (GPU-00000003…): NVIDIA GeForce GTX 1080, 8,192 MiB total, 8,000 MiB free; \
           not used, compute 6.1, needs 8.9",
        ],
    );
    let json = serde_json::to_value(&plan).unwrap();
    let third = &json["eligibility"]["gpus"][2];
    assert_eq!(third["eligible"], false);
    assert_eq!(third["used"], false);
    assert_eq!(third["reason"], "compute 6.1, needs 8.9");
    assert_eq!(third["cuda_index"], serde_json::Value::Null);

    let mut settings = llama_settings();
    settings.capacity.gpus = GpuChoice::listed([SECOND]);
    let plan = build(
        &settings,
        &linux_facts(),
        &listed_4090s(false),
        directory.path(),
    );
    let text = plan.render();
    assert_lines(
        &text,
        &[
            "  GPU 0 (GPU-00000001…): NVIDIA GeForce RTX 4090, 24,564 MiB total, 24,066 MiB \
             free; not used, it is not chosen in capacity.gpus",
            "  GPU 1 (GPU-00000002…): NVIDIA GeForce RTX 4090, 24,564 MiB total, 24,210 MiB \
             free; CUDA0, every layer, the vision projector and the output layer",
            "  GPUs: GPU 1 (GPU-00000002…)",
            "  Context: 188,416 tokens, limited by predicted GPU memory at full offload",
            "Duration: a probe stops the model for about 2 minutes, 80 seconds more if the \
             weights are read from disk, at most 20 minutes; --plan stops nothing",
        ],
    );
    assert!(text.contains("\n  GPU memory: 24,210 MiB free, "), "{text}");
    let json = serde_json::to_value(&plan).unwrap();
    assert_eq!(json["eligibility"]["gpus"][0]["eligible"], true);
    assert_eq!(
        json["eligibility"]["gpus"][1]["layers"],
        serde_json::Value::Null
    );
    assert_eq!(json["eligibility"]["gpus"][1]["projector"], true);
    for field in ["devices", "tensor_split", "pipeline"] {
        assert!(json["prediction"].get(field).is_none(), "{field}");
    }
}

#[test]
fn a_plan_preserves_a_positive_limit_even_when_the_gpu_cannot_join_the_split() {
    use crate::capacity::host::{GpuChoice, gpu::tests::SECOND};
    let directory = tempfile::tempdir().unwrap();
    let mut settings = llama_settings();
    settings.capacity.gpus = GpuChoice::budgets([(FIRST.into(), 1), (SECOND.into(), 100)].into());
    let plan = build(
        &settings,
        &linux_facts(),
        &listed_4090s(false),
        directory.path(),
    );
    let text = plan.render();
    assert!(text.contains("GPU 0 (GPU-00000001…) up to 1%"), "{text}");
    assert!(
        text.contains("1% VRAM limit is too small for a split"),
        "{text}"
    );
    assert!(!text.contains("not chosen"), "{text}");
    let json = serde_json::to_value(&plan).unwrap();
    let rows = &json["eligibility"]["gpus"];
    assert_eq!(rows[0]["eligible"], true);
    assert_eq!(rows[0]["used"], false);
    assert_eq!(rows[1]["cuda_index"], 0);
    assert_eq!(plan.prediction.context_tokens, Some(188_416));
    assert_eq!(plan.fallback.current, 131_072);
}

/// One listed GPU keeps the one-GPU plan: no per-GPU lines or fields.
#[test]
fn a_plan_on_one_gpu_has_no_per_gpu_lines_or_fields() {
    let directory = tempfile::tempdir().unwrap();
    let plan = build(
        &llama_settings(),
        &linux_facts(),
        &qualified_gpu(24_066),
        directory.path(),
    );
    let text = plan.render();
    assert!(text.contains("\n  GPU: NVIDIA GeForce RTX 4090, 24,564 MiB total, 24,066 MiB free\n"));
    assert!(!text.contains("GPU memory per GPU"), "{text}");
    assert!(!text.contains("Tensor split"), "{text}");
    assert!(!text.contains("per-GPU shares"), "{text}");
    let json = serde_json::to_value(&plan).unwrap();
    assert!(json["eligibility"].get("gpus").is_none());
    for field in ["devices", "tensor_split", "pipeline"] {
        assert!(json["prediction"].get(field).is_none(), "{field}");
    }
}

/// Quip's worker on both GPUs counts as free on each, and a GPU too busy
/// for its share is named, with no layers until a tier fits.
#[test]
fn a_split_plan_frees_quips_worker_on_each_gpu_and_names_a_busy_one() {
    use crate::capacity::host::gpu::tests::SECOND;
    let directory = tempfile::tempdir().unwrap();
    let mut gpus = listed_4090s(false);
    gpus.free = vec![
        GpuFreeMemory {
            uuid: FIRST.into(),
            free_mib: Some(4_066),
        },
        GpuFreeMemory {
            uuid: SECOND.into(),
            free_mib: Some(4_210),
        },
    ];
    gpus.apps = [FIRST, SECOND]
        .into_iter()
        .map(|uuid| GpuComputeApp {
            gpu_uuid: uuid.into(),
            pid: QUIP_WORKER,
            used_mib: Some(20_000),
        })
        .collect();
    let quip = |pid: u32| pid == QUIP_WORKER;
    let plan = build_beside(
        &llama_settings(),
        &linux_facts(),
        &gpus,
        directory.path(),
        &quip,
    );
    assert_eq!(plan.prediction.context_tokens, Some(933_888));
    assert_eq!(
        plan.notes,
        [
            "Quip's own llama.cpp worker uses 40,000 MiB of GPU memory. A probe stops it before \
          measuring, so the prediction counts that memory as free.",
            "Estimated fit: 2 × 256K + 1 × 128K or 5 × 128K. Other GPU use, limited system RAM or a lower run limit can \
             reduce the number of concurrent chats."
        ]
    );
    assert_lines(
        &plan.render(),
        &[
            "  - GPU 1: 24,210 MiB free with Quip's worker unloaded (4,210 MiB free now), 23,154 \
           MiB available to the worker, 21,962 MiB predicted",
        ],
    );
    assert_eq!(plan.prediction.devices[0].quip_worker_bytes, 20_000 * MIB);

    // Another job on GPU 1 leaves too little for its share.
    let mut busy = listed_4090s(false);
    busy.free[1].free_mib = Some(9_872);
    busy.apps = vec![GpuComputeApp {
        gpu_uuid: SECOND.into(),
        pid: 4_242,
        used_mib: Some(14_000),
    }];
    let plan = build(&llama_settings(), &linux_facts(), &busy, directory.path());
    assert_eq!(
        plan.prediction.error.as_deref(),
        Some(
            "needs 10,393 MiB of free memory on GPU 1 (GPU-00000002…) for its share of a \
             32,768-token context with Q3_K_M; it has 9,872 MiB free"
        )
    );
    assert_eq!(
        plan.notes,
        [
            "1 compute process outside Quip uses 14,000 MiB of GPU memory; the prediction uses \
          the memory free beside it."
        ]
    );
    assert_lines(
        &plan.render(),
        &[
            "  GPU 1 (GPU-00000002…): NVIDIA GeForce RTX 4090, 24,564 MiB total, 9,872 MiB free; \
           CUDA1",
        ],
    );
}

/// The plan's effective ceiling follows what a launch makes of earlier
/// measurements: one of this very profile is restored.
#[test]
fn a_plan_restores_an_earlier_measurement_of_its_profile() {
    use crate::capacity::{
        host::{GpuChoice, GpuFacts, GpuSetFacts},
        validations::record_validation,
    };
    let directory = tempfile::tempdir().unwrap();
    let settings = llama_settings();
    let facts = linux_facts();
    let gpus = listed_4090s(false);
    let detected = GpuSetFacts::detect(
        directory.path(),
        &facts,
        &gpus,
        EligibilityOptions::default(),
        &GpuChoice::All,
    )
    .unwrap();
    let target = CapacityTarget::for_installation_on(
        &settings,
        directory.path(),
        &facts,
        &GpuFacts::Known(detected.facts()),
    )
    .unwrap();
    let receipt = CapacityReceipt::new(target.profile.clone(), 741_376, 1_765_324_800_000, "test");
    let host_facts = facts.fingerprint_facts();
    record_validation(
        directory.path(),
        &host_facts,
        &receipt,
        &host_facts,
        Some(&detected.facts().used),
        true,
    )
    .unwrap();
    let plan = build(&settings, &facts, &gpus, directory.path());
    assert_eq!(plan.receipt.state, "missing");
    assert_eq!(plan.receipt.effective_context_tokens, Some(741_376));
    assert_eq!(
        plan.receipt.explanation,
        "No saved receipt for this host and profile. An earlier measurement of 741,376 tokens \
         from 2025-12-10 matches this host and profile; the next engine start restores it."
    );
    assert!(!plan.fallback.applies);
    assert_lines(
        &plan.render(),
        &[
            "Fallback without a matching receipt: 262,144 tokens; the restored measurement sets \
           this profile's ceiling.",
        ],
    );
}

/// The facts of a host whose NVIDIA kernel module lists `uuids` as RTX
/// 4090s, as the fingerprint of a receipt's host names them.
fn facts_listing(uuids: &[&str]) -> HostFacts {
    let mut facts = linux_facts();
    if let PlatformFacts::Linux(linux) = &mut facts.platform {
        linux.gpus = uuids
            .iter()
            .map(|uuid| KernelGpu {
                model: "NVIDIA GeForce RTX 4090".into(),
                uuid: Some((*uuid).into()),
            })
            .collect();
    }
    facts
}

/// The receipt of a probe that measured `tokens` with `settings` on a host
/// with `facts` and `gpus`, on 2025-12-10.
fn receipt_on(
    settings: &Settings,
    facts: &HostFacts,
    gpus: &FakeGpus,
    tokens: u64,
) -> CapacityReceipt {
    use crate::capacity::host::{GpuFacts, GpuSetFacts};
    let elsewhere = tempfile::tempdir().unwrap();
    let detected = GpuSetFacts::detect(
        elsewhere.path(),
        facts,
        gpus,
        EligibilityOptions::default(),
        &settings.capacity.gpus,
    )
    .unwrap();
    let target = CapacityTarget::for_installation_on(
        settings,
        elsewhere.path(),
        facts,
        &GpuFacts::Known(detected.facts()),
    )
    .unwrap();
    CapacityReceipt::new(target.profile, tokens, 1_765_324_800_000, "test")
}

/// A measurement on GPU 0 alone, before GPU 1 was added, sets a
/// provisional ceiling for the split across both, as a stale receipt or an
/// earlier measurement: the receipt section names it, and the fallback line
/// says that it, not a receipt, sets the ceiling.
#[test]
fn a_plan_names_the_provisional_ceiling_of_a_measurement_on_fewer_gpus() {
    use crate::capacity::{receipt_path, validations::record_validation};
    let directory = tempfile::tempdir().unwrap();
    let settings = llama_settings();
    let one = facts_listing(&[FIRST]);
    let two = facts_listing(&[FIRST, crate::capacity::host::gpu::tests::SECOND]);
    let measured = receipt_on(&settings, &one, &qualified_gpu(24_066), 327_680);
    write_receipt(directory.path(), &measured).unwrap();
    write_report(directory.path(), &report_for(&measured, &one)).unwrap();
    let fallback = "Fallback without a matching receipt: 262,144 tokens; a measurement on 1 GPU \
                    sets a provisional ceiling until a probe measures these GPUs.";
    let provisional = "A measurement on 1 GPU from 2025-12-10 sets a provisional ceiling of \
                       327,680 tokens until a probe measures the GPUs this profile uses.";

    let plan = build(&settings, &two, &listed_4090s(false), directory.path());
    assert_eq!(plan.receipt.state, "stale");
    assert_eq!(plan.receipt.effective_context_tokens, Some(327_680));
    assert!(
        plan.receipt
            .explanation
            .starts_with("The saved measurement of 327,680 tokens from 2025-12-10 is for another host or profile: "),
        "{}",
        plan.receipt.explanation
    );
    assert!(
        plan.receipt
            .explanation
            .ends_with(&format!(". {provisional}")),
        "{}",
        plan.receipt.explanation
    );
    assert!(!plan.receipt.explanation.contains("Run quip probe"));
    assert!(!plan.fallback.applies);
    let text = plan.render();
    assert_lines(&text, &[fallback]);
    assert!(!text.contains("matching receipt sets"), "{text}");

    // The same measurement from the validations file, with no receipt.
    let host_facts = two.fingerprint_facts();
    record_validation(
        directory.path(),
        &host_facts,
        &measured,
        &one.fingerprint_facts(),
        None,
        false,
    )
    .unwrap();
    std::fs::remove_file(receipt_path(directory.path(), &measured.profile)).unwrap();
    let plan = build(&settings, &two, &listed_4090s(false), directory.path());
    assert_eq!(plan.receipt.state, "missing");
    assert_eq!(plan.receipt.effective_context_tokens, Some(327_680));
    assert_eq!(
        plan.receipt.explanation,
        format!("No saved receipt for this host and profile. {provisional}")
    );
    assert!(!plan.fallback.applies);
    assert_eq!(
        serde_json::to_value(&plan).unwrap()["fallback"]["applies"],
        false
    );
    assert_lines(&plan.render(), &[fallback]);

    // A measurement above the split's static ceiling sets that ceiling,
    // which the section names as the ceiling, not as the measurement.
    let directory = tempfile::tempdir().unwrap();
    let above = receipt_on(&settings, &one, &qualified_gpu(24_066), 1_000_000);
    record_validation(
        directory.path(),
        &host_facts,
        &above,
        &one.fingerprint_facts(),
        None,
        false,
    )
    .unwrap();
    let plan = build(&settings, &two, &listed_4090s(false), directory.path());
    assert_eq!(plan.receipt.effective_context_tokens, Some(933_888));
    assert_eq!(
        plan.receipt.explanation,
        "No saved receipt for this host and profile. A measurement on 1 GPU from 2025-12-10 \
         sets a provisional ceiling of 933,888 tokens until a probe measures the GPUs this \
         profile uses."
    );
}

/// GPU 1 added and left out of `capacity.gpus` carries GPU 0's measurement
/// over, which the plan says is carried over rather than measured on this
/// host; an earlier measurement of the split itself is restored in place
/// of the stale receipt. Neither asks for a probe.
#[test]
fn a_plan_names_a_carried_over_or_restored_measurement_in_place_of_a_stale_receipt() {
    use crate::capacity::{
        host::{GpuChoice, gpu::tests::SECOND},
        validations::record_validation,
    };
    let directory = tempfile::tempdir().unwrap();
    let one = facts_listing(&[FIRST]);
    let two = facts_listing(&[FIRST, SECOND]);
    let measured = receipt_on(&llama_settings(), &one, &qualified_gpu(24_066), 184_320);
    write_receipt(directory.path(), &measured).unwrap();
    write_report(directory.path(), &report_for(&measured, &one)).unwrap();

    let mut first = llama_settings();
    first.capacity.gpus = GpuChoice::listed([FIRST]);
    let plan = build(&first, &two, &listed_4090s(false), directory.path());
    assert_eq!(plan.receipt.state, "stale");
    assert_eq!(plan.receipt.effective_context_tokens, Some(184_320));
    assert!(
        plan.receipt.explanation.ends_with(
            ". A measurement of 184,320 tokens from 2025-12-10 on the GPUs this profile uses is \
             carried over; the host now lists more GPUs. The next engine start saves it for \
             this profile."
        ),
        "{}",
        plan.receipt.explanation
    );
    assert!(!plan.receipt.explanation.contains("Run quip probe"));
    assert!(!plan.receipt.explanation.contains("matches this host"));
    assert!(!plan.fallback.applies);
    assert_lines(
        &plan.render(),
        &[
            "Fallback without a matching receipt: 131,072 tokens; the carried-over measurement \
           sets this profile's ceiling.",
        ],
    );

    // An earlier measurement of both wins over the floor GPU 0's gives.
    let settings = llama_settings();
    let both = receipt_on(&settings, &two, &listed_4090s(false), 741_376);
    let host_facts = two.fingerprint_facts();
    record_validation(
        directory.path(),
        &host_facts,
        &both,
        &host_facts,
        None,
        true,
    )
    .unwrap();
    let plan = build(&settings, &two, &listed_4090s(false), directory.path());
    assert_eq!(plan.receipt.state, "stale");
    assert_eq!(plan.receipt.effective_context_tokens, Some(741_376));
    assert!(
        plan.receipt.explanation.ends_with(
            ". An earlier measurement of 741,376 tokens from 2025-12-10 matches this host and \
             profile; the next engine start restores it."
        ),
        "{}",
        plan.receipt.explanation
    );
    assert!(!plan.receipt.explanation.contains("Run quip probe"));
    assert_lines(
        &plan.render(),
        &[
            "Fallback without a matching receipt: 262,144 tokens; the restored measurement sets \
           this profile's ceiling.",
        ],
    );
}

#[test]
fn the_mac_plan_uses_only_a_compatible_per_instance_cost() {
    use crate::capacity::{
        InstancePolicy, MemoryModel, ProbeStep, ProbeStepKind, ProbeStepOutcome,
    };

    let state = tempfile::tempdir().unwrap();
    let memory = 128 * GIB;
    let facts = HostFacts {
        os: "macos".into(),
        arch: "aarch64".into(),
        platform: PlatformFacts::Mac(MacFacts {
            model: Some("Mac17,1".into()),
            chip: Some("Apple M5 Max".into()),
            memory_bytes: Some(memory),
            os_version: Some("26.2".into()),
            wired_limit_mb: Some(0),
            translated: false,
        }),
    };
    let managed = ManagedOmlxSettings::new("/opt/python".into());
    let target = CapacityTarget::omlx_with_maximum(&managed, 1, &facts).unwrap();
    let settings = Settings {
        execution: ExecutionSettings::ManagedOmlx(managed),
        ..Settings::default()
    };
    let prediction = || build(&settings, &facts, &FakeGpus::default(), state.path()).prediction;
    let unmeasured = prediction().context_tokens;
    let receipt = CapacityReceipt::new(target.profile.clone(), 524_288, 1_765_324_800_000, "test");
    let mut report = report_for(&receipt, &facts);
    report.probe_version = crate::capacity::probe::search::PROBE_VERSION;
    report.decision.quantization = None;
    report.memory_model = Some(MemoryModel {
        resident_bytes: 64 * GIB,
        bytes_per_token: 64 * 1024,
        guard_bytes_per_token: None,
    });
    report.alternatives = plan_mac_instances(&MacInstanceInputs {
        memory_bytes: memory,
        cost: InstanceCost {
            measured: true,
            ..QWEN4_MAC_INSTANCE_ESTIMATE
        },
        model_limit: target.model_limit.unwrap(),
        pinned: None,
    })
    .alternatives;
    // A plan based on measured costs is still only a prediction.
    assert!(report.alternatives.iter().all(|row| !row.measured));
    report.alternatives[0].measured = true;
    // The fit uses the target sizes, even when the counts differ slightly.
    for (tokens, shortfall) in [(32_768_u64, 0), (131_072, 64)] {
        let mut step = ProbeStep::new(ProbeStepKind::Calibrate, ProbeStepOutcome::Passed);
        step.prompt_tokens = Some(tokens - shortfall);
        step.peak_bytes = Some(64 * GIB + tokens * 64 * 1024);
        report.steps.push(step);
    }
    // An older report could mark an untested prediction as measured.
    assert!(!InstanceCost::for_mac(&target, target.instances, memory, Some(&report)).measured);
    report.alternatives[0].context_tokens = Some(report.decision.context_tokens);
    write_report(state.path(), &report).unwrap();
    let measured = prediction();
    assert!(measured.context_tokens < unmeasured);
    assert!(measured.limited_by.unwrap().contains("measured cost"));
    assert!(measured.upper_bound);
    let estimate = |candidate: &CapacityProbeReport, count| {
        InstanceCost::for_mac(&target, count, memory, Some(candidate))
    };
    assert!(estimate(&report, InstancePolicy::Pinned(1)).measured);
    // A saved fallback or an unverifiable slope still supplies the numbers.
    let mut fallback = report.clone();
    fallback.memory_model.as_mut().unwrap().bytes_per_token =
        QWEN4_MAC_INSTANCE_ESTIMATE.bytes_per_token;
    assert!(!estimate(&fallback, target.instances).measured);
    fallback.steps.clear();
    assert!(!estimate(&fallback, target.instances).measured);
    write_report(state.path(), &fallback).unwrap();
    let fallback_plan = prediction();
    assert!(!fallback_plan.upper_bound);
    assert!(fallback_plan.estimate.is_some());
    assert!(fallback_plan.limited_by.unwrap().contains("estimated cost"));
    let mut predicted = report.clone();
    predicted.alternatives[0].measured = false;
    write_report(state.path(), &predicted).unwrap();
    assert!(!estimate(&predicted, target.instances).measured);
    assert!(!prediction().limited_by.unwrap().contains("measured cost"));
    predicted.alternatives.clear();
    assert!(!estimate(&predicted, target.instances).measured);
    let mut pair = report.clone();
    pair.profile.instances = 2;
    pair.decision.instances = 2;
    pair.alternatives[0].instances = Some(2);
    let mut multi = target.clone();
    multi.instances = InstancePolicy::Automatic { max: 2 };
    assert!(InstanceCost::for_mac(&multi, multi.instances, memory, Some(&pair)).measured);
    assert_eq!(
        InstanceCost::for_mac(&multi, InstancePolicy::Pinned(1), memory, Some(&pair)),
        QWEN4_MAC_INSTANCE_ESTIMATE
    );
    assert_eq!(
        estimate(&report, InstancePolicy::Pinned(2)),
        QWEN4_MAC_INSTANCE_ESTIMATE
    );
    let incompatible = |change: fn(&mut CapacityProbeReport)| {
        let mut candidate = report.clone();
        change(&mut candidate);
        assert_eq!(
            estimate(&candidate, target.instances),
            QWEN4_MAC_INSTANCE_ESTIMATE
        );
    };
    incompatible(|r| r.host_facts.clear());
    incompatible(|r| r.profile.host.push('x'));
    incompatible(|r| r.profile.backend_revision.push('x'));
    incompatible(|r| r.profile.model.push('x'));
    incompatible(|r| r.probe_version += 1);
    incompatible(|r| r.decision.instances = 2);
    incompatible(|r| {
        r.profile.instances = 2;
        r.decision.instances = 2;
    });
    incompatible(|r| r.decision.parallel = 2);
    incompatible(|r| r.decision.ple_ssd_offload = true);
    incompatible(|r| {
        r.profile.ple_ssd_offload = true;
        r.decision.ple_ssd_offload = true;
    });
    incompatible(|r| r.memory_model = None);
    incompatible(|r| r.memory_model.as_mut().unwrap().bytes_per_token = 0);
    incompatible(|r| r.memory_model.as_mut().unwrap().resident_bytes = 0);
    incompatible(|r| r.memory_model.as_mut().unwrap().resident_bytes = u64::MAX);
    report.profile.weights.push('x');
    write_report(state.path(), &report).unwrap();
    assert_eq!(prediction().context_tokens, unmeasured);
}

#[test]
fn a_probe_plan_uses_the_verified_tier_even_when_another_tier_would_fit() {
    let root = tempfile::tempdir().unwrap();
    let config = root.path().join("config");
    let mut settings = llama_settings();
    let ExecutionSettings::ManagedLlamaCpp(managed) = &settings.execution else {
        unreachable!()
    };
    let destination = root.path().join("alternate");
    settings
        .model_storage
        .locations
        .insert(managed.model.clone(), destination.clone());
    std::fs::create_dir(&config).unwrap();
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(&config, std::fs::Permissions::from_mode(0o700)).unwrap();
    crate::engine::llama_weights::sparse_tier_fixture(
        &config,
        &managed.model,
        &destination,
        "Q4_K_M",
    );
    let pair = build(&settings, &linux_facts(), &listed_4090s(false), &config);
    assert_eq!(pair.prediction.context_tokens, Some(757_760));
    assert_eq!(pair.prediction.quantization.as_deref(), Some("Q4_K_M"));
    assert_eq!(pair.prediction.quantizations.len(), 2);
    assert!(
        pair.prediction.quantizations[1]
            .reason
            .as_deref()
            .unwrap()
            .contains("This plan uses Q4_K_M")
    );
    let mut single = listed_4090s(false);
    single.devices.truncate(1);
    let one = build(&settings, &linux_facts(), &single, &config);
    assert_eq!(one.prediction.context_tokens, None);
    assert!(one.prediction.error.as_deref().unwrap().contains("Q4_K_M"));
    assert!(
        one.prediction
            .error
            .as_deref()
            .unwrap()
            .contains("24,564 MiB in total")
    );

    // A plan before setup must describe the same verified installation.
    settings.execution = ExecutionSettings::JournalOnly;
    let setup = build(&settings, &linux_facts(), &listed_4090s(false), &config);
    assert_eq!(setup.profile, "setup");
    assert_eq!(setup.prediction.quantization, pair.prediction.quantization);
    assert_eq!(
        setup.prediction.context_tokens,
        pair.prediction.context_tokens
    );
    assert_eq!(setup.prediction.tensor_split, pair.prediction.tensor_split);
}
