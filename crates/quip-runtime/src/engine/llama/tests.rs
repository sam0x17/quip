use super::*;
use std::{
    ffi::OsStr,
    fs::Permissions,
    os::unix::fs::{DirBuilderExt, PermissionsExt},
};

#[test]
#[ignore = "daemon subprocess for the engine lease test"]
fn crash_with_engine() {
    if std::env::var_os("QUIP_TEST_CRASH_DAEMON").is_some() {
        crate::engine::generations::survivor::crash(engine_lease(Path::new(".")).unwrap());
    }
}

#[tokio::test]
async fn an_engine_surviving_daemon_death_holds_the_lease_and_is_never_signaled() {
    crate::engine::generations::survivor::check(
        "engine::llama::tests::crash_with_engine",
        engine_lease,
        |error| matches!(error, LlamaError::PreviousEngineAlive),
    )
    .await;
}

pub(super) fn directory(path: &Path) -> PathBuf {
    fs::DirBuilder::new().mode(0o700).create(path).unwrap();
    path.to_path_buf()
}

pub(super) fn fixture(root: &Path) -> LlamaConfig {
    let libraries = directory(&root.join("runtime"));
    let state = directory(&root.join("state"));
    let model = directory(&root.join("models # with spaces"));
    let weights = model.join("model.Q3_K_M.gguf");
    let projector = model.join("projector.gguf");
    // Minimal metadata containers. The native router can discover them without
    // being able to execute a model request.
    let header = b"GGUF\x03\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0";
    fs::write(&weights, header).unwrap();
    fs::write(&projector, header).unwrap();
    LlamaConfig {
        executable: libraries.join("llama-server"),
        library_directory: libraries,
        weights,
        projector: Some(projector),
        model_id: "local-qwen4".into(),
        context_tokens: 4096,
        output_tokens: 256,
        idle_timeout_seconds: 60,
        placement: WeightPlacement {
            gpu_bytes: 17_157_345_792,
            host_bytes: 12_071_609_728,
            projector_bytes: 899_263_424,
        },
        overhead: Some(crate::capacity::plan::QWEN4_B13085_OVERHEAD),
        backend: "fixture-backend".into(),
        working_directory: directory(&state.join("generation-1")),
        gpu_reading: None,
        allow_partial_offload: false,
        kv_cache: KvCache::F16,
        health: None,
        layer_layout: quip_models::catalog::linux_model_files(
            quip_models::catalog::catalog_entry(quip_models::catalog::DEFAULT_MODEL_ID).unwrap(),
        )
        .weights_bytes
        .layer_layout,
        model_limit: 1_048_576,
    }
}

/// The UUIDs of the fixture's GPUs: its one RTX 4090, and a second one the
/// split tests add.
pub(super) const FIXTURE_GPUS: [&str; 2] = [
    "GPU-00000001-2345-6789-abcd-ef0123456789",
    "GPU-00000002-2345-6789-abcd-ef0123456789",
];

/// A driver that lists `uuids`.
pub(super) fn listing(uuids: &[&str]) -> GpuList {
    let uuids: Vec<String> = uuids.iter().map(|uuid| (*uuid).to_owned()).collect();
    Arc::new(move || Ok(uuids.clone()))
}

/// The fixture's one GPU, an RTX 4090, on a driver that lists both
/// [`FIXTURE_GPUS`].
pub(super) fn device(read: GpuRead) -> GpuSet {
    GpuSet {
        gpus: vec![LaunchedGpu {
            limit_mib: None,
            uuid: FIXTURE_GPUS[0].into(),
            label: "GPU 0 (GPU-00000001…)".into(),
            memory_total_mib: Some(24_564),
            qualified: true,
        }],
        driver: "580.95.05".into(),
        read,
        list: listing(&FIXTURE_GPUS),
    }
}

pub(super) fn unreadable_gpu() -> GpuRead {
    Arc::new(|_| Err("no GPU in this test".into()))
}

pub(super) fn private_temp() -> tempfile::TempDir {
    tempfile::Builder::new()
        .permissions(Permissions::from_mode(0o700))
        .tempdir()
        .unwrap()
}

#[test]
fn staged_preset_is_private_and_does_not_map_download_paths_into_ini() {
    let root = private_temp();
    let config = fixture(root.path());
    fs::write(&config.executable, []).unwrap();
    assert_eq!(config.idle_timeout_seconds, 60);
    let Prepared {
        command,
        api_key: key,
        lease_directory,
        preset_digest,
        probe_claim,
        expected,
        split,
        pool,
        others,
        ..
    } = config
        .prepare_blocking(Some(&device(unreadable_gpu())))
        .unwrap();
    assert!(others.is_empty());
    assert_eq!(expected, placement::Expectation::one(config.placement));
    assert_eq!(split, None);
    assert!(pool.is_none());
    assert!(probe_claim.is_none());
    assert_eq!(key.len(), 64);
    let root = &config.working_directory;
    assert_eq!(
        lease_directory,
        root.parent().unwrap().canonicalize().unwrap()
    );
    assert_eq!(preset_digest.len(), 64);
    assert!(command.as_std().get_envs().any(|variable| variable
        == (
            OsStr::new("CUDA_VISIBLE_DEVICES"),
            Some(OsStr::new("GPU-00000001-2345-6789-abcd-ef0123456789"))
        )));
    let preset = fs::read_to_string(root.join("models.ini")).unwrap();
    assert!(preset.contains("[local-qwen4]\nmodel = weights/model.Q3_K_M.gguf\n"));
    // Quip's idle controller unloads the model. llama.cpp sleep would keep
    // the child process and its CUDA context resident.
    assert!(preset.contains("sleep-idle-seconds = -1\n"));
    // Every layer on the GPU with fit off, so an oversized load fails instead
    // of moving tensors to the CPU.
    assert!(preset.contains("device = CUDA0\nn-gpu-layers = all\nfit = off\n"));
    assert!(!preset.contains("fit-target"));
    assert!(!preset.contains("ngl"));
    assert!(preset.contains("lazy-mode = auto\n"));
    assert!(preset.contains("spec-type = none\n"));
    assert_eq!(
        root.join("weights/model.Q3_K_M.gguf")
            .canonicalize()
            .unwrap(),
        config.weights.canonicalize().unwrap()
    );
    for file in ["models.ini", "api-key"] {
        assert_eq!(root.join(file).metadata().unwrap().mode() & 0o777, 0o600);
    }
    assert!(!root.join("llama.log").exists());
    assert!(!format!("{command:?}").contains(&key));
    // Only Quip's explicit load starts a worker.
    assert!(format!("{command:?}").contains("\"--no-models-autoload\""));
    let state = root.parent().unwrap();
    assert!(matches!(
        engine_lease(state),
        Err(LlamaError::PreviousEngineAlive)
    ));
    drop(command);
    // A parallel test may fork while the staged descriptor is open. Such a
    // child can retain the lease until it execs and closes inherited FDs.
    let deadline = std::time::Instant::now() + Duration::from_secs(1);
    loop {
        match engine_lease(state) {
            Ok(_) => break,
            Err(LlamaError::PreviousEngineAlive) if std::time::Instant::now() < deadline => {
                std::thread::sleep(Duration::from_millis(10));
            }
            Err(error) => panic!("could not reacquire the staged engine lease: {error}"),
        }
    }
}

/// The router may not reach the Hub or inherit the daemon's environment: it
/// runs offline, with the environment cleared and a private home in its
/// generation directory, as the remote-code boundary requires.
#[test]
fn the_router_runs_offline_in_a_private_home_without_the_daemon_environment() {
    let root = private_temp();
    let config = fixture(root.path());
    fs::write(&config.executable, []).unwrap();
    assert!(ROUTER_ARGUMENTS.contains(&"--offline"));
    let prepared = config
        .prepare_blocking(Some(&device(unreadable_gpu())))
        .unwrap();
    let command = prepared.command.as_std();
    assert!(command.get_args().any(|argument| argument == "--offline"));
    let home = command
        .get_envs()
        .find(|(name, _)| *name == "HOME")
        .and_then(|(_, value)| value)
        .unwrap();
    let generation = config.working_directory.canonicalize().unwrap();
    assert_eq!(home, generation.as_os_str());
    assert_eq!(command.get_current_dir(), Some(generation.as_path()));
    // Nothing else from the daemon's environment reaches the router.
    assert!(format!("{command:?}").contains(" && env -i "));
    for (name, _) in command.get_envs() {
        assert!(
            [
                "HOME",
                "PATH",
                "LLAMA_CACHE",
                "LD_LIBRARY_PATH",
                "LLAMA_ARG_API_KEY_FILE",
                "CUDA_VISIBLE_DEVICES"
            ]
            .contains(&name.to_str().unwrap()),
            "{name:?}"
        );
    }
}

/// The preset digest of the fixture, changed by `change`, staged in a fresh
/// state directory.
fn preset_digest(change: impl FnOnce(&mut LlamaConfig, &mut GpuSet)) -> String {
    let root = private_temp();
    let mut config = fixture(root.path());
    fs::write(&config.executable, []).unwrap();
    let mut gpu = device(unreadable_gpu());
    change(&mut config, &mut gpu);
    config.prepare_blocking(Some(&gpu)).unwrap().preset_digest
}

#[test]
fn the_vram_records_key_ignores_only_the_context_and_output_sizes() {
    let base = preset_digest(|_, _| {});
    assert_eq!(base, preset_digest(|_, _| {}));
    // The context size is the record's second key; the output limit does
    // not change what the worker allocates.
    assert_eq!(
        base,
        preset_digest(|config, _| {
            config.context_tokens = 8192;
            config.output_tokens = 512;
        })
    );
    for changed in [
        preset_digest(|config, _| config.backend = "other-backend".into()),
        preset_digest(|_, gpu| gpu.gpus[0].uuid = "GPU-other".into()),
        preset_digest(|_, gpu| gpu.driver = "590.1".into()),
        preset_digest(|config, _| config.model_id = "other-model".into()),
        // Another quantization tier under the same file names.
        preset_digest(|config, _| config.placement.gpu_bytes -= 1),
        preset_digest(|config, _| config.placement.host_bytes += 1),
        preset_digest(|config, _| config.placement.projector_bytes -= 1),
        // A weights or projector file replaced under the same name.
        preset_digest(|config, _| {
            fs::write(&config.weights, b"GGUF\x03 a different file").unwrap();
        }),
        preset_digest(|config, _| {
            fs::write(
                config.projector.as_ref().unwrap(),
                b"GGUF\x03 a smaller projector",
            )
            .unwrap();
        }),
        preset_digest(|config, _| {
            let projector = config.projector.as_mut().unwrap();
            let renamed = projector.with_file_name("projector-q8.gguf");
            fs::rename(&*projector, &renamed).unwrap();
            *projector = renamed;
        }),
    ] {
        assert_ne!(base, changed);
    }
}

#[test]
fn the_vram_records_key_covers_the_runtime_keys_router_arguments_and_placement() {
    let base = PresetKey {
        backend: "fixture-backend",
        device: Some(("GPU-00000001-2345-6789-abcd-ef0123456789", "580.95.05")),
        model: "version = 1\n[local-qwen4]\nmodel = weights/model.gguf\nmmproj = projector.gguf\n",
        runtime: "sleep-idle-seconds = -1\ndevice = CUDA0\nn-gpu-layers = all\nfit = off\n",
        section: staging::Section::default(),
        router_arguments: &ROUTER_ARGUMENTS,
        placement: WeightPlacement {
            gpu_bytes: 17_157_345_792,
            host_bytes: 12_071_609_728,
            projector_bytes: 899_263_424,
        },
        weights: ("model.gguf", 29_715_747_712),
        projector: Some(("mmproj.gguf", 899_283_680)),
    };
    let digest = base.digest();
    assert_eq!(digest.len(), 64);
    let fewer_arguments = &ROUTER_ARGUMENTS[..ROUTER_ARGUMENTS.len() - 2];
    let runtime =
        "sleep-idle-seconds = -1\ndevice = CUDA0\nn-gpu-layers = all\nfit-target = 1024\n";
    let changed = [
        PresetKey { runtime, ..base },
        PresetKey {
            router_arguments: fewer_arguments,
            ..base
        },
        PresetKey {
            device: None,
            ..base
        },
        PresetKey {
            placement: WeightPlacement {
                projector_bytes: 1,
                ..base.placement
            },
            ..base
        },
        PresetKey {
            projector: Some(("mmproj.gguf", 1)),
            ..base
        },
        PresetKey {
            projector: Some(("other.gguf", 899_283_680)),
            ..base
        },
    ];
    for key in changed {
        assert_ne!(key.digest(), digest);
    }
}

