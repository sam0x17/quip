use super::*;
use crate::capacity::host::{
    LinuxFacts, PlatformFacts,
    gpu::tests::{FIRST, FakeGpus, SECOND, THIRD, details, device},
    linux::KernelGpu,
};
use std::os::unix::fs::PermissionsExt;

const RTX_4090: &str = "NVIDIA GeForce RTX 4090";
const DRIVER: &str = "595.91.07";

fn rtx_4090(uuid: &str) -> GpuDevice {
    device(uuid, RTX_4090, "8.9", 24_564, DRIVER)
}

/// A Linux host whose NVIDIA kernel module lists `uuids` under `driver`.
fn host(uuids: &[&str], driver: &str) -> HostFacts {
    HostFacts {
        os: "linux".into(),
        arch: "x86_64".into(),
        platform: PlatformFacts::Linux(LinuxFacts {
            memory_total_kib: Some(65_520_244),
            cpu: None,
            gpus: uuids
                .iter()
                .map(|uuid| KernelGpu {
                    model: RTX_4090.into(),
                    uuid: Some((*uuid).into()),
                })
                .collect(),
            driver: Some(driver.into()),
        }),
    }
}

fn set(legacy: Option<&str>, used: &[&str]) -> GpuSetFacts {
    GpuSetFacts {
        limits: None,
        listed: 2,
        legacy: legacy.map(Into::into),
        used: used.iter().map(|uuid| (*uuid).into()).collect(),
        memory_total_mib: vec![Some(24_564); used.len()],
    }
}

/// Only a host with one GPU can omit its identity from the revision.
#[test]
fn the_set_token_names_even_one_card_on_a_multi_gpu_host() {
    assert_eq!(GpuSetFacts::default().token(), None);
    let mut first = set(Some(&FIRST.to_ascii_uppercase()), &[FIRST]);
    assert_eq!(first.token(), Some(set_token(&[FIRST.into()])));
    first.listed = 1;
    assert_eq!(first.token(), None);
    assert_eq!(set(None, &[]).token(), None);
    assert_eq!(
        set(Some(FIRST), &[SECOND]).token().as_deref(),
        Some("gpus:1-152447ce")
    );
    assert_eq!(
        set(None, &[SECOND]).token().as_deref(),
        Some("gpus:1-152447ce")
    );
    // The digest follows the CUDA order and ignores case.
    assert_eq!(
        set(Some(FIRST), &[FIRST, SECOND]).token().as_deref(),
        Some("gpus:2-01d2998b")
    );
    assert_eq!(
        set(Some(FIRST), &[SECOND, FIRST]).token().as_deref(),
        Some("gpus:2-569da1f9")
    );
    assert_eq!(
        set(Some(FIRST), &[&SECOND.to_ascii_uppercase()])
            .token()
            .as_deref(),
        Some("gpus:1-152447ce")
    );
    assert_eq!(GpuFacts::Unknown.token(), None);
    assert_eq!(GpuFacts::default().token(), None);
}

#[test]
fn a_revision_word_names_the_set_wherever_it_stands() {
    assert_eq!(
        split_gpu_token("aa16847d7 bin:1 cuda:2 preset:3"),
        ("aa16847d7 bin:1 cuda:2 preset:3".into(), None)
    );
    assert_eq!(
        split_gpu_token("aa16847d7 bin:1 cuda:2 preset:3 gpus:2-3f9a1c0e"),
        (
            "aa16847d7 bin:1 cuda:2 preset:3".into(),
            Some("gpus:2-3f9a1c0e")
        )
    );
    assert_eq!(
        split_gpu_token("aa16847d7 gpus:1-3f9a1c0e bin:1 plan:01234567"),
        (
            "aa16847d7 bin:1 plan:01234567".into(),
            Some("gpus:1-3f9a1c0e")
        )
    );
    assert_eq!(token_gpu_count(None), Some(1));
    assert_eq!(token_gpu_count(Some("gpus:2-3f9a1c0e")), Some(2));
    assert_eq!(token_gpu_count(Some("gpus:x-3f9a1c0e")), None);
}

