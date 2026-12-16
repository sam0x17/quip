//! Plan every worker before creating anything in the private generation.

use super::*;
use std::collections::BTreeSet;

/// The command line overrides all preset sections. When one worker has
/// multiple slots, every model must specify its own parallelism and cache
/// budget, including ordinary one-slot companions.
#[derive(Clone, Copy, Default)]
pub(super) struct Section {
    worker: LinuxLayout,
    per_model: bool,
}

impl Section {
    pub(super) fn for_model(worker: LinuxLayout, selected: bool) -> Self {
        Self {
            worker: if selected {
                worker
            } else {
                LinuxLayout::default()
            },
            per_model: worker.sequences() > 1,
        }
    }

    /// Production options only. Probe options belong to the router and
    /// never to the worker identity.
    pub(super) fn arguments<'a>(self, arguments: &[&'a str]) -> Vec<&'a str> {
        if !self.per_model {
            return arguments.to_vec();
        }
        let mut args = arguments.iter().copied();
        let mut production = Vec::new();
        while let Some(arg) = args.next() {
            if matches!(arg, "--parallel" | "--cache-ram") {
                let _ = args.next();
            } else {
                production.push(arg);
            }
        }
        production
    }

    /// The very same suffix is used in the staged section and both
    /// digests. An ordinary one-slot section on its own adds no keys.
    pub(super) fn keys(self) -> String {
        let mut keys = String::new();
        let slots = self.worker.sequences();
        if self.per_model {
            keys.push_str(&format!("parallel = {slots}\ncache-ram = 0\n"));
        }
        if self.worker.layout == Layout::Fixed || slots > 1 {
            keys.push_str(if self.worker.layout == Layout::Fixed {
                "kv-unified = false\n"
            } else {
                "kv-unified = true\n"
            });
        }
        if slots > 1 {
            keys.push_str("ctx-checkpoints = 8\nslot-prompt-similarity = 0\nbatch-size = 2048\n");
        }
        if self.worker.kv_cache == KvCache::Q8 {
            keys.push_str(Q8_FULL_KEYS);
        }
        keys
    }

    /// A fixed layout stages the entire pool as ctx-size. The per-chat
    /// limit and output budget still apply to a single slot.
    fn context(
        self,
        model: &LlamaConfig,
        compute: Compute,
        layout: &GpuLayout,
    ) -> Result<u32, LlamaError> {
        use crate::capacity::plan::{GRANULARITY, MINIMUM_CONTEXT};

        if !self.per_model && self.worker == LinuxLayout::default() {
            return Ok(model.context_tokens);
        }
        let single = layout.gpus == 1
            && self.worker.sequences() == 1
            && self.worker.layout == Layout::Fixed
            && self.worker.kv_cache == KvCache::F16;
        // Keep the dedicated partial-offload cache and projector options
        // separate from the ordinary full-offload proposal.
        if compute != Compute::FullOffload
            || model.kv_cache != KvCache::F16
            || (layout.gpus < 2 && !single)
            || layout.pipeline != PipelineMode::Off
            || (self.worker.sequences() > 1 && self.worker.layout != Layout::Fixed)
        {
            return Err(LlamaError::Invalid("unsupported fixed-slot worker"));
        }
        if self.worker == LinuxLayout::default() {
            return Ok(model.context_tokens);
        }
        let slot = u64::from(model.context_tokens);
        let pool = slot * u64::from(self.worker.sequences());
        if !(MINIMUM_CONTEXT..=model.model_limit.min(quip_types::FULL_CONTEXT_TOKENS))
            .contains(&slot)
            || model.output_tokens == 0
            || model.output_tokens >= model.context_tokens
            || !slot.is_multiple_of(256)
            || !pool.is_multiple_of(GRANULARITY)
        {
            return Err(LlamaError::Invalid("invalid fixed-slot window"));
        }
        // At most 16 slots of at most the model context.
        u32::try_from(pool).map_err(|_| LlamaError::Invalid("fixed-slot pool is too large"))
    }

    /// A distinct cache or several slots need their own load floor and
    /// context proof. Keep the ordinary one-slot and partial paths intact.
    fn pool_budget(
        self,
        model: &LlamaConfig,
        device: Option<&GpuSet>,
        layout: &GpuLayout,
        pool: u32,
    ) -> Result<Option<load::PoolBudget>, LlamaError> {
        use crate::capacity::plan::{
            GPU_CREEP_BYTES, MIB, Q8Estimate, QWEN4_B13085_OVERHEAD, SplitEstimate,
        };

        let slots = self.worker.sequences();
        let q8 = self.worker.kv_cache == KvCache::Q8;
        if slots == 1 && !q8 {
            if self.worker.layout != Layout::Fixed || layout.gpus != 1 {
                return Ok(None);
            }
            let window = u64::from(pool);
            if model.overhead != Some(QWEN4_B13085_OVERHEAD)
                || model.placement.gpu_bytes != 17_157_345_792
                || model.placement.projector_bytes != 899_263_424
                || window != crate::capacity::elastic::ROOT_WINDOW
                || device.is_none_or(|set| set.gpus.len() != 1 || !set.gpus[0].qualified)
            {
                return Err(LlamaError::Invalid(
                    "unsupported independent worker profile",
                ));
            }
            // One fully resident Q3 worker has ten F16 attention blocks
            // and one recurrent state. Check actual bytes after every load.
            let estimate = VramModel {
                weights_bytes: model.placement.gpu_bytes,
                projector_bytes: model.placement.projector_bytes,
                overhead: QWEN4_B13085_OVERHEAD,
            };
            let reserve = self.worker.reserve();
            let free = estimate.predict(window) + 90 * MIB + reserve;
            return Ok(Some(load::PoolBudget {
                context_bytes: vec![
                    66_158_592 + 10 * estimate.overhead.kv_bytes_per_attention_block * window,
                ],
                free_mib: vec![free.div_ceil(MIB)],
                reserve_mib: reserve / MIB,
            }));
        }
        // The context allocations below describe only Qwen4 Q3_K_M on
        // b13085 with five attention blocks per card, in CUDA order.
        let layers = layout
            .layer_layout
            .as_ref()
            .ok_or(LlamaError::Invalid("missing split layer layout"))?;
        if model.overhead != Some(QWEN4_B13085_OVERHEAD)
            || model.placement.gpu_bytes != 17_157_345_792
            || model.placement.projector_bytes != 899_263_424
            || layers.allocated_bytes() != model.placement.gpu_bytes
            || layers.allocated_blocks != 40
            || device
                .is_none_or(|set| set.gpus.len() != 2 || set.gpus.iter().any(|gpu| !gpu.qualified))
            || layout.gpus != 2
            || layout.counts != [20, 22]
            || layout.blocks != [0..20, 20..40]
            || layout.loads.len() != 2
            || layout.loads.iter().any(|load| load.attention_blocks != 5)
        {
            return Err(LlamaError::Invalid("unsupported split cache geometry"));
        }

        // Keep the conservative compute fit, 63.1 MiB per extra slot on
        // each card, and 90 MiB of growth above predicted worker usage.
        const GROWTH: u64 = 90 * MIB;
        let estimate = SplitEstimate::new(
            self.worker,
            (631 * MIB).div_ceil(10),
            911,
            GROWTH - GPU_CREEP_BYTES,
            q8.then_some(Q8Estimate {
                kv_per_block_token: placement::Q8_BLOCK_TOKEN,
                conversion_per_token: 2_048,
            }),
        )
        .map_err(|_| LlamaError::Invalid("missing split cache estimate"))?;
        let vram = VramModel {
            weights_bytes: model.placement.gpu_bytes,
            projector_bytes: model.placement.projector_bytes,
            overhead: QWEN4_B13085_OVERHEAD,
        };
        let pool = u64::from(pool);
        let reserve = self.worker.reserve();
        let rotations = if q8 { 5 * placement::Q8_BLOCK_FIXED } else { 0 };
        let free_mib = (0..2)
            .map(|i| {
                vram.predict_device_for(layers, &layout.loads[i], pool, estimate)
                    .saturating_add(rotations + GROWTH + reserve)
                    .div_ceil(MIB)
            })
            .collect();

        // Compare actual cache bytes separately from the forecast. The
        // worker charges KV per pool token, recurrent state per sequence
        // and Q8 rotations and padding once on each device.
        let kv = 5 * if q8 {
            placement::Q8_BLOCK_TOKEN
        } else {
            vram.overhead.kv_bytes_per_attention_block
        };
        let context_bytes = [33_226_752_u64, 32_931_840]
            .map(|recurrent| recurrent * u64::from(slots) + pool * kv + rotations);
        Ok(Some(load::PoolBudget {
            context_bytes: context_bytes.to_vec(),
            free_mib,
            reserve_mib: reserve / MIB,
        }))
    }
}

