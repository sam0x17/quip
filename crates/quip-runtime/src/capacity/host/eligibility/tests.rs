use super::*;
use crate::capacity::host::{
    LinuxFacts, MacFacts, PlatformFacts,
    gpu::tests::{FIRST, FakeGpus, SECOND, THIRD, details, device, indexed},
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
        &GpuChoice::All,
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
            &GpuChoice::All,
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
            &GpuChoice::All,
        )
    };
    // The engine reads the details too, so it uses the second GPU when the
    // first one is in MIG mode.
    let mig = check(inventory(
        details(FIRST, ComputeMode::Default, Some(true), false),
        details(SECOND, ComputeMode::Default, None, false),
    ));
    assert!(mig.is_eligible());
    assert_eq!(mig.gpu.unwrap().device.uuid, SECOND);
    assert_eq!(
        mig.notices,
        [
            "Quip uses one GPU, GPU-00000002….",
            "GPU-00000001… is not used: MIG enabled."
        ]
    );
    // Alone, such a GPU leaves the requirement it misses unmet.
    let alone = |details: GpuDetails| {
        check(FakeGpus {
            devices: vec![device(FIRST, RTX_4090, "8.9", 24_564, "595.91.07")],
            details: Some(vec![details]),
            ..FakeGpus::default()
        })
    };
    let mig = alone(details(FIRST, ComputeMode::Default, Some(true), false));
    assert_eq!(mig.gpu, None);
    assert_eq!(
        mig.unmet[0].line(),
        "NVIDIA GPU: need an RTX 4090 (compute 8.9, at least 24,000 MiB, driver 570.124.06 or \
         newer, MIG disabled); found NVIDIA GeForce RTX 4090 (compute 8.9, 24,564 MiB, driver \
         595.91.07, MIG enabled)"
    );
    let prohibited = alone(details(FIRST, ComputeMode::Prohibited, Some(true), false));
    assert_eq!(
        prohibited.unmet[0].line(),
        "NVIDIA GPU: need an RTX 4090 (compute 8.9, at least 24,000 MiB, driver 570.124.06 or \
         newer, MIG disabled, a compute mode that allows CUDA); found NVIDIA GeForce RTX 4090 \
         (compute 8.9, 24,564 MiB, driver 595.91.07, MIG enabled, compute mode Prohibited)"
    );
    // When no GPU can run the model, every GPU is listed.
    let neither = check(inventory(
        details(FIRST, ComputeMode::Default, Some(true), false),
        details(SECOND, ComputeMode::Prohibited, None, false),
    ));
    assert_eq!(
        neither.unmet[0].line(),
        "NVIDIA GPU: need an RTX 4090 (compute 8.9, at least 24,000 MiB, driver 570.124.06 or \
         newer, MIG disabled, a compute mode that allows CUDA); found NVIDIA GeForce RTX 4090 \
         (compute 8.9, 24,564 MiB, driver 595.91.07, MIG enabled); NVIDIA GeForce RTX 4090 \
         (compute 8.9, 24,564 MiB, driver 595.91.07, compute mode Prohibited)"
    );
    // An unused GPU's display and compute mode are not noted; why it is
    // not used is.
    let second = check(inventory(
        details(FIRST, ComputeMode::Default, None, false),
        details(SECOND, ComputeMode::Prohibited, Some(true), true),
    ));
    assert!(second.is_eligible());
    assert_eq!(second.gpu.unwrap().device.uuid, FIRST);
    assert_eq!(
        second.notices,
        [
            "Quip uses one GPU, GPU-00000001….",
            "GPU-00000002… is not used: MIG enabled."
        ]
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
        &GpuChoice::All,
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
        &GpuChoice::All,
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
        &GpuChoice::All,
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
        &GpuChoice::All,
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
        &GpuChoice::All,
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
        &GpuChoice::All,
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
        &GpuChoice::All,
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
        &GpuChoice::All,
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
        &GpuChoice::All,
    );
    assert!(!refused.is_eligible());
    assert!(!refused.unmet[0].line().contains("qualified model"));

    // A qualified GPU comes first even with a higher UUID, and the model
    // is split across both, which are different models.
    let qualified = device(SECOND, RTX_4090, "8.9", 24_564, "595.91.07");
    let chosen = Eligibility::llama(
        &qualification_host(),
        &gpus(vec![ada, qualified.clone()]),
        EligibilityOptions {
            allow_unqualified_gpu: true,
        },
        &GpuChoice::All,
    );
    let gpu = chosen.gpu.as_ref().unwrap();
    assert_eq!((&gpu.device, gpu.unqualified), (&qualified, false));
    assert_eq!(
        chosen.notices,
        [
            "Quip splits the model across 2 GPUs: GPU-00000002… and GPU-00000001….",
            "Quip splits the model across different GPU models (NVIDIA GeForce RTX 4090 and \
             NVIDIA RTX 6000 Ada Generation); it sizes each GPU's share from its own memory.",
            "The NVIDIA RTX 6000 Ada Generation is not a qualified GPU. Quip uses it because \
             unqualified GPUs are allowed, and marks its measurements as unqualified.",
        ]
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
        &GpuChoice::All,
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
    let eligibility = Eligibility::llama(
        &mac,
        &unreachable,
        EligibilityOptions::default(),
        &GpuChoice::All,
    );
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
    let lines: Vec<String> = Eligibility::llama(
        &arm,
        &gpus(vec![]),
        EligibilityOptions::default(),
        &GpuChoice::All,
    )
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

const FOURTH: &str = "GPU-00000004-2345-6789-abcd-ef0123456789";
const FIFTH: &str = "GPU-00000005-2345-6789-abcd-ef0123456789";
/// Sorts below every other test UUID.
const ZERO: &str = "GPU-00000000-2345-6789-abcd-ef0123456789";
const ADA: &str = "NVIDIA RTX 6000 Ada Generation";
const ALLOWED: EligibilityOptions = EligibilityOptions {
    allow_unqualified_gpu: true,
};

fn rtx_4090(uuid: &str) -> GpuDevice {
    device(uuid, RTX_4090, "8.9", 24_564, "595.91.07")
}

fn ada(uuid: &str) -> GpuDevice {
    device(uuid, ADA, "8.9", 49_140, "595.91.07")
}

fn uuids<'a>(gpus: impl IntoIterator<Item = &'a GpuDevice>) -> Vec<&'a str> {
    gpus.into_iter()
        .map(|device| device.uuid.as_str())
        .collect()
}

