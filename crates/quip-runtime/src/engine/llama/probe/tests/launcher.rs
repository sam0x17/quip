//! Exercise the same staging and cold admission as a probe spawn.
use super::diagnostic::DiagnosticRouter;
use super::*;
use crate::capacity::{
    ProbeEngine,
    host::{GpuChoice, GpuSetFacts},
    probe::{StartedEngine, overlap::Target},
};
use crate::engine::llama::{DiagnosticPreset, KvCache, Layout, LinuxLayout};

fn preset(
    probe: &ProbeGenerations,
    worker: LinuxLayout,
    primary: &str,
    budget: &str,
) -> ProbePreset {
    let mut preset = ProbePreset::new(probe).unwrap();
    preset.gpu_choice = Some(Arc::new(|| true));
    preset.diagnostic = Some(DiagnosticPreset {
        worker,
        primary_digest: primary.to_owned(),
        budget_digest: budget.to_owned(),
    });
    preset
}

fn arguments(staged: &Prepared) -> Vec<String> {
    staged
        .command
        .as_std()
        .get_args()
        .map(|arg| arg.to_str().unwrap().to_owned())
        .collect()
}

#[tokio::test]
async fn diagnostic_matches_production_and_charges_the_staged_pool() {
    let fixed = LinuxLayout::new(2, Layout::Fixed, KvCache::F16).unwrap();
    let shared = LinuxLayout::shared(2, KvCache::F16, 135_168).unwrap();
    for (worker, split, physical) in [
        (fixed, true, 131_072),
        (shared, true, 135_168),
        (shared, false, 135_168),
    ] {
        let root = private_temp();
        let mut config = fixture(root.path());
        config.context_tokens = 65_536;
        config.output_tokens = 8_192;
        fs::write(&config.executable, []).unwrap();
        let mut cards = if split {
            two_gpus(unreadable_gpu())
        } else {
            device(unreadable_gpu())
        };
        let production = config
            .prepare_inventory(Some(&cards), &[], worker)
            .await
            .unwrap();
        let mut args = arguments(&production);
        assert!(!args.iter().any(|a| a == "--parallel" || a == "--cache-ram"));
        args.extend(ROUTER_ARGUMENTS.map(String::from));
        let text = fs::read_to_string(config.working_directory.join("models.ini")).unwrap();
        assert!(text.contains("parallel = 2\ncache-ram = 0\n"));
        assert!(text.contains(&format!("ctx-size = {physical}\n")));
        let digest = production.primary_digest.clone();
        let key = production.preset_digest.clone();
        let budget = production.pool.as_ref().unwrap().clone();
        drop(production);

        let state = config.working_directory.parent().unwrap();
        let probe = probe_generations(state, "two-slots");
        let expected_ram = MINIMUM_AVAILABLE_RAM_KIB + budget.host_bytes.div_ceil(1024);
        if !split {
            cards.gpus[0].limit_mib = Some(budget.free_mib[0] - budget.reserve_mib);
        }
        let request = |cards: &GpuSet| {
            let key = DiagnosticPreset::budget_digest(cards, &budget);
            preset(&probe, worker, &digest, &key)
        };
        let exact = GpuState {
            available_ram_kib: expected_ram,
            devices: cards
                .gpus
                .iter()
                .zip(&budget.free_mib)
                .map(|(card, &free_mib)| DeviceState {
                    uuid: card.uuid.clone(),
                    free_mib,
                    total_mib: card.memory_total_mib,
                    limit_mib: card.limit_mib,
                    ..Default::default()
                })
                .collect(),
        };
        config.working_directory = generation(&probe);
        // A changed prediction cap leaves the VRAM key alone. Reject it
        // before writing the generation or admitting a load.
        config.output_tokens += 1;
        assert!(matches!(
            ProbeRouter::prepare_on(&config, request(&cards), Some(&cards)).await,
            Err(LlamaError::Invalid("probe primary digest changed"))
        ));
        assert_eq!(fs::read_dir(&config.working_directory).unwrap().count(), 0);
        config.output_tokens -= 1;
        // Total capacity also belongs to the binding when the split and
        // all worker arguments would stay the same.
        let mut stale = cards.clone();
        stale.gpus[0].memory_total_mib = Some(24_565);
        assert!(matches!(
            ProbeRouter::prepare_on(&config, request(&stale), Some(&cards)).await,
            Err(LlamaError::Invalid("probe allocation changed"))
        ));
        assert_eq!(fs::read_dir(&config.working_directory).unwrap().count(), 0);
        let reading = exact.clone();
        cards.read = Arc::new(move |_| Ok(reading.clone()));
        let (prepared, gpu) = ProbeRouter::prepare_on(&config, request(&cards), Some(&cards))
            .await
            .unwrap();
        assert!(probe.claim_engine().is_err());
        assert_eq!(prepared.primary_digest, digest);
        assert_eq!(prepared.preset_digest, key);
        assert_eq!(arguments(&prepared), args);
        assert_eq!(
            fs::read_to_string(config.working_directory.join("models.ini")).unwrap(),
            text
        );
        let (_, need) = gpu.unwrap();
        let pool = need.pool.as_ref().unwrap();
        assert_eq!(pool.worker, worker);
        assert_eq!(pool.physical_tokens, physical);
        assert_eq!(pool.context_bytes, budget.context_bytes);
        assert_eq!(need.gpu_mib, budget.free_mib);
        assert_eq!(need.reserve_mib(), 1_088);
        assert_eq!(need.ram_kib, expected_ram);
        drop(prepared);

        // One unit short on the last GPU, the host or a saved limit.
        let mut low = exact;
        if split {
            low.devices[1].free_mib -= 1;
        } else {
            let cap = budget.free_mib[0] - budget.reserve_mib - 1;
            cards.gpus[0].limit_mib = Some(cap);
            low.devices[0].limit_mib = Some(cap);
        }
        config.working_directory = generation(&probe);
        let reading = low.clone();
        cards.read = Arc::new(move |_| Ok(reading.clone()));
        let failure = ProbeRouter::prepare_on(&config, request(&cards), Some(&cards))
            .await
            .err()
            .unwrap();
        if split {
            assert!(matches!(
                failure,
                LlamaError::GpuRefused(GpuRefusal::InsufficientVram { need_mib, .. })
                    if need_mib == budget.free_mib[1]
            ));
            low.devices[1].free_mib += 1;
            low.available_ram_kib -= 1;
            cards.read = Arc::new(move |_| Ok(low.clone()));
            config.working_directory = generation(&probe);
            assert!(matches!(
                ProbeRouter::prepare_on(&config, request(&cards), Some(&cards)).await,
                Err(LlamaError::GpuRefused(GpuRefusal::HostMemory { need_kib, .. }))
                    if need_kib == expected_ram
            ));
        } else {
            assert!(matches!(failure, LlamaError::Admission(_)));
        }
        probe.finish().unwrap();
    }
}

