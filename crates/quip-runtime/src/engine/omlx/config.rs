use super::OmlxError;
use crate::{
    capacity::plan::{InstanceCost, instances::mac_budget_with_reserve},
    settings::ManagedOmlxSettings,
};
use quip_models::catalog::{
    CASCADE_FAMILY, CatalogEntry, MAC_DFLASH_BYTES, MUSE_FAMILY, NANO_FAMILY, QWEN4_FAMILY,
    catalog_entry, mac_dflash, mac_remote_code_pins,
};
use rustix::fs::{Mode, OFlags, RenameFlags};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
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
const DEFAULT_RESERVE: u8 = ManagedOmlxSettings::DEFAULT_OS_RESERVE_PERCENT;
const INSTANCE_BUDGET_GIB: u64 = 64;
const MAX_INSTANCES: u32 = 16;

const PRIVATE_DIRECTORY: Mode = Mode::from_bits_retain(0o700);
const PRIVATE_FILE: Mode = Mode::from_bits_retain(0o600);
const OPEN_DIRECTORY: OFlags = OFlags::RDONLY
    .union(OFlags::DIRECTORY)
    .union(OFlags::CLOEXEC)
    .union(OFlags::NOFOLLOW);

/// Selected catalog model and native oMLX server settings.
pub struct OmlxConfig {
    pub model_id: String,
    pub weights: PathBuf,
    pub port: NonZeroU16,
    /// Model instances. Each alias serves one request unless rows were validated.
    pub instances: NonZeroU32,
    /// The context ceiling of every instance, from 16,384 tokens to the
    /// model's limit. The daemon stages its resolved capacity here.
    pub context_tokens: u32,
    /// Zero disables oMLX's native idle timeout.
    pub idle_timeout_seconds: u32,
    /// The other installed catalog models a production generation serves
    /// beside `model_id`, which stays the default. Each gets one instance.
    /// A probe stages none.
    pub others: Vec<OmlxModel>,
}

/// Another installed catalog model a generation stages beside the
/// configured one: one instance with its own context ceiling, serving the
/// alias `local-<id>`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OmlxModel {
    pub model_id: String,
    /// The model's verified weights directory.
    pub weights: PathBuf,
    /// From 16,384 tokens to the model's limit.
    pub context_tokens: u32,
}

/// The alias prefix of a model that is not the generation's default. The
/// default keeps its profile's alias, so a generation of one model stages
/// what it always did.
pub(crate) const OTHER_ALIAS_PREFIX: &str = "local-";

/// The server has one scheduler and one memory guard. Context limits
/// follow the alias order, including every instance of a model.
#[derive(Clone)]
pub(super) struct LaunchLimits {
    pub(super) scheduler: u32,
    pub(super) budget: u64,
    pub(super) windows: Vec<u32>,
}

/// Private, staged configuration for one server generation.
pub struct PreparedOmlx {
    pub(super) base: PathBuf,
    pub(super) model_directory: PathBuf,
    pub(super) aliases: Vec<String>,
    /// The catalog model each alias serves, in the same order.
    pub(super) models: Vec<String>,
    /// The instance directory under `models` of each alias, which oMLX
    /// names the model by in its admin routes, in the same order.
    pub(super) directories: Vec<String>,
    pub(super) draft: DraftState,
    pub(super) limits: LaunchLimits,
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

    /// The catalog model each alias serves.
    pub fn models(&self) -> &[String] {
        &self.models
    }

    pub fn port(&self) -> NonZeroU16 {
        self.port
    }
}

/// The repository Python oMLX may run for one model: each file the catalog
/// reviewed for it, with the length and SHA-256 its snapshot pins. Staging
/// lets oMLX run the model's repository code only while every one of these
/// files in its weights directory still hashes to its pin, so the flag
/// follows the catalog's identity, never a setting.
#[derive(Clone, Debug)]
pub(crate) struct ReviewedCode {
    model: &'static str,
    files: Vec<ReviewedFile>,
}

#[derive(Clone, Debug)]
struct ReviewedFile {
    /// A file directly in the weights directory.
    path: String,
    size: u64,
    /// Lowercase hex.
    sha256: String,
}

/// The longest reviewed file Quip hashes: far more than any reviewed
/// tokenizer source, so a file grown out of all proportion is refused
/// without reading it.
const MAX_REVIEWED_FILE_BYTES: u64 = 16 << 20;

impl ReviewedCode {
    /// The code the catalog reviewed for `entry`, as the embedded snapshot
    /// of its Mac revision pins it.
    pub(crate) fn of(entry: &'static CatalogEntry) -> Result<Self, OmlxError> {
        let pins = mac_remote_code_pins(entry).map_err(|_| {
            OmlxError::Invalid("the oMLX model's reviewed remote code is not pinned")
        })?;
        Ok(Self {
            model: entry.id,
            files: pins
                .into_iter()
                .map(|pin| ReviewedFile {
                    path: pin.path.to_owned(),
                    size: pin.size,
                    sha256: pin.sha256.to_owned(),
                })
                .collect(),
        })
    }

    /// Sparse test weights start with zero-filled files of the pinned
    /// lengths. Keep that reference even if a test edits a file later.
    #[cfg(all(test, target_os = "macos", target_arch = "aarch64"))]
    pub(super) fn sparse_fixture(entry: &'static CatalogEntry) -> Result<Self, OmlxError> {
        let mut reviewed = Self::of(entry)?;
        for file in &mut reviewed.files {
            assert!(file.size <= MAX_REVIEWED_FILE_BYTES);
            file.sha256 = hex(&Sha256::digest(vec![0_u8; file.size as usize]));
        }
        Ok(reviewed)
    }

    /// The code in `weights` as it is now, standing in for the catalog's
    /// pins, for tests whose weights are stand-ins.
    #[cfg(test)]
    pub(crate) fn fixture(entry: &'static CatalogEntry, weights: &Path) -> Self {
        Self {
            model: entry.id,
            files: entry
                .mac_remote_code
                .iter()
                .map(|path| {
                    let bytes = fs::read(weights.join(path)).unwrap();
                    ReviewedFile {
                        path: (*path).to_owned(),
                        size: bytes.len() as u64,
                        sha256: hex(&Sha256::digest(&bytes)),
                    }
                })
                .collect(),
        }
    }

    /// Refuse `weights` when a reviewed file there no longer hashes to its
    /// pin, as staging would.
    pub(crate) fn check(&self, weights: &Path) -> Result<(), OmlxError> {
        self.trusted(weights).map(drop)
    }

    /// Whether oMLX may run the model's repository code from `weights`:
    /// `false` when the catalog reviewed none for it, `true` when every
    /// reviewed file there is a regular file that hashes to its pin. A file
    /// that is missing, a link, of another length or another digest refuses
    /// staging with the state that says how to repair it.
    fn trusted(&self, weights: &Path) -> Result<bool, OmlxError> {
        if self.files.is_empty() {
            return Ok(false);
        }
        let directory = File::from(
            rustix::fs::open(weights, OPEN_DIRECTORY, Mode::empty()).map_err(io::Error::from)?,
        );
        for file in &self.files {
            if !file.matches(&directory)? {
                return Err(OmlxError::ReviewedCodeChanged { model: self.model });
            }
        }
        Ok(true)
    }
}

impl ReviewedFile {
    /// Whether the file in `directory` is a regular file of the pinned
    /// length whose bytes hash to the pin. Only an unreadable directory or
    /// file is an error; anything else that differs is a mismatch.
    fn matches(&self, directory: &File) -> Result<bool, OmlxError> {
        if self.path.contains('/') || self.size > MAX_REVIEWED_FILE_BYTES {
            return Err(OmlxError::Invalid(
                "a reviewed remote-code file must sit directly in the model directory",
            ));
        }
        let file = match rustix::fs::openat(
            directory,
            self.path.as_str(),
            OFlags::RDONLY | OFlags::CLOEXEC | OFlags::NOFOLLOW | OFlags::NONBLOCK,
            Mode::empty(),
        ) {
            Ok(file) => File::from(file),
            Err(rustix::io::Errno::NOENT | rustix::io::Errno::LOOP) => return Ok(false),
            Err(error) => return Err(io::Error::from(error).into()),
        };
        let metadata = file.metadata()?;
        if !metadata.is_file() || metadata.len() != self.size {
            return Ok(false);
        }
        // One byte past the pin shows a file that grew since its length was
        // read.
        let mut bytes = Vec::with_capacity(self.size as usize + 1);
        file.take(self.size + 1).read_to_end(&mut bytes)?;
        Ok(bytes.len() as u64 == self.size && hex(&Sha256::digest(&bytes)) == self.sha256)
    }
}

