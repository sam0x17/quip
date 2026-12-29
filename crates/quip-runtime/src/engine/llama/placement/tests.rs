use super::*;
use crate::capacity::plan::split::PipelineMode;
use crate::engine::llama::fake_router::{
    FakeRouter, MODEL, full_offload_memory, memory, split_memory, split_shares,
};
use serde_json::json;

const GIB: f64 = 1024.0 * 1024.0 * 1024.0;

/// Full offload of the pinned Q3_K_M weights: 17,644,137,984 GPU-resident
/// bytes of a 29,715,747,712-byte file, of which b13085 allocates all but
/// the 486,792,192-byte MTP block.
const EXPECTED: WeightPlacement = WeightPlacement {
    gpu_bytes: 17_157_345_792,
    host_bytes: 29_715_747_712 - 17_644_137_984,
    projector_bytes: 899_263_424,
};

#[test]
fn q8_needs_a_complete_matching_allocation_across_host_and_devices() {
    use crate::capacity::elastic::KvCache;
    let check = PlacementCheck::new(EXPECTED, MemoryReports::for_gpus(1));
    assert!(check.cache_matches(None));
    let check = check.with_cache(KvCache::Q8);
    assert!(!check.cache_matches(None));
    let mut report = measured_full().unwrap();
    // The fitted 1M worker on GPU 0, including rotations and padding.
    let expected = 14_332_202_752;
    report.devices[0].context = Some(expected);
    report.host.context = Some(0);
    assert!(check.cache_matches(Some(&report)));
    for bytes in [None, Some(1), Some(u64::MAX)] {
        report.host.context = bytes;
        assert!(!check.cache_matches(Some(&report)));
    }
    report.devices[0].context = Some(expected - 1024);
    report.host.context = Some(1024);
    assert!(!check.cache_matches(Some(&report)));
    report.host.context = Some(0);
    for bytes in [
        None,
        Some(expected - 1),
        Some(expected + 1),
        Some(14_326_792_192),
        Some(26_909_704_192),
    ] {
        report.devices[0].context = bytes;
        assert!(!check.cache_matches(Some(&report)));
    }
    report.devices[0].context = Some(expected);
    report.devices.push(ReportedBytes::default());
    assert!(!check.cache_matches(Some(&report)));
    let split_check = PlacementCheck::expecting(split(&[20, 22], None), MemoryReports::for_gpus(2))
        .with_cache(KvCache::Q8);
    report.devices[0].context = Some(expected / 2);
    report.devices[1].context = Some(expected / 2);
    assert!(!split_check.cache_matches(Some(&report)));
}

#[test]
fn fixed_slots_require_exact_context_on_both_cards_and_none_on_host() {
    let expected = [7_199_475_584_u64, 7_198_885_760];
    let mut memory = split_memory(&[20, 22], 1_048_576, 1);
    let rows = memory["devices"].as_array_mut().unwrap();
    rows[0]["context"] = json!(expected[0]);
    rows[1]["context"] = json!(expected[1]);
    rows.swap(0, 1);
    let mut report = memory_report(memory, 2).unwrap();
    assert!(report.matches_pool(expected));
    assert!(!report.matches_pool([expected[1], expected[0]]));
    assert!(!report.matches_pool([expected[0] - 1, expected[1] + 1]));
    for host in [None, Some(1)] {
        report.host.context = host;
        assert!(!report.matches_pool(expected));
    }
    report.host.context = Some(0);
    report.reported_rows += 1;
    assert!(!report.matches_pool(expected));
    report.reported_rows -= 1;
    report.devices[1].context = None;
    assert!(!report.matches_pool(expected));
    report.devices.pop();
    assert!(!report.matches_pool(expected));
}

fn gib(value: f64) -> u64 {
    (value * GIB) as u64
}

/// The one-GPU report the fake router's memory object with these `model`
/// bytes reads as.
fn report(gpu_model: u64, host_model: u64) -> Option<MemoryReport> {
    memory_report(memory(gpu_model, host_model), 1)
}

/// The 184,320-token load recorded on the RTX 4090 with full offload.
fn measured_full() -> Option<MemoryReport> {
    report(17_157_376_512, 12_060_602_368)
}

#[test]
fn a_load_is_full_only_when_the_signals_say_so() {
    // CUDA0 holds 16.8 GiB of weights and the worker keeps 0.55 GiB of the
    // file resident, as measured with full offload.
    assert_eq!(
        classify(EXPECTED, measured_full(), Some(gib(0.55)), None),
        Verdict::Full
    );
    // An older router without the memory report: signal 2 alone decides.
    assert_eq!(
        classify(EXPECTED, None, Some(gib(0.55)), None),
        Verdict::Full
    );

    // A spilled load kept 15.7 GiB of model file pages.
    assert!(matches!(
        classify(EXPECTED, measured_full(), Some(gib(15.7)), None),
        Verdict::Spilled(Evidence::FileResident { .. })
    ));
    // A missing report never turns a spill into a full load.
    assert!(matches!(
        classify(EXPECTED, None, Some(gib(15.7)), None),
        Verdict::Spilled(Evidence::FileResident { .. })
    ));
    // Expert tensors moved from CUDA0 to Host.
    let minimum = EXPECTED.gpu_bytes * 99 / 100;
    assert!(matches!(
        classify(
            EXPECTED,
            report(minimum - 1, 12_060_602_368),
            Some(gib(0.55)),
            None
        ),
        Verdict::Spilled(Evidence::GpuShort { .. })
    ));
    assert_eq!(
        classify(
            EXPECTED,
            report(minimum + 1, 12_060_602_368),
            Some(gib(0.55)),
            None
        ),
        Verdict::Full
    );
    assert!(matches!(
        classify(EXPECTED, report(gib(15.5), gib(12.0)), None, None),
        Verdict::Spilled(Evidence::GpuShort { .. })
    ));
    assert!(matches!(
        classify(
            EXPECTED,
            report(17_157_376_512, gib(13.0)),
            Some(gib(0.55)),
            None
        ),
        Verdict::Spilled(Evidence::HostOver { .. })
    ));
    // A report without a CUDA0 row placed nothing on the GPU.
    assert!(matches!(
        classify(EXPECTED, report(0, 0), Some(gib(0.55)), None),
        Verdict::Spilled(Evidence::GpuShort { .. })
    ));

    assert_eq!(
        classify(EXPECTED, measured_full(), None, None),
        Verdict::Unknown(Evidence::WorkerUnreadable)
    );
    assert_eq!(
        classify(EXPECTED, None, None, None),
        Verdict::Unknown(Evidence::NoSignals)
    );
}