#[derive(Default)]
pub(super) struct Inventory {
    text: String,
    links: Vec<(String, PathBuf)>,
}

impl Inventory {
    /// Capture the exact section before any companion is appended.
    #[cfg(all(test, target_os = "linux", target_arch = "x86_64"))]
    pub(super) fn primary_text(&self) -> String {
        debug_assert_eq!(self.links.len(), 2);
        self.text.clone()
    }

    pub(super) fn new(
        first: &LlamaConfig,
        others: &[LlamaConfig],
        launch: &Launch,
    ) -> Result<Self, LlamaError> {
        if others.is_empty() {
            return Ok(Self::default());
        }
        if matches!(launch, Launch::Probe(_)) {
            return Err(LlamaError::Invalid("a llama.cpp probe takes one model"));
        }
        let mut ids = BTreeSet::new();
        for model in std::iter::once(first).chain(others) {
            if !ids.insert(model.model_id.as_str()) {
                return Err(LlamaError::Invalid("duplicate llama.cpp model id"));
            }
            if u64::from(model.context_tokens) > quip_types::FULL_CONTEXT_TOKENS
                || u64::from(model.context_tokens) > model.model_limit
                || model.kv_cache != KvCache::F16
            {
                return Err(LlamaError::Invalid(
                    "unsupported llama.cpp inventory context or cache",
                ));
            }
            if model.working_directory != first.working_directory
                || model.library_directory != first.library_directory
                || model.executable != first.executable
                || model.backend != first.backend
                || model.gpu_reading != first.gpu_reading
                || model.allow_partial_offload != first.allow_partial_offload
                || model.idle_timeout_seconds != first.idle_timeout_seconds
            {
                return Err(LlamaError::Invalid(
                    "llama.cpp models must share a router environment",
                ));
            }
        }
        Ok(Self::default())
    }

