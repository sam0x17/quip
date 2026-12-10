use super::OmlxError;
use quip_models::catalog::catalog_entry;
use rustix::fs::{Mode, OFlags, RenameFlags};
use serde_json::{Value, json};
use std::{
    fmt,
    fs::{self, File},
    io::{self, Read, Write},
    num::{NonZeroU16, NonZeroU32},
    os::unix::fs::MetadataExt,
    path::{Path, PathBuf},
};

const GIB: u64 = 1 << 30;
/// The smallest context Quip offers, as for a context pin.
const MINIMUM_CONTEXT_TOKENS: u32 = quip_agent::compaction::MINIMUM_CONTEXT_CEILING as u32;
const MINIMUM_MEMORY_GIB: u64 = 96;
const OS_RESERVE_GIB: u64 = 16;
const INSTANCE_BUDGET_GIB: u64 = 64;
const MAX_INSTANCES: u32 = 16;

const PRIVATE_DIRECTORY: Mode = Mode::from_bits_retain(0o700);
const PRIVATE_FILE: Mode = Mode::from_bits_retain(0o600);
const OPEN_DIRECTORY: OFlags = OFlags::RDONLY
    .union(OFlags::DIRECTORY)
    .union(OFlags::CLOEXEC)
    .union(OFlags::NOFOLLOW);

/// Selected Qwen catalog model and native oMLX server settings.
pub struct OmlxConfig {
    pub model_id: String,
    pub weights: PathBuf,
    pub port: NonZeroU16,
    /// Model instances, each an alias that serves one request at a time.
    pub instances: NonZeroU32,
    /// The context ceiling of every instance, from 16,384 tokens to the
    /// model's limit. The daemon stages its resolved capacity here.
    pub context_tokens: u32,
    /// Zero disables oMLX's native idle timeout.
    pub idle_timeout_seconds: u32,
}

/// Private, staged configuration for one server generation.
pub struct PreparedOmlx {
    pub(super) base: PathBuf,
    pub(super) model_directory: PathBuf,
    pub(super) aliases: Vec<String>,
    pub(super) port: NonZeroU16,
    pub(super) api_key: String,
}

impl fmt::Debug for PreparedOmlx {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("PreparedOmlx")
            .field("base", &self.base)
            .field("model_directory", &self.model_directory)
            .field("aliases", &self.aliases)
            .field("port", &self.port)
            .finish_non_exhaustive()
    }
}

impl PreparedOmlx {
    pub fn base_path(&self) -> &Path {
        &self.base
    }

    pub fn aliases(&self) -> &[String] {
        &self.aliases
    }

    pub fn port(&self) -> NonZeroU16 {
        self.port
    }
}

/// What a staged generation is for.
#[derive(Clone, Copy, Debug)]
pub(crate) enum Staging<'a> {
    /// A production server: the configured idle timeout, and oMLX's SSD
    /// cache in `cache`, or its default directory without one.
    Production { cache: Option<&'a Path> },
    /// A capacity probe's server. oMLX's idle timeout is off, so the model
    /// cannot unload between probe steps. Everything that sets what oMLX
    /// allocates matches production, so the probe measures what production
    /// admits: the memory guard, the hot cache size and the SSD cache. oMLX
    /// 0.8.5 builds its block prefix cache, the boundary snapshots of the
    /// hybrid model's recurrent layers (held in memory until written, up to
    /// 512 MB) and the post-prefill cache extraction only while the SSD cache
    /// is on, so a probe without it would measure a smaller peak than
    /// production reaches. The probe's cache is its own directory,
    /// [`PROBE_CACHE_DIRECTORY`] in the generation, with production's size
    /// limit: it never reads or evicts the production cache, and it goes
    /// with the probe's directory. A long probe prompt still writes its
    /// blocks there, as the same prompt in production would.
    Probe,
}

/// The SSD cache directory of a probe generation, inside it.
pub(crate) const PROBE_CACHE_DIRECTORY: &str = "ssd-cache";

impl OmlxConfig {
    /// Publish a fresh generation directory under an existing private state directory.
    /// The caller verifies the catalog revision's weights before staging. The
    /// instance directories point to those weights without modifying them.
    pub fn stage(&self, base: &Path, host_memory_bytes: u64) -> Result<PreparedOmlx, OmlxError> {
        self.stage_as(
            base,
            host_memory_bytes,
            Staging::Production { cache: None },
            false,
        )
    }