#[test]
fn the_rules_identity_names_every_threshold_and_the_rules_version() {
    // The llama.cpp capacity preset digest includes this text, so a change
    // here invalidates every Linux capacity receipt. Change a threshold
    // through its constant; bump RULES_VERSION for any other rule change.
    assert_eq!(
        rules_identity(),
        "placement-rules-v1 memory_report:cuda0>=99%,host<=105% rss_file:<gpu/4 \
         worker_vram:max(expected/200,128MiB) full:all-agree-and-two-or-rss-only"
    );
    assert_eq!(EXPECTED.minimum_gpu(), EXPECTED.gpu_bytes * 99 / 100);
    assert_eq!(EXPECTED.maximum_file_resident(), EXPECTED.gpu_bytes / 4);
    let band = WorkerVram {
        used_mib: 0,
        expected_mib: 22_944,
    };
    assert_eq!(band.tolerance_mib(), 128);
    assert_eq!(
        WorkerVram {
            expected_mib: 40_000,
            ..band
        }
        .tolerance_mib(),
        200
    );
}

#[test]
fn the_pinned_weights_are_checked_against_what_the_pinned_backend_allocates() {
    use quip_models::catalog::{LLAMA_CPP_CANDIDATE_REVISION, MODEL_CATALOG, linux_model_files};
    // The rules hold for the measured backend only. A new pin fails here
    // until they are rechecked on hardware.
    assert_eq!(RULES_BACKEND_REVISION, LLAMA_CPP_CANDIDATE_REVISION);
    for entry in MODEL_CATALOG {
        if matches!(
            entry.family,
            quip_models::catalog::MUSE_FAMILY | quip_models::catalog::NANO_FAMILY
        ) {
            assert_eq!(
                entry.linux_candidate.backend_source_revision,
                quip_models::catalog::LLAMA_CPP_B13805_REVISION
            );
            assert!(!entry.linux_candidate.runtime_qualified);
            let files = linux_model_files(entry);
            let placement =
                WeightPlacement::full_offload(files.weights_bytes, files.projector_bytes);
            assert_eq!(
                placement.gpu_bytes,
                files.weights_bytes.layer_layout.unwrap().allocated_bytes()
            );
            assert_eq!(placement.projector_bytes > 0, files.projector.is_some());
            continue;
        }
        assert_eq!(
            entry.linux_candidate.backend_source_revision,
            RULES_BACKEND_REVISION
        );
        let files = linux_model_files(entry);
        let bytes = files.weights_bytes;
        let placement = WeightPlacement::full_offload(bytes, files.projector_bytes);
        if entry.family == quip_models::catalog::CASCADE_FAMILY {
            assert_eq!(placement.projector_bytes, 0);
            assert_eq!(placement.gpu_bytes, 19_643_158_272);
            assert_eq!(bytes.mtp, 0);
            assert_eq!(placement.host_bytes, bytes.size - bytes.gpu_resident);
            continue;
        }
        assert_eq!(placement.projector_bytes, EXPECTED.projector_bytes);
        // 16,362.6 MiB of weights and 857.6 MiB of projector.
        assert_eq!(placement.gpu_mib(), 17_221);
        // No MTP tensors are allocated with spec-type none, and they are not
        // in host memory either.
        assert_eq!(placement.gpu_bytes, 17_157_345_792);
        assert_eq!(placement.gpu_bytes, bytes.gpu_resident - bytes.mtp);
        assert_eq!(placement.host_bytes, bytes.size - bytes.gpu_resident);
        // The measured load is full, with 163 MiB to spare.
        assert_eq!(
            classify(placement, measured_full(), Some(gib(0.55)), None),
            Verdict::Full
        );
        let spare = 17_157_376_512 - placement.minimum_gpu();
        assert!(spare > 163 << 20, "{spare}");
        // Moving the expert tensors of the smallest layer (330 MiB) to the
        // CPU is a spill.
        assert!(matches!(
            classify(
                placement,
                report(17_157_376_512 - 346_030_080, 12_060_602_368 + 346_030_080),
                Some(gib(0.55)),
                None
            ),
            Verdict::Spilled(Evidence::GpuShort { .. })
        ));
        // A later backend that also allocates the MTP block still passes.
        assert_eq!(
            classify(
                placement,
                report(17_157_376_512 + bytes.mtp, 12_060_602_368),
                Some(gib(0.55)),
                None
            ),
            Verdict::Full
        );
    }
}

#[test]
fn evidence_names_the_measured_and_limit_sizes() {
    let Verdict::Spilled(evidence) = classify(EXPECTED, measured_full(), Some(gib(15.7)), None)
    else {
        panic!("a 15.7 GiB file-backed RSS is a spill");
    };
    assert_eq!(
        evidence.to_string(),
        "the worker holds 16,076 MiB of the model file in memory; full offload stays under 4,090 MiB"
    );
    let Verdict::Spilled(evidence) = classify(EXPECTED, report(gib(15.5), gib(12.0)), None, None)
    else {
        panic!("15.5 GiB on CUDA0 is a spill");
    };
    assert_eq!(
        evidence.to_string(),
        "the router reports 15,872 MiB of weights on the GPU; full offload puts at least 16,198 MiB there"
    );
}

/// The worker VRAM of the 184,320-token full load on the RTX 4090.
const RECORDED_MIB: u64 = 22_944;

fn vram(used_mib: u64) -> Option<WorkerVram> {
    Some(WorkerVram {
        used_mib,
        expected_mib: RECORDED_MIB,
    })
}

#[test]
fn worker_vram_below_the_last_full_load_is_a_spill() {
    // The tolerance is the 128 MiB floor, above 0.5% of 22,944 MiB.
    let minimum = RECORDED_MIB - 128;
    // A plateau below the band is a spill even when the file-backed RSS
    // looks full or cannot be read, or the memory report is missing.
    for (report, rss_file) in [
        (None, None),
        (None, Some(gib(0.55))),
        (measured_full(), None),
    ] {
        assert_eq!(
            classify(EXPECTED, report.clone(), rss_file, vram(minimum - 1)),
            Verdict::Spilled(Evidence::VramShort {
                used: minimum - 1,
                expected: RECORDED_MIB,
                minimum,
            }),
            "{report:?} {rss_file:?}"
        );
    }
    let Verdict::Spilled(evidence) = classify(EXPECTED, None, None, vram(22_700)) else {
        panic!("22,700 MiB is below the band");
    };
    assert_eq!(
        evidence.to_string(),
        "the worker holds 22,700 MiB of GPU memory; the last full load of this context held \
         22,944 MiB, and a full load holds at least 22,816 MiB"
    );
}