    #[cfg(test)]
    fn add(
        &mut self,
        model: &LlamaConfig,
        device: Option<&GpuSet>,
        layout: &GpuLayout,
    ) -> Result<PreparedModel, LlamaError> {
        self.add_section(model, device, layout, Section::default())
    }

    pub(super) fn add_section(
        &mut self,
        model: &LlamaConfig,
        device: Option<&GpuSet>,
        layout: &GpuLayout,
        section: Section,
    ) -> Result<PreparedModel, LlamaError> {
        let compute = model.compute(device.is_some());
        let context = section.context(model, compute, layout)?;
        let pool = section.pool_budget(model, device, layout, context)?;
        let weights = model.weights.canonicalize()?;
        let projector = model.projector.canonicalize()?;
        if !weights.is_file() || !projector.is_file() || weights == projector {
            return Err(LlamaError::Invalid(
                "llama.cpp requires local weights and projector",
            ));
        }
        let weight_name = weights
            .file_name()
            .and_then(|name| name.to_str())
            .filter(|name| {
                name.ends_with(".gguf")
                    && *name == name.trim_end()
                    && !name.contains(['#', ';'])
                    && !name.chars().any(char::is_control)
            })
            .ok_or(LlamaError::Invalid("invalid llama.cpp weights filename"))?;
        let parent = weights.parent().ok_or(LlamaError::Invalid(
            "llama.cpp weights need a parent directory",
        ))?;
        let projector_name = projector
            .file_name()
            .and_then(|name| name.to_str())
            .ok_or(LlamaError::Invalid("invalid llama.cpp projector filename"))?;
        let id = &model.model_id;
        let mut preset = PresetText::new(
            id,
            weight_name,
            context,
            model.output_tokens,
            compute,
            layout,
        );
        if model.kv_cache == KvCache::Q8 {
            preset.runtime.push_str(Q8_FULL_KEYS);
            if cpu_projector_trial(id, model.kv_cache) {
                preset.runtime.push_str(CPU_PROJECTOR_KEYS);
            }
        }

        // Use the worker's standalone model section for its record. Its position
        // in the inventory changes the private link names but no allocations.
        let visible = device.map(GpuSet::visible_devices);
        let preset_digest = PresetKey {
            backend: &model.backend,
            device: device
                .zip(visible.as_deref())
                .map(|(device, uuids)| (uuids, device.driver.as_str())),
            model: &preset.model,
            runtime: &preset.runtime,
            section,
            // The router strips probe-only arguments before starting a worker.
            router_arguments: &ROUTER_ARGUMENTS,
            placement: model.placement,
            files: [
                (weight_name, weights.metadata()?.len()),
                (projector_name, projector.metadata()?.len()),
            ],
        }
        .digest();
        preset.runtime.push_str(&section.keys());
        let (weight_link, projector_link) = if self.text.is_empty() {
            ("weights".to_owned(), "projector.gguf".to_owned())
        } else {
            let weights = format!("weights-{id}");
            let projector = format!("projector-{id}.gguf");
            preset.model = PresetText::model_section(id, &weights, weight_name, &projector);
            (weights, projector)
        };
        self.links.push((weight_link, parent.to_owned()));
        self.links.push((projector_link, projector));
        self.text.push_str(&preset.text());
        let expected = match device {
            Some(device) => layout.expectation(device, model.placement, compute, context),
            None => placement::Expectation::one(model.placement),
        };
        let mut split = layout.split_load(compute, context);
        if let Some(load) = &mut split
            && section.worker.sequences() > 1
        {
            // The split's graph inputs scale with sequences and pool
            // size. Price eight host checkpoints of 63.1 MiB per slot
            // above the existing host reserve. Every cache budget is zero.
            load.fixed_slots = Some(section.worker.sequences());
            let slots = u64::from(section.worker.sequences());
            let inputs = layout.pipeline.host_bytes(slots * u64::from(context));
            let checkpoints = (slots * 8 * 631 * (1 << 20)).div_ceil(10);
            load.host_bytes = inputs + checkpoints;
        }
        Ok(PreparedModel {
            preset_digest,
            expected,
            split,
            pool,
        })
    }