    pub(super) fn stage_as(
        &self,
        base: &Path,
        host_memory_bytes: u64,
        staging: Staging<'_>,
        qwen4_ple_ssd_offload: bool,
    ) -> Result<PreparedOmlx, OmlxError> {
        let model = catalog_entry(&self.model_id).ok_or(OmlxError::Invalid(
            "unknown oMLX model from the Qwen catalog",
        ))?;
        validate_preferences(self.instances, self.idle_timeout_seconds)?;
        check_capacity(self.instances, host_memory_bytes)?;
        let profile = model.mac_profile;
        if !(MINIMUM_CONTEXT_TOKENS..=profile.context_tokens).contains(&self.context_tokens) {
            return Err(OmlxError::Invalid(
                "the oMLX context must be between 16,384 tokens and the model's limit",
            ));
        }
        let output_tokens = output_tokens(profile.max_output_tokens, self.context_tokens);

        if !self.weights.is_absolute() || !base.is_absolute() {
            return Err(OmlxError::Invalid(
                "oMLX weight and generation paths must be absolute",
            ));
        }
        let weights = fs::canonicalize(&self.weights)?;
        if !weights.is_dir() || !weights.join("config.json").is_file() {
            return Err(OmlxError::Invalid(
                "the selected oMLX weights must contain config.json",
            ));
        }
        let generation_name = base.file_name().ok_or(OmlxError::Invalid(
            "oMLX requires a distinct generation directory",
        ))?;
        let parent_path = fs::canonicalize(
            base.parent()
                .ok_or(OmlxError::Invalid("oMLX requires a generation parent"))?,
        )?;
        let parent = File::from(
            rustix::fs::open(&parent_path, OPEN_DIRECTORY, Mode::empty())
                .map_err(io::Error::from)?,
        );
        let metadata = parent.metadata()?;
        if metadata.uid() != rustix::process::geteuid().as_raw() || metadata.mode() & 0o077 != 0 {
            return Err(OmlxError::Invalid(
                "the oMLX generation parent must be private and owned by the current user",
            ));
        }

        let base = parent_path.join(generation_name);
        let model_directory = base.join("models");
        let model_path = model_directory.to_str().ok_or(OmlxError::Invalid(
            "the oMLX model discovery path must be valid UTF-8",
        ))?;
        let cache = match staging {
            Staging::Production { cache } => cache.map(Path::to_path_buf),
            Staging::Probe => Some(base.join(PROBE_CACHE_DIRECTORY)),
        };
        let cache = cache
            .as_deref()
            .map(|path| {
                path.to_str()
                    .filter(|_| path.is_absolute())
                    .ok_or(OmlxError::Invalid(
                        "the oMLX cache needs an absolute UTF-8 path",
                    ))
            })
            .transpose()?;
        let mut entropy = [0_u8; 32];
        File::open("/dev/urandom")?.read_exact(&mut entropy)?;
        let api_key: String = entropy.iter().map(|byte| format!("{byte:02x}")).collect();

        // Build privately first. The published generation is immutable from the
        // installer's perspective and a concurrent stage can never overwrite it.
        let staging_name = format!(".quip-omlx-{}", quip_types::CommandId::new());
        rustix::fs::mkdirat(&parent, &staging_name, PRIVATE_DIRECTORY).map_err(io::Error::from)?;
        let result: Result<Vec<String>, OmlxError> = (|| {
            let stage = File::from(
                rustix::fs::openat(&parent, &staging_name, OPEN_DIRECTORY, Mode::empty())
                    .map_err(io::Error::from)?,
            );
            rustix::fs::mkdirat(&stage, "models", PRIVATE_DIRECTORY).map_err(io::Error::from)?;
            if matches!(staging, Staging::Probe) {
                rustix::fs::mkdirat(&stage, PROBE_CACHE_DIRECTORY, PRIVATE_DIRECTORY)
                    .map_err(io::Error::from)?;
            }
            let models = File::from(
                rustix::fs::openat(&stage, "models", OPEN_DIRECTORY, Mode::empty())
                    .map_err(io::Error::from)?,
            );

            let reasoning = profile.default_reasoning;
            let sampling = reasoning.sampling();
            let capacity = capacity_settings(&profile);
            let allocation = &capacity["model"];
            let mut options = serde_json::Map::new();
            let mut aliases = Vec::with_capacity(self.instances.get() as usize);
            for slot in 1..=self.instances.get() {
                let instance = format!("{}-instance-{slot}", model.id);
                let alias = if slot == 1 {
                    profile.model_alias.to_owned()
                } else {
                    format!("{}-{slot}", profile.model_alias)
                };
                rustix::fs::symlinkat(&weights, &models, &instance).map_err(io::Error::from)?;
                options.insert(
                    instance,
                    json!({
                        "model_alias": alias,
                        "is_default": slot == 1,
                        "is_pinned": false,
                        "ttl_seconds": null,
                        "trust_remote_code": true,
                        "max_context_window": self.context_tokens,
                        "max_tokens": output_tokens,
                        "temperature": sampling.temperature,
                        "top_p": sampling.top_p,
                        "top_k": sampling.top_k,
                        "min_p": 0.0,
                        "repetition_penalty": 1.0,
                        "mtp_enabled": allocation["mtp_enabled"],
                        "mtp_adaptive_max_depth": allocation["mtp_adaptive_max_depth"],
                        "qwen4_ple_ssd_offload": qwen4_ple_ssd_offload,
                        "turboquant_kv_enabled": allocation["turboquant_kv_enabled"],
                        "chat_template_kwargs": {"reasoning_effort": reasoning.as_str()},
                    }),
                );
                aliases.push(alias);
            }

            write_json(
                &stage,
                "model_settings.json",
                &json!({"version": 3, "models": options}),
            )?;
            let mut cache_settings = capacity["cache"].clone();
            cache_settings["ssd_cache_dir"] = json!(cache);
            let timeout = match staging {
                Staging::Production { .. } => NonZeroU32::new(self.idle_timeout_seconds),
                Staging::Probe => None,
            };
            write_json(
                &stage,
                "settings.json",
                &json!({
                    "server": {"host": "127.0.0.1", "port": self.port.get(), "log_level": "info"},
                    "model": {"model_dirs": [model_path], "model_fallback": false},
                    "scheduler": capacity["scheduler"],
                    "memory": capacity["memory"],
                    "idle_timeout": {"idle_timeout_seconds": timeout},
                    "cache": cache_settings,
                    "auth": {"api_key": api_key, "skip_api_key_verification": false, "allow_unauthenticated_inference": false},
                    "huggingface": {"hf_cache_enabled": false},
                    "sampling": {"max_context_window": self.context_tokens, "max_tokens": output_tokens},
                }),
            )?;
            models.sync_all()?;
            stage.sync_all()?;
            rustix::fs::renameat_with(
                &parent,
                &staging_name,
                &parent,
                generation_name,
                RenameFlags::NOREPLACE,
            )
            .map_err(io::Error::from)?;
            parent.sync_all()?;
            Ok(aliases)
        })();
        if result.is_err() {
            let _ = fs::remove_dir_all(parent_path.join(staging_name));
        }
        Ok(PreparedOmlx {
            aliases: result?,
            base,
            model_directory,
            port: self.port,
            api_key,
        })
    }
}