#[test]
fn the_band_separates_the_measured_full_loads_from_the_measured_spill() {
    let worker = |used_mib, expected_mib| {
        classify(
            EXPECTED,
            None,
            Some(gib(0.55)),
            Some(WorkerVram {
                used_mib,
                expected_mib,
            }),
        )
    };
    // At 196,608 tokens the fit logic moved tensors to the CPU and the worker
    // held 23,090 MiB, where a full load needed 23,265 MiB.
    assert!(matches!(
        worker(23_090, 23_265),
        Verdict::Spilled(Evidence::VramShort {
            minimum: 23_137,
            ..
        })
    ));
    // Full 184,320-token loads held 22,908 to 22,966 MiB, after a text-only
    // first request and after the creep that new request shapes add.
    for (used, recorded) in [
        (22_908, 22_944),
        (22_908, 22_966),
        (22_966, 22_908),
        (22_944, 22_944),
    ] {
        assert_eq!(worker(used, recorded), Verdict::Full, "{used} {recorded}");
    }
}

#[test]
fn two_direct_signals_saying_full_outrank_the_recorded_vram() {
    // The memory report and the file-backed RSS both see the weights on the
    // GPU, so a worker below the record means the record no longer fits
    // this preset, not that tensors moved to the CPU.
    assert_eq!(
        classify(EXPECTED, measured_full(), Some(gib(0.55)), vram(21_300)),
        Verdict::Full
    );
    // Either direct signal's spill still decides.
    assert!(matches!(
        classify(EXPECTED, measured_full(), Some(gib(15.7)), vram(21_300)),
        Verdict::Spilled(Evidence::FileResident { .. })
    ));
}

#[test]
fn worker_vram_within_the_band_joins_the_vote() {
    let minimum = RECORDED_MIB - 128;
    // With an unreadable worker the report and the VRAM make two signals.
    assert_eq!(
        classify(EXPECTED, measured_full(), None, vram(minimum)),
        Verdict::Full
    );
    assert_eq!(
        classify(EXPECTED, measured_full(), None, vram(RECORDED_MIB + 128)),
        Verdict::Full
    );
    assert_eq!(
        classify(EXPECTED, None, Some(gib(0.55)), vram(RECORDED_MIB)),
        Verdict::Full
    );
    // VRAM alone is not enough.
    assert_eq!(
        classify(EXPECTED, None, None, vram(RECORDED_MIB)),
        Verdict::Unknown(Evidence::NoSignals)
    );
    // Within the band never hides another signal's spill.
    assert!(matches!(
        classify(
            EXPECTED,
            measured_full(),
            Some(gib(15.7)),
            vram(RECORDED_MIB)
        ),
        Verdict::Spilled(Evidence::FileResident { .. })
    ));
}

#[test]
fn worker_vram_above_the_band_abstains() {
    // More VRAM than the last full load is not a spill, and not evidence of
    // a full load either.
    assert_eq!(
        classify(EXPECTED, measured_full(), None, vram(RECORDED_MIB + 129)),
        Verdict::Unknown(Evidence::WorkerUnreadable)
    );
    assert_eq!(
        classify(EXPECTED, measured_full(), Some(gib(0.55)), vram(30_000)),
        Verdict::Full
    );
}

#[test]
fn small_records_use_the_128_mib_floor() {
    let small = |used_mib| {
        classify(
            EXPECTED,
            measured_full(),
            None,
            Some(WorkerVram {
                used_mib,
                expected_mib: 4_000,
            }),
        )
    };
    assert_eq!(small(4_000 - 128), Verdict::Full);
    assert!(matches!(
        small(4_000 - 129),
        Verdict::Spilled(Evidence::VramShort { minimum: 3_872, .. })
    ));
    // Large records use 0.5%.
    let large = WorkerVram {
        used_mib: 0,
        expected_mib: 80_000,
    };
    assert_eq!(large.minimum_mib(), 79_600);
}

fn status_change(model: &str, data: serde_json::Value) -> Vec<u8> {
    json!({"model": model, "event": "status_change", "data": data})
        .to_string()
        .into_bytes()
}

fn loaded(event: Option<Option<Status>>) -> Option<Option<MemoryReport>> {
    match event? {
        Some(Status::Loaded(report)) => Some(report),
        _ => None,
    }
}

#[test]
fn q8_rejects_extra_rows_in_the_loaded_event() {
    use crate::capacity::elastic::KvCache;
    let f16 = PlacementCheck::new(EXPECTED, MemoryReports::for_gpus(1));
    let q8 = PlacementCheck::new(EXPECTED, MemoryReports::for_gpus(1)).with_cache(KvCache::Q8);
    let parse = |extra: Option<serde_json::Value>| {
        let mut rows = vec![
            json!({"kind": "device", "name": "CUDA0", "model": 7, "context": 14_332_202_752_u64}),
            json!({"kind": "host", "name": "Host", "model": 3, "context": 0}),
        ];
        rows.extend(extra);
        let event = status_change(
            MODEL,
            json!({"status": "loaded", "memory": {"n_ctx": 1_048_576, "devices": rows}}),
        );
        loaded(status_event(&event, MODEL, 1)).unwrap().unwrap()
    };
    assert!(q8.cache_matches(Some(&parse(None))));
    for extra in [
        json!({"kind": "device", "name": "CUDA1", "model": 0, "context": 1}),
        json!({"kind": "device", "name": "CUDA00", "model": 0}),
        json!({"kind": "host", "name": "Other", "model": 0, "context": 0}),
    ] {
        let report = parse(Some(extra));
        assert!(!q8.cache_matches(Some(&report)));
        assert!(f16.cache_matches(Some(&report)));
        assert_eq!(models(Some(report)), Some((vec![7], 3)));
    }
}

#[test]
fn only_status_changes_of_the_model_are_read() {
    let full = status_change(
        MODEL,
        json!({
            "status": "loaded",
            "info": {"model": "weights/model.gguf", "notes": "free text"},
            "memory": full_offload_memory(),
        }),
    );
    assert_eq!(
        loaded(status_event(&full, MODEL, 1)),
        Some(report(17_157_376_512, 12_060_602_368))
    );
    // Other models and other kinds of event are ignored.
    let other = status_change(
        "other-model",
        json!({"status": "loaded", "memory": full_offload_memory()}),
    );
    assert!(status_event(&other, MODEL, 1).is_none());
    let model_status =
        json!({"model": MODEL, "event": "model_status", "data": {"status": "loaded"}});
    assert!(status_event(model_status.to_string().as_bytes(), MODEL, 1).is_none());
    assert!(status_event(b"not json", MODEL, 1).is_none());
    // A load without a memory report.
    let bare = status_change(MODEL, json!({"status": "loaded"}));
    assert_eq!(loaded(status_event(&bare, MODEL, 1)), Some(None));
    // Loading and unloaded end the previous report.
    assert!(matches!(
        status_event(
            &status_change(
                MODEL,
                json!({"status": "loading", "progress": {"stage": "model"}})
            ),
            MODEL,
            1
        ),
        Some(Some(Status::Loading(None)))
    ));
    assert!(matches!(
        status_event(
            &status_change(MODEL, json!({"status": "unloaded", "exit_code": 1})),
            MODEL,
            1
        ),
        Some(Some(Status::Other))
    ));
    // A status change of the model that cannot be read is not ignored.
    let unreadable = status_change(MODEL, json!({"progress": 3}));
    assert!(matches!(status_event(&unreadable, MODEL, 1), Some(None)));
}