fn used(selection: &GpuSelection) -> Vec<&str> {
    uuids(selection.used.iter().map(|gpu| &gpu.device))
}

fn excluded(selection: &GpuSelection) -> Vec<(&str, &str)> {
    selection
        .excluded
        .iter()
        .map(|gpu| (gpu.device.uuid.as_str(), gpu.reason.text()))
        .collect()
}

/// A qualified RTX 4090, an unqualified Ada card, a 4090 in MIG mode, a
/// 4090 whose compute mode is Prohibited and a GTX 1080, listed at indexes 1,
/// 0, 2, 3 and 4.
fn mixed_host() -> (Vec<GpuDevice>, Vec<GpuDetails>) {
    let devices = vec![
        rtx_4090(FIRST),
        ada(SECOND),
        rtx_4090(THIRD),
        rtx_4090(FOURTH),
        device(FIFTH, "NVIDIA GeForce GTX 1080", "6.1", 8_192, "595.91.07"),
    ];
    let details = vec![
        indexed(FIRST, 1),
        indexed(SECOND, 0),
        GpuDetails {
            mig_enabled: Some(true),
            ..indexed(THIRD, 2)
        },
        GpuDetails {
            compute_mode: Some(ComputeMode::Prohibited),
            ..indexed(FOURTH, 3)
        },
        indexed(FIFTH, 4),
    ];
    (devices, details)
}

const NOT_QUALIFIED: &str =
    "not a qualified model; quip settings set execution.allow_unqualified_gpu true accepts it";
const MIG: &str = "MIG enabled";
const PROHIBITED: &str = "compute mode Prohibited, which allows no CUDA context";
const OLD_COMPUTE: &str = "compute 6.1, needs 8.9";
const NOT_CHOSEN: &str = "it is not chosen in capacity.gpus";

