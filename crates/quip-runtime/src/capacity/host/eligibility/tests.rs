use super::*;
use crate::capacity::host::{
    LinuxFacts, MacFacts, PlatformFacts,
    gpu::tests::{FIRST, FakeGpus, SECOND, details, device},
};

const RTX_4090: &str = "NVIDIA GeForce RTX 4090";
const FOOTER: &str = "To use another inference server instead, set mode = \"external_qwen\" with `quip settings edit`.";

fn linux_host(memory_total_kib: u64) -> HostFacts {
    HostFacts {
        os: "linux".into(),
        arch: "x86_64".into(),
        platform: PlatformFacts::Linux(LinuxFacts {
            memory_total_kib: Some(memory_total_kib),
            ..LinuxFacts::default()
        }),
    }
}

fn qualification_host() -> HostFacts {
    linux_host(65_520_244)
}

fn mac_host(arch: &str, memory_bytes: u64, os_version: &str, translated: bool) -> HostFacts {
    HostFacts {
        os: "macos".into(),
        arch: arch.into(),
        platform: PlatformFacts::Mac(MacFacts {
            memory_bytes: Some(memory_bytes),
            os_version: Some(os_version.into()),
            translated,
            ..MacFacts::default()
        }),
    }
}

fn gpus(devices: Vec<GpuDevice>) -> FakeGpus {
    FakeGpus {
        devices,
        details: Some(Vec::new()),
        ..FakeGpus::default()
    }
}

fn message(eligibility: Eligibility) -> String {
    eligibility.into_result().unwrap_err().to_string()
}

#[test]
fn every_unmet_linux_requirement_is_listed_with_required_and_found_values() {
    let mut eligibility = Eligibility::llama(
        &linux_host(32_715_572),
        &gpus(vec![device(
            FIRST,
            "NVIDIA GeForce RTX 3080",
            "8.6",
            10_240,
            "560.35.03",
        )]),
        EligibilityOptions::default(),
    );
    eligibility.require_disk(
        "Q3_K_M weights",
        "/home/u/.quip/models",
        30_615_031_392,
        12_884_901_888,
    );
    // Enough space is not a requirement left unmet.
    eligibility.require_disk("F16 projector", "/home/u/.quip/models", 1, 1);
    assert_eq!(eligibility.gpu, None);
    let Requirement::Gpu {
        found: GpuFound::Devices(verdicts),
        ..
    } = &eligibility.unmet[1]
    else {
        panic!("{:?}", eligibility.unmet);
    };
    assert_eq!(
        verdicts[0].shortfalls,
        [
            GpuShortfall::ComputeCapability,
            GpuShortfall::Memory,
            GpuShortfall::Driver
        ]
    );
    // No option accepts a GPU that misses a requirement.
    assert_eq!(
        eligibility
            .clone()
            .into_result()
            .unwrap_err()
            .unqualified_gpu(),
        None
    );
    assert_eq!(
        message(eligibility),
        format!(
            "Quip's managed inference cannot run on this machine:\n  \
             - System RAM: need at least 60 GiB; found 31.2 GiB\n  \
             - NVIDIA GPU: need an RTX 4090 (compute 8.9, at least 24,000 MiB, driver 570.124.06 \
             or newer); found NVIDIA GeForce RTX 3080 (compute 8.6, 10,240 MiB, driver \
             560.35.03)\n  \
             - Disk: Q3_K_M weights need 30,615,031,392 bytes in /home/u/.quip/models; \
             12,884,901,888 free\n\
             {FOOTER}"
        )
    );
}

#[test]
fn each_gpu_shortfall_names_the_field_that_falls_short() {
    let cases = [
        (
            device(FIRST, RTX_4090, "8.9", 24_564, "570.124.05"),
            vec![GpuShortfall::Driver],
            "driver 570.124.05)",
        ),
        (
            device(FIRST, RTX_4090, "9.0", 24_564, "595.91.07"),
            vec![GpuShortfall::ComputeCapability],
            "(compute 9.0,",
        ),
        (
            device(FIRST, RTX_4090, "8.9", 23_999, "595.91.07"),
            vec![GpuShortfall::Memory],
            "23,999 MiB",
        ),
        (
            GpuDevice {
                compute_capability: None,
                memory_total_mib: None,
                driver: None,
                ..device(FIRST, RTX_4090, "", 0, "")
            },
            vec![
                GpuShortfall::ComputeCapability,
                GpuShortfall::Memory,
                GpuShortfall::Driver,
            ],
            "found NVIDIA GeForce RTX 4090 (compute unknown, memory unknown, driver unknown)",
        ),
    ];
    for (device, shortfalls, found) in cases {
        assert_eq!(LLAMA_GPU.shortfalls(&device, None), shortfalls);
        assert!(!LLAMA_GPU.qualifies(&device));
        let eligibility = Eligibility::llama(
            &qualification_host(),
            &gpus(vec![device]),
            EligibilityOptions::default(),
        );
        assert_eq!(eligibility.unmet.len(), 1);
        let line = eligibility.unmet[0].line();
        assert!(line.contains(found), "{line}");
    }
}