fn progress(stages: serde_json::Value, current: &str, value: f64) -> Option<Progress> {
    let event = status_change(
        MODEL,
        json!({"status": "loading", "progress": {"stages": stages, "current": current, "value": value}}),
    );
    match status_event(&event, MODEL, 1) {
        Some(Some(Status::Loading(progress))) => progress,
        _ => panic!("a loading status change"),
    }
}

#[test]
fn loading_progress_is_read_as_a_stage_and_a_fraction() {
    let stages = json!(["text_model", "mmproj_model"]);
    assert_eq!(
        progress(stages.clone(), "text_model", 0.25),
        Some(Progress {
            stage: 0,
            value: 250_000
        })
    );
    assert_eq!(
        progress(stages.clone(), "mmproj_model", 1.0),
        Some(Progress {
            stage: 1,
            value: 1_000_000
        })
    );
    // A stage the list does not name is still a stage.
    assert_eq!(
        progress(stages.clone(), "spec_model", 0.5),
        Some(Progress {
            stage: u32::MAX,
            value: 500_000
        })
    );
    for value in [-0.1, 1.5] {
        assert_eq!(progress(stages.clone(), "text_model", value), None);
    }
    for malformed in [
        json!({"stages": ["text_model"], "value": 0.5}),
        json!({"stages": ["text_model"], "current": "text_model", "value": "half"}),
        json!(0.5),
    ] {
        let event = status_change(MODEL, json!({"status": "loading", "progress": malformed}));
        assert!(matches!(
            status_event(&event, MODEL, 1),
            Some(Some(Status::Loading(None)))
        ));
    }
}

#[test]
fn only_changed_progress_counts_and_survives_reconnects() {
    let reports = MemoryReports::new();
    let at = |stage, value| Some(Progress { stage, value });
    reports.connected();
    reports.status(Some(Status::Loading(at(0, 0))));
    assert_eq!(reports.advances(), 1);
    reports.status(Some(Status::Loading(at(0, 0))));
    reports.status(Some(Status::Loading(None)));
    assert_eq!(reports.advances(), 1);
    reports.status(Some(Status::Loading(at(0, 400_000))));
    reports.status(Some(Status::Loading(at(1, 400_000))));
    assert_eq!(reports.advances(), 3);
    // A replayed event after a reconnect is not progress.
    reports.disconnected();
    reports.connected();
    reports.status(Some(Status::Loading(at(1, 400_000))));
    assert_eq!(reports.advances(), 3);
    // A finished or ended load forgets its progress; the next load starts
    // again from zero.
    reports.status(Some(Status::Loaded(measured_full())));
    reports.status(Some(Status::Loading(at(1, 400_000))));
    assert_eq!(reports.advances(), 4);
    reports.status(Some(Status::Other));
    reports.status(Some(Status::Loading(at(1, 400_000))));
    assert_eq!(reports.advances(), 5);
}

/// The `model` bytes of each GPU and of the host.
fn models(report: Option<MemoryReport>) -> Option<(Vec<u64>, u64)> {
    report.map(|report| {
        (
            report.devices.iter().map(|device| device.model).collect(),
            report.host.model,
        )
    })
}

#[test]
fn a_one_gpu_report_keeps_the_cuda0_and_host_rows() {
    let parse = |memory: serde_json::Value| models(memory_report(memory, 1));
    let full = memory_report(memory(17_157_376_512, 12_060_602_368), 1).unwrap();
    assert_eq!(
        full,
        MemoryReport {
            reported_rows: 2,
            devices: vec![ReportedBytes {
                model: 17_157_376_512,
                context: Some(4_784_750_592),
                compute: Some(417_836_672),
            }],
            host: ReportedBytes {
                model: 12_060_602_368,
                context: Some(0),
                compute: Some(71_056_704),
            },
        }
    );
    // Extra devices and fields are skipped, and unreadable context or
    // compute bytes are only missing.
    let extra = json!({"n_ctx": 4096, "devices": [
        {"kind": "device", "name": "CUDA1", "model": 5},
        {"kind": "device", "name": "CUDA0", "model": 7, "context": 1, "label": "text"},
        {"kind": "device", "name": "CUDA00", "model": 9},
        {"kind": "host", "name": "Host", "model": 3, "context": -1, "compute": "x"},
    ]});
    assert_eq!(parse(extra.clone()), Some((vec![7], 3)));
    let read = memory_report(extra, 1).unwrap();
    assert_eq!(
        (read.devices[0].context, read.devices[0].compute),
        (Some(1), None)
    );
    assert_eq!((read.host.context, read.host.compute), (None, None));
    assert_eq!(
        parse(json!({"devices": [{"kind": "host", "name": "Host", "model": 3}]})),
        Some((vec![0], 3))
    );
    for malformed in [
        json!({"devices": [
            {"kind": "device", "name": "CUDA0", "model": 7},
            {"kind": "device", "name": "CUDA0", "model": 8},
        ]}),
        json!({"devices": [
            {"kind": "host", "name": "Host", "model": 7},
            {"kind": "host", "name": "Host", "model": 8},
        ]}),
        json!({"devices": [{"kind": "device", "name": "CUDA0", "model": "7"}]}),
        json!({"devices": [{"kind": "device", "name": "CUDA0", "model": -1}]}),
        json!({"n_ctx": 4096}),
        json!([]),
    ] {
        assert_eq!(parse(malformed.clone()), None, "{malformed}");
    }
}

/// A split's report has exactly one row per GPU of the launch: a missing,
/// repeated or further `CUDA<k>` row makes it unreadable.
#[test]
fn a_split_report_has_one_row_per_gpu() {
    let parse = |memory: serde_json::Value, gpus| models(memory_report(memory, gpus));
    let shares = split_shares(&[20, 22]);
    assert_eq!(
        parse(split_memory(&[20, 22], 184_320, 4), 2),
        Some((shares.clone(), 12_060_602_368))
    );
    let row = |name: &str, model: u64| json!({"kind": "device", "name": name, "model": model});
    let host = json!({"kind": "host", "name": "Host", "model": 3});
    assert_eq!(
        parse(
            json!({"devices": [row("CUDA1", 2), host, row("CUDA0", 1)]}),
            2
        ),
        Some((vec![1, 2], 3))
    );
    for (rows, why) in [
        (vec![row("CUDA0", 1)], "a gap"),
        (vec![row("CUDA1", 2)], "a gap"),
        (
            vec![row("CUDA0", 1), row("CUDA1", 2), row("CUDA1", 3)],
            "a repeat",
        ),
        (
            vec![row("CUDA0", 1), row("CUDA1", 2), row("CUDA2", 3)],
            "beyond the GPUs",
        ),
        (vec![row("CUDA0", 1), row("CUDA2", 3)], "a gap and beyond"),
    ] {
        let mut devices = rows;
        devices.push(host.clone());
        assert_eq!(parse(json!({"devices": devices}), 2), None, "{why}");
    }
    // Three GPUs: every row from CUDA0 to CUDA2.
    assert_eq!(
        parse(
            json!({"devices": [row("CUDA0", 1), row("CUDA1", 2), row("CUDA2", 3), host]}),
            3
        ),
        Some((vec![1, 2, 3], 3))
    );
}