/// A host that lists several GPUs names the GPUs the model is split
/// across, says when they are different models, notes each used GPU's
/// display and compute mode by name, and says why each other GPU is not
/// used, including a chosen GPU the driver does not list.
#[test]
fn several_gpus_are_each_named_in_the_notices() {
    let (devices, mut details) = mixed_host();
    details[0].display_active = Some(true);
    details[1].compute_mode = Some(ComputeMode::ExclusiveProcess);
    let check = |choice: &GpuChoice| {
        Eligibility::llama(
            &qualification_host(),
            &FakeGpus {
                devices: devices.clone(),
                details: Some(details.clone()),
                ..FakeGpus::default()
            },
            ALLOWED,
            choice,
        )
    };
    let all = check(&GpuChoice::All);
    assert!(all.is_eligible());
    assert_eq!(
        all.notices,
        [
            "Quip splits the model across 2 GPUs: GPU 1 (GPU-00000001…) and GPU 0 \
             (GPU-00000002…).",
            "Quip splits the model across different GPU models (NVIDIA GeForce RTX 4090 and \
             NVIDIA RTX 6000 Ada Generation); it sizes each GPU's share from its own memory.",
            "The NVIDIA RTX 6000 Ada Generation is not a qualified GPU. Quip uses it because \
             unqualified GPUs are allowed, and marks its measurements as unqualified.",
            "GPU 1 (GPU-00000001…) drives a display, whose memory use varies and lowers the \
             context Quip can hold.",
            "GPU 0 (GPU-00000002…) is in Exclusive_Process compute mode, so Quip's llama.cpp \
             worker must be its only compute process.",
            "GPU 2 (GPU-00000003…) is not used: MIG enabled.",
            "GPU 3 (GPU-00000004…) is not used: compute mode Prohibited, which allows no CUDA \
             context.",
            "GPU 4 (GPU-00000005…) is not used: compute 6.1, needs 8.9.",
        ]
    );
    // One chosen GPU of several, and a chosen GPU the driver does not list.
    let missing = "GPU-0b3c56a1-8d2e-4f7a-9c11-2e5d6f708192";
    let one = check(&GpuChoice::listed([FIRST, missing]));
    assert_eq!(
        one.notices,
        [
            "Quip uses one GPU, GPU 1 (GPU-00000001…).",
            "GPU 1 (GPU-00000001…) drives a display, whose memory use varies and lowers the \
             context Quip can hold.",
            "GPU 0 (GPU-00000002…) is not used: it is not chosen in capacity.gpus.",
            "GPU 2 (GPU-00000003…) is not used: MIG enabled.",
            "GPU 3 (GPU-00000004…) is not used: compute mode Prohibited, which allows no CUDA \
             context.",
            "GPU 4 (GPU-00000005…) is not used: compute 6.1, needs 8.9.",
            "GPU-0b3c56a1… is chosen in capacity.gpus but the NVIDIA driver does not list it.",
        ]
    );
    // Three GPUs of one model.
    let three = Eligibility::llama(
        &qualification_host(),
        &FakeGpus {
            devices: vec![rtx_4090(FIRST), rtx_4090(SECOND), rtx_4090(THIRD)],
            details: Some(vec![
                indexed(FIRST, 0),
                indexed(SECOND, 1),
                indexed(THIRD, 2),
            ]),
            ..FakeGpus::default()
        },
        EligibilityOptions::default(),
        &GpuChoice::All,
    );
    assert_eq!(
        three.notices,
        [
            "Quip splits the model across 3 GPUs: GPU 0 (GPU-00000001…), GPU 1 (GPU-00000002…) \
          and GPU 2 (GPU-00000003…)."
        ]
    );
}