#[test]
fn only_an_explicit_two_slot_full_offload_probe_can_stage_a_pool() {
    let root = private_temp();
    let mut config = fixture(root.path());
    config.context_tokens = 65_536;
    fs::write(&config.executable, []).unwrap();
    let state = config.working_directory.parent().unwrap();
    let probe = probe_generations(state, "unsupported");
    config.working_directory = generation(&probe);
    let cards = two_gpus(unreadable_gpu());
    let fixed = LinuxLayout::new(2, Layout::Fixed, KvCache::F16).unwrap();
    let launch = |worker| Launch::Probe(preset(&probe, worker, "", ""));
    let ordinary = Launch::Probe(ProbePreset::new(&probe).unwrap());
    assert!(matches!(
        config.prepare_models(Some(&cards), ordinary, &[], fixed),
        Err(LlamaError::Invalid("probe worker differs from its preset"))
    ));
    for worker in [
        LinuxLayout::default(),
        LinuxLayout::new(3, Layout::Fixed, KvCache::F16).unwrap(),
        LinuxLayout::new(2, Layout::Fixed, KvCache::Q8).unwrap(),
    ] {
        assert!(matches!(
            config.prepare_models(Some(&cards), launch(worker), &[], worker),
            Err(LlamaError::Invalid("unsupported diagnostic worker"))
        ));
    }
    let other = std::slice::from_ref(&config);
    assert!(matches!(
        config.prepare_models(Some(&cards), launch(fixed), other, fixed),
        Err(LlamaError::Invalid("a llama.cpp probe takes one model"))
    ));
    let mut unwatched = preset(&probe, fixed, "", "");
    unwatched.gpu_choice = None;
    assert!(matches!(
        config.prepare_models(Some(&cards), Launch::Probe(unwatched), &[], fixed),
        Err(LlamaError::Invalid("missing diagnostic GPU choice check"))
    ));
    let mut unqualified = cards.clone();
    unqualified.gpus[1].qualified = false;
    assert!(matches!(
        config.prepare_models(Some(&unqualified), launch(fixed), &[], fixed),
        Err(LlamaError::Invalid("unsupported split cache geometry"))
    ));
    let unbound = LinuxLayout::new(2, Layout::Shared, KvCache::F16).unwrap();
    let single = device(unreadable_gpu());
    for (worker, device) in [
        (unbound, Some(&cards)),
        (fixed, None),
        (fixed, Some(&single)),
    ] {
        assert!(matches!(
            config.prepare_models(device, launch(worker), &[], worker),
            Err(LlamaError::Invalid("unsupported worker layout"))
        ));
    }
    config.allow_partial_offload = true;
    assert!(matches!(
        config.prepare_models(Some(&cards), launch(fixed), &[], fixed),
        Err(LlamaError::Invalid("unsupported worker layout"))
    ));
    assert_eq!(fs::read_dir(&config.working_directory).unwrap().count(), 0);
    probe.finish().unwrap();
}

