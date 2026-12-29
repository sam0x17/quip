//! Plan every worker before creating anything in the private generation.

use super::*;
use crate::capacity::plan::{GPU_CREEP_BYTES, MIB, Q8Estimate, QWEN4_B13085_OVERHEAD};
use std::collections::BTreeSet;

// Use the same conservative projection for the split and the cold load.
// Growth replaces the one-slot creep allowance. The reserve is separate.
const GROWTH: u64 = 90 * MIB;
const EXTRA_STATE: u64 = (631 * MIB).div_ceil(10);
const EXTRA_COMPUTE: u64 = 911;

fn cache_model(weights: WeightPlacement) -> VramModel {
    VramModel {
        weights_bytes: weights.gpu_bytes,
        projector_bytes: weights.projector_bytes,
        overhead: QWEN4_B13085_OVERHEAD,
    }
}

fn cache_estimate(worker: LinuxLayout) -> Result<SplitEstimate, String> {
    SplitEstimate::new(
        worker,
        EXTRA_STATE,
        EXTRA_COMPUTE,
        GROWTH - GPU_CREEP_BYTES,
        (worker.kv_cache == KvCache::Q8).then_some(Q8Estimate {
            kv_per_block_token: placement::Q8_BLOCK_TOKEN,
            conversion_per_token: 2_048,
        }),
    )
}