/// Cache a private inventory on both single and multi-card hosts.
#[test]
fn detection_caches_vram_without_changing_single_gpu_receipt_identity() {
    let state = tempfile::tempdir().unwrap();
    let cache = state.path().join("capacity/gpus.json");
    let one = FakeGpus {
        devices: vec![rtx_4090(FIRST)],
        details: Some(Vec::new()),
        ..FakeGpus::default()
    };
    let detected = GpuSetFacts::detect(
        state.path(),
        &host(&[FIRST], DRIVER),
        &one,
        EligibilityOptions::default(),
        &GpuChoice::All,
    )
    .unwrap();
    assert_eq!(detected.facts().used, [FIRST]);
    assert_eq!(detected.facts().token(), None);
    assert!(cache.exists());
    let cached = |id, driver| {
        GpuSetFacts::cached(
            state.path(),
            &host(&[id], driver),
            EligibilityOptions::default(),
            &GpuChoice::All,
        )
    };
    assert_eq!(cached(FIRST, DRIVER), detected.receipt_facts());
    for other in [cached(SECOND, DRIVER), cached(FIRST, "another-driver")] {
        assert!(other.known().unwrap().memory_total_mib.is_empty());
        assert_eq!(other.token(), None);
    }

    let two = FakeGpus {
        devices: vec![rtx_4090(SECOND), rtx_4090(FIRST)],
        details: Some(vec![details(
            FIRST,
            ComputeMode::ExclusiveProcess,
            None,
            true,
        )]),
        ..FakeGpus::default()
    };
    let detected = GpuSetFacts::detect(
        state.path(),
        &host(&[FIRST, SECOND], DRIVER),
        &two,
        EligibilityOptions::default(),
        &GpuChoice::listed([SECOND]),
    )
    .unwrap();
    assert_eq!(detected.devices, two.devices);
    assert_eq!(detected.facts(), set(Some(FIRST), &[SECOND]));
    let mode = std::fs::metadata(&cache).unwrap().permissions().mode();
    assert_eq!(mode & 0o777, 0o600);
    let text = std::fs::read_to_string(&cache).unwrap();
    assert!(text.contains("\"schema_version\": 1"), "{text}");
    assert!(
        text.contains("\"compute_mode\": \"Exclusive_Process\""),
        "{text}"
    );
    assert!(text.len() <= MAX_GPU_INVENTORY_BYTES);

    // A failed device query is an error and leaves the cache alone.
    let failing = FakeGpus {
        devices_error: Some(io::ErrorKind::TimedOut),
        ..FakeGpus::default()
    };
    assert!(
        GpuSetFacts::detect(
            state.path(),
            &host(&[FIRST, SECOND], DRIVER),
            &failing,
            EligibilityOptions::default(),
            &GpuChoice::All,
        )
        .is_err()
    );
    assert_eq!(std::fs::read_to_string(&cache).unwrap(), text);

    let options = EligibilityOptions::default();
    let pair = host(&[FIRST, SECOND], DRIVER);
    for partial in [&one, &FakeGpus::default()] {
        GpuSetFacts::detect(state.path(), &pair, &two, options, &GpuChoice::All).unwrap();
        assert!(
            GpuSetFacts::cached(state.path(), &pair, options, &GpuChoice::All)
                .known()
                .is_some()
        );
        GpuSetFacts::detect(state.path(), &pair, partial, options, &GpuChoice::All).unwrap();
        assert_eq!(
            GpuSetFacts::cached(state.path(), &pair, options, &GpuChoice::All),
            GpuFacts::Unknown
        );
    }
}

#[test]
fn an_impossible_split_uses_the_same_singleton_live_and_from_cache() {
    use crate::capacity::host::gpu::tests::indexed;
    let state = tempfile::tempdir().unwrap();
    let host = host(&[FIRST, SECOND], DRIVER);
    let options = EligibilityOptions::default();
    for (limited, full) in [(FIRST, SECOND), (SECOND, FIRST)] {
        // Older settings may still include a disabled and absent card.
        let choice: GpuChoice =
            toml_edit::de::from_str(&format!("{limited} = 1\n{full} = 100\n{THIRD} = 0")).unwrap();
        assert_eq!(choice.percent(THIRD), 0);
        let expected = set(Some(FIRST), &[full]);
        for index in [0, 1] {
            let pair = FakeGpus {
                devices: vec![rtx_4090(SECOND), rtx_4090(FIRST)],
                details: Some(vec![indexed(limited, index), indexed(full, 1 - index)]),
                ..FakeGpus::default()
            };
            let live = GpuSetFacts::detect(state.path(), &host, &pair, options, &choice).unwrap();
            assert_eq!(live.choice, choice);
            assert_eq!(live.devices, pair.devices);
            assert_eq!(live.selection.excluded[0].device.uuid, limited);
            assert_eq!(
                live.selection.excluded[0].details,
                Some(indexed(limited, index))
            );
            assert_eq!(live.facts(), expected);
            assert_eq!(live.facts().budget_digest(), None);
            assert_eq!(live.facts().token(), Some(set_token(&[full.into()])));
            let cached =
                |choice: &GpuChoice| GpuSetFacts::cached(state.path(), &host, options, choice);
            assert_eq!(cached(&choice), live.receipt_facts());
            assert_eq!(cached(&GpuChoice::listed([full])), live.receipt_facts());
            assert_ne!(cached(&GpuChoice::All).token(), live.facts().token());
            assert_ne!(
                cached(&GpuChoice::listed([limited])).token(),
                live.facts().token()
            );
        }
    }
}

#[test]
fn a_selection_without_a_usable_gpu_cannot_recover_an_old_receipt() {
    let state = tempfile::tempdir().unwrap();
    let one = FakeGpus {
        devices: vec![rtx_4090(FIRST)],
        details: Some(vec![details(FIRST, ComputeMode::Prohibited, None, false)]),
        ..FakeGpus::default()
    };
    let detected = GpuSetFacts::detect(
        state.path(),
        &host(&[FIRST], DRIVER),
        &one,
        EligibilityOptions::default(),
        &GpuChoice::All,
    )
    .unwrap();
    assert!(detected.selection.launched().is_empty());
    assert_eq!(detected.receipt_facts(), GpuFacts::Unknown);
}