#[test]
fn select_all_sorts_every_gpu_into_used_and_excluded_with_its_reason() {
    let (devices, details) = mixed_host();
    let select = |details: Option<&[GpuDetails]>, options, choice: &GpuChoice| {
        LLAMA_GPU.select_all(&devices, details, options, choice)
    };

    // Every eligible qualified GPU is used; the others are listed in the
    // driver's order with the first requirement each misses.
    let all = select(
        Some(&details),
        EligibilityOptions::default(),
        &GpuChoice::All,
    );
    assert_eq!(used(&all), [FIRST]);
    assert_eq!(
        excluded(&all),
        [
            (SECOND, NOT_QUALIFIED),
            (THIRD, MIG),
            (FOURTH, PROHIBITED),
            (FIFTH, OLD_COMPUTE),
        ]
    );
    assert_eq!((all.listed, all.legacy.as_deref()), (5, Some(FIRST)));
    assert!(all.missing.is_empty());
    assert!(!all.used[0].unqualified);

    // The option adds the unqualified card after every qualified one.
    let allowed = select(Some(&details), ALLOWED, &GpuChoice::All);
    assert_eq!(used(&allowed), [FIRST, SECOND]);
    assert!(allowed.used[1].unqualified);
    assert_eq!(
        excluded(&allowed),
        [(THIRD, MIG), (FOURTH, PROHIBITED), (FIFTH, OLD_COMPUTE)]
    );

    // Without the best-effort details, MIG and the compute mode are
    // unknown, which is never a shortfall.
    let unread = select(None, EligibilityOptions::default(), &GpuChoice::All);
    assert_eq!(used(&unread), [FIRST, THIRD, FOURTH]);
    assert_eq!(
        excluded(&unread),
        [(SECOND, NOT_QUALIFIED), (FIFTH, OLD_COMPUTE)]
    );
    assert_eq!(
        used(&select(None, ALLOWED, &GpuChoice::All)),
        [FIRST, THIRD, FOURTH, SECOND]
    );
    // A detail row for another GPU, or none, is the same as unknown.
    let partial = [indexed(FIRST, 1)];
    assert_eq!(
        used(&select(
            Some(&partial),
            EligibilityOptions::default(),
            &GpuChoice::All
        )),
        [FIRST, THIRD, FOURTH]
    );

    // A list uses only the eligible GPUs it names. A GPU that cannot run
    // the model keeps that reason whether it is chosen or not, and a chosen
    // UUID the driver does not list is missing.
    let absent = "GPU-0b3c56a1-8d2e-4f7a-9c11-2e5d6f708192";
    let listed = GpuChoice::Listed(vec![SECOND.into(), THIRD.into(), absent.into()]);
    let subset = select(Some(&details), EligibilityOptions::default(), &listed);
    assert!(subset.used.is_empty());
    assert_eq!(
        excluded(&subset),
        [
            (FIRST, NOT_CHOSEN),
            (SECOND, NOT_QUALIFIED),
            (THIRD, MIG),
            (FOURTH, PROHIBITED),
            (FIFTH, OLD_COMPUTE),
        ]
    );
    assert_eq!(subset.missing, [absent]);
    // The legacy pick ignores the choice and the details.
    assert_eq!(subset.legacy.as_deref(), Some(FIRST));
    assert_eq!(subset.legacy_device(), Some(&devices[0]));

    let subset = select(Some(&details), ALLOWED, &listed);
    assert_eq!(used(&subset), [SECOND]);
    assert_eq!(
        excluded(&subset),
        [
            (FIRST, NOT_CHOSEN),
            (THIRD, MIG),
            (FOURTH, PROHIBITED),
            (FIFTH, OLD_COMPUTE),
        ]
    );
    let subset = select(None, EligibilityOptions::default(), &listed);
    assert_eq!(used(&subset), [THIRD]);

    // UUIDs match without regard to case.
    let upper = GpuChoice::Listed(vec![FIRST.to_uppercase()]);
    let chosen = select(Some(&details), EligibilityOptions::default(), &upper);
    assert_eq!(used(&chosen), [FIRST]);
    assert!(chosen.missing.is_empty());

    // No GPU, or none that qualifies, leaves no legacy pick.
    let none = LLAMA_GPU.select_all(&[], None, ALLOWED, &GpuChoice::All);
    assert_eq!((none.listed, none.legacy, none.used.len()), (0, None, 0));
    let old = LLAMA_GPU.select_all(&devices[4..], None, ALLOWED, &GpuChoice::All);
    assert_eq!((old.legacy.as_deref(), old.legacy_device()), (None, None));
    // A GPU listed twice is one device.
    let twice = [rtx_4090(FIRST), rtx_4090(FIRST)];
    let once = LLAMA_GPU.select_all(&twice, None, ALLOWED, &GpuChoice::All);
    assert_eq!((used(&once), once.listed), (vec![FIRST], 1));
}