    /// Create each path exclusively. On failure unwind only paths created
    /// here, without following symlinks or removing any existing entry.
    pub(super) fn write(self, root: &Path, key: &str) -> io::Result<()> {
        let mut created = Vec::new();
        let write = || {
            for (name, target) in self.links {
                let path = root.join(name);
                symlink(target, &path)?;
                created.push(path);
            }
            for (name, text) in [("models.ini", self.text), ("api-key", format!("{key}\n"))] {
                let path = root.join(name);
                let mut file = private_file(&path)?;
                created.push(path);
                file.write_all(text.as_bytes())?;
            }
            Ok(())
        };
        let result = write();
        if result.is_err() {
            for path in created.into_iter().rev() {
                let _ = fs::remove_file(path);
            }
        }
        result
    }
}

#[cfg(test)]
pub(super) fn independent_fixture() -> PreparedModel {
    use super::tests::{device, fixture, private_temp, unreadable_gpu};

    let root = private_temp();
    let mut model = fixture(root.path());
    model.context_tokens = 131_072;
    let devices = device(unreadable_gpu());
    let layout = model.validated_layout(Some(&devices)).unwrap();
    let worker = LinuxLayout::new(1, Layout::Fixed, KvCache::F16).unwrap();
    Inventory::default()
        .add_section(
            &model,
            Some(&devices),
            &layout,
            Section::for_model(worker, true),
        )
        .unwrap()
}