/// Only the automatic F16 shared worker can move blocks. Fixed and
/// experimental presets keep their reviewed layer assignment.
pub(super) fn split_estimate(
    worker: LinuxLayout,
    overhead: Option<&OverheadEstimate>,
) -> Result<SplitEstimate, String> {
    if worker.shared_pool().is_some()
        && worker.kv_cache == KvCache::F16
        && overhead == Some(&QWEN4_B13085_OVERHEAD)
    {
        cache_estimate(worker)
    } else {
        Ok(SplitEstimate::single())
    }
}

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

    /// A chat window no longer identifies the physical allocation when
    /// several slots draw from a unified cache.
    pub(super) fn allocation_key(self, preset: String) -> String {
        match self.worker.shared_pool() {
            Some(total) => vram::digest(&["unified-pool-v1", &preset, &total.to_string()]),
            None => preset,
        }
    }

    /// The preset always takes the total allocation. A unified worker
    /// charges different chat windows against this pool at admission.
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
            || (layout.gpus < 2
                && !single
                && self.worker != LinuxLayout::default()
                && self.worker.shared_pool().is_none())
            || layout.pipeline != PipelineMode::Off
            || (self.worker.shared_pool().is_some()
                != (self.worker.sequences() > 1 && self.worker.layout == Layout::Shared))
        {
            return Err(LlamaError::Invalid("unsupported worker layout"));
        }
        if self.worker == LinuxLayout::default() {
            return Ok(model.context_tokens);
        }
        let slot = u64::from(model.context_tokens);
        let pool = match self.worker.shared_pool() {
            Some(tokens) => {
                let pool = u64::from(tokens);
                if pool > model.model_limit || pool < slot + self.worker.margin() {
                    return Err(LlamaError::Invalid("unsafe unified KV window"));
                }
                pool
            }
            None => slot * u64::from(self.worker.sequences()),
        };
        if !(MINIMUM_CONTEXT..=model.model_limit.min(quip_types::FULL_CONTEXT_TOKENS))
            .contains(&slot)
            || model.output_tokens == 0
            || model.output_tokens >= model.context_tokens
            || (self.worker.shared_pool().is_none() && !slot.is_multiple_of(256))
            || !pool.is_multiple_of(GRANULARITY)
        {
            return Err(LlamaError::Invalid("invalid chat window or KV pool"));
        }
        // At most 16 slots of at most the model context.
        u32::try_from(pool).map_err(|_| LlamaError::Invalid("KV pool is too large"))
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
            let estimate = cache_model(model.placement);
            let reserve = self.worker.reserve();
            let free = estimate.predict(window) + GROWTH + reserve;
            return Ok(Some(load::PoolBudget {
                worker: self.worker,
                physical_tokens: window,
                ordinary: None,
                host_bytes: 0,
                context_bytes: vec![
                    66_158_592 + 10 * estimate.overhead.kv_bytes_per_attention_block * window,
                ],
                free_mib: vec![free.div_ceil(MIB)],
                reserve_mib: reserve / MIB,
            }));
        }
        if device.is_none_or(|set| {
            set.gpus.len() != layout.gpus || set.gpus.iter().any(|gpu| !gpu.qualified)
        }) || model.overhead != Some(QWEN4_B13085_OVERHEAD)
        {
            return Err(LlamaError::Invalid("unsupported split cache geometry"));
        }
        let mut budget = self.cache_budget(model.placement, layout, pool)?;
        if slots > 1 {
            // Reconstruct the actual fallback on these same devices and
            // caps. Its one-slot planner may place a block on another GPU.
            let ordinary = model.layout(device)?;
            let split = ordinary.split_load(Compute::FullOffload, model.context_tokens);
            budget.ordinary = Some(load::OrdinaryBudget::new(
                &cache_model(model.placement),
                model.context_tokens,
                split.as_ref(),
            ));
        }
        Ok(Some(budget))
    }

    fn cache_budget(
        self,
        weights: WeightPlacement,
        layout: &GpuLayout,
        pool: u32,
    ) -> Result<load::PoolBudget, LlamaError> {
        let slots = self.worker.sequences();
        let q8 = self.worker.kv_cache == KvCache::Q8;
        let estimate = cache_estimate(self.worker)
            .map_err(|_| LlamaError::Invalid("missing split cache estimate"))?;
        let vram = cache_model(weights);
        let pool = u64::from(pool);
        let reserve = self.worker.reserve();
        // Graph inputs scale with the physical pool and slot count even
        // on one GPU. Allow eight 63.1 MiB checkpoints per slot. Every
        // section has a zero host prompt cache budget.
        let host_bytes = if slots > 1 {
            let n = u64::from(slots);
            layout.pipeline.host_bytes(n * pool) + (n * 8 * 631 * MIB).div_ceil(10)
        } else {
            0
        };
        if layout.gpus == 1 {
            if self.worker.shared_pool().is_none()
                || q8
                || weights.gpu_bytes != 17_157_345_792
                || weights.projector_bytes != 899_263_424
            {
                return Err(LlamaError::Invalid("unsupported single GPU cache geometry"));
            }
            // No split. The ordinary estimate includes one sequence and
            // all ten attention blocks. Add the remaining states and compute.
            let extra = (u64::from(slots) - 1) * (EXTRA_STATE + EXTRA_COMPUTE * pool);
            let free = vram.predict(pool) + extra + GROWTH + reserve;
            return Ok(load::PoolBudget {
                worker: self.worker,
                physical_tokens: pool,
                ordinary: None,
                host_bytes,
                context_bytes: vec![
                    recurrent_bytes(0..40, 10)? * u64::from(slots)
                        + 10 * vram.overhead.kv_bytes_per_attention_block * pool,
                ],
                free_mib: vec![free.div_ceil(MIB)],
                reserve_mib: reserve / MIB,
            });
        }
        let layers = layout
            .layer_layout
            .as_ref()
            .ok_or(LlamaError::Invalid("missing split layer layout"))?;
        if layers.allocated_bytes() != weights.gpu_bytes
            || layers.allocated_blocks != 40
            || layout.gpus < 2
            || layout.loads.len() != layout.gpus
            || layout.blocks.len() != layout.gpus
            || layout.pipeline != PipelineMode::Off
            || layout.loads.iter().map(|l| l.attention_blocks).sum::<u32>() != 10
            || (self.worker.shared_pool().is_none()
                && (layout.counts != [20, 22]
                    || weights.gpu_bytes != 17_157_345_792
                    || weights.projector_bytes != 899_263_424
                    || layout.blocks != [0..20, 20..40]
                    || layout.loads.iter().any(|load| load.attention_blocks != 5)))
        {
            return Err(LlamaError::Invalid("unsupported split cache geometry"));
        }
        let per_block = if q8 {
            placement::Q8_BLOCK_TOKEN
        } else {
            vram.overhead.kv_bytes_per_attention_block
        };
        let mut free_mib = Vec::with_capacity(layout.gpus);
        let mut context_bytes = Vec::with_capacity(layout.gpus);
        for (range, load) in layout.blocks.iter().zip(&layout.loads) {
            let attention = u64::from(load.attention_blocks);
            let rotations = if q8 {
                attention * placement::Q8_BLOCK_FIXED
            } else {
                0
            };
            free_mib.push(
                vram.predict_device_for(layers, load, pool, estimate)
                    .saturating_add(rotations + GROWTH + reserve)
                    .div_ceil(MIB),
            );
            let state = recurrent_bytes(range.clone(), attention)?;
            context_bytes.push(state * u64::from(slots) + pool * per_block * attention + rotations);
        }
        Ok(load::PoolBudget {
            worker: self.worker,
            physical_tokens: pool,
            ordinary: None,
            host_bytes,
            context_bytes,
            free_mib,
            reserve_mib: reserve / MIB,
        })
    }
}