#[test]
fn only_a_proven_shortfall_on_a_qualified_pair_changes_membership() {
    // The last block is the last allocated block, before prediction.
    for (index, required) in [1_400_954_560, 1_148_500_992].into_iter().enumerate() {
        assert!(split_impossible(index, required - 1));
        assert!(!split_impossible(index, required));
    }
    let mut files = linux_ladder(&MODEL_CATALOG[0])[0].linux_files().unwrap();
    files.weights_bytes.layer_layout = None;
    assert_eq!(split_member_bytes(files, 2, 0), None);

    let pair = [rtx_4090(SECOND), rtx_4090(FIRST)];
    let budgets = |a, b| GpuChoice::budgets([(FIRST.into(), a), (SECOND.into(), b)].into());
    let select = |choice: &GpuChoice| LLAMA_GPU.select_all(&pair, None, ALLOWED, choice);
    for (a, b) in [
        (6, 100),
        (100, 5),
        (100, 60),
        (75, 75),
        (100, 100),
        (1, 1),
        (99, 1),
    ] {
        assert_eq!(used(&select(&budgets(a, b))), [FIRST, SECOND]);
    }
    assert_eq!(used(&select(&budgets(100, 0))), [FIRST]);
    assert_eq!(used(&select(&budgets(0, 1))), [SECOND]);

    let choice = budgets(100, 1);
    assert_eq!(used(&select(&choice)), [FIRST]);
    assert_eq!(
        used(&LLAMA_GPU.select_all(&pair, Some(&[]), ALLOWED, &budgets(1, 100))),
        [SECOND]
    );
    let custom = GpuRequirements {
        min_memory_mib: 20_000,
        ..LLAMA_GPU
    };
    assert_eq!(
        used(&custom.select_all(&pair, None, ALLOWED, &choice)),
        [FIRST, SECOND]
    );
    for devices in [
        vec![rtx_4090(FIRST), ada(SECOND)],
        vec![rtx_4090(FIRST), rtx_4090(SECOND), ada(SECOND)],
        vec![rtx_4090(FIRST), rtx_4090(SECOND), rtx_4090(THIRD)],
    ] {
        assert_eq!(
            used(&LLAMA_GPU.select_all(&devices, None, ALLOWED, &choice)),
            [FIRST, SECOND]
        );
    }
    for rows in [
        [indexed(FIRST, 0), indexed(FIRST, 1)],
        [indexed(FIRST, 0), indexed(SECOND, 0)],
        [indexed(SECOND, 0), indexed(THIRD, 1)],
    ] {
        assert_eq!(
            used(&LLAMA_GPU.select_all(&pair, Some(&rows), ALLOWED, &choice)),
            [FIRST, SECOND]
        );
    }
    for (second_bus, count) in [("0000:0a:00.0", 2), ("0a:00.0", 2), ("0000:0b:00.0", 1)] {
        let mut rows = [indexed(FIRST, 0), indexed(SECOND, 1)];
        rows[0].pci_bus_id = Some("00000000:0A:00.0".into());
        rows[1].pci_bus_id = Some(second_bus.into());
        assert_eq!(
            LLAMA_GPU
                .select_all(&pair, Some(&rows), ALLOWED, &choice)
                .used
                .len(),
            count,
            "{second_bus}"
        );
    }
    let missing = select(&GpuChoice::budgets(
        [(FIRST.into(), 100), (SECOND.into(), 1), (THIRD.into(), 75)].into(),
    ));
    assert_eq!(used(&missing), [FIRST, SECOND]);
    assert_eq!(missing.missing, [THIRD]);
    let mut unknown = pair;
    unknown[1].memory_total_mib = None;
    assert_eq!(
        used(&LLAMA_GPU.select_all(&unknown, None, ALLOWED, &choice)),
        [SECOND]
    );
}