/// Exercise the actual staged split and budget in the fake router.
#[cfg(test)]
pub(super) fn fixed_pair_fixture(window: u32, cache: KvCache) -> PreparedModel {
    use super::tests::{fixture, private_temp, two_gpus, unreadable_gpu};

    let root = private_temp();
    let mut model = fixture(root.path());
    model.context_tokens = window;
    let devices = two_gpus(unreadable_gpu());
    let layout = model.validated_layout(Some(&devices)).unwrap();
    let worker = LinuxLayout::new(2, Layout::Fixed, cache).unwrap();
    Inventory::default()
        .add_section(
            &model,
            Some(&devices),
            &layout,
            Section::for_model(worker, true),
        )
        .unwrap()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::llama::tests::{
        device, directory, fixture, private_temp, two_gpus, unreadable_gpu,
    };
    use std::slice::from_ref;

    fn pair(root: &Path) -> (LlamaConfig, LlamaConfig) {
        let first = fixture(root);
        fs::write(&first.executable, []).unwrap();
        let mut second = fixture(&directory(&root.join("other")));
        second.model_id = "qwen4-standard".into();
        second.working_directory = first.working_directory.clone();
        second.executable = first.executable.clone();
        second.library_directory = first.library_directory.clone();
        second.context_tokens = 65_536;
        second.output_tokens = 1_024;
        (first, second)
    }

    fn next_generation(root: &Path, first: &mut LlamaConfig, second: &mut LlamaConfig, name: &str) {
        first.working_directory = directory(&root.join(name));
        second.working_directory = first.working_directory.clone();
    }

    #[test]
    fn fixed_slots_digest_the_staged_pool_cache_and_router_arguments() {
        let temp = private_temp();
        let mut model = fixture(temp.path());
        let entry = quip_models::catalog::catalog_entry("qwen4-abliterated").unwrap();
        let files = quip_models::catalog::linux_model_files(entry);
        model.model_id = entry.id.into();
        let weights = model.weights.with_file_name(files.weights);
        fs::rename(&model.weights, &weights).unwrap();
        model.weights = weights;
        model.placement = WeightPlacement::full_offload(files.weights_bytes, files.projector_bytes);
        model.context_tokens = 135_168;
        let devices = two_gpus(unreadable_gpu());
        let layout = model.validated_layout(Some(&devices)).unwrap();
        let mut records = BTreeSet::new();
        let mut capacities = BTreeSet::new();
        for slots in [2, 4, 8] {
            for cache in [KvCache::F16, KvCache::Q8] {
                let worker = LinuxLayout::new(slots, Layout::Fixed, cache).unwrap();
                let section = Section::for_model(worker, true);
                let mut inventory = Inventory::default();
                let prepared = inventory
                    .add_section(&model, Some(&devices), &layout, section)
                    .unwrap();
                let text = &inventory.text;
                let pool = u64::from(slots) * u64::from(model.context_tokens);
                assert!(text.contains(&format!("ctx-size = {pool}\npredict = 256\n")));
                assert!(
                    text.contains(
                        "device = CUDA0,CUDA1\nsplit-mode = layer\ntensor-split = 20,22\n"
                    )
                );
                assert!(text.contains(&format!(
                    "parallel = {slots}\ncache-ram = 0\nkv-unified = false\nctx-checkpoints = 8\nslot-prompt-similarity = 0\nbatch-size = 2048\n"
                )));
                assert_eq!(
                    text.matches("cache-type-").count(),
                    if cache == KvCache::Q8 { 2 } else { 0 }
                );
                assert_eq!(text.ends_with(Q8_FULL_KEYS), cache == KvCache::Q8);
                assert!(!text.contains("mmproj-offload"));
                assert!(!text.contains("ubatch-size"));
                assert!(!text.contains("fit-target"));
                let digest = capacity_digest_for(text, model.placement, 2, section);
                assert_eq!(
                    digest,
                    capacity_preset_digest(entry.id, files, &layout, worker)
                );
                assert!(capacities.insert(digest));
                assert!(records.insert(prepared.preset_digest));
                assert_eq!(prepared.split.as_ref().unwrap().fixed_slots, Some(slots));
                let n = u64::from(slots);
                let checkpoints = (n * 8 * 631 * 1_048_576).div_ceil(10);
                assert_eq!(
                    prepared.split.unwrap().host_bytes,
                    21_105_984 + 271 * n * pool + checkpoints
                );
            }
        }
        assert_eq!(model.context_tokens, 135_168);
        assert!(
            fs::read_dir(model.working_directory)
                .unwrap()
                .next()
                .is_none()
        );
    }

    #[test]
    fn fixed_slots_price_the_pool_but_keep_the_chat_window_and_per_card_reserves() {
        let temp = private_temp();
        let mut model = fixture(temp.path());
        model.context_tokens = 524_288;
        let devices = two_gpus(unreadable_gpu());
        let layout = model.validated_layout(Some(&devices)).unwrap();
        let budget = |cache| {
            let worker = LinuxLayout::new(2, Layout::Fixed, cache).unwrap();
            Inventory::default()
                .add_section(
                    &model,
                    Some(&devices),
                    &layout,
                    Section::for_model(worker, true),
                )
                .unwrap()
                .pool
                .unwrap()
        };
        // At this window each card pays for 1,048,576 KV tokens and two
        // recurrent states. Q8 also needs conversion for the entire pool.
        let q8 = budget(KvCache::Q8);
        assert_eq!(q8.context_bytes, [7_199_475_584, 7_198_885_760]);
        let cold = q8.need(model.context_tokens, None);
        assert_eq!(cold.context_tokens, 524_288);
        assert_eq!(cold.mib, [21_343, 20_341]);
        let f16 = budget(KvCache::F16);
        assert_eq!(f16.context_bytes, [13_488_226_304, 13_487_636_480]);
        assert_eq!(f16.need(model.context_tokens, None).mib, [25_293, 24_291]);

        // A previous load can only raise the floor on its own card.
        let previous = [
            vram::FullLoad {
                worker_mib: 19_000,
                free_after_mib: 300,
            },
            vram::FullLoad {
                worker_mib: 20_000,
                free_after_mib: 300,
            },
        ];
        assert_eq!(
            q8.need(model.context_tokens, Some(&previous)).mib,
            [21_343, 21_088]
        );
    }

    #[test]
    fn fixed_slots_single_q8_changes_only_the_cache_on_an_ordinary_split() {
        let temp = private_temp();
        let mut model = fixture(temp.path());
        model.model_id = "qwen4-abliterated".into();
        model.context_tokens = 65_536;
        let devices = two_gpus(unreadable_gpu());
        let layout = model.validated_layout(Some(&devices)).unwrap();
        let mut ordinary = Inventory::default();
        let base = ordinary.add(&model, Some(&devices), &layout).unwrap();
        let mut proposed = Inventory::default();
        let worker = LinuxLayout::new(1, Layout::Shared, KvCache::Q8).unwrap();
        let section = Section::for_model(worker, true);
        let q8 = proposed
            .add_section(&model, Some(&devices), &layout, section)
            .unwrap();
        assert_eq!(section.arguments(&ROUTER_ARGUMENTS), ROUTER_ARGUMENTS);
        assert_eq!(proposed.text, format!("{}{Q8_FULL_KEYS}", ordinary.text));
        assert_eq!(base.split, q8.split);
        assert!(base.pool.is_none());
        let pool = q8.pool.unwrap();
        assert_eq!(pool.context_bytes, [481_576_832, 481_281_920]);
        assert_eq!(pool.need(model.context_tokens, None).mib, [11_608, 10_606]);
        assert_ne!(base.preset_digest, q8.preset_digest);
    }

    #[test]
    fn fixed_slots_only_the_selected_section_gets_multiple_slots_in_either_order() {
        let temp = private_temp();
        let (mut selected, other) = pair(temp.path());
        selected.context_tokens = 65_536;
        let worker = LinuxLayout::new(4, Layout::Fixed, KvCache::Q8).unwrap();
        let devices = two_gpus(unreadable_gpu());
        let mut baseline = None;
        for models in [[&selected, &other], [&other, &selected]] {
            let mut inventory = Inventory::default();
            let mut records = BTreeMap::new();
            for model in models {
                let target = model.model_id == selected.model_id;
                let section = Section::for_model(worker, target);
                let layout = model.validated_layout(Some(&devices)).unwrap();
                let start = inventory.text.len();
                let staged = inventory
                    .add_section(model, Some(&devices), &layout, section)
                    .unwrap();
                assert_eq!(staged.pool.is_some(), target);
                let text = &inventory.text[start..];
                assert_eq!(text.matches("parallel = ").count(), 1);
                assert_eq!(text.matches("cache-ram = 0\n").count(), 1);
                assert_eq!(text.contains(Q8_FULL_KEYS), target);
                assert_eq!(text.contains("kv-unified"), target);
                assert_eq!(text.contains("ctx-checkpoints"), target);
                if target {
                    assert!(text.contains("parallel = 4\n"));
                    assert!(text.contains("ctx-size = 262144\n"));
                } else {
                    assert!(text.ends_with("parallel = 1\ncache-ram = 0\n"));
                    assert!(text.contains("ctx-size = 65536\n"));
                    let ordinary = Inventory::default()
                        .add(model, Some(&devices), &layout)
                        .unwrap();
                    assert_ne!(staged.preset_digest, ordinary.preset_digest);
                    assert_eq!(staged.split, ordinary.split);
                }
                assert_eq!(
                    section.arguments(&ROUTER_ARGUMENTS),
                    [
                        "--host",
                        "127.0.0.1",
                        "--models-preset",
                        "models.ini",
                        "--no-models-autoload",
                        "--models-max",
                        "1",
                        "--metrics",
                        "--offline",
                        "--no-webui",
                    ]
                );
                records.insert(&model.model_id, staged.preset_digest);
            }
            assert_eq!(inventory.text.matches("version = 1\n").count(), 1);
            assert_eq!(records.len(), 2);
            if let Some(previous) = &baseline {
                assert_eq!(&records, previous);
            } else {
                baseline = Some(records);
            }
        }
    }

    #[test]
    fn fixed_slots_reject_unsafe_windows_and_dedicated_profiles_before_staging() {
        let temp = private_temp();
        let mut model = fixture(temp.path());
        let devices = two_gpus(unreadable_gpu());
        let layout = model.validated_layout(Some(&devices)).unwrap();
        let fixed = LinuxLayout::new(4, Layout::Fixed, KvCache::Q8).unwrap();
        let refused = |model: &LlamaConfig, layout: &GpuLayout, worker| {
            let mut inventory = Inventory::default();
            let section = Section::for_model(worker, true);
            assert!(matches!(
                inventory.add_section(model, Some(&devices), layout, section),
                Err(LlamaError::Invalid(_))
            ));
            assert!(inventory.text.is_empty());
            assert!(inventory.links.is_empty());
        };
        for slot in [0, 16_384, 65_537, 65_792, 1_052_672, u32::MAX] {
            model.context_tokens = slot;
            refused(&model, &layout, fixed);
        }
        model.context_tokens = 65_536;
        refused(&model, &GpuLayout::one(), fixed);
        refused(
            &model,
            &layout,
            LinuxLayout::new(4, Layout::Shared, KvCache::F16).unwrap(),
        );
        let mut changed = layout.clone();
        changed.counts = vec![21, 21];
        refused(&model, &changed, fixed);
        let original = model.overhead.take();
        refused(&model, &layout, fixed);
        model.overhead = original;
        model.output_tokens = model.context_tokens;
        refused(&model, &layout, fixed);
        model.output_tokens = 1_024;
        model.allow_partial_offload = true;
        refused(&model, &layout, fixed);
        model.allow_partial_offload = false;
        model.kv_cache = KvCache::Q8;
        refused(&model, &layout, fixed);
    }

    #[tokio::test]
    async fn split_inventory_isolates_same_named_files_and_worker_limits() {
        let temp = private_temp();
        let (first, mut second) = pair(temp.path());
        let alias = temp.path().join("download alias");
        symlink(second.weights.parent().unwrap(), &alias).unwrap();
        second.weights = alias.join(second.weights.file_name().unwrap());
        second.projector = alias.join(second.projector.file_name().unwrap());
        second.placement.projector_bytes += 1024;
        let gpus = two_gpus(unreadable_gpu());
        let staged = first
            .prepare_inventory(Some(&gpus), from_ref(&second), LinuxLayout::default())
            .await
            .unwrap();
        let root = &first.working_directory;
        let ini = root.join("models.ini");
        let text = fs::read_to_string(&ini).unwrap();
        assert_eq!(ini.metadata().unwrap().mode() & 0o777, 0o600);
        assert_eq!(text.matches("version = 1").count(), 1);
        assert_eq!(text.matches("device = CUDA0,CUDA1\n").count(), 2);
        assert_eq!(text.matches("tensor-split = ").count(), 2);
        assert!(!text.contains('#'));
        assert!(!text.contains("download alias"));
        assert!(text.contains(
            "[qwen4-standard]\nmodel = weights-qwen4-standard/model.Q3_K_M.gguf\n\
             mmproj = projector-qwen4-standard.gguf\nctx-size = 65536\npredict = 1024\n"
        ));
        for (model, suffix) in [(&first, ""), (&second, "-qwen4-standard")] {
            assert_eq!(
                fs::read_link(root.join(format!("weights{suffix}"))).unwrap(),
                model.weights.canonicalize().unwrap().parent().unwrap()
            );
            assert_eq!(
                fs::read_link(root.join(format!("projector{suffix}.gguf"))).unwrap(),
                model.projector.canonicalize().unwrap()
            );
        }
        assert_eq!(staged.others.len(), 1);
        let other = &staged.others[0];
        assert_ne!(other.expected, staged.expected);
        assert_ne!(other.split, staged.split);
        second.working_directory = directory(&temp.path().join("standalone"));
        let alone = second.prepare(Some(&gpus)).await.unwrap();
        assert_eq!(other.preset_digest, alone.preset_digest);
        assert_eq!(other.expected, alone.expected);
        assert_eq!(other.split, alone.split);
    }

    #[tokio::test]
    async fn inventory_records_follow_models_across_order_limits_and_file_changes() {
        let temp = private_temp();
        let root = temp.path();
        let (mut first, mut second) = pair(root);
        let gpu = device(unreadable_gpu());
        let staged = first
            .prepare_inventory(Some(&gpu), from_ref(&second), LinuxLayout::default())
            .await
            .unwrap();
        let text = fs::read_to_string(first.working_directory.join("models.ini")).unwrap();
        let primary = staged.preset_digest;
        let other = staged.others.into_iter().next().unwrap().preset_digest;
        assert_ne!(primary, other);

        first.working_directory = directory(&root.join("standalone"));
        assert_eq!(
            first.prepare(Some(&gpu)).await.unwrap().preset_digest,
            primary
        );
        let alone = fs::read_to_string(first.working_directory.join("models.ini")).unwrap();
        assert_eq!(text.split_once("[qwen4-standard]").unwrap().0, alone);

        next_generation(root, &mut first, &mut second, "swapped");
        first.output_tokens *= 2;
        second.context_tokens /= 2;
        let swapped = second
            .prepare_inventory(Some(&gpu), from_ref(&first), LinuxLayout::default())
            .await
            .unwrap();
        assert_eq!(swapped.preset_digest, other);
        assert_eq!(swapped.others[0].preset_digest, primary);
        drop(swapped);

        next_generation(root, &mut first, &mut second, "changed");
        fs::write(&second.projector, b"changed").unwrap();
        let changed = first
            .prepare_inventory(Some(&gpu), from_ref(&second), LinuxLayout::default())
            .await
            .unwrap();
        assert_eq!(changed.preset_digest, primary);
        assert_ne!(changed.others[0].preset_digest, other);
    }

    #[tokio::test]
    async fn an_ordinary_full_window_stages_in_either_position_with_its_own_host_floor() {
        let gpu = device(unreadable_gpu());
        for partial in [false, true] {
            for full_first in [false, true] {
                let root = private_temp();
                let (mut short, mut full) = pair(root.path());
                full.context_tokens = quip_types::FULL_CONTEXT_TOKENS as u32;
                full.allow_partial_offload = partial;
                short.allow_partial_offload = partial;
                let (first, other) = if full_first {
                    (&full, &short)
                } else {
                    (&short, &full)
                };
                first
                    .prepare_inventory(Some(&gpu), from_ref(other), LinuxLayout::default())
                    .await
                    .unwrap();
                let text = fs::read_to_string(first.working_directory.join("models.ini")).unwrap();
                assert_eq!(text.matches("ctx-size = 1048576\n").count(), 1);
                assert_eq!(text.matches("ctx-size = 4096\n").count(), 1);
                assert_eq!(text.contains(FULL_FIT), partial);
                assert_eq!(short.host_floor(Some(&gpu)).unwrap(), None);
                assert_eq!(full.host_floor(Some(&gpu)).unwrap().is_some(), partial);
                if partial {
                    let original = full.host_floor(Some(&gpu)).unwrap().unwrap();
                    let extra = 12345;
                    let size = fs::metadata(&full.weights).unwrap().len();
                    fs::OpenOptions::new()
                        .write(true)
                        .open(&full.weights)
                        .unwrap()
                        .set_len(size + extra)
                        .unwrap();
                    assert_eq!(full.host_floor(Some(&gpu)).unwrap(), Some(original + extra));
                    full.overhead = None;
                    assert!(full.host_floor(Some(&gpu)).is_err());
                }
            }
        }
    }

    #[tokio::test]
    async fn invalid_inventory_leaves_the_generation_empty() {
        async fn refused(first: &LlamaConfig, second: &LlamaConfig) {
            assert!(matches!(
                first
                    .prepare_inventory(None, from_ref(second), LinuxLayout::default())
                    .await,
                Err(LlamaError::Invalid(_))
            ));
            assert!(
                fs::read_dir(&first.working_directory)
                    .unwrap()
                    .next()
                    .is_none()
            );
        }
        let root = private_temp();
        let (first, mut second) = pair(root.path());
        refused(&first, &first).await;
        second.model_id = "model]\n[other".into();
        refused(&first, &second).await;
        second.model_id = "other".into();
        second.context_tokens = quip_types::FULL_CONTEXT_TOKENS as u32 + 1;
        refused(&first, &second).await;
        refused(&second, &first).await;
        second.context_tokens = 4096;
        second.backend.push_str("-other");
        refused(&first, &second).await;
        second.backend = first.backend.clone();
        second.projector = second.weights.clone();
        refused(&first, &second).await;
    }

    #[tokio::test]
    async fn probe_rejects_a_second_worker_before_staging() {
        let root = private_temp();
        let (mut first, mut second) = pair(root.path());
        let state = first.production_lease_directory().unwrap();
        let lease = settled_engine_lease(&state).await.unwrap();
        let probe = crate::engine::ProbeGenerations::create(&state, lease, "inventory").unwrap();
        first.working_directory = directory(&probe.next_generation());
        second.working_directory = first.working_directory.clone();
        let launch = Launch::Probe(ProbePreset::new(&probe).unwrap());
        assert!(matches!(
            first.prepare_models(None, launch, from_ref(&second), LinuxLayout::default()),
            Err(LlamaError::Invalid("a llama.cpp probe takes one model"))
        ));
        assert!(
            fs::read_dir(&first.working_directory)
                .unwrap()
                .next()
                .is_none()
        );
    }

    #[test]
    fn failed_inventory_write_preserves_preexisting_files_and_targets() {
        let root = private_temp();
        let target = root.path().join("target");
        let key = root.path().join("api-key");
        fs::write(&target, b"original").unwrap();
        fs::write(&key, b"existing").unwrap();
        let inventory = Inventory {
            text: "preset".into(),
            links: vec![("weights".into(), target.clone())],
        };
        assert_eq!(
            inventory.write(root.path(), "key").unwrap_err().kind(),
            io::ErrorKind::AlreadyExists
        );
        assert_eq!(fs::read(&key).unwrap(), b"existing");
        assert_eq!(fs::read(&target).unwrap(), b"original");
        assert!(!root.path().join("weights").is_symlink());
        assert!(!root.path().join("models.ini").exists());
    }
}