// Qwen4 b13085 stores state on each non-attention block. The PLE
// convolution state follows block 1, even when only block 0 is on CUDA0.
fn recurrent_bytes(range: std::ops::Range<u32>, attention: u64) -> Result<u64, LlamaError> {
    let recurrent = u64::from(range.end.saturating_sub(range.start))
        .checked_sub(attention)
        .ok_or(LlamaError::Invalid("invalid split block counts"))?;
    Ok(recurrent * 2_195_456 + u64::from(range.contains(&1)) * 294_912)
}

impl GpuLayout {
    /// Preview the same allocation as staging, using physical totals and
    /// the proposed per-device caps. Live free memory can reduce this.
    pub(crate) fn packing(
        entry: &quip_models::catalog::CatalogEntry,
        files: quip_models::catalog::LinuxModelFiles,
        cards: &crate::capacity::host::GpuSetFacts,
        capacity: &crate::capacity::ContextCapacity,
        maximum: u64,
    ) -> Option<LinuxLayout> {
        let weights = WeightPlacement::full_offload(files.weights_bytes, files.projector_bytes);
        // The search can price several pool sizes at one slot count.
        // The layer split depends on the count and the fixed model limit.
        let mut split = None;
        let (shape, ()) = crate::capacity::plan::fit_shared(
            capacity.limit,
            maximum,
            capacity.can_grow_shared(),
            |shape| {
                let slots = shape.sequences();
                if !matches!(&split, Some((count, _)) if *count == slots) {
                    split = Some((slots, Self::for_worker(entry, files, cards, shape)?));
                }
                let (_, layout) = split.as_ref()?;
                let budget = Section::for_model(shape, true)
                    .cache_budget(weights, layout, shape.shared_pool()?)
                    .ok()?;
                if cards.used.len() != budget.free_mib.len()
                    || cards.memory_total_mib.len() != cards.used.len()
                {
                    return None;
                }
                for ((uuid, total), need) in cards
                    .used
                    .iter()
                    .zip(&cards.memory_total_mib)
                    .zip(budget.free_mib)
                {
                    if need > (*total)?
                        || cards
                            .limits
                            .as_ref()
                            .and_then(|c| c.limit_mib(uuid, *total))
                            .is_some_and(|cap| need > cap.saturating_add(budget.reserve_mib))
                    {
                        return None;
                    }
                }
                Some(())
            },
        )?;
        Some(shape)
    }
}

#[derive(Default)]
pub(super) struct Inventory {
    text: String,
    links: Vec<(String, PathBuf)>,
}