#[test]
fn the_capacity_preset_digest_ignores_only_the_context_and_output_sizes() {
    let placement = WeightPlacement {
        gpu_bytes: 17_157_345_792,
        host_bytes: 12_071_609_728,
        projector_bytes: 899_263_424,
    };
    let one = GpuLayout::one();
    let preset = |context, output| {
        PresetText::new(
            "local-qwen4",
            "model.Q3_K_M.gguf",
            context,
            output,
            Compute::FullOffload,
            &one,
        )
        .text()
    };
    let base = capacity_digest(&preset(32_768, 1_024), placement, 1);
    // A change here invalidates every Linux receipt. The digest covers the
    // placement rules as well as the preset.
    assert_eq!(
        base,
        "sha256:a9dbbc29ec49dc63e37bdd9098df234e5ee1edc4aaf48a73bf3e64786621bddc"
    );
    assert_eq!(base, capacity_digest(&preset(131_072, 4_096), placement, 1));
    let text =
        |weights, compute| PresetText::new("local-qwen4", weights, 32_768, 1_024, compute, &one);
    let cpu = text("model.Q3_K_M.gguf", Compute::Cpu).text();
    let tier = text("model.Q4_K_M.gguf", Compute::FullOffload).text();
    let partial = text("model.Q3_K_M.gguf", Compute::PartialOffload).text();
    // Partial offload lets llama.cpp fit the model, as production did
    // before it failed loudly.
    assert!(
        partial.contains("device = CUDA0\nfit-target = 1024\n"),
        "{partial}"
    );
    assert!(!partial.contains("fit = off"), "{partial}");
    for changed in [
        capacity_digest(&cpu, placement, 1),
        capacity_digest(&tier, placement, 1),
        capacity_digest(&partial, placement, 1),
        capacity_digest(
            &preset(32_768, 1_024).replace("fit = off", "fit = on"),
            placement,
            1,
        ),
        capacity_digest(
            &preset(32_768, 1_024),
            WeightPlacement {
                projector_bytes: 1,
                ..placement
            },
            1,
        ),
        // The same text judged by the split's rules.
        capacity_digest(&preset(32_768, 1_024), placement, 2),
    ] {
        assert_ne!(base, changed);
    }

    // The catalog's preset digest is stable and leaves out the placeholders.
    let entry =
        quip_models::catalog::catalog_entry(quip_models::catalog::DEFAULT_MODEL_ID).unwrap();
    let files = quip_models::catalog::linux_model_files(entry);
    let digest = capacity_preset_digest(entry.id, files, &one, LinuxLayout::default());
    // A change here invalidates every Linux receipt of one GPU.
    assert_eq!(
        digest,
        "sha256:bcce2e7869d2d78d5297b5fd34f7d49bec30acb5cbfc1dc99e4267acc48a3081"
    );
    assert_eq!(
        digest,
        capacity_preset_digest(entry.id, files, &one, LinuxLayout::default())
    );
    // Every probe measures with the full-offload keys, so the receipt's
    // digest is theirs whatever `allow_partial_offload` says.
    let full = PresetText::new(
        entry.id,
        files.weights,
        32_768,
        1_024,
        Compute::FullOffload,
        &one,
    );
    assert_eq!(
        digest,
        capacity_digest(
            &full.text(),
            WeightPlacement::full_offload(files.weights_bytes, files.projector_bytes),
            1,
        )
    );
}

/// One GPU keeps the preset, its VRAM records key and its capacity digest
/// byte for byte, so the records and receipts of every existing host stay
/// current.
#[test]
fn one_gpu_keeps_its_preset_and_digests() {
    let root = private_temp();
    let config = fixture(root.path());
    fs::write(&config.executable, []).unwrap();
    let Prepared { preset_digest, .. } = config
        .prepare_blocking(Some(&device(unreadable_gpu())))
        .unwrap();
    assert_eq!(
        preset_digest,
        "30d03535ead5d50a004c554bb48c83eb6db4d10171d0e1a91cdb9d9d06dfc69d"
    );
    assert_eq!(
        fs::read_to_string(config.working_directory.join("models.ini")).unwrap(),
        "version = 1\n[local-qwen4]\nmodel = weights/model.Q3_K_M.gguf\nmmproj = \
         projector.gguf\nctx-size = 4096\npredict = 256\nsleep-idle-seconds = -1\nlazy-mode = \
         auto\nspec-type = none\ndevice = CUDA0\nn-gpu-layers = all\nfit = off\n"
    );
    let key = PresetKey {
        backend: "fixture-backend",
        device: Some(("GPU-00000001-2345-6789-abcd-ef0123456789", "580.95.05")),
        model: "version = 1\n[local-qwen4]\nmodel = weights/model.gguf\nmmproj = projector.gguf\n",
        runtime: "sleep-idle-seconds = -1\ndevice = CUDA0\nn-gpu-layers = all\nfit = off\n",
        section: staging::Section::default(),
        router_arguments: &ROUTER_ARGUMENTS,
        placement: WeightPlacement {
            gpu_bytes: 17_157_345_792,
            host_bytes: 12_071_609_728,
            projector_bytes: 899_263_424,
        },
        weights: ("model.gguf", 29_715_747_712),
        projector: Some(("mmproj.gguf", 899_283_680)),
    };
    assert_eq!(
        key.digest(),
        "82deb42bd996faae15d1920b1e95758ae3b7490f7ef51e6fe18427998d488f7a"
    );
    // A one-GPU layout plans nothing.
    let devices = [SplitDevice {
        uuid: "GPU-00000001-2345-6789-abcd-ef0123456789".into(),
        memory_total_mib: 24_564,
    }];
    assert_eq!(
        GpuLayout::plan(&devices, None, 0, None, 1_048_576),
        Ok(GpuLayout::one())
    );
}

/// Two RTX 4090s of 24,564 MiB, as the split planner reads them.
fn two_4090s() -> Vec<SplitDevice> {
    [
        "GPU-00000001-2345-6789-abcd-ef0123456789",
        "GPU-00000002-2345-6789-abcd-ef0123456789",
    ]
    .into_iter()
    .map(|uuid| SplitDevice {
        uuid: uuid.into(),
        memory_total_mib: 24_564,
    })
    .collect()
}

/// The fixture's layout across two RTX 4090s.
fn split_layout() -> GpuLayout {
    let config = fixture(&private_temp().keep());
    GpuLayout::plan(
        &two_4090s(),
        config.layer_layout,
        config.placement.projector_bytes,
        config.overhead.as_ref(),
        config.model_limit,
    )
    .unwrap()
}

#[test]
fn q8_calibration_keys_change_the_worker_cache_key_and_require_a_fitted_full_slot() {
    let stage = |model: &str, cache| {
        let root = private_temp();
        let mut config = fixture(root.path());
        config.model_id = model.into();
        fs::write(&config.executable, []).unwrap();
        config.context_tokens = 1_048_576;
        config.output_tokens = 32_768;
        config.allow_partial_offload = true;
        config.kv_cache = cache;
        let prepared = config
            .prepare_blocking(Some(&device(unreadable_gpu())))
            .unwrap();
        let preset = fs::read_to_string(config.working_directory.join("models.ini")).unwrap();
        (preset, prepared.preset_digest)
    };
    let (old, old_key) = stage("qwen4-abliterated", KvCache::F16);
    let (new, new_key) = stage("qwen4-abliterated", KvCache::Q8);
    let (control, _) = stage("qwen4-standard", KvCache::Q8);
    assert!(control.ends_with(Q8_FULL_KEYS));
    assert!(!control.contains("mmproj-offload"));
    assert!(old.ends_with(FULL_FIT));
    assert!(!old.contains("cache-type-"));
    assert_eq!(
        new,
        format!(
            "{old}cache-type-k = q8_0\ncache-type-v = q8_0\nflash-attn = on\nmmproj-offload = off\nbatch-size = 1920\nubatch-size = 640\n"
        )
    );
    assert_ne!(old_key, new_key);
    assert!(!old.contains("mmproj-offload"));
    assert_eq!(new.matches("mmproj = projector.gguf\n").count(), 1);
    assert_eq!(new.matches("batch-size").count(), 2);
    let root = private_temp();
    let mut config = fixture(root.path());
    fs::write(&config.executable, []).unwrap();
    config.allow_partial_offload = true;
    config.context_tokens = 1_048_576;
    config.output_tokens = 32_768;
    config.kv_cache = KvCache::Q8;
    let mut unqualified = device(unreadable_gpu());
    unqualified.gpus[0].qualified = false;
    for forbidden in [unqualified, two_gpus(unreadable_gpu())] {
        assert!(matches!(
            config.prepare_blocking(Some(&forbidden)),
            Err(LlamaError::Invalid("unsupported q8_0 full-context profile"))
        ));
    }
    for (context, partial) in [(32_768, true), (1_048_576, false)] {
        let root = private_temp();
        let mut config = fixture(root.path());
        fs::write(&config.executable, []).unwrap();
        config.kv_cache = KvCache::Q8;
        config.context_tokens = context;
        config.output_tokens = 16_384;
        config.allow_partial_offload = partial;
        assert!(matches!(
            config.prepare_blocking(Some(&device(unreadable_gpu()))),
            Err(LlamaError::Invalid("unsupported q8_0 full-context profile"))
        ));
    }
}

#[test]
fn full_context_fit_keeps_one_entire_slot_and_leaves_headroom_on_each_gpu() {
    for (layout, devices) in [(GpuLayout::one(), "CUDA0"), (split_layout(), "CUDA0,CUDA1")] {
        let preset = |compute| {
            PresetText::new(
                "local-qwen4",
                "model.gguf",
                1_048_576,
                32_768,
                compute,
                &layout,
            )
            .text()
        };
        let fit = preset(Compute::PartialOffload);
        assert!(fit.contains("ctx-size = 1048576\npredict = 32768\n"));
        assert!(fit.contains(&format!(
            "device = {devices}\nfit-target = 1280\nfit-ctx = 1048576\n"
        )));
        assert!(!fit.contains("override-tensor"));
        assert!(!fit.contains("tensor-split"));
        let full = preset(Compute::FullOffload);
        assert!(full.contains("fit = off"));
        assert!(!full.contains("fit-ctx"));
        assert!(!full.contains("fit-target"));
    }
}

/// Several GPUs list every GPU. Full offload splits the layers in the
/// planned counts and, with pipeline parallelism off, adds a tensor
/// override that matches nothing; partial offload leaves both to
/// llama.cpp's fit, which the override would abort.
#[test]
fn several_gpus_split_the_layers_in_the_preset() {
    let off = split_layout();
    assert_eq!(off.gpus, 2);
    assert_eq!(off.counts, [20, 22]);
    assert_eq!(off.pipeline, PipelineMode::Off);
    // Each GPU's share is its blocks, with the output layer on the last;
    // together they are the weights the backend allocates.
    let config = fixture(&private_temp().keep());
    assert_eq!(off.shares.iter().sum::<u64>(), config.placement.gpu_bytes);
    assert_eq!(off.shares[0].div_ceil(1 << 20), 8_122);
    let on = GpuLayout {
        pipeline: PipelineMode::On,
        ..off.clone()
    };
    let full = Compute::FullOffload.keys(&on, 32_768);
    assert_eq!(
        full,
        "device = CUDA0,CUDA1\nsplit-mode = layer\ntensor-split = 20,22\nn-gpu-layers = all\n\
         fit = off\n"
    );
    assert_eq!(
        Compute::FullOffload.keys(&off, 32_768),
        format!("{full}override-tensor = ^quip-no-match$=CUDA0\n")
    );
    for layout in [&on, &off] {
        assert_eq!(
            Compute::PartialOffload.keys(layout, 32_768),
            "device = CUDA0,CUDA1\nfit-target = 1024\n"
        );
        assert_eq!(
            Compute::Cpu.keys(layout, 32_768),
            "device = none\nngl = 0\n"
        );
    }
    let three = GpuLayout {
        gpus: 3,
        counts: vec![15, 13, 14],
        ..off.clone()
    };
    assert!(
        Compute::FullOffload.keys(&three, 32_768).starts_with(
            "device = CUDA0,CUDA1,CUDA2\nsplit-mode = layer\ntensor-split = 15,13,14\n"
        )
    );

    // The capacity digest covers the device list, the split and the
    // override, and the split's placement rules.
    let entry =
        quip_models::catalog::catalog_entry(quip_models::catalog::DEFAULT_MODEL_ID).unwrap();
    let files = quip_models::catalog::linux_model_files(entry);
    let one = capacity_preset_digest(entry.id, files, &GpuLayout::one(), LinuxLayout::default());
    let split = capacity_preset_digest(entry.id, files, &off, LinuxLayout::default());
    assert_eq!(
        GpuLayout::for_tier(entry, files, &two_4090s()),
        Ok(off.clone())
    );
    let with = capacity_preset_digest(entry.id, files, &on, LinuxLayout::default());
    let other = capacity_preset_digest(
        entry.id,
        files,
        &GpuLayout {
            counts: vec![21, 21],
            ..off.clone()
        },
        LinuxLayout::default(),
    );
    let digests = [&one, &split, &with, &other];
    for (index, digest) in digests.iter().enumerate() {
        assert_eq!(
            digests.iter().filter(|other| other == &digest).count(),
            1,
            "{index}"
        );
    }
    let text = PresetText::new(
        entry.id,
        files.weights,
        32_768,
        1_024,
        Compute::FullOffload,
        &off,
    );
    let placement = WeightPlacement::full_offload(files.weights_bytes, files.projector_bytes);
    assert_eq!(split, capacity_digest(&text.text(), placement, 2));
    assert_ne!(split, capacity_digest(&text.text(), placement, 1));

    // A split needs each GPU's total memory, the tier's layer layout and
    // the build's coefficients.
    let config = fixture(&private_temp().keep());
    assert!(GpuLayout::plan(&two_4090s(), None, 0, config.overhead.as_ref(), 1_048_576).is_err());
    assert!(GpuLayout::plan(&two_4090s(), config.layer_layout, 0, None, 1_048_576).is_err());
}