/// The output limit staged with a context ceiling: the model's output limit,
/// at most an eighth of the context, which is what a request at that
/// ceiling reserves for output.
pub(crate) fn output_tokens(max_output_tokens: u32, context_tokens: u32) -> u32 {
    max_output_tokens.min(context_tokens / 8).max(1)
}

/// Launch settings that change what oMLX allocates, apart from the context
/// and output limits, which the capacity receipt decides: the scheduler, the
/// memory guard, the caches, and each model's MTP and KV quantization. The
/// stager writes these values, so the capacity digest follows any change.
fn capacity_settings(profile: &quip_models::catalog::MacProfile) -> Value {
    json!({
        "scheduler": {"max_concurrent_requests": profile.inference_slots, "prefill_priority": "context"},
        "memory": {"prefill_memory_guard": true, "memory_guard_tier": "aggressive"},
        "cache": {"enabled": true, "hot_cache_max_size": "0", "ssd_cache_max_size": "64GB"},
        "model": {"mtp_enabled": profile.mtp_enabled, "mtp_adaptive_max_depth": 3, "turboquant_kv_enabled": false},
    })
}

/// A digest of [`capacity_settings`] and the per-image token limit, for the
/// capacity profile's backend revision.
pub(crate) fn capacity_preset_digest(entry: &quip_models::catalog::CatalogEntry) -> String {
    let images = quip_models::vision::ImageTokenProfile::Qwen4Omlx
        .unknown_image_tokens()
        .to_string();
    crate::capacity::digest(&[
        "quip-omlx-capacity-preset-v1",
        &capacity_settings(&entry.mac_profile).to_string(),
        &images,
    ])
}