#[tokio::test]
async fn dedicated_router_keeps_the_staged_pool_and_claim_until_checked_exit() {
    use crate::engine::llama::tests::linux::write_fixture_router;
    use std::sync::atomic::{AtomicBool, Ordering};

    for launch in [false, true] {
        let root = private_temp();
        let mut config = fixture(root.path());
        config.context_tokens = 65_536;
        config.output_tokens = 8_192;
        config.idle_timeout_seconds = 0;
        write_fixture_router(&config);
        let worker = LinuxLayout::shared(2, KvCache::F16, 135_168).unwrap();
        let mut cards = two_gpus(unreadable_gpu());
        let (digest, budget) = config.pool_fit_on(worker, &cards).unwrap();
        let key = DiagnosticPreset::budget_digest(&cards, &budget);
        let floors = budget.free_mib;
        let probe = probe_generations(config.working_directory.parent().unwrap(), "spawn");
        let directory = generation(&probe);
        config.working_directory = directory.clone();
        let choice = Arc::new(AtomicBool::new(true));
        let mut request = preset(&probe, worker, &digest, &key);
        let current = choice.clone();
        request.gpu_choice = Some(Arc::new(move || current.load(Ordering::Acquire)));
        let state = GpuState {
            available_ram_kib: MINIMUM_AVAILABLE_RAM_KIB + budget.host_bytes.div_ceil(1024),
            devices: cards
                .gpus
                .iter()
                .zip(&floors)
                .map(|(card, &free_mib)| DeviceState {
                    uuid: card.uuid.clone(),
                    total_mib: card.memory_total_mib,
                    free_mib,
                    ..Default::default()
                })
                .collect(),
        };
        let during_admission = choice.clone();
        cards.read = Arc::new(move |_| {
            if !launch {
                during_admission.store(false, Ordering::Release);
            }
            Ok(state.clone())
        });
        let started = ProbeRouter::spawn_on(config, request, Some(cards)).await;
        if !launch {
            assert!(
                matches!(started, Err(LlamaError::Admission(detail)) if detail == GPU_CHOICE_CHANGED)
            );
            assert!(!directory.join("router-args").exists());
            drop(ProbePreset::new(&probe).unwrap());
            probe.finish().unwrap();
            continue;
        }

        let mut router = started.unwrap();
        let identity = router.recovery_identity(probe.directory()).unwrap();
        assert_eq!(identity.pid, router.pid());
        assert!(probe.claim_engine().is_err());
        router.wait_ready().await.unwrap();
        let mut oracle = router.oracle().unwrap();
        let need = &oracle.gpu.as_ref().unwrap().1;
        assert_eq!(need.gpu_mib, floors);
        let pool = need.pool.as_ref().unwrap();
        assert_eq!(pool.worker, worker);
        assert_eq!(pool.physical_tokens, 135_168);
        choice.store(false, Ordering::Release);
        let error = oracle.ready_to_count().await.unwrap_err();
        assert!(
            matches!(&error, OracleError::Backend(detail) if detail == GPU_CHOICE_CHANGED),
            "{error:?}"
        );
        assert!(!directory.join("model-state").exists());
        drop(oracle);
        assert!(probe.claim_engine().is_err());
        router.stop().await.unwrap();
        assert!(!group_running(identity.pid).unwrap());
        drop(ProbePreset::new(&probe).unwrap());
        drop(router);
        probe.finish().unwrap();
    }
}