#[test]
fn mig_and_a_prohibited_compute_mode_are_unmet_and_an_exclusive_or_display_gpu_is_noted() {
    let inventory = |first: GpuDetails, second: GpuDetails| FakeGpus {
        devices: vec![
            device(FIRST, RTX_4090, "8.9", 24_564, "595.91.07"),
            device(SECOND, RTX_4090, "8.9", 24_564, "595.91.07"),
        ],
        details: Some(vec![first, second]),
        ..FakeGpus::default()
    };
    let check = |inventory: FakeGpus| {
        Eligibility::llama(
            &qualification_host(),
            &inventory,
            EligibilityOptions::default(),
        )
    };
    // The engine uses the lowest UUID, so a usable second GPU does not help
    // when the first one is in MIG mode or allows no CUDA context.
    let mig = check(inventory(
        details(FIRST, ComputeMode::Default, Some(true), false),
        details(SECOND, ComputeMode::Default, None, false),
    ));
    assert_eq!(mig.gpu, None);
    assert_eq!(
        mig.unmet[0].line(),
        "NVIDIA GPU: need an RTX 4090 (compute 8.9, at least 24,000 MiB, driver 570.124.06 or \
         newer, MIG disabled); found NVIDIA GeForce RTX 4090 (compute 8.9, 24,564 MiB, driver \
         595.91.07, MIG enabled)"
    );
    let prohibited = check(inventory(
        details(FIRST, ComputeMode::Prohibited, Some(true), false),
        details(SECOND, ComputeMode::Default, None, false),
    ));
    assert_eq!(
        prohibited.unmet[0].line(),
        "NVIDIA GPU: need an RTX 4090 (compute 8.9, at least 24,000 MiB, driver 570.124.06 or \
         newer, MIG disabled, a compute mode that allows CUDA); found NVIDIA GeForce RTX 4090 \
         (compute 8.9, 24,564 MiB, driver 595.91.07, MIG enabled, compute mode Prohibited)"
    );
    // The second GPU's details do not matter.
    let second = check(inventory(
        details(FIRST, ComputeMode::Default, None, false),
        details(SECOND, ComputeMode::Prohibited, Some(true), true),
    ));
    assert!(second.is_eligible());
    assert_eq!(second.gpu.unwrap().device.uuid, FIRST);
    assert_eq!(
        second.notices,
        ["Quip uses one GPU, GPU-00000001…; multi-GPU instances are not supported yet."]
    );

    // Exclusive-process mode and an attached display leave the GPU
    // eligible; a GeForce card's `[N/A]` MIG mode is not a shortfall.
    let inventory = FakeGpus {
        devices: vec![device(FIRST, RTX_4090, "8.9", 24_564, "595.91.07")],
        details: Some(vec![details(
            FIRST,
            ComputeMode::ExclusiveProcess,
            None,
            true,
        )]),
        ..FakeGpus::default()
    };
    let eligibility = Eligibility::llama(
        &qualification_host(),
        &inventory,
        EligibilityOptions::default(),
    )
    .into_result()
    .unwrap();
    assert_eq!(eligibility.gpu.as_ref().unwrap().device.uuid, FIRST);
    assert!(!eligibility.gpu.as_ref().unwrap().unqualified);
    assert_eq!(
        eligibility.notices,
        [
            "The GPU is in Exclusive_Process compute mode, so Quip's llama.cpp worker must be \
             its only compute process.",
            "The GPU drives a display, whose memory use varies and lowers the context Quip can \
             hold.",
        ]
    );
}

#[test]
fn a_failing_detail_query_leaves_the_device_query_and_eligibility_intact() {
    let inventory = FakeGpus {
        devices: vec![device(FIRST, RTX_4090, "8.9", 24_564, "595.91.07")],
        details: None,
        ..FakeGpus::default()
    };
    let eligibility = Eligibility::llama(
        &qualification_host(),
        &inventory,
        EligibilityOptions::default(),
    );
    assert!(eligibility.is_eligible());
    let gpu = eligibility.gpu.as_ref().unwrap();
    assert_eq!(gpu.details, None);
    assert_eq!(eligibility.notices.len(), 1);
    assert!(
        eligibility.notices[0].starts_with(
            "Could not read the GPU's compute mode, MIG mode and display state (Field"
        ),
        "{:?}",
        eligibility.notices
    );

    // A detail row for another GPU, or none, is the same as unknown.
    let inventory = FakeGpus {
        devices: vec![device(FIRST, RTX_4090, "8.9", 24_564, "595.91.07")],
        details: Some(vec![details(
            SECOND,
            ComputeMode::Prohibited,
            Some(true),
            true,
        )]),
        ..FakeGpus::default()
    };
    let eligibility = Eligibility::llama(
        &qualification_host(),
        &inventory,
        EligibilityOptions::default(),
    );
    assert!(eligibility.is_eligible() && eligibility.notices.is_empty());
}