pub(crate) fn validate_preferences(
    instances: NonZeroU32,
    idle_timeout_seconds: u32,
) -> Result<(), OmlxError> {
    if idle_timeout_seconds != 0 && !(60..=31_536_000).contains(&idle_timeout_seconds) {
        return Err(OmlxError::Invalid(
            "the oMLX idle timeout must be zero or 60 through 31536000 seconds",
        ));
    }
    if instances.get() > MAX_INSTANCES {
        return Err(OmlxError::Invalid(
            "oMLX supports up to 16 configured instances",
        ));
    }
    Ok(())
}

pub(super) fn check_capacity(
    instances: NonZeroU32,
    host_memory_bytes: u64,
) -> Result<(), OmlxError> {
    if instances.get() > maximum_instances_for_memory(host_memory_bytes) {
        return Err(OmlxError::Invalid(
            "the oMLX configuration requires at least 96 GiB RAM, including a 16 GiB OS reserve and 64 GiB per instance",
        ));
    }
    Ok(())
}

/// The most instances `host_memory_bytes` of unified memory allow: a 16 GiB
/// OS reserve and 64 GiB per instance, at most 16, and none below 96 GiB.
pub fn maximum_instances_for_memory(host_memory_bytes: u64) -> u32 {
    let gib = host_memory_bytes / GIB;
    if gib < MINIMUM_MEMORY_GIB {
        return 0;
    }
    ((gib - OS_RESERVE_GIB) / INSTANCE_BUDGET_GIB).min(u64::from(MAX_INSTANCES)) as u32
}

