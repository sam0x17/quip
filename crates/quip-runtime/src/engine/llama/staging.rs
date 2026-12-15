//! Plan every worker before creating anything in the private generation.

use super::*;
use std::collections::BTreeSet;

#[derive(Default)]
pub(super) struct Inventory {
    text: String,
    links: Vec<(String, PathBuf)>,
}

impl Inventory {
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

    pub(super) fn add(
        &mut self,
        model: &LlamaConfig,
        device: Option<&GpuSet>,
        layout: &GpuLayout,
    ) -> Result<PreparedModel, LlamaError> {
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
        let compute = model.compute(device.is_some());
        let id = &model.model_id;
        let mut preset = PresetText::new(
            id,
            weight_name,
            model.context_tokens,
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
            // The router strips probe-only arguments before starting a worker.
            router_arguments: &ROUTER_ARGUMENTS,
            placement: model.placement,
            files: [
                (weight_name, weights.metadata()?.len()),
                (projector_name, projector.metadata()?.len()),
            ],
        }
        .digest();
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
            Some(device) => {
                layout.expectation(device, model.placement, compute, model.context_tokens)
            }
            None => placement::Expectation::one(model.placement),
        };
        Ok(PreparedModel {
            preset_digest,
            expected,
            split: layout.split_load(compute, model.context_tokens),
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
            .prepare_inventory(Some(&gpus), from_ref(&second))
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
            .prepare_inventory(Some(&gpu), from_ref(&second))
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
            .prepare_inventory(Some(&gpu), from_ref(&first))
            .await
            .unwrap();
        assert_eq!(swapped.preset_digest, other);
        assert_eq!(swapped.others[0].preset_digest, primary);
        drop(swapped);

        next_generation(root, &mut first, &mut second, "changed");
        fs::write(&second.projector, b"changed").unwrap();
        let changed = first
            .prepare_inventory(Some(&gpu), from_ref(&second))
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
                    .prepare_inventory(Some(&gpu), from_ref(other))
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
                first.prepare_inventory(None, from_ref(second)).await,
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
            first.prepare_models(None, launch, from_ref(&second)),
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