impl Inventory {
    /// Capture the exact section before any companion is appended.
    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    pub(super) fn primary_text(&self) -> String {
        debug_assert!((1..=2).contains(&self.links.len()));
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
        let projector = model.projector.as_ref().map(fs::canonicalize).transpose()?;
        if !weights.is_file()
            || projector.is_some() != needs_projector(&model.model_id)
            || projector
                .as_ref()
                .is_some_and(|file| !file.is_file() || file == &weights)
        {
            return Err(LlamaError::Invalid(if needs_projector(&model.model_id) {
                "llama.cpp requires local weights and projector"
            } else {
                "this text-only model requires local weights without a projector"
            }));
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
        let projector_file = match &projector {
            Some(path) => {
                let name = path
                    .file_name()
                    .and_then(|name| name.to_str())
                    .ok_or(LlamaError::Invalid("invalid llama.cpp projector filename"))?;
                Some((name, path.metadata()?.len()))
            }
            None => None,
        };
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
            weights: (weight_name, weights.metadata()?.len()),
            projector: projector_file,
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
        if let Some(projector) = projector {
            self.links.push((projector_link, projector));
        }
        self.text.push_str(&preset.text());
        let expected = match device {
            Some(device) => layout.expectation(device, model.placement, compute, context),
            None => placement::Expectation::one(model.placement),
        };
        let mut split = layout.split_load(compute, context);
        if let Some(load) = &mut split
            && section.worker.sequences() > 1
        {
            load.fixed_slots = Some(section.worker.sequences());
            load.host_bytes = pool.as_ref().expect("multi-slot budget").host_bytes;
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
    split_fixture(window, LinuxLayout::new(2, Layout::Fixed, cache).unwrap())
}

#[cfg(test)]
pub(super) fn split_fixture(window: u32, worker: LinuxLayout) -> PreparedModel {
    use super::tests::{fixture, private_temp, two_gpus, unreadable_gpu};

    let root = private_temp();
    let mut model = fixture(root.path());
    model.context_tokens = window;
    let devices = two_gpus(unreadable_gpu());
    let layout = model
        .validated_worker_layout(Some(&devices), worker)
        .unwrap();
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

    #[test]
    fn recurrent_state_follows_layer_one_across_an_uneven_split() {
        let first = recurrent_bytes(0..1, 0).unwrap();
        let second = recurrent_bytes(1..20, 5).unwrap();
        let third = recurrent_bytes(20..40, 5).unwrap();
        assert_eq!(first, 2_195_456);
        assert_eq!(first + second, 33_226_752);
        assert_eq!(third, 32_931_840);
        assert_eq!(first + second + third, recurrent_bytes(0..40, 10).unwrap());
        assert!(recurrent_bytes(0..1, 2).is_err());
    }

    #[test]
    fn large_single_card_can_stage_multiple_windows_without_splitting() {
        let temp = private_temp();
        let mut model = fixture(temp.path());
        model.context_tokens = 262_144;
        let devices = device(unreadable_gpu());
        let layout = model.validated_layout(Some(&devices)).unwrap();
        let worker = LinuxLayout::shared(4, KvCache::F16, 528_384).unwrap();
        let staged = Inventory::default()
            .add_section(
                &model,
                Some(&devices),
                &layout,
                Section::for_model(worker, true),
            )
            .unwrap();
        assert!(staged.split.is_none());
        let pool = staged.pool.unwrap();
        assert_eq!(pool.worker, worker);
        assert_eq!(pool.physical_tokens, 528_384);
        assert_eq!(pool.context_bytes, [66_158_592 * 4 + 25_600u64 * 528_384]);
        assert_eq!(pool.free_mib.len(), 1);
        assert!(pool.free_mib[0] > 24_564 && pool.free_mib[0] < 48 * 1024);
    }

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
                let digest = capacity_digest_for(entry.id, text, model.placement, 2, section);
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
    fn unified_slots_stage_and_price_one_physical_pool_across_four_chats() {
        let temp = private_temp();
        let mut model = fixture(temp.path());
        model.context_tokens = 262_144;
        model.output_tokens = 32_768;
        let devices = two_gpus(unreadable_gpu());
        let layout = model.validated_layout(Some(&devices)).unwrap();
        let mut keys = BTreeSet::new();
        for tokens in [528_384, 770_048] {
            let worker = LinuxLayout::shared(4, KvCache::F16, tokens).unwrap();
            let section = Section::for_model(worker, true);
            let mut inventory = Inventory::default();
            let staged = inventory
                .add_section(&model, Some(&devices), &layout, section)
                .unwrap();
            assert!(keys.insert(staged.preset_digest));
            assert!(
                inventory
                    .text
                    .contains(&format!("ctx-size = {tokens}\npredict = 32768\n"))
            );
            assert!(
                inventory
                    .text
                    .contains("parallel = 4\ncache-ram = 0\nkv-unified = true\n")
            );
            assert!(!section.arguments(&ROUTER_ARGUMENTS).contains(&"--parallel"));
            assert_eq!(worker.margin(), 2048);
            let budget = staged.pool.unwrap();
            let split = staged.split.unwrap();
            assert_eq!(split.fixed_slots, Some(4));
            assert_eq!(budget.worker, worker);
            assert_eq!(budget.physical_tokens, u64::from(tokens));
            assert_eq!(budget.reserve_mib, 1088);
            let physical = u64::from(tokens);
            let bytes = physical * 12_800;
            assert_eq!(
                budget.context_bytes,
                [4 * 33_226_752 + bytes, 4 * 32_931_840 + bytes]
            );
            assert_eq!(
                budget.need(model.context_tokens, None).context_tokens,
                262_144
            );
            assert_eq!(
                split.host_bytes,
                layout.pipeline.host_bytes(4 * physical)
                    + (4 * 8 * 631 * 1_048_576_u64).div_ceil(10)
            );
        }
    }

    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    #[tokio::test]
    async fn unified_split_refits_a_capped_pair_and_binds_the_staged_preset() {
        use crate::capacity::{
            ContextCapacity,
            host::{GpuChoice, GpuSetFacts},
        };
        use quip_models::catalog::{DEFAULT_MODEL_ID, catalog_entry, linux_model_files};

        let temp = private_temp();
        let (mut model, other) = pair(temp.path());
        model.context_tokens = 262_144;
        let mut devices = two_gpus(unreadable_gpu());
        let first = devices.gpus[0].uuid.clone();
        let second = devices.gpus[1].uuid.clone();
        let choice =
            GpuChoice::budgets(BTreeMap::from([(first.clone(), 100), (second.clone(), 58)]));
        devices.gpus[1].limit_mib = choice.limit_mib(&second, Some(24_564));
        let cards = GpuSetFacts {
            listed: 2,
            used: vec![first, second],
            memory_total_mib: vec![Some(24_564); 2],
            limits: Some(choice),
            ..Default::default()
        };
        let entry = catalog_entry(DEFAULT_MODEL_ID).unwrap();
        let files = linux_model_files(entry);
        let worker = GpuLayout::packing(
            entry,
            files,
            &cards,
            &ContextCapacity::configured(262_144),
            model.model_limit,
        )
        .unwrap();
        assert_eq!(
            worker,
            LinuxLayout::shared(4, KvCache::F16, 528_384).unwrap()
        );

        // Pricing the ordinary split at four sequences exceeds the cap.
        let ordinary = model.validated_layout(Some(&devices)).unwrap();
        assert_eq!(ordinary.counts, [26, 16]);
        let old = Section::for_model(worker, true)
            .cache_budget(model.placement, &ordinary, worker.shared_pool().unwrap())
            .unwrap();
        assert!(old.free_mib[1] - old.reserve_mib > devices.gpus[1].limit_mib.unwrap());

        let planned = GpuLayout::for_worker(entry, files, &cards, worker).unwrap();
        assert_eq!(planned.counts, [27, 15]);
        assert_eq!(planned.static_ceiling(), Some(536_576));
        assert_eq!(
            planned,
            model
                .validated_worker_layout(Some(&devices), worker)
                .unwrap()
        );
        assert_ne!(
            capacity_preset_digest(entry.id, files, &planned, worker),
            capacity_preset_digest(entry.id, files, &ordinary, worker),
        );
        let (key, free, _) = model.shared_fit_on(worker, &devices).unwrap();
        assert_eq!(free, [23_894, 15_100]);
        let staged = model
            .prepare_inventory(Some(&devices), from_ref(&other), worker)
            .await
            .unwrap();
        assert_eq!(staged.primary_digest, key);
        assert_eq!(staged.pool.unwrap().free_mib, free);
        let text = fs::read_to_string(model.working_directory.join("models.ini")).unwrap();
        let (primary, companion) = text.split_once("[qwen4-standard]").unwrap();
        assert!(primary.contains("tensor-split = 27,15\n"));
        assert!(companion.contains("tensor-split = 26,16\n"));

        // Keep the mixed reserve outside the cap, including at the exact
        // boundary. Reconstructing a smaller budget cannot reuse this fit.
        devices.gpus[1].limit_mib = Some(14_012);
        assert_eq!(
            model
                .worker_layout(Some(&devices), worker)
                .unwrap()
                .static_ceiling(),
            Some(528_384)
        );
        assert!(model.shared_fit_on(worker, &devices).is_ok());
        devices.gpus[1].limit_mib = Some(14_011);
        assert!(model.shared_fit_on(worker, &devices).is_err());
        devices.gpus[1].limit_mib = None;
        devices.gpus[1].qualified = false;
        assert!(model.shared_fit_on(worker, &devices).is_err());
    }

    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    #[tokio::test]
    async fn unified_forecast_matches_the_actual_staged_primary_and_honors_each_gpu_cap() {
        let temp = private_temp();
        let (mut model, other) = pair(temp.path());
        model.context_tokens = 262_144;
        let worker = LinuxLayout::shared(4, KvCache::F16, 528_384).unwrap();
        let mut devices = two_gpus(unreadable_gpu());
        let (key, free, host) = model.shared_fit_on(worker, &devices).unwrap();
        assert!(
            fs::read_dir(&model.working_directory)
                .unwrap()
                .next()
                .is_none()
        );
        let staged = model
            .prepare_inventory(Some(&devices), from_ref(&other), worker)
            .await
            .unwrap();
        assert_eq!(staged.primary_digest, key);
        assert_eq!(staged.split.unwrap().host_bytes, host);
        let budget = staged.pool.unwrap();
        assert_eq!(budget.free_mib, free);
        assert!(staged.others[0].pool.is_none());
        for (index, need) in free.iter().enumerate() {
            let cap = *need - budget.reserve_mib;
            devices.gpus[index].limit_mib = Some(cap - 1);
            // The split can move layers off the constrained card. If
            // that works the new budget must still honor the reduced cap.
            if let Ok((new_key, repriced, _)) = model.shared_fit_on(worker, &devices) {
                assert_ne!(new_key, key);
                assert!(repriced[index] < *need);
            }
            devices.gpus[index].limit_mib = Some(1);
            assert!(model.shared_fit_on(worker, &devices).is_err());
            devices.gpus[index].limit_mib = None;
        }
    }

    #[tokio::test]
    async fn single_card_shared_primary_keeps_its_ordinary_companion() {
        let temp = private_temp();
        let (mut model, other) = pair(temp.path());
        model.context_tokens = 65_536;
        let devices = device(unreadable_gpu());
        let worker = LinuxLayout::shared(2, KvCache::F16, 135_168).unwrap();
        let staged = model
            .prepare_inventory(Some(&devices), from_ref(&other), worker)
            .await
            .unwrap();
        assert_eq!(staged.pool.unwrap().worker.sequences(), 2);
        assert!(staged.others[0].pool.is_none());
        let ini = fs::read_to_string(model.working_directory.join("models.ini")).unwrap();
        let (primary, companion) = ini.split_once("[qwen4-standard]").unwrap();
        assert!(primary.contains("parallel = 2\n"));
        assert!(companion.contains("parallel = 1\n"));
    }

    #[test]
    fn unified_worker_requires_a_chat_window_plus_the_safety_margin() {
        let temp = private_temp();
        let mut model = fixture(temp.path());
        let devices = two_gpus(unreadable_gpu());
        let layout = model.validated_layout(Some(&devices)).unwrap();
        let worker = LinuxLayout::shared(4, KvCache::F16, 262_144).unwrap();
        let section = Section::for_model(worker, true);
        model.context_tokens = 262_144;
        assert!(
            section
                .context(&model, Compute::FullOffload, &layout)
                .is_err()
        );
        model.context_tokens -= 2048;
        assert_eq!(
            section
                .context(&model, Compute::FullOffload, &layout)
                .unwrap(),
            262_144
        );
        assert!(
            section
                .context(&model, Compute::PartialOffload, &layout)
                .is_err()
        );
        // On unified workers only the physical cache needs alignment.
        model.context_tokens = 200_001;
        assert_eq!(
            section
                .context(&model, Compute::FullOffload, &layout)
                .unwrap(),
            262_144
        );
        for tokens in [0, 131_072, 528_385, 1_052_672] {
            assert!(LinuxLayout::shared(4, KvCache::F16, tokens).is_err());
        }
        assert!(LinuxLayout::shared(1, KvCache::F16, 528_384).is_err());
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
        second.projector =
            Some(alias.join(second.projector.as_ref().unwrap().file_name().unwrap()));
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
                model.projector.as_ref().unwrap().canonicalize().unwrap()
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
    async fn cascade_stages_without_a_projector_in_either_inventory_position() {
        use quip_models::catalog::{CASCADE_ID, catalog_entry, linux_model_files};

        let temp = private_temp();
        let (mut qwen, mut cascade) = pair(temp.path());
        let entry = catalog_entry(CASCADE_ID).unwrap();
        let files = linux_model_files(entry);
        cascade.model_id = entry.id.into();
        fs::remove_file(cascade.projector.take().unwrap()).unwrap();
        cascade.placement =
            WeightPlacement::full_offload(files.weights_bytes, files.projector_bytes);
        cascade.overhead = OverheadEstimate::find(
            entry.linux_candidate.gguf_architecture,
            entry.linux_candidate.backend_source_revision,
        );
        cascade.layer_layout = files.weights_bytes.layer_layout;
        let gpus = two_gpus(unreadable_gpu());
        let staged = qwen
            .prepare_inventory(Some(&gpus), from_ref(&cascade), LinuxLayout::default())
            .await
            .unwrap();
        let root = &qwen.working_directory;
        let ini = fs::read_to_string(root.join("models.ini")).unwrap();
        let (qwen_text, cascade_text) = ini.split_once(&format!("[{CASCADE_ID}]")).unwrap();
        assert!(qwen_text.contains("mmproj = projector.gguf\n"));
        assert!(!cascade_text.contains("mmproj"));
        assert!(
            !root
                .join(format!("projector-{CASCADE_ID}.gguf"))
                .is_symlink()
        );
        let digest = staged.others[0].preset_digest.clone();
        drop(staged);

        next_generation(temp.path(), &mut qwen, &mut cascade, "swapped");
        let swapped = cascade
            .prepare_inventory(Some(&gpus), from_ref(&qwen), LinuxLayout::default())
            .await
            .unwrap();
        let root = &cascade.working_directory;
        let ini = fs::read_to_string(root.join("models.ini")).unwrap();
        assert_eq!(ini.matches("mmproj").count(), 1);
        assert!(ini.contains("mmproj = projector-local-qwen4.gguf\n"));
        assert!(!root.join("projector.gguf").is_symlink());
        assert_eq!(swapped.preset_digest, digest);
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
        fs::write(second.projector.as_ref().unwrap(), b"changed").unwrap();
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
        second.projector = Some(second.weights.clone());
        refused(&first, &second).await;
        second.model_id = "qwen4-standard".into();
        second.projector = None;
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