fn write_json(parent: &File, name: &str, value: &Value) -> Result<(), OmlxError> {
    let mut file = File::from(
        rustix::fs::openat(
            parent,
            name,
            OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::CLOEXEC | OFlags::NOFOLLOW,
            PRIVATE_FILE,
        )
        .map_err(io::Error::from)?,
    );
    serde_json::to_writer_pretty(&mut file, value)?;
    file.write_all(b"\n")?;
    file.sync_all()?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use quip_models::catalog::DEFAULT_MODEL_ID;
    use std::os::unix::fs::{DirBuilderExt, PermissionsExt, symlink};

    fn private_state(root: &Path) -> PathBuf {
        let state = root.join("engine generations");
        fs::DirBuilder::new().mode(0o700).create(&state).unwrap();
        state
    }

    fn fixture(root: &Path) -> OmlxConfig {
        let weights = root.join("downloaded Qwen weights");
        fs::create_dir(&weights).unwrap();
        fs::write(weights.join("config.json"), b"{}\n").unwrap();
        OmlxConfig {
            model_id: DEFAULT_MODEL_ID.into(),
            weights,
            port: NonZeroU16::new(8200).unwrap(),
            instances: NonZeroU32::new(1).unwrap(),
            context_tokens: 1_048_576,
            idle_timeout_seconds: 900,
        }
    }

    fn read_json(path: PathBuf) -> Value {
        serde_json::from_reader(File::open(path).unwrap()).unwrap()
    }

    #[test]
    fn staged_instances_share_weights_and_preserve_the_pinned_profile() {
        let root = tempfile::tempdir().unwrap();
        let state = private_state(root.path());
        let mut config = fixture(root.path());
        config.instances = NonZeroU32::new(3).unwrap();
        let weights = fs::canonicalize(&config.weights).unwrap();
        // Existing installations and Hugging Face caches can expose aliases.
        config.weights = root.path().join("existing cache link");
        symlink(&weights, &config.weights).unwrap();

        let prepared = config.stage(&state.join("first"), 256 * GIB).unwrap();
        assert_eq!(prepared.port(), config.port);
        assert_eq!(
            prepared.aliases(),
            ["local-qwen4", "local-qwen4-2", "local-qwen4-3"]
        );
        assert_eq!(
            fs::metadata(prepared.base_path())
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o700
        );
        assert_eq!(
            fs::metadata(&prepared.model_directory)
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o700
        );
        assert_eq!(fs::read_dir(&prepared.model_directory).unwrap().count(), 3);
        for name in ["model_settings.json", "settings.json"] {
            assert_eq!(
                fs::metadata(prepared.base.join(name)).unwrap().mode() & 0o777,
                0o600
            );
        }

        let settings = read_json(prepared.base.join("settings.json"));
        assert_eq!(settings["server"]["host"], "127.0.0.1");
        assert_eq!(settings["server"]["port"], 8200);
        assert_eq!(
            settings["model"]["model_dirs"],
            json!([prepared.model_directory])
        );
        assert_eq!(settings["model"]["model_fallback"], false);
        assert_eq!(settings["auth"]["api_key"], prepared.api_key);
        assert_eq!(settings["auth"]["skip_api_key_verification"], false);
        assert_eq!(settings["auth"]["allow_unauthenticated_inference"], false);
        assert_eq!(settings["idle_timeout"]["idle_timeout_seconds"], 900);
        assert_eq!(settings["memory"]["prefill_memory_guard"], true);
        assert_eq!(settings["memory"]["memory_guard_tier"], "aggressive");
        assert_eq!(settings["scheduler"]["max_concurrent_requests"], 1);
        assert_eq!(settings["cache"]["ssd_cache_max_size"], "64GB");
        assert_eq!(settings["huggingface"]["hf_cache_enabled"], false);
        assert!(!format!("{prepared:?}").contains(&prepared.api_key));

        let settings = read_json(prepared.base.join("model_settings.json"));
        assert_eq!(settings["version"], 3);
        for (index, alias) in prepared.aliases().iter().enumerate() {
            let id = format!("{}-instance-{}", config.model_id, index + 1);
            assert_eq!(
                fs::read_link(prepared.model_directory.join(&id)).unwrap(),
                weights
            );
            let slot = &settings["models"][id];
            assert_eq!(slot["model_alias"], *alias);
            assert_eq!(slot["is_default"], index == 0);
            assert_eq!(slot["is_pinned"], false);
            assert!(slot["ttl_seconds"].is_null());
            assert_eq!(slot["max_context_window"], 1_048_576);
            assert_eq!(slot["max_tokens"], 32_768);
            assert_eq!(slot["mtp_enabled"], false);
            assert_eq!(slot["qwen4_ple_ssd_offload"], false);
            assert_eq!(slot["chat_template_kwargs"]["reasoning_effort"], "high");
        }
        assert_eq!(fs::read(weights.join("config.json")).unwrap(), b"{}\n");
    }

    #[test]
    fn the_capacity_digest_covers_the_staged_allocation_settings() {
        let root = tempfile::tempdir().unwrap();
        let state = private_state(root.path());
        let prepared = fixture(root.path())
            .stage(&state.join("digest"), 256 * GIB)
            .unwrap();
        let entry = catalog_entry(DEFAULT_MODEL_ID).unwrap();
        let capacity = capacity_settings(&entry.mac_profile);

        // The stager writes exactly the digested values, in the same order.
        let settings = read_json(prepared.base.join("settings.json"));
        assert_eq!(settings["scheduler"], capacity["scheduler"]);
        assert_eq!(settings["memory"], capacity["memory"]);
        let mut cache = settings["cache"].clone();
        let cache = cache.as_object_mut().unwrap();
        assert!(cache.shift_remove("ssd_cache_dir").is_some());
        assert_eq!(Value::Object(cache.clone()), capacity["cache"]);
        let keys: Vec<&str> = settings["cache"]
            .as_object()
            .unwrap()
            .keys()
            .map(String::as_str)
            .collect();
        assert_eq!(
            keys,
            [
                "enabled",
                "hot_cache_max_size",
                "ssd_cache_max_size",
                "ssd_cache_dir"
            ]
        );
        let models = read_json(prepared.base.join("model_settings.json"));
        let slot = models["models"]
            .as_object()
            .unwrap()
            .values()
            .next()
            .unwrap();
        for (key, value) in capacity["model"].as_object().unwrap() {
            assert_eq!(&slot[key], value, "{key}");
        }

        // A change here invalidates every Mac receipt.
        let digest = capacity_preset_digest(entry);
        assert_eq!(
            digest,
            "sha256:57e043fb19a9a7cbf67d492982cf742801049832992908cc569a85cfe32af181"
        );
        // The context and output limits are not digested.
        let mut limits = *entry;
        limits.mac_profile.context_tokens = 65_536;
        limits.mac_profile.max_output_tokens = 4_096;
        assert_eq!(capacity_preset_digest(&limits), digest);
        let mut slots = *entry;
        slots.mac_profile.inference_slots = 2;
        let mut mtp = *entry;
        mtp.mac_profile.mtp_enabled = true;
        for changed in [slots, mtp] {
            assert_ne!(capacity_preset_digest(&changed), digest);
        }
    }

    #[test]
    fn every_instance_and_the_sampling_defaults_stage_the_given_context() {
        let root = tempfile::tempdir().unwrap();
        let state = private_state(root.path());
        let mut config = fixture(root.path());
        config.instances = NonZeroU32::new(2).unwrap();
        for (name, context, output) in [
            ("measured", 524_288, 32_768),
            ("small", 131_072, 16_384),
            ("floor", 16_384, 2_048),
        ] {
            config.context_tokens = context;
            let prepared = config.stage(&state.join(name), 256 * GIB).unwrap();
            let models = read_json(prepared.base.join("model_settings.json"));
            let models = models["models"].as_object().unwrap();
            assert_eq!(models.len(), 2);
            for model in models.values() {
                assert_eq!(model["max_context_window"], context, "{name}");
                assert_eq!(model["max_tokens"], output, "{name}");
            }
            let settings = read_json(prepared.base.join("settings.json"));
            assert_eq!(settings["sampling"]["max_context_window"], context);
            assert_eq!(settings["sampling"]["max_tokens"], output);
            // oMLX applies the scheduler's limit to each model entry, so
            // every alias serves one request at a time.
            assert_eq!(settings["scheduler"]["max_concurrent_requests"], 1);
        }
        for context in [16_383, 1_048_577] {
            config.context_tokens = context;
            assert!(matches!(
                config.stage(&state.join(format!("refused-{context}")), 256 * GIB),
                Err(OmlxError::Invalid(_))
            ));
        }
    }

    #[test]
    fn stages_ple_offload_for_each_instance_when_enabled() {
        let root = tempfile::tempdir().unwrap();
        let state = private_state(root.path());
        let mut config = fixture(root.path());
        config.instances = NonZeroU32::new(2).unwrap();
        let prepared = config
            .stage_as(
                &state.join("offload"),
                256 * GIB,
                Staging::Production { cache: None },
                true,
            )
            .unwrap();
        let settings = read_json(prepared.base.join("model_settings.json"));
        let models = settings["models"].as_object().unwrap();
        assert_eq!(models.len(), 2);
        for model in models.values() {
            assert_eq!(model["qwen4_ple_ssd_offload"], true);
            assert_eq!(model["max_context_window"], 1_048_576);
        }
    }

    #[test]
    fn refuses_invalid_profiles_and_untrusted_generation_destinations() {
        let root = tempfile::tempdir().unwrap();
        let state = private_state(root.path());
        let base = state.join("first");
        let mut config = fixture(root.path());
        for bytes in [0, 96 * GIB - 1] {
            assert!(matches!(
                config.stage(&base, bytes),
                Err(OmlxError::Invalid(_))
            ));
        }
        config.instances = NonZeroU32::new(2).unwrap();
        assert!(matches!(
            config.stage(&base, 128 * GIB),
            Err(OmlxError::Invalid(_))
        ));
        config.instances = NonZeroU32::new(1).unwrap();
        config.idle_timeout_seconds = 59;
        assert!(matches!(
            config.stage(&base, 96 * GIB),
            Err(OmlxError::Invalid(_))
        ));
        config.idle_timeout_seconds = 60;
        config.model_id = "../foreign-model".into();
        assert!(matches!(
            config.stage(&base, 96 * GIB),
            Err(OmlxError::Invalid(_))
        ));
        config.model_id = DEFAULT_MODEL_ID.into();
        assert!(matches!(
            config.stage(Path::new("first"), 96 * GIB),
            Err(OmlxError::Invalid(_))
        ));
        let public = root.path().join("public");
        fs::create_dir(&public).unwrap();
        fs::set_permissions(&public, fs::Permissions::from_mode(0o755)).unwrap();
        assert!(matches!(
            config.stage(&public.join("first"), 96 * GIB),
            Err(OmlxError::Invalid(_))
        ));
        fs::remove_file(config.weights.join("config.json")).unwrap();
        assert!(matches!(
            config.stage(&base, 96 * GIB),
            Err(OmlxError::Invalid(_))
        ));
        assert!(fs::read_dir(state).unwrap().next().is_none());
        assert!(fs::read_dir(public).unwrap().next().is_none());
    }

    #[test]
    fn a_probe_generation_never_idles_and_keeps_production_s_guard_and_caches_in_its_own_directory()
    {
        let root = tempfile::tempdir().unwrap();
        let state = private_state(root.path());
        let cache = root.path().join("production cache");
        let mut config = fixture(root.path());
        config.context_tokens = 524_288;
        let production = config
            .stage_as(
                &state.join("production"),
                128 * GIB,
                Staging::Production {
                    cache: Some(&cache),
                },
                true,
            )
            .unwrap();
        let probe = config
            .stage_as(&state.join("probe"), 128 * GIB, Staging::Probe, true)
            .unwrap();
        let production_settings = read_json(production.base.join("settings.json"));
        let probe_settings = read_json(probe.base.join("settings.json"));

        assert_eq!(
            production_settings["idle_timeout"]["idle_timeout_seconds"],
            900
        );
        assert!(probe_settings["idle_timeout"]["idle_timeout_seconds"].is_null());
        assert_eq!(production_settings["cache"]["enabled"], true);
        assert_eq!(
            production_settings["cache"]["ssd_cache_dir"],
            cache.to_str().unwrap()
        );
        // The probe's SSD cache is on with production's limits, in a private
        // directory of its own generation.
        let probe_cache = probe.base.join(PROBE_CACHE_DIRECTORY);
        assert_eq!(
            probe_settings["cache"],
            json!({
                "enabled": true,
                "hot_cache_max_size": "0",
                "ssd_cache_max_size": "64GB",
                "ssd_cache_dir": probe_cache.to_str().unwrap(),
            })
        );
        let metadata = fs::symlink_metadata(&probe_cache).unwrap();
        assert!(metadata.is_dir());
        assert_eq!(metadata.permissions().mode() & 0o777, 0o700);
        assert!(fs::read_dir(&probe_cache).unwrap().next().is_none());
        let mut production_cache = production_settings["cache"].clone();
        production_cache["ssd_cache_dir"] = probe_settings["cache"]["ssd_cache_dir"].clone();
        assert_eq!(probe_settings["cache"], production_cache);
        assert!(!production.base.join(PROBE_CACHE_DIRECTORY).exists());
        // The guard, the scheduler, the context and every model setting are
        // production's.
        assert_eq!(
            probe_settings["memory"],
            json!({"prefill_memory_guard": true, "memory_guard_tier": "aggressive"})
        );
        for key in ["memory", "scheduler", "sampling", "huggingface"] {
            assert_eq!(probe_settings[key], production_settings[key], "{key}");
        }
        assert_eq!(probe_settings["sampling"]["max_context_window"], 524_288);
        assert_eq!(
            read_json(probe.base.join("model_settings.json"))["models"],
            read_json(production.base.join("model_settings.json"))["models"]
        );
        // Each generation has its own key.
        assert_ne!(probe.api_key, production.api_key);
        assert_eq!(
            probe_settings["auth"]["api_key"].as_str(),
            Some(probe.api_key.as_str())
        );
    }

    #[test]
    fn disabled_idle_is_null_and_staging_never_replaces_a_generation() {
        let root = tempfile::tempdir().unwrap();
        let state = private_state(root.path());
        let mut config = fixture(root.path());
        config.model_id = "qwen4-standard".into();
        config.idle_timeout_seconds = 0;
        let base = state.join("first");
        let first = config.stage(&base, 96 * GIB).unwrap();
        let settings = read_json(first.base.join("settings.json"));
        assert!(settings["idle_timeout"]["idle_timeout_seconds"].is_null());
        assert!(
            first
                .model_directory
                .join("qwen4-standard-instance-1")
                .exists()
        );

        assert!(
            matches!(config.stage(&base, 96 * GIB), Err(OmlxError::Io(error)) if error.kind() == io::ErrorKind::AlreadyExists)
        );
        assert_eq!(read_json(first.base.join("settings.json")), settings);
        let second = config.stage(&state.join("second"), 96 * GIB).unwrap();
        assert_ne!(first.api_key, second.api_key);
        assert_eq!(fs::read_dir(state).unwrap().count(), 2);
    }
}