/// What a full-offload split of the Q3_K_M weights into `counts` puts on
/// each GPU, with pipeline parallelism expected at `context` tokens, or
/// never checked with `None`, counted in copies of the measured `Host`
/// bytes per token.
fn split(counts: &[u32], pipeline_context: Option<u64>) -> Expectation {
    Expectation {
        weights: EXPECTED,
        split: Some(SplitExpectation {
            gpus: split_shares(counts)
                .into_iter()
                .enumerate()
                .map(|(index, bytes)| GpuShare {
                    label: format!("GPU {index} (GPU-0000000{index}…)"),
                    model_bytes: Some(bytes),
                })
                .collect(),
            pipeline_context,
            copy_bytes_per_token: PIPELINE_COPY_BYTES_PER_TOKEN,
        }),
    }
}

#[test]
fn a_split_load_is_full_when_each_gpu_holds_its_share() {
    let counts = [20, 22];
    let expected = split(&counts, None);
    let full = memory_report(split_memory(&counts, 184_320, 4), 2);
    assert_eq!(
        check(&expected, full.as_ref(), Some(gib(0.55)), &[]),
        Verdict::Full
    );
    assert_eq!(
        votes(&expected, full.as_ref(), Some(gib(0.55))),
        (Some(true), Some(true))
    );
    // The shares sum to the weights llama.cpp allocates.
    let shares = split_shares(&counts);
    assert_eq!(shares.iter().sum::<u64>(), EXPECTED.gpu_bytes);

    // GPU 1 holds 6,912 of its 8,241 MiB: a layer's expert tensors went to
    // the host, so the GPUs together are short too, but the GPU is named.
    let moved = shares[1] - 6_912 * MIB;
    let mut spilled = full.clone().unwrap();
    spilled.devices[1].model -= moved;
    spilled.host.model += moved;
    let verdict = check(&expected, Some(&spilled), Some(gib(0.55)), &[]);
    let Verdict::Spilled(evidence) = verdict else {
        panic!("{verdict:?}")
    };
    assert_eq!(
        evidence.to_string(),
        "GPU 1 (GPU-00000001…) holds 6,912 of its 8,241 MiB share"
    );
    assert_eq!(
        votes(&expected, Some(&spilled), Some(gib(0.55))),
        (Some(false), Some(true))
    );
    // A share moved between the GPUs, which the totals alone would accept.
    let mut moved = full.clone().unwrap();
    moved.devices[0].model -= 512 * MIB;
    moved.devices[1].model += 512 * MIB;
    assert!(matches!(
        check(&expected, Some(&moved), Some(gib(0.55)), &[]),
        Verdict::Spilled(Evidence::DeviceShort { ref label, .. }) if label.starts_with("GPU 0 ")
    ));
    // Within 1% of each share is full.
    let mut close = full.clone().unwrap();
    close.devices[1].model = shares[1] * 99 / 100 + 1;
    close.host.model += shares[1] - close.devices[1].model;
    assert_eq!(
        check(&expected, Some(&close), Some(gib(0.55)), &[]),
        Verdict::Full
    );

    // Partial offload leaves each GPU's share to llama.cpp's fit: only the
    // total is checked.
    let mut partial = expected.clone();
    for gpu in &mut partial.split.as_mut().unwrap().gpus {
        gpu.model_bytes = None;
    }
    assert_eq!(
        check(&partial, Some(&moved), Some(gib(0.55)), &[]),
        Verdict::Full
    );
    assert!(matches!(
        check(&partial, Some(&spilled), Some(gib(0.55)), &[]),
        Verdict::Spilled(Evidence::GpuShort { .. })
    ));
}

/// Each GPU of a split is held to the band around its own record.
#[test]
fn each_gpu_of_a_split_is_held_to_its_own_worker_vram_record() {
    let counts = [20, 22];
    let expected = split(&counts, None);
    let full = memory_report(split_memory(&counts, 184_320, 4), 2);
    let worker = |gpu_0: u64, gpu_1: u64| {
        [
            WorkerVram {
                used_mib: gpu_0,
                expected_mib: 22_880,
            },
            WorkerVram {
                used_mib: gpu_1,
                expected_mib: 22_150,
            },
        ]
    };
    let rss = Some(gib(0.55));
    assert_eq!(
        check(&expected, None, rss, &worker(22_880, 22_150)),
        Verdict::Full
    );
    // GPU 1 sits 175 MiB below its record, past the 128 MiB band, though
    // GPU 0 is within its own.
    let short = worker(22_880, 21_975);
    let verdict = check(&expected, None, rss, &short);
    let Verdict::Spilled(evidence) = verdict else {
        panic!("{verdict:?}")
    };
    assert_eq!(
        evidence,
        Evidence::DeviceVramShort {
            label: "GPU 1 (GPU-00000001…)".into(),
            used: 21_975,
            expected: 22_150,
            minimum: 22_022,
        }
    );
    assert_eq!(
        evidence.to_string(),
        "the worker holds 21,975 MiB of GPU 1 (GPU-00000001…); the last full load of this \
         context held 22,150 MiB there, and a full load holds at least 22,022 MiB"
    );
    // A GPU above its band makes the signal abstain, leaving the RSS.
    assert_eq!(
        check(&expected, None, rss, &worker(23_200, 22_150)),
        Verdict::Full
    );
    // Two direct signals that agree on a full load outrank the records.
    assert_eq!(check(&expected, full.as_ref(), rss, &short), Verdict::Full);
}