#[test]
fn cuda_order_puts_qualified_models_first_then_ascending_uuids() {
    // An eligible unqualified card whose UUID sorts below the 4090 is CUDA1,
    // and the 4090, the GPU the engine has always used, is CUDA0.
    let devices = [ada(ZERO), rtx_4090(SECOND)];
    let selection = LLAMA_GPU.select_all(&devices, None, ALLOWED, &GpuChoice::All);
    assert_eq!(used(&selection), [SECOND, ZERO]);
    assert_eq!(selection.legacy.as_deref(), Some(SECOND));
    assert_eq!(LLAMA_GPU.legacy_pick(&devices, ALLOWED), Some(&devices[1]));

    // The driver's listing order does not matter.
    let devices = [rtx_4090(THIRD), ada(ZERO), rtx_4090(FIRST), ada(FOURTH)];
    let selection = LLAMA_GPU.select_all(&devices, None, ALLOWED, &GpuChoice::All);
    assert_eq!(used(&selection), [FIRST, THIRD, ZERO, FOURTH]);

    // Whenever the legacy pick is used, it is CUDA0, whatever the options,
    // details and choice.
    let (devices, details) = mixed_host();
    let choices = [
        GpuChoice::All,
        GpuChoice::Listed(vec![FIRST.into()]),
        GpuChoice::Listed(vec![SECOND.into(), THIRD.into()]),
        GpuChoice::Listed(vec![FIRST.into(), FOURTH.into(), SECOND.into()]),
    ];
    for options in [EligibilityOptions::default(), ALLOWED] {
        for details in [None, Some(details.as_slice())] {
            for choice in &choices {
                let selection = LLAMA_GPU.select_all(&devices, details, options, choice);
                let legacy = selection.legacy.as_deref();
                assert_eq!(legacy, Some(FIRST));
                if used(&selection).contains(&FIRST) {
                    assert_eq!(used(&selection)[0], FIRST, "{options:?} {choice:?}");
                }
                assert_eq!(
                    selection.used.len() + selection.excluded.len(),
                    selection.listed
                );
            }
        }
    }
}

#[test]
fn each_reason_names_the_first_requirement_a_gpu_misses() {
    let reason = |device: GpuDevice, details: Option<GpuDetails>, options| {
        LLAMA_GPU
            .verdict(device, details)
            .reason(&LLAMA_GPU, options)
    };
    let default = EligibilityOptions::default();
    let cases = [
        (
            device(FIRST, "NVIDIA GeForce GTX 1080", "6.1", 8_192, "560.35.03"),
            None,
            "compute 6.1, needs 8.9",
        ),
        (
            device(FIRST, RTX_4090, "8.9", 23_999, "560.35.03"),
            None,
            "23,999 MiB, needs at least 24,000",
        ),
        (
            device(FIRST, RTX_4090, "8.9", 24_564, "570.124.05"),
            None,
            "driver 570.124.05, needs 570.124.06 or newer",
        ),
        (
            rtx_4090(FIRST),
            Some(details(FIRST, ComputeMode::Prohibited, Some(true), false)),
            "MIG enabled",
        ),
        (
            rtx_4090(FIRST),
            Some(details(FIRST, ComputeMode::Prohibited, None, false)),
            "compute mode Prohibited, which allows no CUDA context",
        ),
        (ada(FIRST), None, NOT_QUALIFIED),
        (
            GpuDevice {
                compute_capability: None,
                ..rtx_4090(FIRST)
            },
            None,
            "compute unknown, needs 8.9",
        ),
        (
            GpuDevice {
                memory_total_mib: None,
                ..rtx_4090(FIRST)
            },
            None,
            "memory unknown, needs at least 24,000 MiB",
        ),
        (
            GpuDevice {
                driver: None,
                ..rtx_4090(FIRST)
            },
            None,
            "driver unknown, needs 570.124.06 or newer",
        ),
    ];
    for (device, details, expected) in cases {
        assert_eq!(
            reason(device.clone(), details.clone(), default).as_deref(),
            Some(expected),
            "{device:?}"
        );
    }
    // A GPU that can run the model has no reason; the option accepts an
    // unqualified one but no shortfall.
    assert_eq!(reason(rtx_4090(FIRST), None, default), None);
    assert_eq!(
        reason(
            rtx_4090(FIRST),
            Some(details(FIRST, ComputeMode::ExclusiveProcess, None, true)),
            default
        ),
        None
    );
    assert_eq!(reason(ada(FIRST), None, ALLOWED), None);
    let small = device(FIRST, "NVIDIA GeForce RTX 4080", "8.9", 16_376, "595.91.07");
    assert_eq!(
        reason(small, None, ALLOWED).as_deref(),
        Some("16,376 MiB, needs at least 24,000")
    );
    assert_eq!(Exclusion::NotChosen.text(), NOT_CHOSEN);
}