/// The used GPUs of a reading, which come from the GPUs it lists, in CUDA
/// order.
#[test]
fn a_launch_uses_every_gpu_the_reading_lists_in_cuda_order() {
    use crate::capacity::host::{
        EligibilityOptions, GpuChoice, LLAMA_GPU,
        gpu::tests::{FIRST, SECOND, device as gpu, indexed},
    };
    let rtx_4090 = |uuid| gpu(uuid, "NVIDIA GeForce RTX 4090", "8.9", 24_564, "580.95.05");
    let devices = vec![rtx_4090(SECOND), rtx_4090(FIRST)];
    let details = vec![indexed(SECOND, 0), indexed(FIRST, 1)];
    let reading = |devices: Vec<_>, choice: GpuChoice| DetectedGpus {
        selection: LLAMA_GPU.select_all(
            &devices,
            Some(&details),
            EligibilityOptions::default(),
            &choice,
        ),
        devices,
        details: Some(details.clone()),
        choice,
    };
    let both = reading(devices.clone(), GpuChoice::All);
    let set = GpuSet::of(&both, "580.95.05".into(), unreadable_gpu(), listing(&[])).unwrap();
    assert_eq!(set.visible_devices(), format!("{FIRST},{SECOND}"));
    assert_eq!(
        set.gpus
            .iter()
            .map(|gpu| gpu.label.as_str())
            .collect::<Vec<_>>(),
        ["GPU 1 (GPU-00000001…)", "GPU 0 (GPU-00000002…)"]
    );
    assert_eq!(
        set.split_devices(SplitEstimate::single()).unwrap(),
        two_4090s()
    );

    // The first GPU of the set a later listing of the driver leaves out,
    // whatever the case of its UUID.
    let listed = |uuids: &[&str]| {
        uuids
            .iter()
            .map(|uuid| (*uuid).to_owned())
            .collect::<Vec<_>>()
    };
    assert_eq!(
        set.unlisted(&listed(&[FIRST]))
            .map(|gpu| gpu.label.as_str()),
        Some("GPU 0 (GPU-00000002…)")
    );
    assert_eq!(
        set.unlisted(&listed(&[SECOND]))
            .map(|gpu| gpu.label.as_str()),
        Some("GPU 1 (GPU-00000001…)")
    );
    assert_eq!(
        set.unlisted(&listed(&[&SECOND.to_uppercase(), FIRST])),
        None
    );

    // One chosen GPU is one UUID.
    let second = reading(devices.clone(), GpuChoice::listed([SECOND]));
    let set = GpuSet::of(&second, "580.95.05".into(), unreadable_gpu(), listing(&[])).unwrap();
    assert_eq!(set.visible_devices(), SECOND);

    // Nothing used is today's error.
    let none = reading(
        devices,
        GpuChoice::listed(["GPU-0b3c56a1-8d2e-4f7a-9c11-2e5d6f708192"]),
    );
    assert!(matches!(
        GpuSet::of(&none, "580.95.05".into(), unreadable_gpu(), listing(&[])),
        Err(LlamaError::ChosenGpusUnavailable(_))
    ));
}

#[test]
fn hardware_requires_an_exact_full_offload_launch() {
    use crate::capacity::host::{GpuChoice, LLAMA_GPU, gpu::tests::device as gpu};
    let root = private_temp();
    let mut config = fixture(root.path());
    let devices =
        FIXTURE_GPUS.map(|id| gpu(id, "NVIDIA GeForce RTX 4090", "8.9", 24_564, "580.95.05"));
    let mut reading = DetectedGpus {
        selection: LLAMA_GPU.select_all(&devices, None, Default::default(), &GpuChoice::All),
        choice: GpuChoice::All,
        devices: devices.to_vec(),
        details: None,
    };
    let set = two_gpus(unreadable_gpu());
    assert_eq!(config.hardware(Some(&set)), None);
    config.gpu_reading = Some(Arc::new(reading.clone()));
    assert_eq!(config.hardware(None), None);
    assert_eq!(
        config.hardware(Some(&set)),
        quip_types::GenerationHardware::rtx_4090(2)
    );
    config.allow_partial_offload = true;
    assert_eq!(config.hardware(Some(&set)), None);
    config.allow_partial_offload = false;
    let mut wrong = set.clone();
    wrong.gpus.reverse();
    assert_eq!(config.hardware(Some(&wrong)), None);
    let mut unqualified = set.clone();
    unqualified.gpus[0].qualified = false;
    assert_eq!(config.hardware(Some(&unqualified)), None);
    reading.selection.used[1].device.name.push_str(" Custom");
    config.gpu_reading = Some(Arc::new(reading));
    assert_eq!(config.hardware(Some(&set)), None);
}

/// A split needs each GPU's total memory: a launch without one fails
/// before anything is staged, naming the GPU.
#[test]
fn a_split_without_a_gpus_total_memory_does_not_launch() {
    let root = private_temp();
    let config = fixture(root.path());
    fs::write(&config.executable, []).unwrap();
    let mut set = two_gpus(unreadable_gpu());
    set.gpus[1].memory_total_mib = None;
    let Err(error) = config.prepare_blocking(Some(&set)) else {
        panic!("staged a split without a GPU's total");
    };
    assert_eq!(
        error.to_string(),
        "managed llama.cpp cannot split the model across 2 GPUs: nvidia-smi does not report \
         the total memory of GPU 1 (GPU-00000002…)"
    );
    assert!(!config.working_directory.join("models.ini").exists());
    // With it, the split stages, with each GPU's UUID in CUDA order.
    set.gpus[1].memory_total_mib = Some(24_564);
    let Prepared { command, .. } = config.prepare_blocking(Some(&set)).unwrap();
    assert!(command.as_std().get_envs().any(|variable| variable
        == (
            OsStr::new("CUDA_VISIBLE_DEVICES"),
            Some(OsStr::new(
                "GPU-00000001-2345-6789-abcd-ef0123456789,GPU-00000002-2345-6789-abcd-ef0123456789"
            ))
        )));
    let preset = fs::read_to_string(config.working_directory.join("models.ini")).unwrap();
    assert!(
        preset.ends_with(
            "device = CUDA0,CUDA1\nsplit-mode = layer\ntensor-split = 20,22\nn-gpu-layers = all\n\
             fit = off\noverride-tensor = ^quip-no-match$=CUDA0\n"
        ),
        "{preset}"
    );
}

/// A probe on two GPUs measures the split its routers launch: each GPU's
/// blocks and share in CUDA order, the counts and the pipeline mode. One
/// GPU has no split, and a GPU without its total memory cannot be split.
#[test]
fn a_probe_on_two_gpus_measures_the_split_its_routers_launch() {
    let entry =
        quip_models::catalog::catalog_entry(quip_models::catalog::DEFAULT_MODEL_ID).unwrap();
    let files = quip_models::catalog::linux_model_files(entry);
    let gpus = two_gpus(unreadable_gpu()).gpus;
    let split = probe_split(entry, files, &gpus).unwrap().unwrap();
    let layout = GpuLayout::for_tier(entry, files, &two_4090s()).unwrap();
    assert_eq!(split.counts, [20, 22]);
    assert_eq!(split.counts, layout.counts);
    assert_eq!(split.pipeline, layout.pipeline);
    assert_eq!(Some(split.layout), layout.layer_layout);
    assert_eq!(
        split
            .devices
            .iter()
            .map(|gpu| (
                gpu.label.as_str(),
                gpu.blocks.clone(),
                gpu.load.projector,
                gpu.load.output,
                gpu.memory_total_mib,
            ))
            .collect::<Vec<_>>(),
        [
            ("GPU 0 (GPU-00000001…)", 0..20, true, false, Some(24_564)),
            ("GPU 1 (GPU-00000002…)", 20..40, false, true, Some(24_564)),
        ]
    );
    assert!(probe_split(entry, files, &gpus[..1]).unwrap().is_none());
    let mut unknown = gpus;
    unknown[1].memory_total_mib = None;
    assert_eq!(
        probe_split(entry, files, &unknown).unwrap_err(),
        "nvidia-smi does not report the total memory of GPU 1 (GPU-00000002…)"
    );
}

/// The fixture's RTX 4090 and a second one, in CUDA order, whose first GPU
/// `read` reads.
pub(super) fn two_gpus(read: GpuRead) -> GpuSet {
    let mut set = device(read);
    set.gpus.push(LaunchedGpu {
        limit_mib: None,
        uuid: FIXTURE_GPUS[1].into(),
        label: "GPU 1 (GPU-00000002…)".into(),
        memory_total_mib: Some(24_564),
        qualified: true,
    });
    set
}

/// The placement expectation of a split of the fixture's weights across
/// [`two_gpus`], each GPU with `model_bytes`, pipeline parallelism expected
/// at `pipeline_context` tokens.
fn split_expectation(
    weights: WeightPlacement,
    model_bytes: [Option<u64>; 2],
    pipeline_context: Option<u64>,
) -> placement::Expectation {
    placement::Expectation {
        weights,
        split: Some(placement::SplitExpectation {
            gpus: ["GPU 0 (GPU-00000001…)", "GPU 1 (GPU-00000002…)"]
                .into_iter()
                .zip(model_bytes)
                .map(|(label, model_bytes)| placement::GpuShare {
                    label: label.into(),
                    model_bytes,
                })
                .collect(),
            pipeline_context,
            copy_bytes_per_token: placement::PIPELINE_COPY_BYTES_PER_TOKEN,
        }),
    }
}

/// What every load of a launch must put where. One GPU keeps its check. A
/// full-offload split checks each GPU's share of the weights, its blocks
/// and the output layer on the last, and with pipeline parallelism on
/// whether llama.cpp kept it at the launch's context; partial offload
/// leaves the shares to llama.cpp's fit and expects no pipeline
/// parallelism.
#[test]
fn a_split_expects_each_gpus_share_and_its_pipeline_parallelism() {
    let weights = fixture(&private_temp().keep()).placement;
    assert_eq!(
        GpuLayout::one().expectation(
            &device(unreadable_gpu()),
            weights,
            Compute::FullOffload,
            184_320
        ),
        placement::Expectation::one(weights)
    );
    let set = two_gpus(unreadable_gpu());
    let on = GpuLayout {
        pipeline: PipelineMode::On,
        ..split_layout()
    };
    let off = GpuLayout {
        pipeline: PipelineMode::Off,
        ..on.clone()
    };
    let shares = fake_router::split_shares(&[20, 22]);
    assert_eq!(on.shares, shares);
    let full = [Some(shares[0]), Some(shares[1])];
    let expected = on.expectation(&set, weights, Compute::FullOffload, 262_144);
    assert_eq!(expected, split_expectation(weights, full, Some(262_144)));
    assert_eq!(expected.gpus(), 2);
    assert_eq!(
        off.expectation(&set, weights, Compute::FullOffload, 262_144),
        split_expectation(weights, full, None)
    );
    for layout in [&on, &off] {
        assert_eq!(
            layout.expectation(&set, weights, Compute::PartialOffload, 262_144),
            split_expectation(weights, [None, None], None)
        );
    }
}

/// Production and probe routers judge every load by the expectation their
/// staged launch carries, and read a report row for each GPU it names: on
/// two GPUs with full offload each GPU's share, and pipeline parallelism at
/// the launch's context when the split runs with it; with partial offload
/// neither. A CPU launch and a launch on one GPU expect today's check.
#[test]
fn a_staged_split_carries_each_gpus_share_to_its_placement_check() {
    let staged = |device: Option<GpuSet>, allow_partial_offload| {
        let root = private_temp();
        let mut config = fixture(root.path());
        config.context_tokens = 262_144;
        config.allow_partial_offload = allow_partial_offload;
        fs::write(&config.executable, []).unwrap();
        let Prepared { expected, .. } = config.prepare_blocking(device.as_ref()).unwrap();
        (config.placement, expected)
    };
    let shares = fake_router::split_shares(&[20, 22]);
    let (weights, full) = staged(Some(two_gpus(unreadable_gpu())), false);
    assert_eq!(
        full,
        split_expectation(
            weights,
            [Some(shares[0]), Some(shares[1])],
            (PIPELINE_MODE == PipelineMode::On).then_some(262_144)
        )
    );
    assert_eq!(full.gpus(), 2);
    let (weights, partial) = staged(Some(two_gpus(unreadable_gpu())), true);
    assert_eq!(partial, split_expectation(weights, [None, None], None));
    for (device, partial) in [
        (Some(device(unreadable_gpu())), false),
        (None, false),
        (None, true),
    ] {
        let (weights, expected) = staged(device, partial);
        assert_eq!(expected, placement::Expectation::one(weights));
        assert_eq!(expected.gpus(), 1);
    }
}

/// A staged split hands the production router each GPU's part of the
/// model, which sizes the free memory a load needs on that GPU, and the
/// pinned host memory of the split's graph inputs at the launch's context,
/// which a load needs beside the 16 GiB floor: one copy of them in Quip's
/// pipeline mode. Partial offload keeps both, since llama.cpp's fit may
/// still put every layer on the GPUs, and counts four copies, since its
/// preset has no override to keep pipeline parallelism off. A launch on one
/// GPU or none has no split, so its load needs today's figures.
#[test]
fn a_staged_split_carries_each_gpus_part_to_its_admission() {
    let staged = |device: Option<GpuSet>, allow_partial_offload| {
        let root = private_temp();
        let mut config = fixture(root.path());
        config.context_tokens = 262_144;
        config.allow_partial_offload = allow_partial_offload;
        fs::write(&config.executable, []).unwrap();
        let Prepared { split, .. } = config.prepare_blocking(device.as_ref()).unwrap();
        split
    };
    let split = |mode: PipelineMode| load::SplitLoad {
        fixed_slots: None,
        layout: *fake_router::q3_layout(),
        devices: fake_router::split_loads(&[20, 22]),
        host_bytes: mode.host_bytes(262_144),
    };
    assert_eq!(PIPELINE_MODE, PipelineMode::Off);
    for (partial, mode) in [(false, PIPELINE_MODE), (true, PipelineMode::On)] {
        assert_eq!(
            staged(Some(two_gpus(unreadable_gpu())), partial),
            Some(split(mode)),
            "partial offload {partial}"
        );
        assert_eq!(staged(Some(device(unreadable_gpu())), partial), None);
        assert_eq!(staged(None, partial), None);
    }
}

#[test]
fn the_cpu_fixture_profile_keeps_every_layer_off_the_gpu() {
    let root = private_temp();
    let config = fixture(root.path());
    fs::write(&config.executable, []).unwrap();
    let Prepared { command, .. } = config.prepare_blocking(None).unwrap();
    let preset = fs::read_to_string(config.working_directory.join("models.ini")).unwrap();
    assert!(preset.contains("device = none\nngl = 0\n"));
    assert!(preset.contains("sleep-idle-seconds = -1\n"));
    for key in ["n-gpu-layers", "fit = ", "fit-target", "CUDA0"] {
        assert!(!preset.contains(key), "{key}");
    }
    drop(command);
}