/// With pipeline parallelism expected, the `Host` row's compute bytes show
/// whether llama.cpp kept it: four copies of the graph inputs with it, one
/// after it fell back. Only a full load is checked, and a one-GPU load
/// never is.
#[test]
fn a_split_load_that_dropped_pipeline_parallelism_reads_as_fallen_back() {
    let counts = [20, 22];
    let copy = PIPELINE_COPY_BYTES_PER_TOKEN.unwrap();
    for context in [65_536, 262_144, 831_488] {
        let expected = split(&counts, Some(context));
        let kept = memory_report(split_memory(&counts, context, 4), 2);
        let dropped = memory_report(split_memory(&counts, context, 1), 2);
        assert_eq!(
            check(&expected, kept.as_ref(), Some(gib(0.55)), &[]),
            Verdict::Full,
            "{context}"
        );
        assert_eq!(
            pipeline_fell_back(kept.as_ref().unwrap(), context, copy),
            Some(false)
        );
        assert_eq!(
            check(&expected, dropped.as_ref(), Some(gib(0.55)), &[]),
            Verdict::FellBack,
            "{context}"
        );
        assert!(Verdict::FellBack.is_full());
        // Without the expectation, as under PipelineMode::Off or partial
        // offload, nothing is checked, and neither is it without one
        // copy's size.
        assert_eq!(
            check(
                &split(&counts, None),
                dropped.as_ref(),
                Some(gib(0.55)),
                &[]
            ),
            Verdict::Full
        );
        let mut unmeasured = expected.clone();
        unmeasured.split.as_mut().unwrap().copy_bytes_per_token = None;
        assert_eq!(
            check(&unmeasured, dropped.as_ref(), Some(gib(0.55)), &[]),
            Verdict::Full
        );
        // A spilled load is spilled, whatever its compute bytes.
        let mut spilled = dropped.clone().unwrap();
        spilled.devices[1].model /= 2;
        assert!(matches!(
            check(&expected, Some(&spilled), Some(gib(0.55)), &[]),
            Verdict::Spilled(_)
        ));
    }
    // The threshold sits at 2.5 copies above one copy's fixed bytes.
    let context = 262_144;
    let at = |compute: u64| {
        let mut report = memory_report(split_memory(&counts, context, 4), 2).unwrap();
        report.host.compute = Some(compute);
        pipeline_fell_back(&report, context, copy)
    };
    assert_eq!(
        at(HOST_INPUT_FIXED_BYTES + 5 * copy * context / 2),
        Some(false)
    );
    assert_eq!(
        at(HOST_INPUT_FIXED_BYTES + 5 * copy * context / 2 - 1),
        Some(true)
    );
    assert_eq!(at(0), Some(true));
    // At a small context one copy's fixed bytes, far more than its bytes
    // per token, still leave a fallback below the line, and four copies
    // above it.
    for context in [4_096, 32_768, 40_960, 45_056] {
        for (copies, fell_back) in [(1, true), (4, false)] {
            let report = memory_report(split_memory(&counts, context, copies), 2).unwrap();
            assert_eq!(
                pipeline_fell_back(&report, context, copy),
                Some(fell_back),
                "{context} with {copies}"
            );
        }
    }
    // A row without compute bytes cannot tell, so the load is full.
    let mut unknown = memory_report(split_memory(&counts, context, 1), 2).unwrap();
    unknown.host.compute = None;
    assert_eq!(pipeline_fell_back(&unknown, context, copy), None);
    assert_eq!(
        check(
            &split(&counts, Some(context)),
            Some(&unknown),
            Some(gib(0.55)),
            &[]
        ),
        Verdict::Full
    );
    // A one-GPU load's host compute is never read.
    let one = report(17_157_376_512, 12_060_602_368).map(|mut report| {
        report.host.compute = Some(0);
        report
    });
    assert_eq!(
        classify(EXPECTED, one, Some(gib(0.55)), None),
        Verdict::Full
    );
}

/// The `Host` compute bytes of every split load of the two-GPU
/// qualification of 2026-12-12 read as the copies llama.cpp logged: four
/// with pipeline parallelism from 262,144 to 831,488 tokens, one without it,
/// and one after llama.cpp dropped it at 1,052,672 tokens, from the
/// `CUDA_Host` compute buffer it logged before that load failed. The design
/// took one copy to be the 1,024-byte-per-token KQ mask, at which every
/// one of them would read as fallen back.
#[test]
fn the_pipeline_check_reads_the_qualifications_host_rows() {
    assert_eq!(PIPELINE_COPY_BYTES_PER_TOKEN, Some(271));
    let copy = PIPELINE_COPY_BYTES_PER_TOKEN.unwrap();
    let counts = [20, 22];
    let loads: [(u64, u64, bool); 7] = [
        (262_144, 330_839_296, false),
        (524_288, 615_003_392, false),
        (765_952, 876_967_168, false),
        (831_488, 948_008_192, false),
        (262_144, 92_147_008, true),
        (524_288, 163_188_032, true),
        // 292.19 MiB, as the router log rounds it.
        (1_052_672, 306_383_421, true),
    ];
    for (context, compute, fell_back) in loads {
        let mut report = memory_report(split_memory(&counts, context, 4), 2).unwrap();
        report.host.compute = Some(compute);
        assert_eq!(
            pipeline_fell_back(&report, context, copy),
            Some(fell_back),
            "{context}: {compute}"
        );
        assert_eq!(
            pipeline_fell_back(&report, context, 1_024),
            Some(true),
            "{context}: {compute}"
        );
        assert_eq!(
            check(
                &split(&counts, Some(context)),
                Some(&report),
                Some(gib(0.55)),
                &[]
            ),
            if fell_back {
                Verdict::FellBack
            } else {
                Verdict::Full
            },
            "{context}: {compute}"
        );
    }
    // The fake router reports the same rows.
    for (context, compute) in [(262_144, 330_839_296), (524_288, 615_003_392)] {
        let report = memory_report(split_memory(&counts, context, 4), 2).unwrap();
        assert_eq!(report.host.compute, Some(compute));
    }
    for (context, compute) in [(262_144, 92_147_008), (524_288, 163_188_032)] {
        let report = memory_report(split_memory(&counts, context, 1), 2).unwrap();
        assert_eq!(report.host.compute, Some(compute));
    }
}

/// The memory report of a split load of the two-GPU qualification of
/// 2026-12-12, as the router sent it: each GPU's `model` bytes, then the
/// `Host` row's.
fn qualification_report(gpus: [u64; 2], host: u64) -> Option<MemoryReport> {
    let row = |index: usize, model: u64| {
        json!({"kind": "device", "name": format!("CUDA{index}"), "model": model,
               "context": 0, "compute": 0})
    };
    memory_report(
        json!({"devices": [
            row(0, gpus[0]),
            row(1, gpus[1]),
            {"kind": "host", "name": "Host", "model": host, "context": 0, "compute": 0},
        ]}),
        2,
    )
}