fn hex(digest: &[u8]) -> String {
    digest.iter().map(|byte| format!("{byte:02x}")).collect()
}

/// What staging writes for one model: its weights, its instances and their
/// limits, and whether oMLX may run its reviewed repository code.
struct StagedModel<'a> {
    entry: &'a CatalogEntry,
    /// The generation's default model, which serves its profile's alias
    /// and whose first instance is oMLX's default.
    default: bool,
    instances: NonZeroU32,
    context_tokens: u32,
    output_tokens: u32,
    qwen4_ple_ssd_offload: bool,
    trust_remote_code: bool,
}

/// One instance of a staged model: its directory under `models`, the
/// alias it serves and its `model_settings.json` entry.
struct StagedInstance {
    directory: String,
    alias: String,
    settings: Value,
}

impl StagedModel<'_> {
    /// The alias of the model's first instance: the profile's for the
    /// generation's default, `local-<id>` for any other model.
    fn alias(&self) -> String {
        if self.default {
            self.entry.mac_profile.model_alias.to_owned()
        } else {
            format!("{OTHER_ALIAS_PREFIX}{}", self.entry.id)
        }
    }

    /// Production loads one catalog model at a time. All of that model's
    /// copies can be busy, each with its own drafter. Keep the full context
    /// and the process guard unchanged. Allow an extra GiB per copy for
    /// the drafter's 2,048-token ring and verification buffers.
    fn fits_dflash(&self, budget: u64) -> bool {
        let target = InstanceCost::mac_estimate(self.entry.id);
        let bytes = target
            .resident_bytes
            .saturating_add(
                target
                    .bytes_per_token
                    .saturating_mul(u64::from(self.context_tokens)),
            )
            .saturating_add(MAC_DFLASH_BYTES)
            .saturating_add(GIB);
        bytes.saturating_mul(u64::from(self.instances.get())) <= budget
    }

    /// Each instance of the model, the first serving [`Self::alias`] and,
    /// for the generation's default model, being oMLX's default. Every
    /// instance shares the model's settings, sampled at its default
    /// reasoning level.
    fn instances(&self) -> Vec<StagedInstance> {
        let profile = self.entry.mac_profile;
        let reasoning = profile.default_reasoning;
        // Keep template and sampling defaults overridable per request. Zero
        // disables top-k in oMLX. Muse ships generation_config.json, while
        // Nano's recommended sampler uses min-p instead of a top-k cut.
        let mut sampling = reasoning.sampling();
        let mut min_p = 0.0;
        let effort = reasoning.as_str();
        let kwargs = match self.entry.family {
            CASCADE_FAMILY => {
                sampling.top_k = Some(0);
                json!({"enable_thinking": true})
            }
            MUSE_FAMILY => {
                sampling.top_k = Some(64);
                json!({"reasoning_effort": effort})
            }
            NANO_FAMILY => {
                sampling.top_p = 1.0;
                sampling.top_k = Some(0);
                min_p = 0.005;
                let effort = if effort == "xhigh" { "max" } else { effort };
                json!({"reasoning_effort": effort})
            }
            _ => json!({"reasoning_effort": effort}),
        };
        let capacity = capacity_settings(&profile);
        let allocation = &capacity["model"];
        let first = self.alias();
        (1..=self.instances.get())
            .map(|slot| {
                let alias = if slot == 1 {
                    first.clone()
                } else {
                    format!("{first}-{slot}")
                };
                let mut settings = json!({
                    "model_alias": alias,
                    "is_default": self.default && slot == 1,
                    "is_pinned": false,
                    "ttl_seconds": null,
                    "trust_remote_code": self.trust_remote_code,
                    "max_context_window": self.context_tokens,
                    "max_tokens": self.output_tokens,
                    "temperature": sampling.temperature,
                    "top_p": sampling.top_p,
                    "top_k": sampling.top_k,
                    "min_p": min_p,
                    "repetition_penalty": 1.0,
                    "mtp_enabled": allocation["mtp_enabled"],
                    "mtp_adaptive_max_depth": allocation["mtp_adaptive_max_depth"],
                });
                if self.entry.family == QWEN4_FAMILY {
                    settings["qwen4_ple_ssd_offload"] = json!(self.qwen4_ple_ssd_offload);
                }
                settings["turboquant_kv_enabled"] = allocation["turboquant_kv_enabled"].clone();
                settings["chat_template_kwargs"] = kwargs.clone();
                StagedInstance {
                    directory: format!("{}-instance-{slot}", self.entry.id),
                    alias,
                    settings,
                }
            })
            .collect()
    }
}

/// Hold per-model choices even while the companion is absent.
#[derive(Clone, Copy, Debug)]
pub(crate) struct DraftConfig<'a> {
    pub(super) preferences: &'a std::collections::BTreeMap<String, bool>,
    pub(super) weights: Option<&'a Path>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum DraftState {
    Disabled,
    Download,
    Staged,
}

impl DraftState {
    /// A staged draft may be incompatible with the local engine. Only
    /// retry a failed activation after the child has been reaped.
    pub(super) fn try_ordinary_launch(self, error: &OmlxError) -> bool {
        self == Self::Staged
            && matches!(
                error,
                OmlxError::StartupExit | OmlxError::MissingAliases | OmlxError::StartupTimeout
            )
    }
}

