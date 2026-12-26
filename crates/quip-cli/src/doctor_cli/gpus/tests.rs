use super::*;
use quip_runtime::capacity::host::{
    EligibilityOptions, LLAMA_GPU,
    gpu::{ComputeMode, GpuDetails, GpuDevice},
};

const E97: &str = "GPU-e97ced9a-8975-3c69-2ee4-b5506c58b591";
const F3A: &str = "GPU-f3a81c52-1d2e-4f7a-9c11-2e5d6f708192";
const C1D: &str = "GPU-1c2d3e4f-0000-4000-8000-000000000001";
const ABSENT: &str = "GPU-0b3c56a1-8d2e-4f7a-9c11-2e5d6f708192";

fn device(uuid: &str, name: &str, capability: &str, mib: u64) -> GpuDevice {
    GpuDevice {
        uuid: uuid.into(),
        name: name.into(),
        compute_capability: Some(capability.into()),
        memory_total_mib: Some(mib),
        driver: Some("595.91.07".into()),
    }
}

fn rtx_4090(uuid: &str) -> GpuDevice {
    device(uuid, "NVIDIA GeForce RTX 4090", "8.9", 24_564)
}

fn row(uuid: &str, index: u32, display: bool) -> GpuDetails {
    GpuDetails {
        uuid: uuid.into(),
        compute_mode: Some(ComputeMode::Default),
        mig_enabled: None,
        display_active: Some(display),
        index: Some(index),
        pci_bus_id: None,
    }
}

fn read(
    devices: Vec<GpuDevice>,
    details: Vec<GpuDetails>,
    choice: &GpuChoice,
) -> Result<DetectedGpus, String> {
    Ok(DetectedGpus {
        selection: LLAMA_GPU.select_all(
            &devices,
            Some(&details),
            EligibilityOptions::default(),
            choice,
        ),
        devices,
        details: Some(details),
        choice: choice.clone(),
    })
}

#[test]
fn doctor_shows_the_saved_selection_and_the_effective_vram_limit() {
    let capped = GpuChoice::AllCapped(80);
    let (_, detail) = describe(
        read(vec![rtx_4090(E97)], vec![row(E97, 0, false)], &capped),
        &GpuChoice::All,
        None,
    );
    assert!(detail.contains("capacity.gpus = all"));
    assert!(detail.contains("VRAM limit 80% (19.2 GiB)"));
}

/// One GPU: the model uses it, with everything on it.
#[test]
fn one_gpu_carries_the_whole_model() {
    let all = GpuChoice::All;
    assert_eq!(
        describe(
            read(vec![rtx_4090(E97)], vec![row(E97, 0, true)], &all),
            &all,
            None
        ),
        (
            Status::Ok,
            "1 GPU listed; the model uses GPU 0 (capacity.gpus = all). GPU 0 (GPU-e97ced9a…), \
             NVIDIA GeForce RTX 4090, 24,564 MiB: CUDA0, every layer, the vision projector \
             and the output layer; drives a display."
                .into()
        )
    );
}

/// Two GPUs: the model is split across both, the first holding the vision
/// projector and the last the output layer, and a GPU the choice leaves
/// out says so.
#[test]
fn two_gpus_split_the_model_or_use_the_chosen_one() {
    let all = GpuChoice::All;
    let two = |choice: &GpuChoice| {
        read(
            vec![rtx_4090(E97), rtx_4090(F3A)],
            vec![row(E97, 0, true), row(F3A, 1, false)],
            choice,
        )
    };
    assert_eq!(
        describe(two(&all), &all, None),
        (
            Status::Ok,
            "2 GPUs listed; the model is split across both (capacity.gpus = all). GPU 0 \
             (GPU-e97ced9a…), NVIDIA GeForce RTX 4090, 24,564 MiB: CUDA0 and the vision \
             projector; drives a display. GPU 1 (GPU-f3a81c52…), NVIDIA GeForce RTX 4090, \
             24,564 MiB: CUDA1 and the output layer."
                .into()
        )
    );
    let second = GpuChoice::listed([F3A]);
    assert_eq!(
        describe(two(&second), &second, None),
        (
            Status::Ok,
            "2 GPUs listed; the model uses GPU 1 only (capacity.gpus lists 1). GPU 0 \
             (GPU-e97ced9a…), NVIDIA GeForce RTX 4090, 24,564 MiB: not chosen in \
             capacity.gpus. GPU 1 (GPU-f3a81c52…), NVIDIA GeForce RTX 4090, 24,564 MiB: \
             CUDA0, every layer, the vision projector and the output layer."
                .into()
        )
    );
}