/// The qualification's loads read as they landed. With full offload every
/// split held its planned shares exactly (8,121.62 and 8,240.93 MiB at 20
/// and 22 slots), with pipeline parallelism on or off and at every
/// context. Its partial-offload load at 1,048,576 tokens kept all 42 layer
/// slots on the GPUs but moved 3.27 GiB of tensors to the host, so the
/// spill shows only in the rows: the GPUs together short of the weights,
/// and the host above the file bytes. Nothing reads a layer count, and the
/// evidence names the GPUs.
#[test]
fn the_two_gpu_qualifications_reports_read_as_its_loads_landed() {
    let host_full = 12_060_602_368;
    for (counts, gpus) in [
        ([20, 22], [8_516_134_144, 8_641_242_368]),
        ([21, 21], [8_906_873_600, 8_250_502_912]),
    ] {
        let report = qualification_report(gpus, host_full);
        assert_eq!(
            check(&split(&counts, None), report.as_ref(), Some(gib(0.55)), &[]),
            Verdict::Full,
            "{counts:?}"
        );
        // Each GPU held its share to the planned bytes, within the 30,720
        // bytes the router counts above the pinned weights.
        for (share, measured) in split_shares(&counts).into_iter().zip(gpus) {
            assert!(measured >= share && measured - share < 32 * 1024);
        }
    }

    // Partial offload: llama.cpp's fit decides the shares, so only the
    // GPUs' total and the host row are checked.
    let fit = qualification_report([8_128_079_360, 5_519_647_744], 15_570_251_776);
    let mut partial = split(&[20, 22], None);
    for gpu in &mut partial.split.as_mut().unwrap().gpus {
        gpu.model_bytes = None;
    }
    let verdict = check(&partial, fit.as_ref(), Some(gib(0.55)), &[]);
    let Verdict::Spilled(evidence) = verdict else {
        panic!("{verdict:?}")
    };
    assert!(matches!(evidence, Evidence::GpuShort { split: true, .. }));
    assert_eq!(
        evidence.to_string(),
        "the router reports 13,015 MiB of weights on the GPUs; full offload puts at least \
         16,198 MiB there"
    );
    // Its host row alone also reads as the spill: 3,509,649,408 bytes
    // above full offload's.
    assert_eq!(15_570_251_776 - host_full, 3_509_649_408);
    let host_only = qualification_report([8_516_134_144, 8_641_242_368], 15_570_251_776);
    assert!(matches!(
        check(&partial, host_only.as_ref(), Some(gib(0.55)), &[]),
        Verdict::Spilled(Evidence::HostOver { .. })
    ));
    // A one-GPU load short on the GPU still says so in the singular.
    let one = report(gib(15.5), 12_060_602_368);
    let Verdict::Spilled(evidence) = classify(EXPECTED, one, Some(gib(0.55)), None) else {
        panic!("a one-GPU spill")
    };
    assert_eq!(
        evidence.to_string(),
        "the router reports 15,872 MiB of weights on the GPU; full offload puts at least \
         16,198 MiB there"
    );
}

#[test]
fn the_split_rules_have_their_own_identity() {
    // A launch on several GPUs folds this text into its capacity preset
    // digest; one GPU keeps rules_identity. Quip splits with pipeline
    // parallelism off, so nothing is checked and the check's constants are
    // left out; on, it names them, or says it is unchecked without one
    // copy's size.
    assert_eq!(
        rules_identity_multi(),
        "quip-placement-multi-v1 memory_report:sum>=99%,each>=99%-of-share,host<=105% \
         rss_file:<gpu/4 worker_vram:max(expected/200,128MiB) \
         pipeline:off full:all-agree-and-two-or-rss-only"
    );
    assert_eq!(
        multi_rules_identity(PipelineMode::On, Some(271)),
        "quip-placement-multi-v1 memory_report:sum>=99%,each>=99%-of-share,host<=105% \
         rss_file:<gpu/4 worker_vram:max(expected/200,128MiB) \
         pipeline:host_compute-21105984B>=2.5x271B/token full:all-agree-and-two-or-rss-only"
    );
    assert_eq!(
        multi_rules_identity(PipelineMode::On, None),
        "quip-placement-multi-v1 memory_report:sum>=99%,each>=99%-of-share,host<=105% \
         rss_file:<gpu/4 worker_vram:max(expected/200,128MiB) \
         pipeline:unchecked full:all-agree-and-two-or-rss-only"
    );
    assert_eq!(
        multi_rules_identity(PipelineMode::Off, None),
        rules_identity_multi()
    );
    assert_ne!(rules_identity_multi(), rules_identity());
}

fn frames(parser: &mut EventParser, bytes: &[u8]) -> Vec<Option<Vec<u8>>> {
    let mut frames = Vec::new();
    parser.feed(bytes, &mut frames);
    frames
        .into_iter()
        .map(|frame| match frame {
            Frame::Data(data) => Some(data),
            Frame::Dropped => None,
        })
        .collect()
}

#[test]
fn the_event_parser_splits_data_payloads_across_chunks() {
    let mut parser = EventParser::default();
    assert!(frames(&mut parser, b"data: {\"a\"").is_empty());
    assert_eq!(
        frames(
            &mut parser,
            b":1}\r\n\r\n: comment\nevent: x\nid: 1\ndata: one\ndata:two\n\n\n"
        ),
        [Some(b"{\"a\":1}".to_vec()), Some(b"one\ntwo".to_vec())]
    );
    // An oversized event is dropped as a whole and the next one is read.
    let mut huge = b"data: ".to_vec();
    huge.extend(std::iter::repeat_n(b'x', MAX_EVENT_BYTES + 1));
    assert!(frames(&mut parser, &huge).is_empty());
    assert_eq!(
        frames(&mut parser, b"\ndata: more\n\ndata: next\n\n"),
        [None, Some(b"next".to_vec())]
    );
}

#[test]
fn reports_follow_the_latest_status_change() {
    let reports = MemoryReports::new();
    reports.connected();
    let mark = reports.mark();
    reports.status(Some(Status::Loaded(measured_full())));
    let state = reports.snapshot();
    assert_eq!(
        (state.connection, state.loads, state.report),
        (1, 1, measured_full())
    );
    assert!(state.loads > mark.loads);
    reports.status(Some(Status::Other));
    assert_eq!(reports.snapshot().report, None);
    reports.status(Some(Status::Loaded(measured_full())));
    reports.status(None);
    assert_eq!(reports.snapshot().report, None);
    reports.disconnected();
    let state = reports.snapshot();
    assert_eq!(
        (state.connection, state.connected, state.loads),
        (1, false, 0)
    );
}

#[tokio::test]
async fn a_report_from_before_a_reconnect_is_never_matched() {
    let reports = MemoryReports::new();
    reports.connected();
    let mark = reports.mark();
    reports.disconnected();
    reports.connected();
    reports.status(Some(Status::Loaded(measured_full())));
    assert_eq!(
        reports.report_after(mark, Duration::from_millis(50)).await,
        None
    );
    // The latest report is still there for a model found loaded.
    assert_eq!(
        reports.current(Duration::from_millis(50)).await,
        measured_full()
    );
    let mark = reports.mark();
    assert_eq!(
        reports.report_after(mark, Duration::from_millis(50)).await,
        None
    );
}