#[test]
fn an_unreadable_or_empty_gpu_inventory_is_unmet_with_the_reason() {
    let missing = FakeGpus {
        devices_error: Some(io::ErrorKind::NotFound),
        ..FakeGpus::default()
    };
    let lines: Vec<String> = Eligibility::llama(
        &qualification_host(),
        &missing,
        EligibilityOptions::default(),
    )
    .unmet
    .iter()
    .map(Requirement::line)
    .collect();
    assert_eq!(
        lines,
        [
            "NVIDIA GPU: need an RTX 4090 (compute 8.9, at least 24,000 MiB, driver 570.124.06 or \
          newer); found none, because nvidia-smi was not found; install the NVIDIA driver"
        ]
    );
    let hanging = FakeGpus {
        devices_error: Some(io::ErrorKind::TimedOut),
        ..FakeGpus::default()
    };
    let line = Eligibility::llama(
        &qualification_host(),
        &hanging,
        EligibilityOptions::default(),
    )
    .unmet[0]
        .line();
    assert!(
        line.ends_with("found none, because nvidia-smi failed: scripted device query failure"),
        "{line}"
    );
    let line = Eligibility::llama(
        &qualification_host(),
        &gpus(vec![]),
        EligibilityOptions::default(),
    )
    .unmet[0]
        .line();
    assert!(line.ends_with("; found no NVIDIA GPU"), "{line}");
}

#[test]
fn an_unqualified_gpu_is_refused_by_default_and_marked_when_allowed() {
    let ada = device(
        FIRST,
        "NVIDIA RTX 6000 Ada Generation",
        "8.9",
        49_140,
        "595.91.07",
    );
    let refused = Eligibility::llama(
        &qualification_host(),
        &gpus(vec![ada.clone()]),
        EligibilityOptions::default(),
    );
    // The refusal names the GPU the option would accept.
    assert_eq!(
        refused.clone().into_result().unwrap_err().unqualified_gpu(),
        Some(&ada)
    );
    assert_eq!(
        message(refused),
        format!(
            "Quip's managed inference cannot run on this machine:\n  \
             - NVIDIA GPU: need an RTX 4090 (compute 8.9, at least 24,000 MiB, driver 570.124.06 \
             or newer); found NVIDIA RTX 6000 Ada Generation (compute 8.9, 49,140 MiB, driver \
             595.91.07), which meets these requirements but is not a qualified model\n\
             {FOOTER}"
        )
    );

    let allowed = Eligibility::llama(
        &qualification_host(),
        &gpus(vec![ada.clone()]),
        EligibilityOptions {
            allow_unqualified_gpu: true,
        },
    )
    .into_result()
    .unwrap();
    assert_eq!(
        allowed.gpu,
        Some(SelectedGpu {
            device: ada.clone(),
            details: None,
            unqualified: true,
        })
    );
    assert_eq!(
        allowed.notices,
        [
            "The NVIDIA RTX 6000 Ada Generation is not a qualified GPU. Quip uses it because \
          unqualified GPUs are allowed, and marks its measurements as unqualified."
        ]
    );

    // Permission never turns an ineligible GPU into an unqualified one.
    let small = device(FIRST, "NVIDIA GeForce RTX 4080", "8.9", 16_376, "595.91.07");
    let refused = Eligibility::llama(
        &qualification_host(),
        &gpus(vec![small]),
        EligibilityOptions {
            allow_unqualified_gpu: true,
        },
    );
    assert!(!refused.is_eligible());
    assert!(!refused.unmet[0].line().contains("qualified model"));

    // A qualified GPU wins over an unqualified one even with a lower UUID,
    // and several eligible GPUs are noted.
    let qualified = device(SECOND, RTX_4090, "8.9", 24_564, "595.91.07");
    let chosen = Eligibility::llama(
        &qualification_host(),
        &gpus(vec![ada, qualified.clone()]),
        EligibilityOptions {
            allow_unqualified_gpu: true,
        },
    );
    let gpu = chosen.gpu.as_ref().unwrap();
    assert_eq!((&gpu.device, gpu.unqualified), (&qualified, false));
    assert_eq!(
        chosen.notices,
        ["Quip uses one GPU, GPU-00000002…; multi-GPU instances are not supported yet."]
    );
}