#[test]
fn every_gpu_is_labelled_by_its_index_and_the_start_of_its_uuid() {
    let (devices, details) = mixed_host();
    let selection = LLAMA_GPU.select_all(&devices, Some(&details), ALLOWED, &GpuChoice::All);
    let labels: Vec<String> = selection
        .used
        .iter()
        .map(SelectedGpu::label)
        .chain(selection.excluded.iter().map(ExcludedGpu::label))
        .collect();
    assert_eq!(
        labels,
        [
            "GPU 1 (GPU-00000001…)",
            "GPU 0 (GPU-00000002…)",
            "GPU 2 (GPU-00000003…)",
            "GPU 3 (GPU-00000004…)",
            "GPU 4 (GPU-00000005…)",
        ]
    );
    // Without the index, the label is the start of the UUID.
    let unread = LLAMA_GPU.select_all(&devices, None, ALLOWED, &GpuChoice::All);
    assert_eq!(unread.used[0].label(), "GPU-00000001…");
    assert_eq!(unread.excluded[0].label(), "GPU-00000005…");
    let verdict = LLAMA_GPU.verdict(rtx_4090(SECOND), Some(indexed(SECOND, 7)));
    assert_eq!(verdict.label(), "GPU 7 (GPU-00000002…)");
}

#[test]
fn eligibility_lists_every_gpu_and_keeps_its_one_gpu_check() {
    // Two eligible RTX 4090s: the check covers the first used GPU, the
    // legacy pick, and the notice names both, which the model is split
    // across.
    let inventory = FakeGpus {
        devices: vec![rtx_4090(SECOND), rtx_4090(FIRST)],
        details: Some(vec![indexed(SECOND, 0), indexed(FIRST, 1)]),
        ..FakeGpus::default()
    };
    let eligibility = Eligibility::llama(
        &qualification_host(),
        &inventory,
        EligibilityOptions::default(),
        &GpuChoice::All,
    );
    assert!(eligibility.is_eligible());
    assert_eq!(eligibility.gpu.as_ref().unwrap().device.uuid, FIRST);
    assert_eq!(
        eligibility.notices,
        ["Quip splits the model across 2 GPUs: GPU 1 (GPU-00000001…) and GPU 0 (GPU-00000002…)."]
    );
    let gpus = eligibility.gpus.as_ref().unwrap();
    assert_eq!(used(gpus), [FIRST, SECOND]);
    assert_eq!(gpus.legacy.as_deref(), Some(FIRST));
    assert_eq!(gpus.used[1].label(), "GPU 0 (GPU-00000002…)");

    // When the legacy pick is in MIG mode, the check and the engine use
    // the other 4090, the first used GPU.
    let inventory = FakeGpus {
        devices: vec![rtx_4090(FIRST), rtx_4090(SECOND)],
        details: Some(vec![
            details(FIRST, ComputeMode::Default, Some(true), false),
            details(SECOND, ComputeMode::Default, None, false),
        ]),
        ..FakeGpus::default()
    };
    let mig = Eligibility::llama(
        &qualification_host(),
        &inventory,
        EligibilityOptions::default(),
        &GpuChoice::All,
    );
    assert!(mig.is_eligible());
    assert_eq!(mig.gpu.as_ref().unwrap().device.uuid, SECOND);
    assert_eq!(
        mig.notices,
        [
            "Quip uses one GPU, GPU-00000002….",
            "GPU-00000001… is not used: MIG enabled."
        ]
    );
    let gpus = mig.gpus.as_ref().unwrap();
    assert_eq!(used(gpus), [SECOND]);
    assert_eq!(excluded(gpus), [(FIRST, MIG)]);

    // One GPU: one used GPU and no notice.
    let single = Eligibility::llama(
        &qualification_host(),
        &gpus_with_details(vec![rtx_4090(FIRST)]),
        EligibilityOptions::default(),
        &GpuChoice::All,
    );
    assert!(single.notices.is_empty());
    let gpus = single.gpus.unwrap();
    assert_eq!((used(&gpus), gpus.listed), (vec![FIRST], 1));

    // GPUs that were not listed leave no selection.
    let unreadable = FakeGpus {
        devices_error: Some(io::ErrorKind::NotFound),
        ..FakeGpus::default()
    };
    assert_eq!(
        Eligibility::llama(
            &qualification_host(),
            &unreadable,
            EligibilityOptions::default(),
            &GpuChoice::All
        )
        .gpus,
        None
    );
    let mac = mac_host("aarch64", 137_438_953_472, "27.2.1", false);
    assert_eq!(Eligibility::omlx(&mac).gpus, None);
    assert_eq!(
        Eligibility::llama(
            &mac,
            &unreadable,
            EligibilityOptions::default(),
            &GpuChoice::All
        )
        .gpus,
        None
    );
    // A failing detail query keeps the selection by the device query.
    let failing = FakeGpus {
        devices: vec![rtx_4090(FIRST), ada(SECOND)],
        details: None,
        ..FakeGpus::default()
    };
    let gpus = Eligibility::llama(&qualification_host(), &failing, ALLOWED, &GpuChoice::All)
        .gpus
        .unwrap();
    assert_eq!(used(&gpus), [FIRST, SECOND]);
}