async fn wait_until(mut condition: impl FnMut() -> bool) {
    timeout(Duration::from_secs(10), async {
        while !condition() {
            sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("condition never held");
}

#[tokio::test]
async fn the_stream_reader_survives_reconnects() {
    let fake = FakeRouter::start().await;
    let reports = MemoryReports::new();
    let _task = watch_memory_reports(fake.router(true), reports.clone());
    wait_until(|| reports.snapshot().connected).await;

    fake.event("model_status", json!({"status": "loaded"}));
    fake.event(
        "status_change",
        json!({"status": "loaded", "info": {"notes": "text"}, "memory": full_offload_memory()}),
    );
    wait_until(|| reports.snapshot().loads == 1).await;
    assert_eq!(reports.snapshot().report, measured_full());

    fake.drop_streams();
    wait_until(|| fake.sse_connections() == 2 && reports.snapshot().connected).await;
    let state = reports.snapshot();
    assert_eq!((state.connection, state.loads, state.report), (2, 0, None));

    // Events of other models and raw payloads that are not events are skipped.
    fake.raw_event(
        json!({"model": "other", "event": "status_change", "data": {"status": "loaded", "memory": memory(1, 1)}})
            .to_string(),
    );
    fake.raw_event("not json".into());
    fake.event(
        "status_change",
        json!({"status": "loaded", "memory": memory(9, 4)}),
    );
    wait_until(|| reports.snapshot().loads == 1).await;
    assert_eq!(reports.snapshot().report, report(9, 4));

    // Loading progress in the router's format.
    fake.progress(0.0);
    fake.progress(0.0);
    fake.progress(0.3);
    wait_until(|| reports.advances() == 2).await;
    assert_eq!(reports.snapshot().report, None);
}

#[tokio::test]
async fn the_key_is_sent_only_to_the_owned_listener() {
    let fake = FakeRouter::start().await;
    let reports = MemoryReports::new();
    let _task = watch_memory_reports(fake.router(false), reports.clone());
    sleep(Duration::from_millis(600)).await;
    assert_eq!(fake.sse_connections(), 0);
    assert!(!reports.snapshot().connected);
}

#[test]
fn stat_fields_follow_the_last_parenthesis() {
    let stat = "4242 (llama (server) x) S 77 4242 4242 0 -1 4194560 0 0 0 0 0 0 0 0 20 0 1 0 98765 1000 100\n";
    assert_eq!(parent_and_start(stat), Some((77, 98_765)));
    assert_eq!(parent_and_start("4242 (llama-server) S 77"), None);
    assert_eq!(parent_and_start("no parenthesis"), None);
}

fn process(root: &Path, pid: u32, parent: u32, start: u64, status: &str) {
    let directory = root.join(pid.to_string());
    fs::create_dir_all(&directory).unwrap();
    fs::write(
        directory.join("stat"),
        format!(
            "{pid} (llama-server) S {parent} 1 1 0 -1 0 0 0 0 0 0 0 0 0 20 0 1 0 {start} 1 1\n"
        ),
    )
    .unwrap();
    fs::write(directory.join("status"), status).unwrap();
}

#[tokio::test]
async fn the_worker_is_the_routers_only_child_with_its_start_time() {
    let root = tempfile::tempdir().unwrap();
    let check = PlacementCheck::new(EXPECTED, MemoryReports::new())
        .with_proc_root(root.path().to_owned(), Duration::ZERO);
    assert_eq!(check.worker(10).await, None);
    process(
        root.path(),
        11,
        10,
        500,
        "Name:\tllama-server\nRssFile:\t  580000 kB\n",
    );
    process(root.path(), 12, 1, 600, "Name:\tother\n");
    fs::create_dir(root.path().join("self")).unwrap();
    let worker = check.worker(10).await.unwrap();
    assert_eq!(
        worker,
        Worker {
            pid: 11,
            start: 500
        }
    );
    assert_eq!(check.rss_file(worker).await, Some(580_000 * 1024));

    assert!(!worker.replaced(root.path()));
    // A reused PID is a different process.
    process(
        root.path(),
        11,
        10,
        501,
        "Name:\tllama-server\nRssFile:\t  1 kB\n",
    );
    assert_eq!(check.rss_file(worker).await, None);
    assert!(worker.replaced(root.path()));
    fs::write(root.path().join("11/stat"), "unknown").unwrap();
    assert!(!worker.replaced(root.path()));
    process(root.path(), 11, 10, 501, "");
    // Two children leave the worker unknown.
    process(root.path(), 13, 10, 700, "Name:\tllama-server\n");
    assert_eq!(check.worker(10).await, None);

    for status in [
        "RssFile:\t580000\n",
        "RssFile:\t580000 MB\n",
        "RssFile:\tmany kB\n",
        "VmRSS:\t1 kB\n",
    ] {
        fs::write(root.path().join("11/status"), status).unwrap();
        assert_eq!(rss_file_bytes(root.path(), 11), None, "{status}");
    }
}

#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
#[tokio::test]
async fn cancelled_discovery_keeps_every_observed_child_until_exit() {
    use super::super::slots::Bindings;
    use std::process::Stdio;

    // Give each real process its own group. Isolate the test's child
    // list from other concurrent tests, retaining actual PID start times.
    let children = || {
        tokio::process::Command::new("/bin/cat")
            .env_clear()
            .process_group(0)
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .kill_on_drop(true)
            .spawn()
            .unwrap()
    };
    let mut first = children();
    let mut second = children();
    let root = tempfile::tempdir().unwrap();
    for child in [&first, &second] {
        let worker = Worker::observed_child(child.id().unwrap());
        process(root.path(), worker.pid, 10, worker.start, "");
    }

    let slots = Bindings::default();
    let scan = slots.discovery().unwrap();
    let (pause, resume) = std::sync::mpsc::channel();
    let (complete, done) = tokio::sync::oneshot::channel();
    let (running, started) = tokio::sync::oneshot::channel();
    let handle = tokio::task::spawn_blocking(move || {
        running.send(()).unwrap();
        resume.recv_timeout(Duration::from_secs(5)).unwrap();
        let observed = find_worker(root.path(), 10, Some(scan));
        complete.send(observed).unwrap();
    });
    started.await.unwrap();
    handle.abort();
    drop(handle);
    slots.close();
    assert!(slots.discovery().is_none());
    assert!(!slots.workers_gone());
    pause.send(()).unwrap();
    // Ambiguity prevents admission. Both identities must survive it.
    assert_eq!(done.await.unwrap(), None);
    for child in [&mut first, &mut second] {
        assert!(!slots.workers_gone());
        drop(child.stdin.take());
        assert!(
            tokio::time::timeout(Duration::from_secs(5), child.wait())
                .await
                .unwrap()
                .unwrap()
                .success()
        );
    }
    assert!(slots.workers_gone());
}