/// A GPU that cannot run the model, a chosen GPU the driver does not list,
/// no usable GPU, or an unreadable inventory make the check a notice.
#[test]
fn an_unusable_or_missing_gpu_is_a_notice() {
    let all = GpuChoice::All;
    let three = |choice: &GpuChoice| {
        read(
            vec![
                rtx_4090(E97),
                rtx_4090(F3A),
                device(C1D, "NVIDIA GeForce GTX 1080", "6.1", 8_192),
            ],
            vec![row(E97, 0, false), row(F3A, 1, false), row(C1D, 2, false)],
            choice,
        )
    };
    let (status, detail) = describe(three(&all), &all, None);
    assert_eq!(status, Status::Notice);
    assert!(
        detail.starts_with("3 GPUs listed; the model is split across 2 (capacity.gpus = all)."),
        "{detail}"
    );
    assert!(
        detail.ends_with(
            " GPU 2 (GPU-1c2d3e4f…), NVIDIA GeForce GTX 1080, 8,192 MiB: not used, compute \
             6.1, needs 8.9."
        ),
        "{detail}"
    );

    let with_absent = GpuChoice::listed([E97, ABSENT]);
    let (status, detail) = describe(three(&with_absent), &with_absent, None);
    assert_eq!(status, Status::Notice);
    assert!(
        detail.starts_with("3 GPUs listed; the model uses GPU 0 only (capacity.gpus lists 2)."),
        "{detail}"
    );
    assert!(
        detail.ends_with(
            " GPU-0b3c56a1… is chosen in capacity.gpus but the NVIDIA driver does not list it."
        ),
        "{detail}"
    );

    let gone = GpuChoice::listed([ABSENT]);
    let (status, detail) = describe(three(&gone), &gone, None);
    assert_eq!(status, Status::Notice);
    assert!(
        detail.starts_with(
            "3 GPUs listed; the model can use none of them (capacity.gpus lists 1). GPU 0 \
             (GPU-e97ced9a…), NVIDIA GeForce RTX 4090, 24,564 MiB: not chosen in capacity.gpus."
        ),
        "{detail}"
    );

    assert_eq!(
        describe(
            Err("could not run nvidia-smi: timed out after 2 seconds".into()),
            &all,
            None
        ),
        (
            Status::Notice,
            "Could not list the GPUs: could not run nvidia-smi: timed out after 2 seconds.".into()
        )
    );
    assert_eq!(
        describe(read(Vec::new(), Vec::new(), &all), &all, None),
        (
            Status::Notice,
            "The NVIDIA driver lists no GPU (capacity.gpus = all).".into()
        )
    );
}

/// Three GPUs, every one used: the middle one holds layers only.
#[test]
fn every_gpu_of_three_holds_its_part() {
    let all = GpuChoice::All;
    const D4E: &str = "GPU-d4e5f6a7-0000-4000-8000-000000000002";
    let (status, detail) = describe(
        read(
            vec![rtx_4090(E97), rtx_4090(F3A), rtx_4090(D4E)],
            vec![row(E97, 0, false), row(F3A, 2, true), row(D4E, 1, false)],
            &all,
        ),
        &all,
        None,
    );
    assert_eq!(status, Status::Ok);
    assert_eq!(
        detail,
        "3 GPUs listed; the model is split across all 3 (capacity.gpus = all). GPU 0 \
         (GPU-e97ced9a…), NVIDIA GeForce RTX 4090, 24,564 MiB: CUDA1. GPU 2 (GPU-f3a81c52…), \
         NVIDIA GeForce RTX 4090, 24,564 MiB: CUDA2 and the output layer; drives a display. \
         GPU 1 (GPU-d4e5f6a7…), NVIDIA GeForce RTX 4090, 24,564 MiB: CUDA0 and the vision \
         projector."
    );
}