/// What a staged generation is for.
#[derive(Clone, Copy, Debug)]
pub(crate) enum Staging<'a> {
    /// A production server: the configured idle timeout, and oMLX's SSD
    /// cache in `cache`, or its default directory without one.
    Production {
        cache: Option<&'a Path>,
        /// The separately verified companion for the pinned Muse QAD models.
        dflash: Option<DraftConfig<'a>>,
    },
    /// A capacity probe's server. oMLX's idle timeout is off, so the model
    /// cannot unload between probe steps. Everything that sets what oMLX
    /// allocates matches production, so the probe measures what production
    /// admits: the memory guard, the hot cache size and the SSD cache. oMLX
    /// builds its block prefix cache, the boundary snapshots of the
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
    /// oMLX runs the model's repository code only while the files the
    /// catalog reviewed still hash to their pins; staging refuses otherwise.
    pub fn stage(&self, base: &Path, host_memory_bytes: u64) -> Result<PreparedOmlx, OmlxError> {
        let reviewed = ReviewedCode::of(self.catalog_entry()?)?;
        let others = self
            .others
            .iter()
            .map(|other| {
                catalog_entry(&other.model_id)
                    .ok_or(OmlxError::Invalid("unknown oMLX catalog model"))
                    .and_then(ReviewedCode::of)
            })
            .collect::<Result<Vec<_>, _>>()?;
        self.stage_with_others(
            base,
            host_memory_bytes,
            Staging::Production {
                cache: None,
                dflash: None,
            },
            false,
            &reviewed,
            &others,
        )
    }

    fn catalog_entry(&self) -> Result<&'static CatalogEntry, OmlxError> {
        catalog_entry(&self.model_id).ok_or(OmlxError::Invalid("unknown oMLX catalog model"))
    }

    /// [`Self::stage`] for `staging`, checking the model's remote code
    /// against `reviewed`, which must be the code reviewed for this model.
    #[cfg(test)]
    pub(super) fn stage_as(
        &self,
        base: &Path,
        host_memory_bytes: u64,
        staging: Staging<'_>,
        qwen4_ple_ssd_offload: bool,
        reviewed: &ReviewedCode,
    ) -> Result<PreparedOmlx, OmlxError> {
        self.stage_with_others(
            base,
            host_memory_bytes,
            staging,
            qwen4_ple_ssd_offload,
            reviewed,
            &[],
        )
    }

    /// [`Self::stage_as`] for a generation that also serves
    /// [`Self::others`], whose reviewed remote code is `others_reviewed`,
    /// in the same order. Each other model gets one instance at its own
    /// context ceiling, and oMLX may run its reviewed code only while that
    /// code still hashes to its pins, as for the default model.
    pub(super) fn stage_with_others(
        &self,
        base: &Path,
        host_memory_bytes: u64,
        staging: Staging<'_>,
        qwen4_ple_ssd_offload: bool,
        reviewed: &ReviewedCode,
        others_reviewed: &[ReviewedCode],
    ) -> Result<PreparedOmlx, OmlxError> {
        self.stage_generation(
            base,
            (host_memory_bytes, DEFAULT_RESERVE),
            staging,
            qwen4_ple_ssd_offload,
            (reviewed, others_reviewed),
            None,
        )
    }

    pub(super) fn stage_generation(
        &self,
        base: &Path,
        (host_memory_bytes, reserve): (u64, u8),
        staging: Staging<'_>,
        qwen4_ple_ssd_offload: bool,
        reviews: (&ReviewedCode, &[ReviewedCode]),
        rows: Option<crate::capacity::elastic::rows_check::Rows>,
    ) -> Result<PreparedOmlx, OmlxError> {
        let (reviewed, others_reviewed) = reviews;
        let model = self.catalog_entry()?;
        if reviewed.model != model.id {
            return Err(OmlxError::Invalid(
                "the reviewed remote code belongs to another oMLX model",
            ));
        }
        if self.others.len() != others_reviewed.len() {
            return Err(OmlxError::Invalid(
                "every staged oMLX model needs its reviewed remote code",
            ));
        }
        if matches!(staging, Staging::Probe) && !self.others.is_empty() {
            return Err(OmlxError::Invalid(
                "a probe generation stages only the model it measures",
            ));
        }
        validate_preferences(self.instances, self.idle_timeout_seconds)?;
        check_capacity(self.instances, host_memory_bytes, reserve)?;
        let mut profile = model.mac_profile;
        if let Some(rows) = rows {
            // The scheduler setting is server-wide. Never raise it for an
            // alias that the rows check did not exercise.
            if self.instances.get() != 1
                || !self.others.is_empty()
                || (qwen4_ple_ssd_offload && model.family == QWEN4_FAMILY)
                || u64::from(self.context_tokens) != rows.window
            {
                return Err(OmlxError::Invalid(
                    "Mac rows require one resident alias at the checked window",
                ));
            }
            profile.inference_slots = rows.count.into();
        }
        if !(MINIMUM_CONTEXT_TOKENS..=profile.context_tokens).contains(&self.context_tokens) {
            return Err(OmlxError::Invalid(
                "the oMLX context must be between 16,384 tokens and the model's limit",
            ));
        }
        let default_output = output_tokens(profile.max_output_tokens, self.context_tokens);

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
        // The code runs in the server, so it is hashed at every staging.
        let staged = StagedModel {
            entry: model,
            default: true,
            instances: self.instances,
            context_tokens: self.context_tokens,
            output_tokens: default_output,
            qwen4_ple_ssd_offload,
            trust_remote_code: reviewed.trusted(&weights)?,
        };
        let mut models = vec![(staged, weights)];
        for (other, reviewed) in self.others.iter().zip(others_reviewed) {
            let entry = catalog_entry(&other.model_id)
                .ok_or(OmlxError::Invalid("unknown oMLX catalog model"))?;
            if models.iter().any(|(staged, _)| staged.entry.id == entry.id) {
                return Err(OmlxError::Invalid(
                    "an oMLX generation stages each model once",
                ));
            }
            if reviewed.model != entry.id {
                return Err(OmlxError::Invalid(
                    "the reviewed remote code belongs to another oMLX model",
                ));
            }
            let limit = entry.mac_profile.context_tokens;
            if !(MINIMUM_CONTEXT_TOKENS..=limit).contains(&other.context_tokens) {
                return Err(OmlxError::Invalid(
                    "the oMLX context must be between 16,384 tokens and the model's limit",
                ));
            }
            if !other.weights.is_absolute() {
                return Err(OmlxError::Invalid(
                    "oMLX weight and generation paths must be absolute",
                ));
            }
            let weights = fs::canonicalize(&other.weights)?;
            if !weights.is_dir() || !weights.join("config.json").is_file() {
                return Err(OmlxError::Invalid(
                    "the selected oMLX weights must contain config.json",
                ));
            }
            let staged = StagedModel {
                entry,
                default: false,
                instances: NonZeroU32::MIN,
                context_tokens: other.context_tokens,
                output_tokens: output_tokens(
                    entry.mac_profile.max_output_tokens,
                    other.context_tokens,
                ),
                qwen4_ple_ssd_offload,
                trust_remote_code: reviewed.trusted(&weights)?,
            };
            models.push((staged, weights));
        }

        let base = parent_path.join(generation_name);
        let model_directory = base.join("models");
        let model_path = model_directory.to_str().ok_or(OmlxError::Invalid(
            "the oMLX model discovery path must be valid UTF-8",
        ))?;
        let (cache, dflash) = match staging {
            Staging::Production { cache, dflash } => (cache.map(Path::to_path_buf), dflash),
            Staging::Probe => (Some(base.join(PROBE_CACHE_DIRECTORY)), None),
        };
        // A checked multi-row scheduler was measured without a drafter.
        // Never pass a remote ID or a missing local draft to the loader.
        let dflash = dflash.filter(|_| rows.is_none());
        let draft_weights = dflash
            .and_then(|config| config.weights)
            .filter(|path| path.is_absolute() && !path.is_symlink())
            .filter(|path| {
                ["config.json", "model.safetensors"].iter().all(|name| {
                    fs::symlink_metadata(path.join(name)).is_ok_and(|meta| meta.is_file())
                })
            })
            .and_then(Path::to_str);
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
        let mut limits = LaunchLimits {
            scheduler: profile.inference_slots,
            budget: mac_budget_with_reserve(host_memory_bytes, reserve),
            windows: Vec::new(),
        };
        let mut draft_state = DraftState::Disabled;
        type Slots = (Vec<String>, Vec<String>, Vec<String>);
        let result: Result<Slots, OmlxError> = (|| {
            let stage = File::from(
                rustix::fs::openat(&parent, &staging_name, OPEN_DIRECTORY, Mode::empty())
                    .map_err(io::Error::from)?,
            );
            rustix::fs::mkdirat(&stage, "models", PRIVATE_DIRECTORY).map_err(io::Error::from)?;
            if matches!(staging, Staging::Probe) {
                rustix::fs::mkdirat(&stage, PROBE_CACHE_DIRECTORY, PRIVATE_DIRECTORY)
                    .map_err(io::Error::from)?;
            }
            let models_directory = File::from(
                rustix::fs::openat(&stage, "models", OPEN_DIRECTORY, Mode::empty())
                    .map_err(io::Error::from)?,
            );

            // oMLX expresses its process-wide custom ceiling in GiB.
            // Keep the prefill guard and its lower Metal limit in effect.
            let mut capacity = capacity_settings(&profile);
            capacity["memory"]["memory_guard_custom_ceiling_gb"] =
                json!(limits.budget as f64 / GIB as f64);
            let mut options = serde_json::Map::new();
            let (mut aliases, mut served, mut directories) = (Vec::new(), Vec::new(), Vec::new());
            let mut version = 3;
            for (staged, weights) in &models {
                let draft = dflash.and_then(|config| {
                    let pin = mac_dflash(staged.entry)?;
                    if config.preferences.get(staged.entry.id) == Some(&false)
                        || !staged.fits_dflash(limits.budget)
                    {
                        return None;
                    }
                    if let Some(path) = draft_weights {
                        draft_state = DraftState::Staged;
                        Some((path, pin.revision))
                    } else {
                        draft_state = DraftState::Download;
                        None
                    }
                });
                for mut instance in staged.instances() {
                    if let Some((path, revision)) = draft {
                        // oMLX migrates settings older than v4 by dropping
                        // the quantization opt-out and verification mode.
                        version = 4;
                        instance.settings["mtp_enabled"] = json!(false);
                        instance.settings["dflash_enabled"] = json!(true);
                        instance.settings["dflash_draft_model"] = json!(path);
                        instance.settings["dflash_draft_quant_enabled"] = json!(false);
                        instance.settings["dflash_verify_mode"] = json!("adaptive");
                        instance.settings["dflash_block_size"] = json!(8);
                        // Prefix-cache entries with and without draft features
                        // need distinct discovery IDs. The public alias stays fixed.
                        instance.directory.push_str("-dflash-");
                        instance.directory.push_str(revision);
                    }
                    if aliases.contains(&instance.alias) {
                        return Err(OmlxError::Invalid(
                            "two staged oMLX models would share an alias",
                        ));
                    }
                    rustix::fs::symlinkat(weights, &models_directory, &instance.directory)
                        .map_err(io::Error::from)?;
                    options.insert(instance.directory.clone(), instance.settings);
                    limits.windows.push(staged.context_tokens);
                    aliases.push(instance.alias);
                    served.push(staged.entry.id.to_owned());
                    directories.push(instance.directory);
                }
            }

            write_json(
                &stage,
                "model_settings.json",
                &json!({"version": version, "models": options}),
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
                    "sampling": {"max_context_window": self.context_tokens, "max_tokens": default_output},
                }),
            )?;
            models_directory.sync_all()?;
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
            Ok((aliases, served, directories))
        })();
        if result.is_err() {
            let _ = fs::remove_dir_all(parent_path.join(staging_name));
        }
        let (aliases, models, directories) = result?;
        Ok(PreparedOmlx {
            draft: draft_state,
            limits,
            aliases,
            models,
            directories,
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
        "memory": {"prefill_memory_guard": true, "memory_guard_tier": "custom"},
        "cache": {"enabled": true, "hot_cache_max_size": "0", "ssd_cache_max_size": "64GB"},
        "model": {"mtp_enabled": profile.mtp_enabled, "mtp_adaptive_max_depth": 3, "turboquant_kv_enabled": false},
    })
}