/// The cached set takes no inventory, so it cannot run `nvidia-smi`. It
/// reads nothing on a host without GPUs, uses a cache that matches
/// `/proc`, and is unknown when the cache is missing, names other GPUs or
/// another driver.
#[test]
fn the_cached_set_reads_only_proc_and_a_cache_that_matches_it() {
    let state = tempfile::tempdir().unwrap();
    let options = EligibilityOptions::default();
    let mac = HostFacts {
        os: "macos".into(),
        arch: "aarch64".into(),
        platform: PlatformFacts::Other,
    };
    assert_eq!(
        GpuSetFacts::cached(state.path(), &mac, options, &GpuChoice::All),
        GpuFacts::default()
    );
    let single = GpuSetFacts::cached(
        state.path(),
        &host(&[FIRST], DRIVER),
        options,
        &GpuChoice::listed([SECOND]),
    );
    assert_eq!(single, GpuFacts::Unknown);
    let selected = GpuSetFacts::cached(
        state.path(),
        &host(&[FIRST], DRIVER),
        options,
        &GpuChoice::listed([FIRST]),
    );
    assert_eq!(selected.token(), None);
    assert_eq!(selected.known().unwrap().listed, 1);

    let pair = host(&[FIRST, SECOND], DRIVER);
    assert_eq!(
        GpuSetFacts::cached(state.path(), &pair, options, &GpuChoice::All),
        GpuFacts::Unknown
    );
    // The legacy GPU is in MIG mode, which only the details show: the
    // cached set uses the other GPU, as detection and the engine do.
    let inventory = FakeGpus {
        devices: vec![rtx_4090(FIRST), rtx_4090(SECOND)],
        details: Some(vec![
            details(FIRST, ComputeMode::Default, Some(true), false),
            details(SECOND, ComputeMode::Default, None, false),
        ]),
        ..FakeGpus::default()
    };
    let detected =
        GpuSetFacts::detect(state.path(), &pair, &inventory, options, &GpuChoice::All).unwrap();
    let cached = GpuSetFacts::cached(state.path(), &pair, options, &GpuChoice::All);
    assert_eq!(cached, GpuFacts::Known(detected.facts()));
    assert_eq!(cached.known().unwrap().used, [SECOND]);
    assert_eq!(cached.token().as_deref(), Some("gpus:1-152447ce"));
    // The cache serves any choice and options.
    let first_only = GpuSetFacts::cached(state.path(), &pair, options, &GpuChoice::listed([FIRST]));
    assert_eq!(first_only.known().unwrap().used, Vec::<String>::new());
    // UUIDs compare without regard to case.
    let upper = host(&[&FIRST.to_ascii_uppercase(), SECOND], DRIVER);
    assert_eq!(
        GpuSetFacts::cached(state.path(), &upper, options, &GpuChoice::All),
        cached
    );

    // Another GPU, one fewer of several, or another driver makes it
    // outdated.
    for outdated in [
        host(&[FIRST, THIRD], DRIVER),
        host(&[FIRST, SECOND, THIRD], DRIVER),
        host(&[FIRST, SECOND], "600.12.01"),
    ] {
        assert_eq!(
            GpuSetFacts::cached(state.path(), &outdated, options, &GpuChoice::All),
            GpuFacts::Unknown
        );
    }
    // A GPU the driver has not initialized has no UUID to compare.
    let mut uninitialized = pair.clone();
    if let PlatformFacts::Linux(linux) = &mut uninitialized.platform {
        linux.gpus[1].uuid = None;
    }
    assert_eq!(
        GpuSetFacts::cached(state.path(), &uninitialized, options, &GpuChoice::All),
        GpuFacts::Unknown
    );

    // A cache from a later format, or one that is not a cache, is unknown.
    let cache = state.path().join("capacity/gpus.json");
    let text = std::fs::read_to_string(&cache).unwrap();
    std::fs::write(
        &cache,
        text.replace("\"schema_version\": 1", "\"schema_version\": 2"),
    )
    .unwrap();
    assert_eq!(
        GpuSetFacts::cached(state.path(), &pair, options, &GpuChoice::All),
        GpuFacts::Unknown
    );
    std::fs::write(&cache, "not json").unwrap();
    assert_eq!(
        GpuSetFacts::cached(state.path(), &pair, options, &GpuChoice::All),
        GpuFacts::Unknown
    );
}

/// Only managed llama.cpp reads the cache for saved settings.
#[test]
fn saved_settings_read_the_cache_only_for_managed_llama() {
    let state = tempfile::tempdir().unwrap();
    let pair = host(&[FIRST, SECOND], DRIVER);
    let llama = Settings {
        execution: ExecutionSettings::ManagedLlamaCpp(Default::default()),
        ..Settings::default()
    };
    assert_eq!(
        GpuFacts::cached_for(&llama, state.path(), &pair),
        GpuFacts::Unknown
    );
    assert_eq!(
        GpuFacts::cached_for(&Settings::default(), state.path(), &pair),
        GpuFacts::default()
    );
}