/// With the installed tier's layer layout, each GPU of a split names its
/// layers; one GPU holds every layer whatever the layout.
#[test]
fn a_split_names_each_gpus_layers_from_the_installed_tier() {
    use quip_runtime::{
        ExecutionSettings, Settings, capacity::installed_holdings, settings::ManagedLlamaSettings,
    };
    let all = GpuChoice::All;
    let config = tempfile::tempdir().unwrap();
    let settings = Settings {
        execution: ExecutionSettings::ManagedLlamaCpp(ManagedLlamaSettings::default()),
        ..Settings::default()
    };
    let two = || {
        read(
            vec![rtx_4090(E97), rtx_4090(F3A)],
            vec![row(E97, 0, true), row(F3A, 1, false)],
            &all,
        )
    };
    // Without verified weights the tier is the one setup installs.
    let holdings = installed_holdings(&settings, config.path(), &two().unwrap().facts()).unwrap();
    assert_eq!(
        describe(two(), &all, Some(&holdings)),
        (
            Status::Ok,
            "2 GPUs listed. Estimated split across both for one request (capacity.gpus = all). GPU 0 \
             (GPU-e97ced9a…), NVIDIA GeForce RTX 4090, 24,564 MiB: CUDA0, layers 0–19 and the \
             vision projector; drives a display. GPU 1 (GPU-f3a81c52…), NVIDIA GeForce RTX \
             4090, 24,564 MiB: CUDA1, layers 20–39 and the output layer."
                .into()
        )
    );
    // Holdings for another count of GPUs are not used.
    assert_eq!(
        describe(two(), &all, Some(&holdings[..1])).1,
        describe(two(), &all, None).1
    );
    // With partial offload the preset carries no split: llama.cpp's fit
    // divides the layers at load, so no GPU's layers are named.
    let mut partial = settings.clone();
    partial.capacity.allow_partial_offload = true;
    assert_eq!(
        installed_holdings(&partial, config.path(), &two().unwrap().facts()),
        None
    );
    assert_eq!(
        describe(two(), &all, None).1,
        "2 GPUs listed; the model is split across both (capacity.gpus = all). GPU 0 \
         (GPU-e97ced9a…), NVIDIA GeForce RTX 4090, 24,564 MiB: CUDA0 and the vision projector; \
         drives a display. GPU 1 (GPU-f3a81c52…), NVIDIA GeForce RTX 4090, 24,564 MiB: CUDA1 \
         and the output layer."
    );
    let one = read(vec![rtx_4090(E97)], vec![row(E97, 0, false)], &all).unwrap();
    for settings in [&settings, &partial] {
        assert_eq!(
            installed_holdings(settings, config.path(), &one.facts()),
            Some(vec![GpuHolding::whole()])
        );
    }
    // Another backend has none.
    assert_eq!(
        installed_holdings(&Settings::default(), config.path(), &one.facts()),
        None
    );
}

#[test]
fn a_selected_gpu_skipped_for_budget_is_a_notice() {
    let choice = GpuChoice::budgets([(E97.into(), 1), (F3A.into(), 100)].into());
    let inventory = read(
        vec![rtx_4090(E97), rtx_4090(F3A)],
        vec![row(E97, 1, false), row(F3A, 0, false)],
        &choice,
    );
    let (status, detail) = describe(inventory, &choice, None);
    assert_eq!(status, Status::Notice);
    assert!(detail.contains("GPU 0 only"), "{detail}");
    assert!(detail.contains("GPU 1 (GPU-e97ced9a…)"), "{detail}");
    assert!(detail.contains("VRAM limit 1%"), "{detail}");
    assert!(
        detail.contains("1% VRAM limit is too small for a split"),
        "{detail}"
    );
    assert!(!detail.contains("not chosen"), "{detail}");
}

#[test]
fn per_card_limits_are_distinct_from_physical_memory() {
    let choice = GpuChoice::budgets([(F3A.to_owned(), 75)].into());
    let inventory = read(
        vec![rtx_4090(E97), rtx_4090(F3A)],
        vec![row(E97, 0, false), row(F3A, 1, false)],
        &choice,
    );
    let (status, detail) = describe(inventory, &choice, None);
    assert_eq!(status, Status::Ok);
    assert!(detail.contains("GPU 1 only"));
    assert!(detail.contains("24,564 MiB, VRAM limit 0% (0.0 GiB)"));
    assert!(detail.contains("24,564 MiB, VRAM limit 75% (18.0 GiB)"));
}