/// A choice none of whose GPUs can run gives one reason per chosen GPU,
/// in the driver's order, then each chosen GPU the driver does not list:
/// the engine's refusal and the check's unmet requirement say the same.
/// Every GPU, or no listed GPU, gives no such reason.
#[test]
fn an_unusable_choice_names_each_chosen_gpu_and_why() {
    const GONE: &str = "GPU-0b3c56a1-0000-4000-8000-000000000000";
    let (devices, details) = mixed_host();
    let choice = GpuChoice::listed([THIRD.to_owned(), GONE.to_owned()]);
    let selection = LLAMA_GPU.select_all(&devices, Some(&details), ALLOWED, &choice);
    const TEXT: &str = "none of the GPUs in capacity.gpus can run managed llama.cpp: GPU 2 \
                        (GPU-00000003…): MIG enabled; GPU-0b3c56a1… is not listed by the NVIDIA \
                        driver";
    assert_eq!(selection.unusable_choice(&choice).as_deref(), Some(TEXT));
    let inventory = FakeGpus {
        devices,
        details: Some(details),
        ..FakeGpus::default()
    };
    let eligibility = Eligibility::llama(&qualification_host(), &inventory, ALLOWED, &choice);
    assert_eq!(
        eligibility.unmet,
        [Requirement::ChosenGpus(TEXT.to_owned())]
    );
    assert_eq!(eligibility.unmet[0].line(), format!("NVIDIA GPU: {TEXT}"));
    assert_eq!(selection.unusable_choice(&GpuChoice::All), None);
    let none = LLAMA_GPU.select_all(&[], None, ALLOWED, &choice);
    assert_eq!(none.unusable_choice(&choice), None);
}

fn gpus_with_details(devices: Vec<GpuDevice>) -> FakeGpus {
    let details = devices
        .iter()
        .zip(0..)
        .map(|(device, index)| indexed(&device.uuid, index))
        .collect();
    FakeGpus {
        devices,
        details: Some(details),
        ..FakeGpus::default()
    }
}