/// Use the normal production fixture as an independent reference, then
/// transfer the *admitted* budget and claim to the scripted worker.
pub(crate) struct DedicatedFixture {
    config: LlamaConfig,
    devices: GpuSet,
    budget: String,
    pub(crate) primary: String,
    pub(crate) facts: GpuSetFacts,
    pub(crate) limits: [Option<u64>; 2],
}

impl LlamaOracle {
    pub(crate) async fn dedicated_fixture(root: &Path, script: Target<'_>) -> DedicatedFixture {
        let mut config = fixture(root);
        config.context_tokens = u32::try_from(script.physical_tokens().unwrap() / 2).unwrap();
        config.output_tokens = config.context_tokens / 8;
        fs::write(&config.executable, []).unwrap();
        let mut devices = two_gpus(unreadable_gpu());
        let cap = GpuChoice::AllCapped(94);
        let limits = FIXTURE_GPUS.map(|id| cap.limit_mib(id, Some(24_564)));
        for (card, limit) in devices.gpus.iter_mut().zip(limits) {
            card.limit_mib = limit;
        }
        let cold = GpuState {
            available_ram_kib: 32 * 1024 * 1024,
            devices: devices
                .gpus
                .iter()
                .map(|card| DeviceState {
                    uuid: card.uuid.clone(),
                    total_mib: card.memory_total_mib,
                    free_mib: 24_066,
                    limit_mib: card.limit_mib,
                    ..Default::default()
                })
                .collect(),
        };
        devices.read = Arc::new(move |_| Ok(cold.clone()));
        let production = config
            .prepare_inventory(Some(&devices), &[], script.shape)
            .await
            .unwrap();
        DedicatedFixture {
            config,
            budget: DiagnosticPreset::budget_digest(&devices, production.pool.as_ref().unwrap()),
            devices,
            primary: production.primary_digest,
            facts: GpuSetFacts {
                listed: 2,
                legacy: None,
                used: FIXTURE_GPUS.map(String::from).into(),
                memory_total_mib: vec![Some(24_564); 2],
                limits: Some(cap),
            },
            limits,
        }
    }
}

pub(crate) struct PendingPair {
    pub(crate) router: DiagnosticRouter,
    pub(crate) identity: ProbeEngine,
    _claim: ProbeEngineClaim,
}

impl DedicatedFixture {
    pub(crate) fn generations(&self, run: &str) -> ProbeGenerations {
        probe_generations(self.config.working_directory.parent().unwrap(), run)
    }

    pub(crate) async fn start(
        &mut self,
        probe: &ProbeGenerations,
        target: Target<'_>,
        choice: ChoiceCheck,
    ) -> Result<(PendingPair, StartedEngine<RecallSession<LlamaOracle>>), LlamaError> {
        let mut request = preset(probe, target.shape, target.primary_digest, &self.budget);
        request.gpu_choice = Some(choice.clone());
        self.config.working_directory = generation(probe);
        let (prepared, gpu) =
            ProbeRouter::prepare_on(&self.config, request, Some(&self.devices)).await?;
        let (_, need) = gpu.ok_or(LlamaError::Invalid("missing staged GPU budget"))?;
        if !choice()
            || need.pool.as_ref().map(|pool| pool.physical_tokens) != target.physical_tokens()
        {
            return Err(LlamaError::Invalid("stale diagnostic launch"));
        }
        let claim = prepared.probe_claim.unwrap();
        let (mut started, router) =
            DiagnosticRouter::admitted(target.shape, self.limits, need, choice).await;
        // A synthetic ID for a private test journal only. Never send
        // signals to this PID or hand it to process recovery.
        let identity = ProbeEngine {
            pid: ROUTER_PID,
            start_time: 1,
            executable: self.config.executable.clone(),
            generation: probe.directory().to_owned(),
        };
        started.identity = Some(identity.clone());
        Ok((
            PendingPair {
                router,
                identity,
                _claim: claim,
            },
            started,
        ))
    }
}