#[test]
fn the_lowest_qualified_uuid_is_selected_as_the_engine_selects_it() {
    let inventory = gpus(vec![
        device(SECOND, RTX_4090, "8.9", 24_564, "595.91.07"),
        device(FIRST, RTX_4090, "8.9", 24_564, "595.91.07"),
    ]);
    let eligibility = Eligibility::llama(
        &qualification_host(),
        &inventory,
        EligibilityOptions::default(),
    );
    assert_eq!(eligibility.gpu.unwrap().device.uuid, FIRST);
}

#[test]
fn another_platform_is_named_without_probing_linux_hardware() {
    let mac = mac_host("aarch64", 137_438_953_472, "27.2.1", false);
    let unreachable = FakeGpus {
        devices_error: Some(io::ErrorKind::Other),
        ..FakeGpus::default()
    };
    let eligibility = Eligibility::llama(&mac, &unreachable, EligibilityOptions::default());
    assert_eq!(
        eligibility
            .unmet
            .iter()
            .map(Requirement::line)
            .collect::<Vec<_>>(),
        ["Platform: need x86_64 Linux; found macos aarch64"]
    );
    // ARM64 Linux is named, and its RAM and GPU are still checked.
    let arm = HostFacts {
        arch: "aarch64".into(),
        ..linux_host(32 << 20)
    };
    let lines: Vec<String> = Eligibility::llama(&arm, &gpus(vec![]), EligibilityOptions::default())
        .unmet
        .iter()
        .map(Requirement::line)
        .collect();
    assert_eq!(lines.len(), 3, "{lines:?}");
    assert_eq!(lines[0], "Platform: need x86_64 Linux; found linux aarch64");
    assert_eq!(lines[1], "System RAM: need at least 60 GiB; found 32 GiB");
}

#[test]
fn every_unmet_mac_requirement_is_listed() {
    let eligible = Eligibility::omlx(&mac_host("aarch64", 137_438_953_472, "27.2.1", false));
    assert!(eligible.is_eligible(), "{:?}", eligible.unmet);
    assert_eq!(eligible.machine, Machine::Mac);

    let small = Eligibility::omlx(&mac_host("aarch64", 64 << 30, "27.2.1", false));
    assert_eq!(
        message(small),
        format!(
            "Quip's managed inference cannot run on this Mac:\n  \
             - Unified memory: need at least 96 GiB for the resident 8-bit profile; found 64 GiB\n\
             {FOOTER}"
        )
    );

    let rosetta = Eligibility::omlx(&mac_host("x86_64", 64 << 30, "14.6.1", true))
        .into_result()
        .unwrap_err();
    let lines: Vec<String> = rosetta.unmet.iter().map(Requirement::line).collect();
    assert_eq!(
        lines,
        [
            "Quip build: need the arm64 build; found the x86_64 build running under Rosetta. \
             Install the arm64 build of Quip",
            "macOS: need 15 or newer; found 14.6.1",
            "Unified memory: need at least 96 GiB for the resident 8-bit profile; found 64 GiB",
        ]
    );
    assert_eq!(
        rosetta.summary(),
        "Quip build: need the arm64 build; found the x86_64 build running under Rosetta. \
         Install the arm64 build of Quip. macOS: need 15 or newer; found 14.6.1. Unified memory: \
         need at least 96 GiB for the resident 8-bit profile; found 64 GiB."
    );

    let intel = Eligibility::omlx(&mac_host("x86_64", 137_438_953_472, "15.7", false));
    assert_eq!(
        intel.unmet,
        [Requirement::Platform {
            need: "Apple Silicon",
            found: "an Intel Mac (x86_64)".into(),
        }]
    );
    let unknown = Eligibility::omlx(&HostFacts {
        platform: PlatformFacts::Mac(MacFacts::default()),
        ..mac_host("aarch64", 0, "", false)
    });
    assert_eq!(
        unknown
            .unmet
            .iter()
            .map(Requirement::line)
            .collect::<Vec<_>>(),
        [
            "macOS: need 15 or newer; found an unknown version",
            "Unified memory: need at least 96 GiB for the resident 8-bit profile; found an \
             unknown amount",
        ]
    );
    let linux = Eligibility::omlx(&qualification_host());
    assert_eq!(linux.machine, Machine::Other);
    assert_eq!(
        linux.unmet,
        [Requirement::Platform {
            need: "native Apple Silicon macOS",
            found: "linux x86_64".into(),
        }]
    );
}

#[test]
fn memory_below_a_floor_never_prints_as_the_floor() {
    assert_eq!(gib(64 << 30), "64 GiB");
    assert_eq!(gib((60 << 30) - 1), "59.9 GiB");
    assert_eq!(gib(65_520_244 * 1024), "62.4 GiB");
}