#[test]
fn busy_or_ambiguous_router_status_never_authorizes_shutdown() {
    let active = b"llamacpp:requests_processing 1\nllamacpp:requests_deferred 0\n";
    let queued = b"llamacpp:requests_processing 0\nllamacpp:requests_deferred 1\n";
    let idle = b"llamacpp:requests_processing 0\nllamacpp:requests_deferred 0\n";
    let requests =
        |bytes: &[u8]| parse_metrics(bytes).map(|metrics| (metrics.processing, metrics.deferred));
    assert_eq!(requests(active).unwrap(), (1, 0));
    assert_eq!(requests(queued).unwrap(), (0, 1));
    assert_eq!(requests(idle).unwrap(), (0, 0));
    assert!(requests(b"llamacpp:requests_processing 0\n").is_err());
    assert!(requests(&[&idle[..], &idle[..]].concat()).is_err());
    assert!(model_state(br#"{"data":[]}"#, "local-qwen4").is_err());
    assert!(
        model_state(
            br#"{"data":[{"id":"foreign","status":{"value":"unloaded"}}]}"#,
            "local-qwen4"
        )
        .is_err()
    );
}

#[test]
fn router_inventory_is_exact_and_exclusively_resident() {
    let parse = |rows: &[(&str, &str)]| {
        let data: Vec<_> = rows
            .iter()
            .map(|(id, value)| serde_json::json!({"id":id,"status":{"value":value}}))
            .collect();
        model_states(
            &serde_json::to_vec(&serde_json::json!({"data":data})).unwrap(),
            &["a", "b"],
        )
    };
    let states = parse(&[("b", "loaded"), ("a", "unloaded")]).unwrap();
    assert_eq!(states["b"], ModelState::Loaded);
    assert_eq!(states["a"], ModelState::Unloaded);
    for rows in [
        &[("b", "loaded")][..],
        &[("b", "unloaded"), ("b", "loaded")],
        &[("b", "loaded"), ("c", "unloaded")],
        &[("b", "loaded"), ("a", "unloaded"), ("c", "unloaded")],
        &[("b", "loading"), ("a", "sleeping")],
        &[("b", "loaded"), ("a", "loaded")],
        &[("b", "unloaded"), ("a", "unknown")],
    ] {
        assert!(matches!(parse(rows), Err(LlamaError::InvalidStatus)));
    }
}

#[test]
fn metrics_read_the_token_counters_in_the_pinned_server_format() {
    // The pinned server prints every metric as a double after its HELP and
    // TYPE lines, so totals from a million up use exponent notation.
    let metrics = b"# HELP llamacpp:prompt_tokens_total Number of prompt tokens processed.\n\
        # TYPE llamacpp:prompt_tokens_total counter\n\
        llamacpp:prompt_tokens_total 1.23457e+06\n\
        # HELP llamacpp:tokens_predicted_total Number of generation tokens processed.\n\
        # TYPE llamacpp:tokens_predicted_total counter\n\
        llamacpp:tokens_predicted_total 4096\n\
        llamacpp:prompt_seconds_total 164.598\n\
        llamacpp:tokens_predicted_seconds_total 37.2364\n\
        llamacpp:n_decode_total 4130\n\
        llamacpp:requests_processing 0\n\
        llamacpp:requests_deferred 0\n";
    assert_eq!(
        parse_metrics(metrics).unwrap(),
        Metrics {
            processing: 0,
            deferred: 0,
            work: Some(WorkCounters {
                prompt_tokens: 1_234_570.0,
                predicted_tokens: 4_096.0,
                prompt_seconds: Some(164.598),
                predicted_seconds: Some(37.2364),
                decodes: Some(4_130.0),
            }),
        }
    );
    // A server without the time totals still reports its token totals.
    let tokens_only = b"llamacpp:prompt_tokens_total 12\nllamacpp:tokens_predicted_total 3\n\
        llamacpp:n_decode_total oops\nllamacpp:requests_processing 0\n\
        llamacpp:requests_deferred 0\n";
    let work = parse_metrics(tokens_only).unwrap().work.unwrap();
    assert_eq!(
        (work.prompt_tokens, work.prompt_seconds, work.decodes),
        (12.0, None, None)
    );
    // Missing, repeated or malformed counters leave the request counts
    // usable and the token counters unknown.
    let requests = "llamacpp:requests_processing 1\nllamacpp:requests_deferred 2\n";
    for counters in [
        "",
        "llamacpp:prompt_tokens_total 12\n",
        "llamacpp:prompt_tokens_total 12\nllamacpp:tokens_predicted_total nan\n",
        "llamacpp:prompt_tokens_total -1\nllamacpp:tokens_predicted_total 3\n",
        "llamacpp:prompt_tokens_total 1\nllamacpp:prompt_tokens_total 2\n\
         llamacpp:tokens_predicted_total 3\n",
    ] {
        let metrics = parse_metrics(format!("{counters}{requests}").as_bytes()).unwrap();
        assert_eq!((metrics.processing, metrics.deferred), (1, 2), "{counters}");
        assert_eq!(metrics.work, None, "{counters}");
    }
}

#[test]
fn model_state_reads_a_failed_load_and_its_exit_code() {
    let status = |status: serde_json::Value| {
        let models = serde_json::json!({
            "data": [{"id": "local-qwen4", "aliases": [], "status": status}],
            "object": "list",
        });
        model_state(models.to_string().as_bytes(), "local-qwen4")
    };
    for (value, state) in [
        ("loaded", ModelState::Loaded),
        ("loading", ModelState::Loading),
        ("unloaded", ModelState::Unloaded),
        ("sleeping", ModelState::Sleeping),
    ] {
        let parsed = status(serde_json::json!({"value": value, "args": ["--ctx-size", "4096"]}));
        assert_eq!(parsed.unwrap(), state);
    }
    // Recorded from the pinned router after a worker exited during its load.
    assert_eq!(
        status(serde_json::json!({
            "value": "unloaded",
            "args": [],
            "exit_code": 1,
            "failed": true,
        }))
        .unwrap(),
        ModelState::Failed { exit_code: 1 }
    );
    // A failed model holds no weights and reports no activity.
    assert_eq!(
        model_activity(ModelState::Failed { exit_code: 1 }, (0, 0)),
        model_activity(ModelState::Unloaded, (0, 0))
    );
    for malformed in [
        serde_json::json!({"value": "unloaded", "failed": true}),
        serde_json::json!({"value": "unloaded", "failed": true, "exit_code": 0}),
        serde_json::json!({"value": "loaded", "failed": true, "exit_code": 1}),
        serde_json::json!({"value": "unloaded", "failed": "yes", "exit_code": 1}),
        serde_json::json!({"value": "unloaded", "failed": true, "exit_code": "1"}),
        serde_json::json!({"value": "unloaded", "failed": true, "exit_code": 4_294_967_296_u64}),
        serde_json::json!({"value": "downloading"}),
        serde_json::json!({"failed": false}),
    ] {
        assert!(
            matches!(status(malformed.clone()), Err(LlamaError::InvalidStatus)),
            "{malformed}"
        );
    }
}

#[cfg(target_os = "linux")]
pub(crate) mod linux {
    use super::*;
    use crate::engine::llama::fake_router::{memory, split_memory};
    use quip_types::EngineActivity;
    use std::{
        io::{BufRead, BufReader},
        net::TcpStream,
    };

    #[test]
    fn router_fixture_child() {
        let Ok(port) = std::env::var("QUIP_TEST_LLAMA_FIXTURE_PORT") else {
            return;
        };
        // Discover every model through the staged preset, just as the router
        // does. One worker can hold the resident slot at a time.
        let preset = fs::read_to_string("models.ini").unwrap();
        let models: Vec<_> = preset
            .lines()
            .filter_map(|line| line.strip_prefix('[')?.strip_suffix(']'))
            .collect();
        let mut resident = models[0];
        let mut confirming = false;
        let trace = |event: &str, id: &str| {
            if models.len() > 1 {
                let mut file = OpenOptions::new()
                    .create(true)
                    .append(true)
                    .mode(0o600)
                    .open("transitions")
                    .unwrap();
                writeln!(file, "{event} {id}").unwrap();
            }
        };
        let listener = TcpListener::bind(format!("127.0.0.1:{port}")).unwrap();
        let key = fs::read_to_string("api-key").unwrap();
        let expected = format!("Bearer {}", key.trim_end());
        let mut initializing = true;
        // Stands in for the router's per-model llama-server child.
        let mut model: Option<std::process::Child> = None;
        // Open `/models/sse` streams.
        let mut streams: Vec<TcpStream> = Vec::new();
        let publish = |streams: &mut Vec<TcpStream>, model_id: &str, data: serde_json::Value| {
            let event = serde_json::json!({
                "model": model_id,
                "event": "status_change",
                "data": data,
            });
            streams.retain_mut(|stream| write!(stream, "data: {event}\n\n").is_ok());
        };
        for incoming in listener.incoming() {
            let mut incoming = incoming.unwrap();
            let mut request = BufReader::new(&incoming);
            let mut line = String::new();
            request.read_line(&mut line).unwrap();
            let method = line.split_whitespace().next().unwrap_or("").to_owned();
            let path = line.split_whitespace().nth(1).unwrap_or("").to_owned();
            let mut authorized = false;
            let mut no_store = false;
            let mut skip_cache = false;
            let mut length = 0;
            loop {
                line.clear();
                if request.read_line(&mut line).unwrap() == 0 || line == "\r\n" {
                    break;
                }
                if let Some((name, value)) = line.split_once(':') {
                    if name.eq_ignore_ascii_case("authorization") {
                        authorized = value.trim() == expected;
                    } else if name.eq_ignore_ascii_case("cache-control") {
                        no_store = value.trim() == "no-store";
                    } else if name.eq_ignore_ascii_case("x-omlx-cache-store") {
                        skip_cache = value.trim() == "off";
                    } else if name.eq_ignore_ascii_case("content-length") {
                        length = value.trim().parse().unwrap();
                    }
                }
            }
            let mut payload = vec![0; length];
            std::io::Read::read_exact(&mut request, &mut payload).unwrap();
            // Only record counts of requests and the cache flags. Record
            // arrivals even when a stale request could not be authorized.
            let record = |file: &str| {
                let mut f = OpenOptions::new()
                    .create(true)
                    .append(true)
                    .mode(0o600)
                    .open(file)
                    .unwrap();
                writeln!(f, "{no_store} {skip_cache}").unwrap();
            };
            let stall = |flag: &str| {
                if Path::new(flag).exists() {
                    fs::remove_file(flag).unwrap();
                    fs::write("pause-stream", []).unwrap();
                    let until = std::time::Instant::now() + Duration::from_secs(30);
                    while Path::new("pause-stream").exists() && std::time::Instant::now() < until {
                        std::thread::sleep(Duration::from_millis(10));
                    }
                }
            };
            if method == "POST" && path == "/v1/chat/completions/input_tokens" {
                record("counts");
                stall("stall-count");
            }
            if authorized && method == "GET" && path == "/models/sse" {
                write!(
                    incoming,
                    "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n"
                )
                .unwrap();
                streams.push(incoming);
                continue;
            }
            let slot = fs::read_to_string("fixed-slot")
                .ok()
                .map(|text| text.parse::<u32>().unwrap());
            let slots = fs::read_to_string("shared-slots")
                .map(|text| text.parse::<usize>().unwrap())
                .unwrap_or(1);
            let state = fs::read_to_string("model-state").unwrap_or_else(|_| "unloaded".into());
            let (status, body) = if !authorized {
                ("401 Unauthorized", "{}".to_owned())
            } else if path == "/v1/models" && initializing {
                initializing = false;
                ("503 Service Unavailable", "{}".to_owned())
            } else if method == "POST" && path == "/models/load" {
                // Quip loads the model explicitly before dispatch.
                let body: serde_json::Value = serde_json::from_slice(&payload).unwrap();
                if let Some(&id) = models
                    .iter()
                    .find(|id| body == serde_json::json!({"model": id}))
                    && state == "unloaded"
                    && !confirming
                {
                    resident = id;
                    trace("load", id);
                    publish(
                        &mut streams,
                        id,
                        serde_json::json!({"status": "loading", "progress": {
                            "stages": ["text_model"], "current": "text_model", "value": 0.0,
                        }}),
                    );
                    let child = if models.len() == 1
                        && slot.is_none()
                        && !Path::new("independent-worker").exists()
                        && !Path::new("exit-with-router").exists()
                    {
                        std::process::Command::new("/bin/sleep").arg("600").spawn()
                    } else {
                        // Exit on pipe closure even if a switch assertion fails.
                        std::process::Command::new("/bin/cat")
                            .stdin(Stdio::piped())
                            .spawn()
                    }
                    .unwrap();
                    fs::write("model-pid", child.id().to_string()).unwrap();
                    fs::write("model-state", "loaded").unwrap();
                    model = Some(child);
                    // The worker's memory report, as the test wrote it.
                    let mut loaded = serde_json::json!({"status": "loaded"});
                    if let Ok(memory) = fs::read("memory") {
                        loaded["memory"] = serde_json::from_slice(&memory).unwrap();
                    }
                    publish(&mut streams, id, loaded);
                    ("200 OK", r#"{"success":true}"#.into())
                } else {
                    ("400 Bad Request", "{}".into())
                }
            } else if method == "POST" && path == "/v1/chat/completions/input_tokens" {
                let request: serde_json::Value = serde_json::from_slice(&payload).unwrap();
                if slot.is_some()
                    && state == "loaded"
                    && request["model"] == resident
                    && request.get("id_slot").is_none()
                {
                    // The fixture's text tokenizer counts whitespace-delimited words.
                    let words = |v: &serde_json::Value| {
                        v.as_str().map_or(0, |text| text.split_whitespace().count())
                    };
                    let mut tokens: usize = request["messages"]
                        .as_array()
                        .into_iter()
                        .flatten()
                        .map(|message| {
                            let content = &message["content"];
                            match content.as_array() {
                                Some(parts) => parts.iter().map(|part| words(&part["text"])).sum(),
                                None => words(content),
                            }
                        })
                        .sum();
                    // Use the recall stream's own accounting for the survey.
                    if Path::new("recall-count").exists() {
                        tokens = super::super::fake_router::prompt_tokens(&request) as usize;
                    }
                    (
                        "200 OK",
                        serde_json::json!({"object":"response.input_tokens","input_tokens":tokens})
                            .to_string(),
                    )
                } else {
                    ("400 Bad Request", "{}".into())
                }
            } else if method == "POST" && path == "/v1/chat/completions" {
                if slot.is_some() && state == "loaded" {
                    record("completion-flags");
                    use crate::engine::llama::fake_router::{RecallScript, recall_stream};
                    let request: serde_json::Value = serde_json::from_slice(&payload).unwrap();
                    let id = request["id_slot"].as_u64().expect("slot id");
                    assert!(id < slots as u64);
                    let mut sends = OpenOptions::new()
                        .create(true)
                        .append(true)
                        .open("sends")
                        .unwrap();
                    if slots == 1 {
                        writeln!(sends, "sent").unwrap();
                    } else {
                        writeln!(sends, "{id}").unwrap();
                    }
                    let reply = recall_stream(&request, RecallScript::Echo);
                    let _ = write!(
                        incoming,
                        "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        reply.len()
                    );
                    let pause_here = fs::read_to_string("pause-at").is_ok_and(|index| {
                        index
                            == fs::read_to_string("sends")
                                .unwrap()
                                .lines()
                                .count()
                                .to_string()
                    });
                    if pause_here || Path::new("pause-stream").exists() {
                        let (first, rest) = reply.split_once("\n\n").unwrap();
                        if write!(incoming, "{first}\n\n").is_err() {
                            continue;
                        }
                        if pause_here {
                            // The test cannot release this reply before the
                            // first frame has been written successfully.
                            fs::write("pause-stream", []).unwrap();
                        }
                        let until = std::time::Instant::now() + Duration::from_secs(30);
                        while Path::new("pause-stream").exists()
                            && std::time::Instant::now() < until
                        {
                            std::thread::sleep(Duration::from_millis(10));
                        }
                        if !Path::new("truncate-stream").exists() {
                            let _ = incoming.write_all(rest.as_bytes());
                        }
                    } else {
                        let _ = incoming.write_all(reply.as_bytes());
                    }
                    continue;
                }
                // Without autoload the router refuses an unloaded model.
                if state == "unloaded"
                    || (models.len() > 1
                        && serde_json::from_slice::<serde_json::Value>(&payload).unwrap()["model"]
                            != resident)
                {
                    (
                        "400 Bad Request",
                        r#"{"error":{"code":400,"message":"model is not loaded"}}"#.into(),
                    )
                } else {
                    ("200 OK", "{}".into())
                }
            } else if method == "POST" && path == "/models/unload" {
                let body: serde_json::Value = serde_json::from_slice(&payload).unwrap();
                if body != serde_json::json!({"model": resident}) {
                    ("400 Bad Request", "{}".into())
                } else if state == "loaded" || state == "sleeping" {
                    if let Some(mut child) = model.take() {
                        child.kill().unwrap();
                        child.wait().unwrap();
                    }
                    let mut unloads = OpenOptions::new()
                        .create(true)
                        .append(true)
                        .open("unloads")
                        .unwrap();
                    writeln!(unloads, "unload").unwrap();
                    fs::write("model-state", "unloaded").unwrap();
                    trace("unload", resident);
                    confirming = models.len() > 1;
                    ("200 OK", r#"{"success":true}"#.into())
                } else {
                    ("400 Bad Request", "{}".into())
                }
            } else if path == "/v1/models" {
                if confirming {
                    trace("confirmed", resident);
                    confirming = false;
                }
                let rows: Vec<_> = models
                    .iter()
                    .rev()
                    .map(|&id| {
                        let value = if id == resident {
                            state.as_str()
                        } else {
                            "unloaded"
                        };
                        serde_json::json!({"id": id, "status": {"value": value}})
                    })
                    .collect();
                ("200 OK", serde_json::json!({"data": rows}).to_string())
            } else if let Some(window) = slot
                && path == format!("/props?model={resident}&autoload=false")
            {
                (
                    "200 OK",
                    serde_json::json!({"model_alias": resident, "total_slots":slots,
                    "endpoint_slots":true, "is_sleeping":false,
                    "default_generation_settings":{"n_ctx":window}})
                    .to_string(),
                )
            } else if let Some(window) = slot
                && path == format!("/slots?model={resident}&autoload=false")
            {
                if Path::new("counts").exists() && !Path::new("sends").exists() {
                    stall("stall-slot");
                }
                (
                    "200 OK",
                    serde_json::Value::Array((0..slots).map(|id|
                        serde_json::json!({"id":id, "is_processing":false, "n_ctx":window})
                    ).collect()).to_string(),
                )
            } else if path == format!("/metrics?model={resident}&autoload=false") {
                ("200 OK", fs::read_to_string("metrics").unwrap())
            } else {
                ("404 Not Found", "{}".into())
            };
            write!(
                incoming,
                "HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            )
            .unwrap();
        }
    }

    async fn launch_router(config: LlamaConfig) -> LlamaEngine {
        launch_router_on(config, None).await
    }

    async fn launch_router_on(config: LlamaConfig, device: Option<GpuSet>) -> LlamaEngine {
        write_fixture_router(&config);
        LlamaEngine::launch(config, device).await.unwrap()
    }

    /// Replace `config`'s executable with a script that runs
    /// [`router_fixture_child`] for the staged models on the port the engine
    /// passes.
    pub(in crate::engine::llama) fn write_fixture_router(config: &LlamaConfig) {
        let quote = |text: &str| format!("'{}'", text.replace('\'', "'\\''"));
        let runner = std::env::current_exe().unwrap();
        let wrapper = format!(
            "#!/bin/sh\numask 077\n\
             printf '%s\\n' \"$@\" > router-args\n\
             while [ \"$#\" -gt 0 ]; do\n\
             if [ \"$1\" = --port ]; then export QUIP_TEST_LLAMA_FIXTURE_PORT=\"$2\"; fi\n\
             shift\ndone\nexec {} --exact engine::llama::tests::linux::router_fixture_child\n",
            quote(runner.to_str().unwrap()),
        );
        crate::test_support::write_executable(&config.executable, &wrapper);
    }

    /// An RTX 4090 with no compute process and 24,066 MiB free, as the
    /// qualification host idled, on a host with 64 GiB of available memory.
    fn idle_gpu() -> GpuRead {
        Arc::new(|_| {
            Ok(gpu::GpuState {
                available_ram_kib: 64 * 1024 * 1024,
                devices: vec![gpu::DeviceState {
                    free_mib: 24_066,
                    total_mib: Some(24_564),
                    ..gpu::DeviceState::default()
                }],
            })
        })
    }

    /// Start a probe router for `config` on the fixture router, with an idle
    /// GPU device the fixture ignores, as a managed plan's probe would start
    /// `llama-server`. The router script goes into `runtime`.
    pub(crate) async fn launch_fixture_probe_router(
        mut config: LlamaConfig,
        preset: ProbePreset,
        runtime: PathBuf,
    ) -> Result<ProbeRouter, LlamaError> {
        config.executable = runtime.join("llama-server");
        config.library_directory = runtime;
        write_fixture_router(&config);
        ProbeRouter::launch(config, preset, Some(device(idle_gpu()))).await
    }

    /// Start `config` on the fixture router without a physical GPU, as a managed
    /// plan's launch would start `llama-server`. The router script goes into
    /// `runtime`, a private directory, so the provisioned environment the
    /// plan verifies stays unchanged.
    pub(crate) async fn launch_fixture_router(
        mut config: LlamaConfig,
        runtime: PathBuf,
    ) -> Result<LlamaEngine, LlamaError> {
        config.executable = runtime.join("llama-server");
        config.library_directory = runtime;
        write_fixture_router(&config);
        let devices = (config.kv_cache == KvCache::Q8).then(|| device(idle_gpu()));
        LlamaEngine::launch(config, devices).await
    }

    /// Substitute the fixture executable and driver for a managed launch,
    /// keeping the plan's selected GPU, verified weights and original locks.
    pub(in crate::engine) async fn launch_fixture_inventory(
        first: LlamaConfig,
        others: Vec<LlamaConfig>,
        stores: BTreeMap<String, crate::engine::weight_removal::Serving>,
        runtime: PathBuf,
    ) -> Result<LlamaEngine, LlamaError> {
        launch_fixture_worker(first, others, stores, runtime, LinuxLayout::default()).await
    }

    fn fixture_inventory_gpu(first: &LlamaConfig) -> Result<GpuSet, LlamaError> {
        let generation = &first.working_directory;
        let foreign = generation.join("foreign-job");
        let idle = idle_gpu();
        let selected = first
            .gpu_reading
            .as_ref()
            .unwrap()
            .selection
            .launched()
            .iter()
            .map(|g| g.device.uuid.clone())
            .collect::<Vec<_>>();
        let devices = listing(&selected.iter().map(String::as_str).collect::<Vec<_>>());
        GpuSet::of(
            first.gpu_reading.as_deref().unwrap(),
            "595.91.07".into(),
            Arc::new(move |devices| {
                let mut state = idle(devices)?;
                let template = state.devices.remove(0);
                for (index, uuid) in selected.iter().enumerate() {
                    state.devices.push(gpu::DeviceState {
                        uuid: uuid.clone(),
                        index: Some(index as u32),
                        ..template.clone()
                    });
                }
                if foreign.exists() {
                    state
                        .devices
                        .last_mut()
                        .unwrap()
                        .foreign
                        .push(gpu::ComputeApp {
                            pid: 24,
                            name: Some("fixture job".into()),
                            used_mib: Some(1),
                        });
                }
                Ok(state)
            }),
            devices,
        )
    }

    #[cfg(target_arch = "x86_64")]
    pub(in crate::engine) async fn launch_fixture_copies(
        mut configs: Vec<LlamaConfig>,
        runtime: PathBuf,
    ) -> Result<LlamaEngine, LlamaError> {
        let mut paths = Vec::new();
        for config in &mut configs {
            config.executable = runtime.join("llama-server");
            config.library_directory = runtime.clone();
            paths.push((
                config.working_directory.clone(),
                config.weights.parent().unwrap().canonicalize()?,
            ));
        }
        write_fixture_router(&configs[0]);
        let engine = LlamaEngine::start_copies_with(configs, fixture_inventory_gpu).await?;
        for (router, (generation, model)) in engine.copies().zip(paths) {
            inherited_stores(router.pid(), &[model]);
            fs::write(generation.join("independent-worker"), [])?;
            fs::write(
                generation.join("metrics"),
                "llamacpp:requests_processing 0\nllamacpp:requests_deferred 0\n",
            )?;
            fs::write(
                generation.join("memory"),
                memory(17_157_376_512, 12_060_602_368).to_string(),
            )?;
        }
        Ok(engine)
    }

    pub(in crate::engine) async fn launch_fixture_worker(
        mut first: LlamaConfig,
        mut others: Vec<LlamaConfig>,
        stores: BTreeMap<String, crate::engine::weight_removal::Serving>,
        runtime: PathBuf,
        layout: LinuxLayout,
    ) -> Result<LlamaEngine, LlamaError> {
        let generation = first.working_directory.clone();
        let mut paths = Vec::new();
        for worker in std::iter::once(&mut first).chain(&mut others) {
            paths.push(worker.weights.parent().unwrap().canonicalize()?);
            worker.executable = runtime.join("llama-server");
            worker.library_directory = runtime.clone();
        }
        write_fixture_router(&first);
        let single = first
            .gpu_reading
            .as_ref()
            .unwrap()
            .selection
            .launched()
            .len()
            == 1;
        let gpu = fixture_inventory_gpu(&first)?;
        let engine =
            LlamaEngine::launch_inventory(first, Some(gpu), others, stores, layout).await?;
        inherited_stores(engine.pid(), &paths);
        // Inventory workers follow the router lifetime even when a
        // pressure fallback leaves just one model and one slot.
        fs::write(generation.join("exit-with-router"), [])?;
        fs::write(
            generation.join("metrics"),
            "llamacpp:requests_processing 0\nllamacpp:requests_deferred 0\n",
        )?;
        let report = if let Some(pool) = layout.shared_pool().filter(|_| single) {
            // One card carries all ten attention and thirty recurrent
            // blocks. Match the independent device report to the preset.
            let slots = u64::from(layout.sequences());
            fs::write(generation.join("fixed-slot"), pool.to_string())?;
            fs::write(generation.join("shared-slots"), slots.to_string())?;
            let mut report = memory(17_157_376_512, 12_060_602_368);
            report["n_ctx"] = pool.into();
            report["devices"][0]["context"] =
                (66_158_592 * slots + 25_600 * u64::from(pool)).into();
            report
        } else if let Some(pool) = layout.shared_pool() {
            // Two equal 4090s. The shared pool spans five attention and
            // fifteen recurrent blocks per card, with PLE on CUDA0.
            let slots = u64::from(layout.sequences());
            fs::write(generation.join("fixed-slot"), pool.to_string())?;
            fs::write(generation.join("shared-slots"), slots.to_string())?;
            let mut report = split_memory(&[20, 22], u64::from(pool), 1);
            for (index, extra) in [294_912_u64, 0].into_iter().enumerate() {
                let context = &mut report["devices"][index]["context"];
                *context = (context.as_u64().unwrap() + slots * (15 * 2_195_456 + extra)).into();
            }
            report
        } else {
            memory(17_157_376_512, 12_060_602_368)
        };
        fs::write(generation.join("memory"), report.to_string())?;
        Ok(engine)
    }

    /// Start `config` on a router that exits at once, as a launch whose
    /// `llama-server` cannot start does. The script goes into `runtime`.
    pub(crate) async fn launch_failing_router(
        mut config: LlamaConfig,
        runtime: PathBuf,
    ) -> Result<LlamaEngine, LlamaError> {
        config.executable = runtime.join("llama-server");
        config.library_directory = runtime;
        crate::test_support::write_executable(&config.executable, "#!/bin/sh\nexit 1\n");
        let devices = (config.kv_cache == KvCache::Q8).then(|| device(idle_gpu()));
        LlamaEngine::launch(config, devices).await
    }

    #[tokio::test]
    async fn ownership_and_busy_stop_are_enforced_by_the_router() {
        let root = private_temp();
        let config = fixture(root.path());
        let generation = config.working_directory.clone();
        let mut engine = launch_router(config).await;
        let address = engine.control.address;
        assert!(owns_listener(engine.pid(), address).unwrap());
        assert!(!owns_listener(std::process::id(), address).unwrap());
        assert!(matches!(
            engine_lease(generation.parent().unwrap()),
            Err(LlamaError::PreviousEngineAlive)
        ));
        assert_eq!(
            engine.status().await.unwrap(),
            Some(EngineActivity {
                loaded_models: 0,
                loading_models: 0,
                sleeping_models: 0,
                active_requests: 0,
                queued_requests: 0,
            })
        );
        let gate = engine.gate();
        let lease = gate.acquire().unwrap();
        assert!(matches!(engine.prepare_stop().await, Err(LlamaError::Busy)));
        assert!(matches!(engine.stop(true).await, Err(LlamaError::Busy)));

        assert!(gate.check_dispatch().await.is_ok());
        drop(lease);
        fs::write(generation.join("model-state"), "loading").unwrap();
        assert_eq!(
            engine.status().await.unwrap(),
            Some(EngineActivity {
                loaded_models: 0,
                loading_models: 1,
                sleeping_models: 0,
                active_requests: 0,
                queued_requests: 0,
            })
        );
        assert!(matches!(engine.prepare_stop().await, Err(LlamaError::Busy)));
        fs::write(generation.join("model-state"), "loaded").unwrap();
        fs::write(
            generation.join("metrics"),
            "llamacpp:requests_processing 1\nllamacpp:requests_deferred 2\n",
        )
        .unwrap();
        assert_eq!(
            engine.status().await.unwrap(),
            Some(EngineActivity {
                loaded_models: 1,
                loading_models: 0,
                sleeping_models: 0,
                active_requests: 1,
                queued_requests: 2,
            })
        );
        assert!(matches!(engine.prepare_stop().await, Err(LlamaError::Busy)));
        fs::write(generation.join("model-state"), "sleeping").unwrap();
        fs::remove_file(generation.join("metrics")).unwrap();
        // A sleeping child is resident without weights, unlike an unloaded model.
        assert_eq!(
            engine.status().await.unwrap(),
            Some(EngineActivity {
                loaded_models: 0,
                loading_models: 0,
                sleeping_models: 1,
                active_requests: 0,
                queued_requests: 0,
            })
        );
        let permit = engine.prepare_stop().await.unwrap();
        assert!(gate.acquire().is_err());
        engine.stop_prepared(permit).await.unwrap();
        assert!(gate.acquire().is_err());
        assert_eq!(engine.status().await.unwrap(), None);
        // The real router stops its worker when it stops. The fixture's
        // worker from the explicit load inherited the lease, so end it here.
        kill_process(model_pid(&generation), Signal::KILL).unwrap();
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while engine_lease(generation.parent().unwrap()).is_err() {
            assert!(
                std::time::Instant::now() < deadline,
                "the lease stayed held"
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    /// Run a dispatch check until it waits for the GPU, then cancel it.
    async fn waiting_dispatch(engine: &LlamaEngine, gate: &dyn InferenceGate) -> String {
        let mut dispatch = gate.check_dispatch();
        let message = timeout(Duration::from_secs(15), async {
            loop {
                tokio::select! {
                    result = &mut dispatch => panic!("the dispatch must wait, not end with {result:?}"),
                    () = tokio::time::sleep(Duration::from_millis(20)) => {}
                }
                if let Some(message) = engine.gpu_wait() {
                    return message;
                }
            }
        })
        .await
        .expect("the dispatch never waited");
        drop(dispatch);
        assert_eq!(engine.gpu_wait(), None);
        message
    }

    async fn wait_for_state(engine: &mut LlamaEngine, expected: EngineActivity) {
        let deadline = std::time::Instant::now() + Duration::from_secs(15);
        loop {
            let status = engine.status().await.unwrap();
            if status == Some(expected) {
                return;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "router stayed at {status:?}"
            );
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }

    /// Emit the split report for the next load from the verified tier
    /// and its staged slot counts, independently of the loader's expectation.
    pub(in crate::engine) fn stage_split_report(
        work: &Path,
        section: &str,
        weights: quip_models::catalog::LinuxFileBytes,
        context: u64,
    ) {
        let counts = section
            .lines()
            .find_map(|line| line.strip_prefix("tensor-split = "))
            .unwrap()
            .split(',')
            .map(|count| count.parse::<u32>().unwrap())
            .collect::<Vec<_>>();
        let layout = weights.layer_layout.unwrap();
        assert_eq!(counts.len(), 2);
        assert_eq!(counts.iter().sum::<u32>(), layout.slots());
        // Trailing empty slots alone would leave the second card idle.
        assert!((1..layout.allocated_blocks).contains(&counts[0]));
        let memory = super::super::fake_router::split_memory_for(
            layout,
            weights.host_resident(),
            &counts,
            context,
            crate::capacity::plan::split::PIPELINE_MODE.copies(),
        );
        fs::write(work.join("memory"), memory.to_string()).unwrap();
    }

    pub(in crate::engine) async fn request(engine: &LlamaEngine, model: &str) {
        let response = engine
            .control
            .client
            .post(format!(
                "http://{}/v1/chat/completions",
                engine.control.address
            ))
            .bearer_auth(&engine.control.api_key)
            .body(serde_json::json!({"model": model}).to_string())
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
    }

    fn model_pid(generation: &Path) -> Pid {
        let pid = fs::read_to_string(generation.join("model-pid")).unwrap();
        Pid::from_raw(pid.parse().unwrap()).unwrap()
    }

    fn unloads(generation: &Path) -> usize {
        fs::read_to_string(generation.join("unloads")).map_or(0, |unloads| unloads.lines().count())
    }

    /// A held lock in the parent alone would let another daemon remove the
    /// weights if the parent died before its router. Check the descriptors
    /// after exec, including the model that has not loaded yet.
    fn inherited_stores(pid: u32, stores: &[PathBuf]) {
        let descriptors: Vec<_> = fs::read_dir(format!("/proc/{pid}/fd"))
            .unwrap()
            .filter_map(|entry| fs::read_link(entry.ok()?.path()).ok())
            .collect();
        for store in stores {
            assert!(
                descriptors.contains(store),
                "missing inherited store {store:?}"
            );
            let directory = File::open(store).unwrap();
            assert_eq!(
                FileExt::try_lock_exclusive(&directory).unwrap_err().kind(),
                io::ErrorKind::WouldBlock
            );
        }
    }

    fn inventory_pair(root: &Path) -> (LlamaConfig, LlamaConfig) {
        let mut first = fixture(root);
        let mut second = fixture(&directory(&root.join("other")));
        first.model_id = "qwen4-abliterated".into();
        second.model_id = "qwen4-standard".into();
        first.idle_timeout_seconds = 0;
        second.idle_timeout_seconds = 0;
        second.executable = first.executable.clone();
        second.library_directory = first.library_directory.clone();
        second.working_directory = first.working_directory.clone();
        write_fixture_router(&first);
        (first, second)
    }

    #[tokio::test]
    async fn inventory_requires_a_lease_for_every_store_before_staging() {
        use crate::engine::weight_removal::Serving;

        let root = private_temp();
        let (first, second) = inventory_pair(root.path());
        let generation = first.working_directory.clone();
        let store = Serving::acquire(first.weights.parent().unwrap()).unwrap();
        let stores = BTreeMap::from([(first.model_id.clone(), store)]);
        assert!(matches!(
            LlamaEngine::launch_inventory(
                first,
                None,
                vec![second],
                stores,
                LinuxLayout::default()
            )
            .await,
            Err(LlamaError::Invalid(_))
        ));
        assert!(fs::read_dir(generation).unwrap().next().is_none());
    }

    #[tokio::test]
    async fn inventory_switch_confirms_unload_and_respects_external_work_on_either_model() {
        use crate::engine::weight_removal::Serving;

        const A: &str = "qwen4-abliterated";
        const B: &str = "qwen4-standard";
        const IDLE: &str = "llamacpp:requests_processing 0\nllamacpp:requests_deferred 0\n";
        let root = private_temp();
        let (first, second) = inventory_pair(root.path());
        let generation = first.working_directory.clone();
        let stores = [&first, &second]
            .map(|config| config.weights.parent().unwrap().canonicalize().unwrap());
        let leases = [A, B]
            .into_iter()
            .zip(&stores)
            .map(|(id, path)| (id.to_owned(), Serving::acquire(path).unwrap()))
            .collect();
        let mut engine = LlamaEngine::launch_inventory(
            first,
            Some(device(idle_gpu())),
            vec![second],
            leases,
            LinuxLayout::default(),
        )
        .await
        .unwrap();
        inherited_stores(engine.pid(), &stores);
        assert!(engine.gate_for("not-installed").is_err());
        let unloaded = model_activity(ModelState::Unloaded, (0, 0));
        assert_eq!(engine.status().await.unwrap(), Some(unloaded));
        let residency = engine.residency(None);
        assert_eq!(residency.resident(), None);
        assert!(!generation.join("transitions").exists());
        let trace = || fs::read_to_string(generation.join("transitions")).unwrap();
        fs::write(generation.join("metrics"), IDLE).unwrap();
        fs::write(
            generation.join("memory"),
            memory(17_157_376_512, 12_060_602_368).to_string(),
        )
        .unwrap();

        // The same chat changes models, so it need not wait out another
        // chat's linger period. Take the lease before residency as routes do.
        let session = quip_types::SessionId::new();
        for (id, other) in [(A, B), (B, A)] {
            let gate = engine.gate_for(id).unwrap();
            let lease = gate.acquire().unwrap();
            let admission = timeout(
                Duration::from_secs(15),
                residency.admit_window(id, session, false),
            )
            .await
            .expect("inventory admission did not settle")
            .unwrap();
            assert_eq!(residency.resident().as_deref(), Some(id));
            if id == B {
                // No status call by the test or the second loader can
                // substitute for the unloader's own confirmation.
                assert_eq!(trace(), format!("load {A}\nunload {A}\nconfirmed {A}\n"));
                assert!(rustix::process::test_kill_process(model_pid(&generation)).is_err());
            }
            timeout(Duration::from_secs(15), gate.check_dispatch())
                .await
                .expect("worker dispatch did not settle")
                .unwrap();
            let pid = u32::try_from(model_pid(&generation).as_raw_nonzero().get()).unwrap();
            inherited_stores(pid, &stores);
            assert_eq!(
                engine.control.model_state(other).await.unwrap(),
                ModelState::Unloaded
            );
            request(&engine, id).await;
            assert_eq!(
                engine.status().await.unwrap(),
                Some(model_activity(ModelState::Loaded, (0, 0)))
            );
            assert!(matches!(engine.prepare_stop().await, Err(LlamaError::Busy)));
            drop((admission, lease));

            // The worker is busy outside Quip's leases. Neither stopping
            // the router nor removing this model may terminate that work.
            fs::write(
                generation.join("metrics"),
                "llamacpp:requests_processing 1\nllamacpp:requests_deferred 2\n",
            )
            .unwrap();
            assert_eq!(
                engine.status().await.unwrap(),
                Some(model_activity(ModelState::Loaded, (1, 2)))
            );
            assert!(matches!(engine.prepare_stop().await, Err(LlamaError::Busy)));
            assert!(matches!(
                engine.release_for_removal(id).await,
                Err(LlamaError::Busy)
            ));
            assert!(rustix::process::test_kill_process(model_pid(&generation)).is_ok());
            fs::write(generation.join("metrics"), IDLE).unwrap();
        }
        engine.release_for_removal(B).await.unwrap();
        assert_eq!(
            trace(),
            format!("load {A}\nunload {A}\nconfirmed {A}\nload {B}\nunload {B}\nconfirmed {B}\n")
        );
        assert_eq!(engine.status().await.unwrap(), Some(unloaded));
        // With both workers gone and our own copies closed, the router
        // alone still protects both stores until its process exits.
        engine.stores.clear();
        inherited_stores(engine.pid(), &stores);
        engine.stop(false).await.unwrap();
        assert_eq!(engine.status().await.unwrap(), None);
    }

    #[tokio::test]
    async fn idle_release_ends_the_model_child_and_the_next_request_reloads_it() {
        let root = private_temp();
        let mut config = fixture(root.path());
        config.idle_timeout_seconds = 1;
        let generation = config.working_directory.clone();
        let mut engine = launch_router(config).await;
        let idle = "llamacpp:requests_processing 0\nllamacpp:requests_deferred 0\n";
        fs::write(generation.join("metrics"), idle).unwrap();
        let loaded = EngineActivity {
            loaded_models: 1,
            loading_models: 0,
            sleeping_models: 0,
            active_requests: 0,
            queued_requests: 0,
        };
        let unloaded = EngineActivity {
            loaded_models: 0,
            ..loaded
        };
        let gate = engine.gate();

        let lease = gate.acquire().unwrap();
        gate.check_dispatch().await.unwrap();
        request(&engine, "local-qwen4").await;
        let first = model_pid(&generation);
        assert_eq!(engine.status().await.unwrap(), Some(loaded));
        // A held lease covers admitted, queued, loading and running work.
        tokio::time::sleep(Duration::from_millis(2500)).await;
        assert_eq!(engine.status().await.unwrap(), Some(loaded));
        assert!(rustix::process::test_kill_process(first).is_ok());
        drop(lease);

        wait_for_state(&mut engine, unloaded).await;
        assert_eq!(unloads(&generation), 1);
        assert!(rustix::process::test_kill_process(first).is_err());

        let lease = gate.acquire().unwrap();
        gate.check_dispatch().await.unwrap();
        request(&engine, "local-qwen4").await;
        let second = model_pid(&generation);
        assert_ne!(first, second);
        assert_eq!(engine.status().await.unwrap(), Some(loaded));
        // Router-reported work outside Quip's leases also keeps the model.
        fs::write(
            generation.join("metrics"),
            "llamacpp:requests_processing 1\nllamacpp:requests_deferred 0\n",
        )
        .unwrap();
        drop(lease);
        tokio::time::sleep(Duration::from_millis(2500)).await;
        assert_eq!(unloads(&generation), 1);
        assert!(rustix::process::test_kill_process(second).is_ok());
        fs::write(generation.join("metrics"), idle).unwrap();
        wait_for_state(&mut engine, unloaded).await;
        assert_eq!(unloads(&generation), 2);
        assert!(rustix::process::test_kill_process(second).is_err());

        engine.stop(false).await.unwrap();
        assert_eq!(engine.status().await.unwrap(), None);
    }

    #[tokio::test]
    async fn a_router_exit_does_not_prove_that_its_workers_have_left() {
        let root = private_temp();
        let mut engine = launch_router(fixture(root.path())).await;
        let mut worker = tokio::process::Command::new("/bin/cat")
            .env_clear()
            .process_group(i32::try_from(engine.pid()).unwrap())
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::null())
            .kill_on_drop(true)
            .spawn()
            .unwrap();
        let input = worker.stdin.take().unwrap();
        engine.stop_owned().await.unwrap();
        assert_eq!(engine.status().await.unwrap(), None);
        assert!(worker.try_wait().unwrap().is_none());
        assert!(!engine.gate.slots.exited.is_cancelled());
        let reason = engine.confirm_worker_exit().await.unwrap_err().to_string();
        assert!(reason.contains("could not confirm that all workers exited"));
        assert!(worker.try_wait().unwrap().is_none());
        drop(input);
        assert!(
            timeout(Duration::from_secs(5), worker.wait())
                .await
                .unwrap()
                .unwrap()
                .success()
        );
        engine.wait_for_exit().await.unwrap();
        engine.confirm_worker_exit().await.unwrap();
        assert!(engine.gate.slots.exited.is_cancelled());
    }

    #[cfg(target_arch = "x86_64")]
    #[tokio::test]
    async fn idle_unload_does_not_forget_a_worker_outside_the_router_group() {
        let root = private_temp();
        let mut config = fixture(root.path());
        config.context_tokens = 131_072;
        config.output_tokens = 8192;
        config.idle_timeout_seconds = 0;
        write_fixture_router(&config);
        let files = config.working_directory.clone();
        let lease = slots::group::lease::GroupLease::acquire(files.parent().unwrap())
            .await
            .unwrap();
        let mut engine = lease.launch(config, device(idle_gpu())).await.unwrap();
        let mut memory = fake_router::full_offload_memory();
        memory["n_ctx"] = serde_json::json!(131_072);
        memory["devices"][0]["context"] = serde_json::json!(3_421_601_792_u64);
        fs::write(files.join("memory"), memory.to_string()).unwrap();
        fs::write(files.join("fixed-slot"), "131072").unwrap();
        fs::write(
            files.join("metrics"),
            "llamacpp:requests_processing 0\nllamacpp:requests_deferred 0\n",
        )
        .unwrap();
        let gate = engine.gate.clone();
        let pool = FixedPool::new(&gate).unwrap();
        pool.recover_on_failure(Arc::new(AtomicBool::new(false)));
        let held = gate.acquire().unwrap();
        gate.check_dispatch().await.unwrap();
        assert!(!gate.slots.workers_gone());
        let slots = FixedSlots::bind(gate.clone()).await.unwrap();
        drop(held);

        // Stand in for an observed worker that changed groups. Keep it a
        // direct child of the test so even a failed assertion cannot orphan it.
        let mut escaped = tokio::process::Command::new("/bin/cat")
            .env_clear()
            .process_group(0)
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .kill_on_drop(true)
            .spawn()
            .unwrap();
        let input = escaped.stdin.take().unwrap();
        gate.slots.discovery().unwrap().remember(
            crate::engine::llama::placement::Worker::observed_child(escaped.id().unwrap()),
        );
        assert_eq!(
            gate.activity.release(&gate.loader.router).await.unwrap(),
            idle::Release::Unloaded
        );
        assert!(!slots.ledger().admission_status().0);
        engine.stop_owned().await.unwrap();
        assert!(escaped.try_wait().unwrap().is_none());
        assert!(!gate.slots.exited.is_cancelled());
        drop(input);
        assert!(
            timeout(Duration::from_secs(5), escaped.wait())
                .await
                .unwrap()
                .unwrap()
                .success()
        );
        engine.wait_for_exit().await.unwrap();
        assert!(gate.slots.exited.is_cancelled());
    }

    #[tokio::test]
    async fn forced_engine_stop_reaps_the_owned_router_while_inference_is_admitted() {
        let root = private_temp();
        let config = fixture(root.path());
        let generation = config.working_directory.clone();
        let mut engine = launch_router(config).await;
        let gate = engine.gate();
        let lease = gate.acquire().unwrap();
        fs::write(generation.join("model-state"), "loading").unwrap();
        assert!(matches!(engine.prepare_stop().await, Err(LlamaError::Busy)));

        engine.stop_owned().await.unwrap();

        assert_eq!(engine.status().await.unwrap(), None);
        assert!(gate.acquire().is_err());
        assert!(engine_lease(generation.parent().unwrap()).is_ok());
        drop(lease);
    }

    #[tokio::test]
    async fn a_gpu_launch_checks_each_load_and_unloads_a_spilled_one() {
        let root = private_temp();
        let config = fixture(root.path());
        let generation = config.working_directory.clone();
        // Production wiring: a GPU device turns on GPU admission, the
        // placement check, the event stream reader and the GPU reading. The
        // driver reports no per-process VRAM here, so nothing is recorded.
        let foreign = Arc::new(AtomicBool::new(false));
        let python = foreign.clone();
        let gpu = device(Arc::new(move |_| {
            Ok(gpu::GpuState {
                available_ram_kib: 64 * 1024 * 1024,
                devices: vec![gpu::DeviceState {
                    free_mib: 24_066,
                    total_mib: Some(24_564),
                    foreign: if python.load(Ordering::Acquire) {
                        vec![gpu::ComputeApp {
                            pid: 48_213,
                            name: Some("python3".into()),
                            used_mib: Some(600),
                        }]
                    } else {
                        Vec::new()
                    },
                    ..gpu::DeviceState::default()
                }],
            })
        }));
        let mut engine = launch_router_on(config, Some(gpu)).await;
        let gate = engine.gate();
        // The worker's memory report puts the expert tensors of one layer
        // (330 MiB) on the host instead of CUDA0.
        let layer = 346_030_080;
        let spilled = memory(17_157_376_512 - layer, 12_060_602_368 + layer);
        fs::write(generation.join("memory"), spilled.to_string()).unwrap();
        fs::write(
            generation.join("metrics"),
            "llamacpp:requests_processing 0\nllamacpp:requests_deferred 0\n",
        )
        .unwrap();

        // Another compute job holds the dispatch before any load.
        let lease = gate.acquire().unwrap();
        foreign.store(true, Ordering::Release);
        assert_eq!(
            waiting_dispatch(&engine, gate.as_ref()).await,
            "Another compute job is using the GPU. Process 48213 (python3) uses 600 MiB."
        );
        // The router never saw a load.
        assert!(!generation.join("model-state").exists());
        foreign.store(false, Ordering::Release);

        // A spilled load is unloaded. With no record of a full load and no
        // other compute process, the context does not fit, so the dispatch
        // fails instead of waiting for a GPU change.
        assert_eq!(
            gate.check_dispatch().await.unwrap_err(),
            "llama.cpp loaded local-qwen4 with part of it on the CPU instead of the GPU (the \
             router reports 16,032 MiB of weights on the GPU; full offload puts at least 16,198 \
             MiB there), so Quip unloaded it. The weights and the 4,096-token context must fit \
             in free GPU memory; free GPU memory or lower context_tokens"
        );
        let first = model_pid(&generation);
        assert_eq!(unloads(&generation), 1);
        assert!(rustix::process::test_kill_process(first).is_err());
        assert_eq!(
            fs::read_to_string(generation.join("model-state")).unwrap(),
            "unloaded"
        );
        drop(lease);

        // A full report verifies the next load, and the verified worker is
        // kept.
        fs::write(
            generation.join("memory"),
            memory(17_157_376_512, 12_060_602_368).to_string(),
        )
        .unwrap();
        let lease = gate.acquire().unwrap();
        gate.check_dispatch().await.unwrap();
        let second = model_pid(&generation);
        assert_ne!(first, second);
        gate.check_dispatch().await.unwrap();
        assert_eq!(model_pid(&generation), second);
        assert_eq!(unloads(&generation), 1);
        assert!(rustix::process::test_kill_process(second).is_ok());
        drop(lease);

        engine.stop(false).await.unwrap();
        kill_process(second, Signal::KILL).unwrap();
    }

    #[tokio::test]
    async fn a_gpu_launch_sizes_an_unrecorded_load_by_the_planning_estimate() {
        let root = private_temp();
        let config = fixture(root.path());
        let generation = config.working_directory.clone();
        // At 4,096 tokens the fixture's weights and projector, the estimated
        // context memory, the reserve and the creep allowance need 19,413
        // MiB; the weights, projector and fixed overhead alone need 18,757.
        let gpu = device(Arc::new(|_| {
            Ok(gpu::GpuState {
                available_ram_kib: 64 * 1024 * 1024,
                devices: vec![gpu::DeviceState {
                    free_mib: 19_000,
                    total_mib: Some(24_564),
                    ..gpu::DeviceState::default()
                }],
            })
        }));
        let mut engine = launch_router_on(config, Some(gpu)).await;
        let gate = engine.gate();
        let lease = gate.acquire().unwrap();
        assert_eq!(
            waiting_dispatch(&engine, gate.as_ref()).await,
            "GPU has 19,000 MiB free; the 4,096-token context needs an estimated 19,413 MiB. No \
             compute process uses the GPU. Unless a display or other non-compute use releases \
             memory, the context does not fit this GPU; lower context_tokens."
        );
        // The router never saw a load.
        assert!(!generation.join("model-state").exists());
        drop(lease);
        engine.stop(false).await.unwrap();
    }

    /// Drive `dispatch` until the engine's GPU wait reads `expected`; the
    /// dispatch must not end before it does.
    async fn until_gpu_wait<F>(engine: &LlamaEngine, dispatch: &mut F, expected: &str)
    where
        F: std::future::Future<Output = Result<(), String>> + Unpin,
    {
        let waited = timeout(Duration::from_secs(15), async {
            loop {
                tokio::select! {
                    result = &mut *dispatch => panic!("the dispatch must wait, not end with {result:?}"),
                    () = tokio::time::sleep(Duration::from_millis(20)) => {}
                }
                if engine.gpu_wait().as_deref() == Some(expected) {
                    return;
                }
            }
        })
        .await;
        assert!(
            waited.is_ok(),
            "the dispatch never waited with {expected:?}; it waits with {:?}",
            engine.gpu_wait()
        );
    }

    /// A launch on two GPUs admits its loads on each: the dispatch waits
    /// while another compute job uses GPU 1, then while GPU 1 has less free
    /// memory than its share of the model needs, and each wait names GPU 1
    /// in the engine's `gpu_wait` with how to run without it. Once GPU 1 is
    /// free the split loads. Only the split's own need holds the second
    /// wait: the whole model's estimate at this context, 19,413 MiB, fits
    /// GPU 0's free memory.
    #[tokio::test]
    async fn a_split_waits_for_gpu_1_by_name_and_loads_once_it_is_free() {
        let root = private_temp();
        let config = fixture(root.path());
        let generation = config.working_directory.clone();
        let gpu_at = |index: usize, free_mib, foreign| gpu::DeviceState {
            uuid: FIXTURE_GPUS[index].into(),
            index: Some(index as u32),
            free_mib,
            total_mib: Some(24_564),
            foreign,
            ..gpu::DeviceState::default()
        };
        let python = vec![gpu::ComputeApp {
            pid: 48_213,
            name: Some("python3".into()),
            used_mib: Some(600),
        }];
        let reading = Arc::new(std::sync::Mutex::new(gpu::GpuState {
            available_ram_kib: 64 * 1024 * 1024,
            devices: vec![gpu_at(0, 24_066, Vec::new()), gpu_at(1, 23_416, python)],
        }));
        let read = reading.clone();
        let set = two_gpus(Arc::new(move |_| Ok(read.lock().unwrap().clone())));
        let mut engine = launch_router_on(config, Some(set)).await;
        let gate = engine.gate();
        // A full split load reports each GPU's share of the weights.
        fs::write(
            generation.join("memory"),
            split_memory(&[20, 22], 4_096, 4).to_string(),
        )
        .unwrap();
        fs::write(
            generation.join("metrics"),
            "llamacpp:requests_processing 0\nllamacpp:requests_deferred 0\n",
        )
        .unwrap();

        let lease = gate.acquire().unwrap();
        let mut dispatch = gate.check_dispatch();
        until_gpu_wait(
            &engine,
            &mut dispatch,
            "Another compute job is using GPU 1 (GPU-00000002…). Process 48213 (python3) uses 600 \
             MiB on GPU 1. To run without GPU 1, uncheck it in /settings → GPUs. This turn then continues on the remaining GPUs.",
        )
        .await;
        // The job ends, but GPU 1 has less free memory than the estimate of
        // its share at 4,096 tokens.
        reading.lock().unwrap().devices[1] = gpu_at(1, 9_000, Vec::new());
        until_gpu_wait(
            &engine,
            &mut dispatch,
            "GPU 1 (GPU-00000002…) has 9,000 MiB free; its share of the 4,096-token context \
             needs an estimated 10,075 MiB. No compute process uses GPU 1. Unless a display or \
             other non-compute use releases memory, its share of the context does not fit GPU \
             1; lower context_tokens. To run without GPU 1, uncheck it in /settings → GPUs. This turn then continues on the remaining GPUs.",
        )
        .await;
        // The router never saw a load.
        assert!(!generation.join("model-state").exists());

        // Once GPU 1 has the memory, the next reading admits the dispatch
        // and the split loads.
        reading.lock().unwrap().devices[1] = gpu_at(1, 24_016, Vec::new());
        timeout(Duration::from_secs(15), dispatch)
            .await
            .expect("the dispatch kept waiting")
            .unwrap();
        assert_eq!(engine.gpu_wait(), None);
        assert_eq!(
            fs::read_to_string(generation.join("model-state")).unwrap(),
            "loaded"
        );
        let worker = model_pid(&generation);
        drop(lease);
        engine.stop(false).await.unwrap();
        kill_process(worker, Signal::KILL).unwrap();
    }

    #[tokio::test]
    #[ignore = "requires an extracted pinned native llama-server and its system libraries"]
    async fn pinned_router_refuses_unloaded_requests_and_reports_a_failed_load_with_its_exit_code()
    {
        let artifact = PathBuf::from(std::env::var_os("QUIP_TEST_LLAMA_APP").unwrap());
        let root = private_temp();
        let config = fixture(root.path());
        fs::copy(artifact.join("llama-server"), &config.executable).unwrap();
        for file in fs::read_dir(artifact).unwrap() {
            let file = file.unwrap();
            if file.file_name().to_string_lossy().starts_with("lib") {
                symlink(file.path(), config.library_directory.join(file.file_name())).unwrap();
            }
        }
        let generation = config.working_directory.clone();
        let mut engine = LlamaEngine::launch(config, None).await.unwrap();
        let address = engine.control.address;
        let response = engine
            .control
            .client
            .get(format!("http://{address}/v1/models"))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
        assert!(matches!(
            engine.control.model_state("local-qwen4").await.unwrap(),
            ModelState::Unloaded
        ));
        // Without autoload a request does not start a worker.
        let refused = async || {
            let response = engine
                .control
                .client
                .post(format!("http://{address}/v1/chat/completions"))
                .bearer_auth(&engine.control.api_key)
                .header(reqwest::header::CONTENT_TYPE, "application/json")
                .body(r#"{"model":"local-qwen4","messages":[{"role":"user","content":"hi"}]}"#)
                .send()
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::BAD_REQUEST);
            let body: serde_json::Value =
                serde_json::from_slice(&response.bytes().await.unwrap()).unwrap();
            assert_eq!(body["error"]["message"], "model is not loaded");
        };
        refused().await;
        assert!(matches!(
            engine.control.model_state("local-qwen4").await.unwrap(),
            ModelState::Unloaded
        ));
        // The event stream carries the worker's loading progress.
        let reports = placement::MemoryReports::new();
        let pid = engine.pid();
        let _stream = placement::watch_memory_reports(
            Router {
                control: engine.control.clone(),
                model_id: "local-qwen4".into(),
                owned: Arc::new(move || owns_listener(pid, address).unwrap_or(false)),
            },
            reports.clone(),
        );
        tokio::time::sleep(Duration::from_secs(1)).await;
        let gate = engine.gate();
        let lease = gate.acquire().unwrap();
        // The fixture weights are only a GGUF header, so the explicit load
        // fails and dispatch is refused with the worker's exit code.
        let error = gate.check_dispatch().await.unwrap_err();
        assert!(
            error.starts_with(
                "model name=local-qwen4 failed to load: its llama.cpp worker exited with code "
            ),
            "{error}"
        );
        assert!(matches!(
            engine.control.model_state("local-qwen4").await.unwrap(),
            ModelState::Failed { .. }
        ));
        // The worker reported its first 0% sample before it failed.
        assert!(reports.advances() >= 1);
        refused().await;
        drop(lease);
        engine.stop(false).await.unwrap();
        assert!(engine_lease(generation.parent().unwrap()).is_ok());
    }
}

#[test]
fn linux_layout_binds_both_digests_to_the_production_worker() {
    let entry =
        quip_models::catalog::catalog_entry(quip_models::catalog::DEFAULT_MODEL_ID).unwrap();
    let files = quip_models::catalog::linux_model_files(entry);
    let one = GpuLayout::one();
    let mut capacity = std::collections::BTreeSet::new();
    let mut records = std::collections::BTreeSet::new();
    for worker in [
        LinuxLayout::default(),
        LinuxLayout::new(1, Layout::Shared, KvCache::Q8).unwrap(),
        LinuxLayout::new(2, Layout::Shared, KvCache::F16).unwrap(),
        LinuxLayout::new(4, Layout::Shared, KvCache::F16).unwrap(),
        LinuxLayout::new(4, Layout::Fixed, KvCache::F16).unwrap(),
        LinuxLayout::new(4, Layout::Fixed, KvCache::Q8).unwrap(),
    ] {
        let section = staging::Section::for_model(worker, true);
        let arguments = section.arguments(&ROUTER_ARGUMENTS).join(" ");
        assert!(!arguments.contains("--models-memory-margin"));
        if worker.sequences() == 1 {
            assert_eq!(arguments, ROUTER_ARGUMENTS.join(" "));
        } else {
            assert_eq!(
                arguments,
                "--host 127.0.0.1 --models-preset models.ini --no-models-autoload --models-max 1 --metrics --offline --no-webui"
            );
        }
        let digest = capacity_preset_digest(entry.id, files, &one, worker);
        let key = PresetKey {
            backend: "test",
            device: Some(("GPU-A", "test")),
            model: "model",
            runtime: "fit = off\n",
            section,
            router_arguments: &ROUTER_ARGUMENTS,
            placement: WeightPlacement::full_offload(files.weights_bytes, files.projector_bytes),
            weights: ("model.gguf", 100),
            projector: Some(("projector.gguf", 10)),
        };
        assert!(capacity.insert(digest));
        assert!(records.insert(key.digest()));
    }
}

mod fixed_dispatch {
    use super::fake_router::{FakeRouter, KEY, MODEL};
    use crate::engine::pool::{Layout, Ledger, Plan, Request};
    use quip_models::{
        CompletionRequest, EndpointConfig, ErrorKind, LlamaSlot, ModelError, OpenAiProvider,
        ProviderProfile, RequestMessage, StreamLimits,
    };
    use quip_types::SessionId;
    use std::sync::Mutex;

    fn fixed() -> Ledger {
        Ledger::new(Plan::Llama {
            devices: vec![655_360, 524_288],
            sequences: 2,
            layout: Layout::Fixed,
            host_cache: false,
        })
        .unwrap()
    }

    fn request() -> Request {
        let session = SessionId::new();
        Request {
            root: session,
            session,
            copy: 0,
            tokens: 262_144,
            exclusive: false,
        }
    }

    fn chat() -> CompletionRequest {
        CompletionRequest {
            messages: vec![RequestMessage::user(
                "Marker A: 123456789. Stop after the fourth code.",
            )],
            max_output_tokens: Some(64),
            ..Default::default()
        }
    }

    fn bound(router: &FakeRouter, slot: LlamaSlot) -> OpenAiProvider {
        let endpoint =
            EndpointConfig::new(&format!("http://{}/v1/chat/completions", router.address))
                .unwrap()
                .with_api_key(KEY);
        let prepared = Mutex::new(Some(slot));
        OpenAiProvider::new(
            endpoint,
            ProviderProfile::qwen_llama_cpp(MODEL),
            StreamLimits::default(),
        )
        .unwrap()
        .with_llama_slot_dispatch(move || {
            prepared
                .lock()
                .unwrap()
                .take()
                .ok_or_else(|| ModelError::new(ErrorKind::Backend, "no prepared slot"))
        })
    }

    #[tokio::test]
    async fn slots_survive_summary_chunks_and_an_interrupted_neighbour_drains() {
        let router = FakeRouter::start().await;
        router.with(|state| state.status = "loaded");
        let ledger = fixed();
        let root = request();
        let mut a = ledger.acquire(root).await.unwrap();
        let mut b = ledger
            .acquire(Request {
                root: root.root,
                ..request()
            })
            .await
            .unwrap();
        let summary = bound(&router, a.prepare_fixed(128, 64).unwrap());
        assert!(a.prepare_fixed(128, 64).is_err());
        summary.complete(chat()).await.unwrap();
        assert!(!a.stream_ended(None));
        assert_eq!(
            summary.stream(chat()).await.unwrap_err().kind,
            ErrorKind::Backend
        );

        let interrupted = bound(&router, b.prepare_fixed(128, 64).unwrap());
        let stream = interrupted.stream(chat()).await.unwrap();
        assert!(!b.overlapped());
        let answer = bound(&router, a.prepare_fixed(262_080, 64).unwrap());
        answer.complete(chat()).await.unwrap();
        assert!(a.stream_ended(None));
        assert!(b.overlapped());
        drop((stream, b));
        let drains = ledger.drains();
        assert_eq!(drains.len(), 1);
        assert_eq!(drains[0].slot, 0);
        a.finish(128);
        let next = ledger.acquire(root).await.unwrap();
        assert_eq!(next.slot(), 1);
        drop(next);
        ledger.confirm_idle(drains[0]);
        assert!(ledger.activity().drained());
        assert_eq!(
            router.with(|state| state.chat_slots.clone()),
            [Some(1), Some(0), Some(1)]
        );
    }

    #[tokio::test]
    async fn expired_changed_or_duplicate_admissions_send_no_chat() {
        let router = FakeRouter::start().await;
        router.with(|state| state.status = "loaded");
        let ledger = fixed();
        let session = request();
        let mut row = ledger.acquire(session).await.unwrap();
        let old = bound(&router, row.prepare_fixed(128, 64).unwrap());
        drop(row);
        let mut row = ledger.acquire(session).await.unwrap();
        assert_eq!(
            old.stream(chat()).await.unwrap_err().kind,
            ErrorKind::Backend
        );
        let invalid = bound(&router, row.prepare_fixed(128, 64).unwrap());
        let mut changed = chat();
        changed.max_output_tokens = Some(65);
        assert_eq!(
            invalid.stream(changed).await.unwrap_err().kind,
            ErrorKind::InvalidRequest
        );
        let earlier = bound(&router, row.prepare_fixed(128, 64).unwrap());
        let mut row = row.settle(192).await.unwrap();
        let pending = bound(&router, row.prepare_fixed(128, 64).unwrap());
        assert_eq!(
            earlier.stream(chat()).await.unwrap_err().kind,
            ErrorKind::Backend
        );
        ledger.close();
        assert_eq!(
            pending.stream(chat()).await.unwrap_err().kind,
            ErrorKind::Backend
        );
        drop(row);
        assert!(ledger.activity().drained());
        assert!(router.with(|state| state.chats.is_empty()));
    }
}

#[test]
fn uneven_caps_change_the_split_consistently_without_rewriting_card_sizes() {
    use crate::capacity::host::{
        GpuChoice, LLAMA_GPU,
        gpu::tests::{FIRST, SECOND, device as gpu, indexed},
    };
    let entry =
        quip_models::catalog::catalog_entry(quip_models::catalog::DEFAULT_MODEL_ID).unwrap();
    let files = quip_models::catalog::linux_model_files(entry);
    let devices = [SECOND, FIRST]
        .map(|id| gpu(id, "NVIDIA GeForce RTX 4090", "8.9", 24_564, "580.95.05"))
        .to_vec();
    let details = vec![indexed(SECOND, 0), indexed(FIRST, 1)];
    for (left, right) in [(60, 100), (100, 60), (100, 100)] {
        let choice =
            GpuChoice::budgets([(FIRST.to_owned(), left), (SECOND.to_owned(), right)].into());
        let reading = DetectedGpus {
            selection: LLAMA_GPU.select_all(&devices, Some(&details), Default::default(), &choice),
            choice,
            devices: devices.clone(),
            details: Some(details.clone()),
        };
        let host = reading.facts();
        let set = GpuSet::of(&reading, "580.95.05".into(), unreadable_gpu(), listing(&[])).unwrap();
        assert_eq!(set.visible_devices(), format!("{FIRST},{SECOND}"));
        assert_eq!(host.memory_total_mib, [Some(24_564); 2]);
        let planned = host.split_devices().unwrap();
        assert_eq!(set.split_devices(SplitEstimate::single()).unwrap(), planned);
        let layout = GpuLayout::for_tier(entry, files, &planned).unwrap();
        let probe = probe_split(entry, files, &set.gpus).unwrap().unwrap();
        assert_eq!(layout.counts, probe.counts);
        assert_eq!(
            probe
                .devices
                .iter()
                .map(|g| g.memory_total_mib)
                .collect::<Vec<_>>(),
            [Some(24_564); 2]
        );
        if left < right {
            assert!(layout.counts[0] < 20);
        } else if right < left {
            assert!(layout.counts[0] > 20);
        } else {
            assert_eq!(layout.counts, [20, 22]);
        }
    }
}