/// A digest of [`capacity_settings`] and the per-image token limit, for the
/// capacity profile's backend revision.
pub(crate) fn capacity_preset_digest(entry: &quip_models::catalog::CatalogEntry) -> String {
    let images = if entry.mac_profile.capabilities.supports_images {
        quip_models::ProviderProfile::managed_omlx(entry.mac_profile.model_alias)
            .image_tokens
            .unknown_image_tokens()
    } else {
        0
    };
    crate::capacity::digest(&[
        "quip-omlx-capacity-preset-v1",
        &capacity_settings(&entry.mac_profile).to_string(),
        &images.to_string(),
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
    reserve: u8,
) -> Result<(), OmlxError> {
    if instances.get() > maximum_instances_for_reserve(host_memory_bytes, reserve) {
        return Err(OmlxError::Invalid(
            "oMLX needs at least 96 GiB RAM and 64 GiB per instance after the macOS reserve. Lower execution.os_reserve_percent or execution.instances",
        ));
    }
    Ok(())
}

/// The most instances this Mac permits with the default OS reserve.
pub fn maximum_instances_for_memory(host_memory_bytes: u64) -> u32 {
    maximum_instances_for_reserve(host_memory_bytes, DEFAULT_RESERVE)
}

/// The backend's hard bound. Planning also checks the full context cost.
pub fn maximum_instances_for_reserve(host_memory_bytes: u64, reserve: u8) -> u32 {
    if host_memory_bytes < MINIMUM_MEMORY_GIB * GIB {
        return 0;
    }
    (mac_budget_with_reserve(host_memory_bytes, reserve) / (INSTANCE_BUDGET_GIB * GIB))
        .min(u64::from(MAX_INSTANCES)) as u32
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
    use quip_models::catalog::{CASCADE_ID, DEFAULT_MODEL_ID, QWEN4_REMOTE_CODE};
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
        for path in QWEN4_REMOTE_CODE {
            fs::write(weights.join(path), format!("# reviewed {path}\n")).unwrap();
        }
        OmlxConfig {
            model_id: DEFAULT_MODEL_ID.into(),
            weights,
            port: NonZeroU16::new(8200).unwrap(),
            instances: NonZeroU32::new(1).unwrap(),
            context_tokens: 1_048_576,
            idle_timeout_seconds: 900,
            others: Vec::new(),
        }
    }

    /// The stand-in weights' reviewed code as it is now.
    fn reviewed(config: &OmlxConfig) -> ReviewedCode {
        ReviewedCode::fixture(catalog_entry(&config.model_id).unwrap(), &config.weights)
    }

    /// [`OmlxConfig::stage`], trusting the stand-ins' reviewed code.
    fn stage(
        config: &OmlxConfig,
        base: &Path,
        host_memory_bytes: u64,
    ) -> Result<PreparedOmlx, OmlxError> {
        config.stage_as(
            base,
            host_memory_bytes,
            Staging::Production {
                cache: None,
                dflash: None,
            },
            false,
            &reviewed(config),
        )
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

        let prepared = stage(&config, &state.join("first"), 256 * GIB).unwrap();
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
        assert_eq!(settings["memory"]["memory_guard_tier"], "custom");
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
            assert_eq!(slot["trust_remote_code"], true);
            assert_eq!(slot["max_context_window"], 1_048_576);
            assert_eq!(slot["max_tokens"], 32_768);
            assert_eq!(slot["mtp_enabled"], false);
            assert_eq!(slot["qwen4_ple_ssd_offload"], false);
            assert_eq!(slot["chat_template_kwargs"]["reasoning_effort"], "high");
        }
        assert_eq!(fs::read(weights.join("config.json")).unwrap(), b"{}\n");
    }

    #[test]
    fn cascade_stages_its_native_template_without_remote_code_or_qwen_options() {
        let root = tempfile::tempdir().unwrap();
        let state = private_state(root.path());
        let mut config = fixture(root.path());
        let entry = catalog_entry(CASCADE_ID).unwrap();
        let weights = root.path().join("Cascade");
        fs::create_dir(&weights).unwrap();
        fs::write(
            weights.join("config.json"),
            br#"{"model_type":"nemotron_h"}"#,
        )
        .unwrap();
        config.others.push(OmlxModel {
            model_id: CASCADE_ID.to_owned(),
            weights,
            context_tokens: 131_072,
        });
        for default in [false, true] {
            if default {
                let other = &mut config.others[0];
                std::mem::swap(&mut config.weights, &mut other.weights);
                std::mem::swap(&mut config.model_id, &mut other.model_id);
                std::mem::swap(&mut config.context_tokens, &mut other.context_tokens);
            }
            let other = &config.others[0];
            let prepared = config
                .stage_with_others(
                    &state.join(if default { "primary" } else { "additional" }),
                    128 * GIB,
                    Staging::Production {
                        cache: None,
                        dflash: None,
                    },
                    true,
                    &reviewed(&config),
                    &[ReviewedCode::fixture(
                        catalog_entry(&other.model_id).unwrap(),
                        &other.weights,
                    )],
                )
                .unwrap();
            let models = read_json(prepared.base.join("model_settings.json"));
            let cascade = &models["models"]["nemotron-cascade-3-instance-1"];
            assert_eq!(cascade["model_alias"], entry.mac_profile.model_alias);
            assert_eq!(cascade["is_default"], default);
            assert_eq!(cascade["max_context_window"], 131_072);
            assert_eq!(cascade["max_tokens"], 16_384);
            assert_eq!(cascade["trust_remote_code"], false);
            assert_eq!(cascade["mtp_enabled"], false);
            assert_eq!(cascade["top_k"], 0);
            assert_eq!(
                cascade["chat_template_kwargs"],
                json!({"enable_thinking": true})
            );
            assert!(cascade.get("qwen4_ple_ssd_offload").is_none());
            let qwen = &models["models"]["qwen4-abliterated-instance-1"];
            assert_eq!(qwen["qwen4_ple_ssd_offload"], true);
            assert_eq!(qwen["trust_remote_code"], true);
            assert_eq!(qwen["chat_template_kwargs"]["reasoning_effort"], "high");
        }
    }

    #[test]
    fn glimmer_and_nano_stage_native_defaults_for_peers_and_numbered_instances() {
        let entries: Vec<_> = quip_models::catalog::MODEL_CATALOG
            .iter()
            .filter(|entry| matches!(entry.family, MUSE_FAMILY | NANO_FAMILY))
            .collect();
        for family in [MUSE_FAMILY, NANO_FAMILY] {
            assert!(
                entries
                    .iter()
                    .filter(|entry| entry.family == family)
                    .count()
                    >= 2
            );
        }
        let root = tempfile::tempdir().unwrap();
        let state = private_state(root.path());
        for entry in &entries {
            let weights = root.path().join(entry.id);
            fs::create_dir(&weights).unwrap();
            fs::write(weights.join("config.json"), b"{}").unwrap();
        }
        for primary in &entries {
            let config = OmlxConfig {
                model_id: primary.id.into(),
                weights: root.path().join(primary.id),
                port: NonZeroU16::new(8200).unwrap(),
                instances: NonZeroU32::new(2).unwrap(),
                context_tokens: 65_536,
                idle_timeout_seconds: 900,
                others: entries
                    .iter()
                    .filter(|entry| entry.id != primary.id)
                    .map(|entry| OmlxModel {
                        model_id: entry.id.into(),
                        weights: root.path().join(entry.id),
                        context_tokens: 32_768,
                    })
                    .collect(),
            };
            let prepared = config.stage(&state.join(primary.id), 256 * GIB).unwrap();
            let models = read_json(prepared.base.join("model_settings.json"));
            assert_eq!(prepared.aliases.len(), entries.len() + 1);
            for (slot, alias) in prepared.aliases.iter().enumerate() {
                let entry = catalog_entry(&prepared.models[slot]).unwrap();
                let nano = entry.family == NANO_FAMILY;
                let settings = &models["models"][&prepared.directories[slot]];
                assert_eq!(settings["model_alias"], alias.as_str());
                assert_eq!(settings["is_default"], slot == 0);
                assert_eq!(settings["trust_remote_code"], false);
                assert!(settings.get("qwen4_ple_ssd_offload").is_none());
                assert_eq!(settings["mtp_enabled"], nano);
                assert_eq!(settings["mtp_adaptive_max_depth"], 3);
                assert_eq!(settings["temperature"], 1.0);
                assert_eq!(settings["top_k"], if nano { 0 } else { 64 });
                assert_eq!(settings["top_p"], if nano { 1.0 } else { 0.95 });
                assert_eq!(settings["min_p"], if nano { 0.005 } else { 0.0 });
                assert_eq!(
                    settings["chat_template_kwargs"],
                    json!({"reasoning_effort": "high"})
                );
                let profile = quip_models::ProviderProfile::managed_omlx(alias);
                assert!(profile.supports_tools && profile.supports_reasoning());
                assert!(!profile.qwen_reasoning && !profile.cascade);
                assert_eq!(
                    profile.supports_images,
                    entry.mac_profile.capabilities.supports_images
                );
            }
        }
    }

    fn draft_fixture(root: &Path) -> PathBuf {
        let path = root.join("verified draft");
        fs::create_dir(&path).unwrap();
        fs::write(path.join("config.json"), b"{}").unwrap();
        fs::write(path.join("model.safetensors"), b"fixture").unwrap();
        path
    }

    #[test]
    fn muse_dflash_stages_only_the_eligible_targets_and_keeps_their_aliases() {
        let root = tempfile::tempdir().unwrap();
        let state = private_state(root.path());
        let draft = draft_fixture(root.path());
        let mut config = fixture(root.path());
        config.model_id = "muse-glimmer-1-5-qad-abliterated".into();
        config.instances = NonZeroU32::new(2).unwrap();
        let mut reviews = Vec::new();
        for id in [
            "muse-glimmer-1-5-standard",
            "muse-glimmer-1-5-abliterated",
            "mistral-5-nano-standard",
        ] {
            let weights = root.path().join(id);
            fs::create_dir(&weights).unwrap();
            fs::write(weights.join("config.json"), b"{}").unwrap();
            reviews.push(ReviewedCode::of(catalog_entry(id).unwrap()).unwrap());
            config.others.push(OmlxModel {
                model_id: id.into(),
                weights,
                context_tokens: 65_536,
            });
        }
        let ordinary = config.stage(&state.join("ordinary"), 256 * GIB).unwrap();
        let prepared = config
            .stage_with_others(
                &state.join("accelerated"),
                256 * GIB,
                Staging::Production {
                    cache: None,
                    dflash: Some(DraftConfig {
                        weights: Some(&draft),
                        preferences: &std::collections::BTreeMap::new(),
                    }),
                },
                false,
                &reviewed(&config),
                &reviews,
            )
            .unwrap();
        assert_eq!(ordinary.draft, DraftState::Disabled);
        assert_eq!(prepared.draft, DraftState::Staged);
        assert!(prepared.draft.try_ordinary_launch(&OmlxError::StartupExit));
        assert!(
            prepared
                .draft
                .try_ordinary_launch(&OmlxError::MissingAliases)
        );
        assert!(
            !prepared
                .draft
                .try_ordinary_launch(&OmlxError::ShutdownTimeout)
        );
        assert!(
            !prepared
                .draft
                .try_ordinary_launch(&OmlxError::ForeignListener)
        );
        assert!(!ordinary.draft.try_ordinary_launch(&OmlxError::StartupExit));
        assert_eq!(prepared.models(), ordinary.models());
        assert_eq!(prepared.aliases(), ordinary.aliases());
        assert_eq!(prepared.limits.windows, ordinary.limits.windows);
        assert_eq!(prepared.limits.budget, ordinary.limits.budget);
        assert_eq!(fs::read_dir(&prepared.model_directory).unwrap().count(), 5);
        // A peer can opt out without disabling the shared draft for the primary.
        let preferences =
            std::collections::BTreeMap::from([("muse-glimmer-1-5-standard".into(), false)]);
        let mixed = config
            .stage_with_others(
                &state.join("mixed"),
                256 * GIB,
                Staging::Production {
                    cache: None,
                    dflash: Some(DraftConfig {
                        weights: Some(&draft),
                        preferences: &preferences,
                    }),
                },
                false,
                &reviewed(&config),
                &reviews,
            )
            .unwrap();
        assert_eq!(mixed.directories[..2], prepared.directories[..2]);
        assert_eq!(mixed.directories[2..], ordinary.directories[2..]);
        let before = read_json(ordinary.base.join("model_settings.json"));
        let after = read_json(prepared.base.join("model_settings.json"));
        assert_eq!(before["version"], 3);
        assert_eq!(after["version"], 4);
        for (index, key) in prepared.directories.iter().enumerate() {
            let old_key = &ordinary.directories[index];
            let mut expected = before["models"][old_key].clone();
            assert!(expected.get("dflash_enabled").is_none());
            if index < 3 {
                let entry = catalog_entry(&prepared.models[index]).unwrap();
                let pin = mac_dflash(entry).unwrap();
                assert_eq!(key, &format!("{old_key}-dflash-{}", pin.revision));
                assert_eq!(expected["mtp_enabled"], false);
                expected["dflash_enabled"] = json!(true);
                expected["dflash_draft_model"] = json!(draft);
                expected["dflash_draft_quant_enabled"] = json!(false);
                expected["dflash_verify_mode"] = json!("adaptive");
                expected["dflash_block_size"] = json!(8);
            } else {
                assert_eq!(key, old_key);
            }
            assert_eq!(after["models"][key], expected);
        }
    }

    #[test]
    fn muse_dflash_falls_back_for_missing_drafts_probes_and_checked_rows() {
        let root = tempfile::tempdir().unwrap();
        let state = private_state(root.path());
        let mut config = fixture(root.path());
        config.model_id = "muse-glimmer-1-5-standard".into();
        config.context_tokens = 65_536;
        let draft = draft_fixture(root.path());
        let stage = |name: &str, staging, rows| {
            let prepared = config
                .stage_generation(
                    &state.join(name),
                    (128 * GIB, DEFAULT_RESERVE),
                    staging,
                    false,
                    (&reviewed(&config), &[]),
                    rows,
                )
                .unwrap();
            read_json(prepared.base.join("model_settings.json"))
        };
        for (name, enabled, expected) in [
            ("opt-out", false, DraftState::Disabled),
            ("pending", true, DraftState::Download),
        ] {
            let preferences =
                std::collections::BTreeMap::from([(config.model_id.clone(), enabled)]);
            let prepared = config
                .stage_generation(
                    &state.join(name),
                    (128 * GIB, DEFAULT_RESERVE),
                    Staging::Production {
                        cache: None,
                        dflash: Some(DraftConfig {
                            weights: None,
                            preferences: &preferences,
                        }),
                    },
                    false,
                    (&reviewed(&config), &[]),
                    None,
                )
                .unwrap();
            assert_eq!(prepared.draft, expected);
            assert!(!prepared.draft.try_ordinary_launch(&OmlxError::StartupExit));
        }
        let ordinary = stage("probe", Staging::Probe, None);
        assert_eq!(ordinary["version"], 3);
        let production = Staging::Production {
            cache: None,
            dflash: Some(DraftConfig {
                weights: Some(&draft),
                preferences: &std::collections::BTreeMap::new(),
            }),
        };
        let rows = crate::capacity::elastic::rows_check::Rows::new(2, 65_536).unwrap();
        assert_eq!(stage("rows", production, Some(rows)), ordinary);
        assert_eq!(stage("available", production, None)["version"], 4);
        let weight = draft.join("model.safetensors");
        fs::remove_file(&weight).unwrap();
        assert_eq!(stage("missing", production, None), ordinary);
        symlink(draft.join("config.json"), &weight).unwrap();
        assert_eq!(stage("linked", production, None), ordinary);
    }

    #[test]
    fn muse_dflash_prices_the_drafter_and_context_for_each_copy() {
        let entry = catalog_entry("muse-glimmer-1-5-standard").unwrap();
        let staged = StagedModel {
            entry,
            default: true,
            instances: NonZeroU32::new(2).unwrap(),
            context_tokens: 262_144,
            output_tokens: 32_768,
            qwen4_ple_ssd_offload: false,
            trust_remote_code: false,
        };
        let cost = InstanceCost::mac_estimate(entry.id);
        let target = cost.resident_bytes + cost.bytes_per_token * u64::from(staged.context_tokens);
        let total = 2 * (target + MAC_DFLASH_BYTES + GIB);
        assert!(!staged.fits_dflash(total - 1));
        assert!(staged.fits_dflash(total));
    }

    /// Stand-in weights for the standard Qwen model.
    fn other_model(root: &Path, context_tokens: u32) -> (OmlxModel, ReviewedCode) {
        let entry = catalog_entry("qwen4-standard").unwrap();
        let weights = root.join("standard Qwen weights");
        fs::create_dir(&weights).unwrap();
        fs::write(weights.join("config.json"), b"{}\n").unwrap();
        for path in entry.mac_remote_code {
            fs::write(weights.join(path), format!("# reviewed standard {path}\n")).unwrap();
        }
        let reviewed = ReviewedCode::fixture(entry, &weights);
        let model = OmlxModel {
            model_id: entry.id.into(),
            weights,
            context_tokens,
        };
        (model, reviewed)
    }

    #[test]
    fn another_installed_model_stages_one_instance_under_its_own_alias_and_context() {
        let root = tempfile::tempdir().unwrap();
        let state = private_state(root.path());
        let mut config = fixture(root.path());
        config.instances = NonZeroU32::new(2).unwrap();
        let (other, other_reviewed) = other_model(root.path(), 262_144);
        let other_weights = fs::canonicalize(&other.weights).unwrap();
        config.others = vec![other];

        let prepared = config
            .stage_with_others(
                &state.join("two models"),
                256 * GIB,
                Staging::Production {
                    cache: None,
                    dflash: None,
                },
                true,
                &reviewed(&config),
                std::slice::from_ref(&other_reviewed),
            )
            .unwrap();
        assert_eq!(
            prepared.aliases(),
            ["local-qwen4", "local-qwen4-2", "local-qwen4-standard"]
        );
        assert_eq!(
            prepared.models(),
            ["qwen4-abliterated", "qwen4-abliterated", "qwen4-standard"]
        );
        assert_eq!(
            prepared.directories,
            [
                "qwen4-abliterated-instance-1",
                "qwen4-abliterated-instance-2",
                "qwen4-standard-instance-1"
            ]
        );
        assert_eq!(
            fs::read_link(prepared.model_directory.join("qwen4-standard-instance-1")).unwrap(),
            other_weights
        );
        let models = read_json(prepared.base.join("model_settings.json"));
        let slot = &models["models"]["qwen4-standard-instance-1"];
        assert_eq!(slot["model_alias"], "local-qwen4-standard");
        assert_eq!(slot["is_default"], false);
        assert_eq!(slot["trust_remote_code"], true);
        assert_eq!(slot["max_context_window"], 262_144);
        assert_eq!(slot["max_tokens"], output_tokens(32_768, 262_144));
        assert_eq!(slot["qwen4_ple_ssd_offload"], true);
        let default = &models["models"]["qwen4-abliterated-instance-1"];
        assert_eq!(default["is_default"], true);
        assert_eq!(default["max_context_window"], 1_048_576);
        // The server-wide sampling defaults stay the default model's.
        let settings = read_json(prepared.base.join("settings.json"));
        assert_eq!(settings["sampling"]["max_context_window"], 1_048_576);
    }

    #[test]
    fn another_model_is_refused_when_its_review_context_or_staging_is_wrong() {
        let root = tempfile::tempdir().unwrap();
        let state = private_state(root.path());
        let mut config = fixture(root.path());
        let (other, other_reviewed) = other_model(root.path(), 262_144);
        let default_reviewed = reviewed(&config);
        config.others = vec![other.clone()];
        let stage_two = |config: &OmlxConfig, staging, others: &[ReviewedCode]| {
            config.stage_with_others(
                &state.join("refused"),
                256 * GIB,
                staging,
                false,
                &default_reviewed,
                others,
            )
        };
        let production = Staging::Production {
            cache: None,
            dflash: None,
        };

        assert!(matches!(
            stage_two(&config, production, &[]),
            Err(OmlxError::Invalid(_))
        ));
        assert!(matches!(
            stage_two(
                &config,
                Staging::Probe,
                std::slice::from_ref(&other_reviewed)
            ),
            Err(OmlxError::Invalid(_))
        ));
        assert!(matches!(
            stage_two(&config, production, std::slice::from_ref(&default_reviewed)),
            Err(OmlxError::Invalid(_))
        ));
        config.others[0].context_tokens = 1_048_577;
        assert!(matches!(
            stage_two(&config, production, std::slice::from_ref(&other_reviewed)),
            Err(OmlxError::Invalid(_))
        ));
        config.others = vec![OmlxModel {
            model_id: config.model_id.clone(),
            weights: config.weights.clone(),
            context_tokens: 262_144,
        }];
        assert!(matches!(
            stage_two(&config, production, std::slice::from_ref(&default_reviewed)),
            Err(OmlxError::Invalid(_))
        ));
        // Changed reviewed code of the other model refuses the generation.
        config.others = vec![other.clone()];
        let path = catalog_entry("qwen4-standard").unwrap().mac_remote_code[0];
        fs::write(other.weights.join(path), b"# edited\n").unwrap();
        assert!(matches!(
            stage_two(&config, production, std::slice::from_ref(&other_reviewed)),
            Err(OmlxError::ReviewedCodeChanged {
                model: "qwen4-standard"
            })
        ));
        // Nothing refused left a generation behind.
        assert_eq!(fs::read_dir(&state).unwrap().count(), 0);
    }

    #[test]
    fn the_capacity_digest_covers_the_staged_allocation_settings() {
        let root = tempfile::tempdir().unwrap();
        let state = private_state(root.path());
        let prepared = stage(&fixture(root.path()), &state.join("digest"), 256 * GIB).unwrap();
        let entry = catalog_entry(DEFAULT_MODEL_ID).unwrap();
        let mut capacity = capacity_settings(&entry.mac_profile);
        capacity["memory"]["memory_guard_custom_ceiling_gb"] = json!(192.0);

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
            "sha256:d2e1e6972b740935196b41a42fe2e5a24fe674058bdd8381066a416a63059f0d"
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
    fn the_configured_mac_reserve_limits_the_entire_process_including_probes() {
        let root = tempfile::tempdir().unwrap();
        let state = private_state(root.path());
        let mut config = fixture(root.path());
        config.instances = NonZeroU32::new(2).unwrap();
        let stage = |name: &str, kind, reserve| {
            config.stage_generation(
                &state.join(name),
                (256 * GIB, reserve),
                kind,
                false,
                (&reviewed(&config), &[]),
                None,
            )
        };
        for (name, kind) in [
            (
                "production",
                Staging::Production {
                    cache: None,
                    dflash: None,
                },
            ),
            ("probe", Staging::Probe),
        ] {
            let prepared = stage(name, kind, 50).unwrap();
            let settings = read_json(prepared.base.join("settings.json"));
            assert_eq!(settings["memory"]["memory_guard_custom_ceiling_gb"], 128.0);
        }
        assert!(stage("too-many", Staging::Probe, 51).is_err());
    }

    #[test]
    fn rows_stage_the_same_scheduler_for_probe_and_production() {
        let root = tempfile::tempdir().unwrap();
        let state = private_state(root.path());
        let mut config = fixture(root.path());
        config.context_tokens = 131_072;
        let rows = crate::capacity::elastic::rows_check::Rows::new(4, 131_072).unwrap();
        let mut entry = *catalog_entry(DEFAULT_MODEL_ID).unwrap();
        entry.mac_profile.inference_slots = rows.count.into();
        for (name, kind) in [
            (
                "production",
                Staging::Production {
                    cache: None,
                    dflash: None,
                },
            ),
            ("probe", Staging::Probe),
        ] {
            let prepared = config
                .stage_generation(
                    &state.join(name),
                    (128 * GIB, DEFAULT_RESERVE),
                    kind,
                    false,
                    (&reviewed(&config), &[]),
                    Some(rows),
                )
                .unwrap();
            let settings = read_json(prepared.base.join("settings.json"));
            assert_eq!(prepared.limits.scheduler, 4);
            assert_eq!(prepared.limits.windows, [131_072]);
            assert_eq!(
                prepared.limits.budget,
                mac_budget_with_reserve(128 * GIB, DEFAULT_RESERVE)
            );
            assert_eq!(settings["scheduler"]["max_concurrent_requests"], 4);
            assert_eq!(
                settings["scheduler"],
                capacity_settings(&entry.mac_profile)["scheduler"]
            );
            let models = read_json(prepared.base.join("model_settings.json"));
            assert_eq!(
                models["models"]
                    .as_object()
                    .unwrap()
                    .values()
                    .next()
                    .unwrap()["max_context_window"],
                131_072
            );
        }
        assert_eq!(
            capacity_preset_digest(&entry),
            "sha256:d725988f157773b6294781833cd888355213e864fd19ffcfbdcac06de282d840"
        );
        config.instances = NonZeroU32::new(2).unwrap();
        assert!(
            config
                .stage_generation(
                    &state.join("multi"),
                    (256 * GIB, DEFAULT_RESERVE),
                    Staging::Probe,
                    false,
                    (&reviewed(&config), &[]),
                    Some(rows)
                )
                .is_err()
        );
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
            let prepared = stage(&config, &state.join(name), 256 * GIB).unwrap();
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
                stage(
                    &config,
                    &state.join(format!("refused-{context}")),
                    256 * GIB
                ),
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
                Staging::Production {
                    cache: None,
                    dflash: None,
                },
                true,
                &reviewed(&config),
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
                    dflash: None,
                },
                true,
                &reviewed(&config),
            )
            .unwrap();
        let probe = config
            .stage_as(
                &state.join("probe"),
                128 * GIB,
                Staging::Probe,
                true,
                &reviewed(&config),
            )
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
            json!({"prefill_memory_guard": true, "memory_guard_tier": "custom", "memory_guard_custom_ceiling_gb": 96.0})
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
        let first = stage(&config, &base, 96 * GIB).unwrap();
        let settings = read_json(first.base.join("settings.json"));
        assert!(settings["idle_timeout"]["idle_timeout_seconds"].is_null());
        assert!(
            first
                .model_directory
                .join("qwen4-standard-instance-1")
                .exists()
        );

        assert!(
            matches!(stage(&config, &base, 96 * GIB), Err(OmlxError::Io(error)) if error.kind() == io::ErrorKind::AlreadyExists)
        );
        assert_eq!(read_json(first.base.join("settings.json")), settings);
        let second = stage(&config, &state.join("second"), 96 * GIB).unwrap();
        assert_ne!(first.api_key, second.api_key);
        assert_eq!(fs::read_dir(state).unwrap().count(), 2);
    }

    /// `text` with the generation's key and the temporary root replaced, as
    /// the files under `staged/` record them.
    fn normalized(text: &str, prepared: &PreparedOmlx, root: &Path) -> String {
        let canonical = fs::canonicalize(root).unwrap();
        text.replace(&prepared.api_key, "API-KEY")
            .replace(canonical.to_str().unwrap(), "ROOT")
            .replace(root.to_str().unwrap(), "ROOT")
    }

    #[test]
    fn each_curated_model_stages_the_bytes_it_staged_before_the_per_model_entries() {
        // Captured from the stager that wrote one literal for every model:
        // a production generation of the uncensored model with an SSD
        // cache, and a two-instance probe of the standard model with PLE
        // offload.
        let cases = [
            (
                "qwen4-abliterated",
                1,
                1_048_576,
                false,
                8200,
                include_str!("staged/qwen4-abliterated.model_settings.json"),
                include_str!("staged/qwen4-abliterated.settings.json"),
            ),
            (
                "qwen4-standard",
                2,
                524_288,
                true,
                8201,
                include_str!("staged/qwen4-standard.model_settings.json"),
                include_str!("staged/qwen4-standard.settings.json"),
            ),
        ];
        for (model, instances, context, probe, port, model_settings, settings) in cases {
            let root = tempfile::tempdir().unwrap();
            let state = private_state(root.path());
            let mut config = fixture(root.path());
            config.model_id = model.into();
            config.port = NonZeroU16::new(port).unwrap();
            config.instances = NonZeroU32::new(instances).unwrap();
            config.context_tokens = context;
            let cache = root.path().join("production cache");
            let staging = if probe {
                Staging::Probe
            } else {
                Staging::Production {
                    cache: Some(&cache),
                    dflash: None,
                }
            };
            let prepared = config
                .stage_as(
                    &state.join("generation"),
                    256 * GIB,
                    staging,
                    probe,
                    &reviewed(&config),
                )
                .unwrap();
            for (name, expected) in [
                ("model_settings.json", model_settings),
                ("settings.json", settings),
            ] {
                let text = fs::read_to_string(prepared.base.join(name)).unwrap();
                assert_eq!(
                    normalized(&text, &prepared, root.path()),
                    expected,
                    "{model} {name}"
                );
            }
        }
    }

    /// The shared cache directory names the default revision only. Check
    /// the other input to prefix reuse, the discovered instance ID. When
    /// a pin changes, invalidate old blocks before accepting a new mapping.
    #[test]
    fn shared_ssd_cache_ids_still_name_the_same_weights() {
        let pins = [
            (
                "qwen4-abliterated",
                "zviratko/Qwen4-35B-A3B-Uncensored-oQ8e-mtp",
                "8bc9462d38ad77ac86149115145712cccc5f51d3",
            ),
            (
                "qwen4-standard",
                "mlx-community/Qwen4-35B-A3B-oQ8e-mtp",
                "a6ecad024f2202ba0f0969d5f98d2e4498494619",
            ),
            (
                CASCADE_ID,
                "dsif2012/Nemotron-Labs-Cascade-3-30B-A3B-oQ8e",
                "e148438c3c8a06a097f0b47c526e6051ab8a8e44",
            ),
            (
                "muse-glimmer-1-5-standard",
                "seudonym/Muse-Glimmer-1.5-30B-QAD-INT4-MLX-4bit",
                "65a1fcd3f48de9599e39d65b0fd87e389512b926",
            ),
            (
                "muse-glimmer-1-5-abliterated",
                "mlx-community/Muse-Glimmer-1.5-30B-Uncensored-MLX-4bit",
                "b9b46f683a2a5831612adc0a0f6312454e68ad12",
            ),
            (
                "muse-glimmer-1-5-qad-abliterated",
                "lukejstern/Muse-Glimmer-1.5-30B-abliterated-QAD-INT4-MLX-4bit",
                "31eca710f17029b3c762efdb56bec85e29176b58",
            ),
            (
                "mistral-5-nano-standard",
                "mlx-community/NemoChonk-Nano-95B-A7B-Preview-oQ4e-mtp",
                "61c1d01de54b593656b7120aadff1bf0b321c20f",
            ),
            (
                "mistral-5-nano-abliterated",
                "dsif2012/NemoChonk-Nano-95B-A7B-Uncensored-oQ4e-mtp",
                "3c5ad4cee3b3e05662e2f8ad41277eadd18c7878",
            ),
            (
                "mistral-5-nano-heretic",
                "underlotus/NemoChonk-Nano-95B-A7B-Heretic-oQ4e-mtp",
                "df6c3be8edb8ccd3fb2a2e26671e8843da68f284",
            ),
            (
                "mistral-5-nano-kitani",
                "KeyAI-LLM/NemoChonk-Nano-95B-A7B-Abliterated-oQ4e-mtp",
                "e60b91d986848e19589ea0a0f2052a61561f3f58",
            ),
        ];
        assert_eq!(pins.len(), quip_models::catalog::MODEL_CATALOG.len());
        for (id, repository, revision) in pins {
            let entry = catalog_entry(id).unwrap();
            let staged = StagedModel {
                entry,
                default: false,
                instances: NonZeroU32::MIN,
                context_tokens: 262_144,
                output_tokens: 32_768,
                qwen4_ple_ssd_offload: false,
                trust_remote_code: false,
            };
            let cache_id = &staged.instances()[0].directory;
            assert_eq!(cache_id, &format!("{id}-instance-1"));
            assert_eq!(
                (entry.mac_artifact.repository, entry.mac_artifact.revision),
                (repository, revision),
                "invalidate existing SSD blocks for {cache_id} before reusing this name",
            );
        }
    }

    #[test]
    fn the_catalog_pins_each_curated_model_s_reviewed_code() {
        for model in ["qwen4-abliterated", "qwen4-standard"] {
            let entry = catalog_entry(model).unwrap();
            let reviewed = ReviewedCode::of(entry).unwrap();
            assert_eq!(reviewed.model, model);
            let paths: Vec<&str> = reviewed
                .files
                .iter()
                .map(|file| file.path.as_str())
                .collect();
            assert_eq!(paths, QWEN4_REMOTE_CODE);
            for file in &reviewed.files {
                assert!(file.size > 0 && file.size <= MAX_REVIEWED_FILE_BYTES);
                assert_eq!(file.sha256.len(), 64);
                assert!(
                    file.sha256
                        .bytes()
                        .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
                );
            }
        }
    }

    #[test]
    fn stand_in_code_never_matches_the_catalog_pins() {
        let root = tempfile::tempdir().unwrap();
        let state = private_state(root.path());
        let config = fixture(root.path());
        let error = config.stage(&state.join("first"), 256 * GIB).unwrap_err();
        assert!(matches!(
            error,
            OmlxError::ReviewedCodeChanged {
                model: "qwen4-abliterated"
            }
        ));
        assert!(fs::read_dir(state).unwrap().next().is_none());
    }

    #[test]
    fn a_changed_reviewed_file_refuses_staging_with_the_repair() {
        let root = tempfile::tempdir().unwrap();
        let state = private_state(root.path());
        let mut config = fixture(root.path());
        config.model_id = "qwen4-standard".into();
        let pinned = reviewed(&config);
        let original = fs::read(config.weights.join("tokenization_qwen4.py")).unwrap();
        let elsewhere = root.path().join("elsewhere.py");
        fs::write(&elsewhere, &original).unwrap();
        type Change = fn(&Path, &Path);
        let changes: [(&str, Change); 5] = [
            ("same length", |file, _| {
                let mut bytes = fs::read(file).unwrap();
                bytes[0] ^= 1;
                fs::write(file, bytes).unwrap();
            }),
            ("appended", |file, _| {
                let mut bytes = fs::read(file).unwrap();
                bytes.push(b'\n');
                fs::write(file, bytes).unwrap();
            }),
            ("missing", |file, _| fs::remove_file(file).unwrap()),
            ("a link to the same bytes", |file, elsewhere| {
                fs::remove_file(file).unwrap();
                symlink(elsewhere, file).unwrap();
            }),
            ("a directory", |file, _| {
                fs::remove_file(file).unwrap();
                fs::create_dir(file).unwrap();
            }),
        ];
        let file = config.weights.join("tokenization_qwen4.py");
        for (name, change) in changes {
            change(&file, &elsewhere);
            let error = config
                .stage_as(
                    &state.join("changed"),
                    256 * GIB,
                    Staging::Production {
                        cache: None,
                        dflash: None,
                    },
                    false,
                    &pinned,
                )
                .unwrap_err();
            assert_eq!(
                error.to_string(),
                "qwen4-standard's reviewed tokenizer code changed on disk; run quip model \
                 download qwen4-standard to repair it",
                "{name}"
            );
            assert!(pinned.check(&config.weights).is_err(), "{name}");
            // Nothing is staged, not even the private directory.
            assert!(fs::read_dir(&state).unwrap().next().is_none(), "{name}");
            match fs::symlink_metadata(&file) {
                Ok(metadata) if metadata.is_dir() => fs::remove_dir(&file).unwrap(),
                Ok(_) => fs::remove_file(&file).unwrap(),
                Err(_) => {}
            }
            fs::write(&file, &original).unwrap();
        }

        // The pinned bytes back in place stage again, trusted.
        pinned.check(&config.weights).unwrap();
        let prepared = config
            .stage_as(
                &state.join("repaired"),
                256 * GIB,
                Staging::Production {
                    cache: None,
                    dflash: None,
                },
                false,
                &pinned,
            )
            .unwrap();
        let models = read_json(prepared.base.join("model_settings.json"));
        assert_eq!(
            models["models"]["qwen4-standard-instance-1"]["trust_remote_code"],
            true
        );
    }

    #[test]
    fn only_reviewed_code_of_this_model_is_trusted() {
        let root = tempfile::tempdir().unwrap();
        let state = private_state(root.path());
        let mut config = fixture(root.path());
        config.instances = NonZeroU32::new(2).unwrap();
        let entry = catalog_entry(DEFAULT_MODEL_ID).unwrap();

        // A model the catalog reviewed no code for stages without it.
        let none = ReviewedCode {
            model: entry.id,
            files: Vec::new(),
        };
        let prepared = config
            .stage_as(
                &state.join("none"),
                256 * GIB,
                Staging::Production {
                    cache: None,
                    dflash: None,
                },
                false,
                &none,
            )
            .unwrap();
        let models = read_json(prepared.base.join("model_settings.json"));
        for model in models["models"].as_object().unwrap().values() {
            assert_eq!(model["trust_remote_code"], false);
        }

        // Another model's review, or a pin outside the model directory, is
        // refused before anything is staged.
        let foreign =
            ReviewedCode::fixture(catalog_entry("qwen4-standard").unwrap(), &config.weights);
        let mut nested = reviewed(&config);
        nested.files[0].path = "nested/tokenization_qwen4.py".into();
        for (name, code) in [("another model", foreign), ("nested", nested)] {
            assert!(
                matches!(
                    config.stage_as(
                        &state.join(name),
                        256 * GIB,
                        Staging::Production {
                            cache: None,
                            dflash: None
                        },
                        false,
                        &code,
                    ),
                    Err(OmlxError::Invalid(_))
                ),
                "{name}"
            );
            assert!(!state.join(name).exists(), "{name}");
        }
        assert_eq!(fs::read_dir(&state).unwrap().count(), 1);
    }
}
