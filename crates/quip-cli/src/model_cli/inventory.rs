//! What `quip model list`, `quip model available` and `/model` show: each
//! curated model this platform offers and where its files stand. "Installed"
//! means what `quip model download` and the daemon mean by it: the files in
//! the model's storage directory match their verification receipt. Only
//! receipts, small download records and file metadata are read, never the
//! weights, so a check takes milliseconds, and what cannot be read is a
//! model's state, not an error.
//!
//! `list` and `available` also show each model's unfinished install job
//! (model-install MIA2b): the Quip service's when it answers, which has the
//! running job's progress, and otherwise the jobs it recorded. Either way
//! the output has the same shape.

use quip_models::{
    catalog::{
        CatalogEntry, MODEL_CATALOG, PinnedArtifact, linux_download_manifest, linux_setup_tier,
        mac_download_manifest,
    },
    download::ArtifactManifest,
    mirror::fetch::human_bytes,
};
use quip_runtime::{
    RuntimePaths,
    engine::{llama_weights, omlx},
    migration::LegacySource,
    models::{
        download_space,
        storage::{linux_model_name, linux_tier_name, mac_model_name},
    },
    settings::{ExecutionSettings, Settings, SettingsError, SettingsStore},
};
use quip_tui::settings::{
    CatalogModel, CatalogModelState, CuratedModels, InstallFacts, ModelCatalog, ModelSwitch,
};
use quip_types::{ModelJob, ModelJobPhase};
use serde_json::{Value, json};
use std::{
    fs,
    io::{self, Write},
    os::unix::fs::MetadataExt,
    path::{Path, PathBuf},
};

/// The platforms with a managed engine and the artifacts it runs.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Platform {
    /// Apple Silicon macOS: the 8-bit MLX snapshots oMLX serves.
    MacMlx,
    /// x86_64 Linux: the GGUF candidates llama.cpp serves.
    LinuxGguf,
}

impl Platform {
    /// This build's platform, or `None` where Quip manages no engine.
    pub(crate) fn current() -> Option<Self> {
        if cfg!(all(target_os = "macos", target_arch = "aarch64")) {
            Some(Self::MacMlx)
        } else if cfg!(all(target_os = "linux", target_arch = "x86_64")) {
            Some(Self::LinuxGguf)
        } else {
            None
        }
    }

    pub(crate) fn managed(execution: &ExecutionSettings) -> Option<Self> {
        match execution {
            ExecutionSettings::ManagedOmlx(_) => Some(Self::MacMlx),
            ExecutionSettings::ManagedLlamaCpp(_) => Some(Self::LinuxGguf),
            _ => None,
        }
    }

    fn label(self) -> &'static str {
        match self {
            Self::MacMlx => "macos-mlx",
            Self::LinuxGguf => "linux-gguf",
        }
    }

    /// The pinned files `quip model download` fetches for `entry` here, or
    /// `None` when the platform does not offer it.
    fn manifest(self, entry: &CatalogEntry) -> Option<ArtifactManifest> {
        match self {
            Self::MacMlx => mac_download_manifest(entry).ok(),
            Self::LinuxGguf => linux_download_manifest(entry).ok(),
        }
    }

    /// The canonical directory and, for GGUF, the tier that matched its
    /// verification receipt. Reading them together keeps the inventory
    /// consistent if the selected installation changes during a refresh.
    pub(crate) fn verified(
        self,
        config: &Path,
        model: &str,
        location: &Path,
    ) -> Option<(PathBuf, Option<llama_weights::GgufTier>)> {
        match self {
            Self::MacMlx => Some((
                omlx::verified_model_path(config, model, location).ok()?,
                None,
            )),
            Self::LinuxGguf => {
                let verified = llama_weights::verified_weights(config, model, location).ok()?;
                Some((verified.directory, Some(verified.tier)))
            }
        }
    }

    /// The setup command's flags before `--model`.
    fn setup(self) -> &'static str {
        match self {
            Self::MacMlx => "quip setup",
            Self::LinuxGguf => "quip setup --linux-candidate",
        }
    }

    fn setup_command(self, model: &str, config_flag: &str, state_flag: &str) -> String {
        format!("{} --model {model}{config_flag}{state_flag}", self.setup())
    }

    pub(crate) fn model_name(self, entry: &CatalogEntry) -> &'static str {
        match self {
            Self::MacMlx => mac_model_name(entry),
            Self::LinuxGguf => linux_model_name(entry),
        }
    }

    /// The pinned repository and commit the platform's files come from.
    fn artifact(self, entry: &CatalogEntry) -> PinnedArtifact {
        match self {
            Self::MacMlx => entry.mac_artifact,
            Self::LinuxGguf => entry.linux_candidate.model_artifact,
        }
    }

    /// The default download tier on platforms that report a quantization.
    fn quantization(self, entry: &CatalogEntry) -> Option<&'static str> {
        match self {
            Self::MacMlx => None,
            Self::LinuxGguf => Some(linux_setup_tier(entry).id),
        }
    }
}

/// What the inventory needs to know about the machine besides the config
/// directory.
#[derive(Clone, Debug)]
pub(crate) struct Host {
    /// `None` where Quip manages no engine, which lists no models.
    pub(crate) platform: Option<Platform>,
    /// The earlier install, whose models `/settings` and `quip setup` verify
    /// and reuse on a Mac.
    pub(crate) legacy: Option<LegacySource>,
    /// The directories a bare `quip` uses, when known.
    pub(crate) defaults: Option<RuntimePaths>,
}

impl Host {
    /// The command shown by the settings editor when no local engine is configured.
    pub(crate) fn setup_command(&self, paths: &RuntimePaths, id: &str) -> Option<String> {
        let entry = MODEL_CATALOG.iter().find(|entry| entry.id == id)?;
        let flag = config_flag(&paths.config, self);
        let platform = self.platform?;
        Some(platform.setup_command(entry.id, &flag, &self.state_flag(paths)))
    }

    /// Setup activates the service bound to this state and config pair.
    fn state_flag(&self, paths: &RuntimePaths) -> String {
        let default = self.defaults.as_ref().map(|d| &d.state);
        if default == Some(&paths.state) {
            String::new()
        } else {
            format!(
                " --state-dir {}",
                shell_words::quote(&paths.state.to_string_lossy())
            )
        }
    }

    pub(crate) fn inventory_for(&self, paths: &RuntimePaths) -> Inventory {
        let mut models = inventory(&paths.config, self);
        models.state_flag = self.state_flag(paths);
        models
    }

    pub(crate) fn current() -> Self {
        Self {
            platform: Platform::current(),
            legacy: LegacySource::from_environment(None, None).ok(),
            defaults: RuntimePaths::from_environment().ok(),
        }
    }
}

/// The engine the saved settings choose.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Backend {
    /// A managed engine serving this catalog model.
    Managed(String),
    /// An inference server Quip does not manage.
    ExternalEndpoint,
    /// No engine yet: journal-only or no settings.
    NotSetUp,
    /// The settings could not be read: a short reason.
    Unreadable(String),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum ModelState {
    /// The files match their verification receipt.
    Installed,
    NotDownloaded,
    /// Bytes are present from a stopped download.
    Partial(u64),
    /// Every file is present at its pinned size without a matching receipt.
    Unverified,
    /// Nothing at the location, but the earlier install has the model.
    EarlierInstall,
    /// A short reason, such as `permission denied`.
    Unknown(String),
}

#[derive(Clone, Debug)]
pub(crate) struct ModelRecord {
    pub(crate) entry: &'static CatalogEntry,
    pub(crate) name: &'static str,
    pub(crate) size_bytes: u64,
    quantization: Option<&'static str>,
    /// Where the model is: the verified directory when it is installed,
    /// else where `quip model download` puts it; `None` when the settings
    /// that say so cannot be read.
    pub(crate) location: Option<PathBuf>,
    pub(crate) state: ModelState,
}

#[derive(Clone, Debug)]
pub(crate) struct Inventory {
    /// `None` on a platform where Quip manages no engine, which lists no
    /// models.
    pub(crate) platform: Option<Platform>,
    pub(crate) backend: Backend,
    pub(crate) models: Vec<ModelRecord>,
    /// ` --config-dir PATH` when the commands Quip prints must name the
    /// config directory, which is not the one a bare `quip` uses.
    config_flag: String,
    /// Setup also uses the state directory for the engine and service.
    state_flag: String,
    /// The install jobs `list` and `available` show beside the models.
    jobs: ServiceJobs,
}

/// Where the install jobs beside the models come from.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) enum JobSource {
    /// The running Quip service.
    Running,
    /// The records of a Quip service that is not running, or of one nobody
    /// asked, when its directories are unknown.
    #[default]
    NotRunning,
    /// A service from before model jobs, which has none.
    Older,
    /// The records, because the service did not answer: why not.
    Unanswered(String),
}

impl JobSource {
    fn as_str(&self) -> &'static str {
        match self {
            Self::Running => "running",
            Self::NotRunning => "not_running",
            Self::Older => "older",
            Self::Unanswered(_) => "unanswered",
        }
    }
}

/// The Quip service's install jobs that have not ended, newest first, and
/// where they come from.
#[derive(Clone, Debug, Default)]
pub(crate) struct ServiceJobs {
    pub(crate) source: JobSource,
    pub(crate) jobs: Vec<ModelJob>,
}

pub(super) fn config_flag(config: &Path, host: &Host) -> String {
    let default = host.defaults.as_ref().map(|d| d.config.as_path());
    if default == Some(config) {
        String::new()
    } else {
        format!(
            " --config-dir {}",
            shell_words::quote(&config.to_string_lossy())
        )
    }
}

/// Only offer local commands for known, locally supported models.
pub(crate) fn catalog_commands(paths: &RuntimePaths, catalog: &mut ModelCatalog) {
    let ModelCatalog::Managed(curated) = catalog else {
        return;
    };
    let host = Host::current();
    let Some(platform) = host.platform else {
        return;
    };
    let flag = config_flag(&absolute(&paths.config), &host);
    let state_flag = host.state_flag(paths);
    if let ModelSwitch::UnreadableSettings { doctor, .. } = &mut curated.switch {
        *doctor = format!("quip doctor{flag}");
    }
    curated.models.retain_mut(|row| {
        if !MODEL_CATALOG.iter().any(|entry| entry.id == row.id) {
            return false;
        }
        row.download = format!("quip model download {}{flag}", row.id);
        row.setup = platform.setup_command(&row.id, &flag, &state_flag);
        true
    });
}

/// Every curated model `host` offers, in catalog order, with its state
/// under the config directory `config`.
pub(crate) fn inventory(config: &Path, host: &Host) -> Inventory {
    let config = absolute(config);
    let config_flag = config_flag(&config, host);
    let settings = read_settings(&config);
    let backend = match &settings {
        Ok(settings) => match &settings.execution {
            ExecutionSettings::ManagedOmlx(managed) => Backend::Managed(managed.model.clone()),
            ExecutionSettings::ManagedLlamaCpp(managed) => Backend::Managed(managed.model.clone()),
            ExecutionSettings::ExternalQwen(_) => Backend::ExternalEndpoint,
            ExecutionSettings::JournalOnly => Backend::NotSetUp,
        },
        Err(reason) => Backend::Unreadable(reason.clone()),
    };
    let Some(platform) = host.platform else {
        return Inventory {
            platform: None,
            backend,
            models: Vec::new(),
            config_flag,
            state_flag: String::new(),
            jobs: ServiceJobs::default(),
        };
    };
    // Setup and `/settings` reuse the earlier install's copy only on a Mac.
    let legacy = match (platform, &host.legacy) {
        (Platform::MacMlx, Some(source)) => source.model_candidates().unwrap_or_default(),
        _ => Vec::new(),
    };
    let models = MODEL_CATALOG
        .iter()
        .filter_map(|entry| {
            let manifest = platform.manifest(entry)?;
            let mut location = settings
                .as_ref()
                .ok()
                .and_then(|settings| settings.model_storage.destination(&config, entry.id).ok());
            let mut installed_tier = None;
            let state = match (&settings, &location) {
                (Err(reason), _) => ModelState::Unknown(reason.clone()),
                (Ok(_), None) => ModelState::Unknown("its saved location is invalid".into()),
                (Ok(settings), Some(path)) => {
                    if let Some((directory, tier)) = platform.verified(&config, entry.id, path) {
                        location = Some(directory);
                        installed_tier = tier;
                        ModelState::Installed
                    } else {
                        let explicit = settings.model_storage.directory.is_some()
                            || settings.model_storage.locations.contains_key(entry.id);
                        let earlier = !explicit && legacy.iter().any(|model| model.id == entry.id);
                        state(&manifest, path, earlier)
                    }
                }
            };
            let (name, size_bytes, quantization) = match installed_tier {
                Some(tier) => (
                    linux_tier_name(entry, tier.id),
                    tier.files.weights_bytes.size + tier.files.projector_bytes.size,
                    Some(tier.id),
                ),
                None => (
                    platform.model_name(entry),
                    manifest.total_bytes(),
                    platform.quantization(entry),
                ),
            };
            Some(ModelRecord {
                entry,
                name,
                size_bytes,
                quantization,
                location,
                state,
            })
        })
        .collect();
    Inventory {
        platform: Some(platform),
        backend,
        models,
        config_flag,
        state_flag: String::new(),
        jobs: ServiceJobs::default(),
    }
}

/// A failed install at another location stays in job history. At the
/// current location, a terminal install can finish outside the service.
pub(super) fn obsolete_failure(config: &Path, job: &ModelJob) -> bool {
    let (Some(platform), Ok(settings)) = (Platform::current(), read_settings(config)) else {
        return false;
    };
    let Ok(path) = settings.model_storage.destination(config, &job.model) else {
        return false;
    };
    job.destination
        .as_ref()
        .is_some_and(|dest| !same_place(dest, &path))
        || platform.verified(config, &job.model, &path).is_some()
}

/// The saved settings, the defaults when there are none, or why they
/// cannot be read, in a few words that name what to fix.
fn read_settings(config: &Path) -> Result<Settings, String> {
    let private = |error: &SettingsError| {
        // "storage must be private and owned by the current user", for the
        // directory from `open` and for the file from `load`.
        matches!(error, SettingsError::Invalid(message) if message.contains("must be private"))
    };
    let store = SettingsStore::open(config).map_err(|error| match &error {
        error if private(error) => "the config directory is not private".to_owned(),
        SettingsError::Io(error) => {
            format!("the config directory could not be read ({})", error.kind())
        }
        _ => "the config directory cannot be used".to_owned(),
    })?;
    match store.load() {
        Ok(snapshot) => Ok(snapshot.settings),
        Err(SettingsError::Missing) => Ok(Settings::default()),
        Err(error) if private(&error) => Err("settings.toml is not private".into()),
        Err(SettingsError::Io(error)) => Err(format!(
            "settings.toml could not be read ({})",
            error.kind()
        )),
        Err(SettingsError::UnsupportedVersion(_)) => {
            Err("settings.toml is from a newer Quip".into())
        }
        Err(_) => Err("settings.toml is invalid".into()),
    }
}

/// Where the files of a model that is not installed stand at `location`.
/// `earlier` says whether the earlier install has the model and no saved
/// location overrides it, so setup and `/settings` would reuse that copy
/// while nothing is at `location`.
fn state(manifest: &ArtifactManifest, location: &Path, earlier: bool) -> ModelState {
    // `quip model download` refuses a destination that is not a private
    // directory of this user, a link to one included.
    match fs::symlink_metadata(location) {
        Ok(metadata)
            if !metadata.is_dir()
                || metadata.uid() != rustix::process::geteuid().as_raw()
                || metadata.mode() & 0o077 != 0 =>
        {
            return ModelState::Unknown("not a private directory".into());
        }
        Ok(_) => {}
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            if earlier {
                return ModelState::EarlierInstall;
            }
        }
        Err(error) => return ModelState::Unknown(error.kind().to_string()),
    }
    match manifest.present_bytes(location) {
        Ok(0) => ModelState::NotDownloaded,
        // An HTTP staging file may have reached full length just before
        // a restart. Only finalized files can be verified in place.
        Ok(bytes) if bytes >= manifest.total_bytes() && complete_copy(manifest, location) => {
            ModelState::Unverified
        }
        Ok(bytes) => ModelState::Partial(bytes),
        Err(error) => ModelState::Unknown(error.kind().to_string()),
    }
}

/// Offline verification accepts older, readable copies if only the owner
/// can change them. Match the verifier's flat file inventory without reading
/// any weights. Only the receipt check can mark a model as installed.
fn complete_copy(manifest: &ArtifactManifest, directory: &Path) -> bool {
    let owner_controlled = |entry: &fs::Metadata| {
        entry.uid() == rustix::process::geteuid().as_raw() && entry.mode() & 0o022 == 0
    };
    if !fs::symlink_metadata(directory).is_ok_and(|dir| dir.is_dir() && owner_controlled(&dir))
        || !manifest.artifacts().iter().all(|file| {
            fs::symlink_metadata(directory.join(file.path())).is_ok_and(|entry| {
                entry.is_file()
                    && entry.nlink() == 1
                    && owner_controlled(&entry)
                    && entry.len() == file.size()
            })
        })
    {
        return false;
    }
    let Ok(mut entries) = fs::read_dir(directory) else {
        return false;
    };
    entries.all(|entry| {
        entry.is_ok_and(|entry| {
            let name = entry.file_name();
            matches!(
                name.to_str(),
                Some(".cache" | ".quip-download" | ".DS_Store")
            ) || manifest.artifacts().iter().any(|file| name == file.path())
        })
    })
}

/// Whether `a` and `b` name the same directory, links resolved where both
/// exist.
fn same_place(a: &Path, b: &Path) -> bool {
    a == b || matches!((fs::canonicalize(a), fs::canonicalize(b)), (Ok(a), Ok(b)) if a == b)
}

fn absolute(path: &Path) -> PathBuf {
    if path.is_absolute() {
        return path.to_owned();
    }
    std::env::current_dir().map_or_else(|_| path.to_owned(), |cwd| cwd.join(path))
}

impl Inventory {
    /// The inventory with `jobs` beside its models.
    pub(crate) fn with_jobs(self, jobs: ServiceJobs) -> Self {
        Self { jobs, ..self }
    }

    fn in_use(&self, id: &str) -> bool {
        matches!(&self.backend, Backend::Managed(model) if model == id)
    }

    /// `model`'s unfinished install job, if it has one. A job whose files
    /// go elsewhere is another config directory's, as when `--config-dir`
    /// names one the service does not use, and is left out.
    fn job(&self, model: &ModelRecord) -> Option<&ModelJob> {
        self.jobs.jobs.iter().find(|job| {
            job.model == model.entry.id
                && match (&job.destination, &model.location) {
                    (Some(destination), Some(location)) => same_place(destination, location),
                    _ => true,
                }
        })
    }

    /// The lines after a table that shows install jobs: where they come
    /// from when the service did not say, and where to see the rest.
    fn job_lines(&self, shown: &[&ModelRecord]) -> Vec<String> {
        if !shown.iter().any(|model| self.job(model).is_some()) {
            return Vec::new();
        }
        let mut lines = Vec::new();
        match &self.jobs.source {
            JobSource::NotRunning => lines.push(
                "The Quip service is not running: these install jobs are from its records, and \
                 continue when it starts, a paused one once it is resumed."
                    .to_owned(),
            ),
            JobSource::Unanswered(reason) => lines.push(crate::terminal_safe(&format!(
                "The Quip service did not answer ({reason}): these install jobs are from its \
                 records."
            ))),
            JobSource::Running | JobSource::Older => {}
        }
        lines.push("`quip model jobs` shows each install job with its next step.".to_owned());
        lines
    }

    /// The command that downloads and verifies `entry`.
    pub(crate) fn download_command(&self, entry: &CatalogEntry) -> String {
        format!("quip model download {}{}", entry.id, self.config_flag)
    }

    /// The command that sets up the managed engine with `model`.
    fn setup_command(&self, platform: Platform, model: &str) -> String {
        platform.setup_command(model, &self.config_flag, &self.state_flag)
    }

    fn doctor_command(&self) -> String {
        format!("quip doctor{}", self.config_flag)
    }

    /// How to choose a curated model as the default.
    fn switch(&self) -> ModelSwitch {
        match &self.backend {
            Backend::Unreadable(reason) => ModelSwitch::UnreadableSettings {
                reason: reason.clone(),
                doctor: self.doctor_command(),
            },
            Backend::Managed(_) => ModelSwitch::SettingsNextTurn,
            Backend::NotSetUp | Backend::ExternalEndpoint => ModelSwitch::Setup,
        }
    }

    /// What `/model` lists: `None` where Quip manages no engine.
    pub(crate) fn catalog(&self) -> Option<ModelCatalog> {
        let platform = self.platform?;
        if self.backend == Backend::ExternalEndpoint {
            return Some(ModelCatalog::ExternalEndpoint);
        }
        let models = self
            .models
            .iter()
            .map(|model| CatalogModel {
                id: model.entry.id.into(),
                name: model.name.into(),
                size: human_bytes(model.size_bytes),
                state: match &model.state {
                    ModelState::Installed => CatalogModelState::Installed,
                    ModelState::NotDownloaded => CatalogModelState::NotDownloaded,
                    ModelState::Partial(bytes) => CatalogModelState::Partial(human_bytes(*bytes)),
                    ModelState::Unverified => CatalogModelState::Unverified,
                    ModelState::EarlierInstall => CatalogModelState::EarlierInstall,
                    ModelState::Unknown(reason) => CatalogModelState::Unknown(reason.clone()),
                },
                download: self.download_command(model.entry),
                setup: self.setup_command(platform, model.entry.id),
                install: self.install_facts(platform, model),
            })
            .collect();
        Some(ModelCatalog::Managed(CuratedModels {
            models,
            switch: self.switch(),
        }))
    }

    /// What `/model`'s install confirmation shows of `model`: where it comes
    /// from, what is already here, the free space where it goes and the
    /// license the catalog records for it.
    fn install_facts(&self, platform: Platform, model: &ModelRecord) -> InstallFacts {
        let artifact = platform.artifact(model.entry);
        let present_bytes = match &model.state {
            ModelState::Installed | ModelState::Unverified => Some(model.size_bytes),
            ModelState::NotDownloaded | ModelState::EarlierInstall => Some(0),
            ModelState::Partial(bytes) => Some(*bytes),
            ModelState::Unknown(_) => None,
        };
        let space = model
            .location
            .as_deref()
            .and_then(|location| download_space(location).ok());
        InstallFacts {
            repository: artifact.repository.into(),
            revision: artifact.revision.into(),
            total_bytes: model.size_bytes,
            present_bytes,
            // Match the service's canonical job path even when a parent is
            // a link and the job has yet to create the model directory.
            destination: model
                .location
                .as_deref()
                .and_then(|path| super::existing_location(path).ok()),
            free_bytes: space.map(|space| space.free_bytes),
            margin_bytes: space.map_or(0, |space| space.margin_bytes),
            license: Some(model.entry.license.label().to_owned()),
            quantization: model.quantization.map(str::to_owned),
            configured: self.in_use(model.entry.id),
        }
    }

    /// The line that says the settings could not be read, if they could
    /// not.
    fn unreadable_line(&self) -> Option<String> {
        match &self.backend {
            Backend::Unreadable(reason) => Some(format!(
                "Quip could not read its settings: {}. `{}` shows what to fix.",
                crate::terminal_safe(reason),
                crate::terminal_safe(&self.doctor_command())
            )),
            _ => None,
        }
    }

    /// Show each model once. Complete local copies with stale or missing
    /// receipts belong beside verified copies, with the offline repair step.
    pub(crate) fn write_overview(&self, json: bool, mut output: impl Write) -> io::Result<()> {
        let mut models = self.models.clone();
        if let Some(platform) = self.platform {
            for model in &mut models {
                show_unverified_copy(platform, model);
            }
        }
        let (installed, available): (Vec<_>, Vec<_>) = models.iter().partition(|model| {
            matches!(model.state, ModelState::Installed | ModelState::Unverified)
        });
        if json {
            return write_json(
                &json!({
                    "platform": self.platform.map(Platform::label),
                    "external_endpoint": self.backend == Backend::ExternalEndpoint,
                    "service": self.jobs.source.as_str(),
                    "installed": installed.iter().map(|model| self.installed_record(model)).collect::<Vec<_>>(),
                    "available": available.iter().map(|model| self.available_record(model)).collect::<Vec<_>>(),
                }),
                output,
            );
        }
        if self.platform.is_none() {
            return writeln!(output, "{UNSUPPORTED}");
        }
        if let Some(line) = self.unreadable_line() {
            writeln!(output, "{line}\n")?;
        }
        writeln!(output, "Installed models")?;
        if installed.is_empty() {
            writeln!(output, "No installed models found.")?;
        } else {
            self.write_installed_table(&installed, &mut output)?;
            writeln!(
                output,
                "\nRun `quip models verify{}` to verify local files offline.",
                crate::terminal_safe(&self.config_flag)
            )?;
        }
        writeln!(output, "\nAvailable to download")?;
        if available.is_empty() {
            writeln!(output, "All catalog models are present.")?;
        } else {
            self.write_available_table(&available, &mut output)?;
        }
        let jobs = self.job_lines(&self.models.iter().collect::<Vec<_>>());
        if !jobs.is_empty() {
            writeln!(output, "\n{}", jobs.join("\n"))?;
        }
        Ok(())
    }

    fn installed_record(&self, model: &ModelRecord) -> Value {
        let mut record = json!({
            "id": model.entry.id,
            "name": model.name,
            "size_bytes": model.size_bytes,
            "location": model.location,
            "verification": "verified",
            "in_use": self.in_use(model.entry.id),
            "job": self.job(model),
        });
        match &model.state {
            ModelState::Unverified => record["verification"] = json!("unverified"),
            ModelState::Unknown(reason) => {
                record["verification"] = json!("unknown");
                record["reason"] = json!(reason);
            }
            _ => {}
        }
        record
    }

    /// `quip model list`: the installed curated models, and those whose
    /// files could not be checked, which may be installed.
    pub(crate) fn write_list(&self, json: bool, mut output: impl Write) -> io::Result<()> {
        let listed: Vec<_> = self
            .models
            .iter()
            .filter(|model| matches!(model.state, ModelState::Installed | ModelState::Unknown(_)))
            .collect();
        if json {
            let models: Vec<Value> = listed
                .iter()
                .map(|model| self.installed_record(model))
                .collect();
            return write_json(
                &json!({
                    "platform": self.platform.map(Platform::label),
                    "service": self.jobs.source.as_str(),
                    "models": models,
                }),
                output,
            );
        }
        if self.platform.is_none() {
            return writeln!(output, "{UNSUPPORTED}");
        }
        if listed.is_empty() {
            return writeln!(
                output,
                "No curated models are installed. `quip model available` lists the models to download."
            );
        }
        self.write_installed_table(&listed, &mut output)?;
        let jobs = self.job_lines(&listed);
        if !jobs.is_empty() {
            writeln!(output, "\n{}", jobs.join("\n"))?;
        }
        if let Some(line) = self.unreadable_line() {
            writeln!(output, "\n{line}")?;
        }
        Ok(())
    }

    fn write_installed_table(
        &self,
        listed: &[&ModelRecord],
        output: &mut impl Write,
    ) -> io::Result<()> {
        let rows = listed
            .iter()
            .map(|model| {
                let mut state = match (&model.state, self.in_use(model.entry.id)) {
                    (ModelState::Unknown(reason), _) => {
                        format!("could not check: {}", crate::terminal_safe(reason))
                    }
                    (ModelState::Unverified, _) => "needs verification".to_owned(),
                    (_, true) => "verified, in use".to_owned(),
                    (_, false) => "verified".to_owned(),
                };
                if let Some(job) = self.job(model) {
                    state.push_str(&format!(", install job {}", job.short_state()));
                }
                [
                    model.entry.id.to_owned(),
                    model.name.to_owned(),
                    human_bytes(model.size_bytes),
                    state,
                    model
                        .location
                        .as_ref()
                        .map(|path| crate::terminal_safe(&path.display().to_string()))
                        .unwrap_or_default(),
                ]
            })
            .collect();
        write_table(["id", "name", "size", "state", "location"], rows, output)
    }

    fn available_record(&self, model: &ModelRecord) -> Value {
        let (state, present) = match &model.state {
            ModelState::Installed => unreachable!("installed models are left out"),
            ModelState::NotDownloaded => ("not_downloaded", json!(0)),
            ModelState::Partial(bytes) => ("partial", json!(bytes)),
            ModelState::Unverified => ("unverified", json!(model.size_bytes)),
            ModelState::EarlierInstall => ("earlier_install", json!(0)),
            ModelState::Unknown(_) => ("unknown", Value::Null),
        };
        let mut record = json!({
            "id": model.entry.id,
            "name": model.name,
            "size_bytes": model.size_bytes,
            "state": state,
            "present_bytes": present,
            "location": model.location,
            "in_use": self.in_use(model.entry.id),
            "command": self.download_command(model.entry),
            "job": self.job(model),
        });
        if let ModelState::Unknown(reason) = &model.state {
            record["reason"] = json!(reason);
        }
        record
    }

    /// `quip model available`: the curated models not installed, with the
    /// command that downloads each.
    pub(crate) fn write_available(&self, json: bool, mut output: impl Write) -> io::Result<()> {
        let available: Vec<_> = self
            .models
            .iter()
            .filter(|model| model.state != ModelState::Installed)
            .collect();
        let external = self.backend == Backend::ExternalEndpoint;
        if json {
            let models: Vec<Value> = available
                .iter()
                .map(|model| self.available_record(model))
                .collect();
            return write_json(
                &json!({
                    "platform": self.platform.map(Platform::label),
                    "external_endpoint": external,
                    "service": self.jobs.source.as_str(),
                    "models": models,
                }),
                output,
            );
        }
        let Some(platform) = self.platform else {
            return writeln!(output, "{UNSUPPORTED}");
        };
        if external {
            writeln!(
                output,
                "Models are managed by your inference server. These downloads are for Quip's \
                 managed engine."
            )?;
        }
        if let Some(line) = self.unreadable_line() {
            writeln!(output, "{line}")?;
        }
        if available.is_empty() {
            return writeln!(
                output,
                "Every curated model for this platform is installed. `quip model list` shows where."
            );
        }
        self.write_available_table(&available, &mut output)?;
        let jobs = self.job_lines(&available);
        if !jobs.is_empty() {
            writeln!(output, "\n{}", jobs.join("\n"))?;
        }
        let switch = self.switch();
        if matches!(switch, ModelSwitch::UnreadableSettings { .. }) {
            return Ok(());
        }
        let setup = crate::terminal_safe(&self.setup_command(platform, "ID"));
        writeln!(
            output,
            "\nA download stages and verifies the files, resumes a partial one, and only \
             verifies files already in place."
        )?;
        writeln!(
            output,
            "{}",
            match switch {
                ModelSwitch::Settings => "To make a downloaded model the default, choose it \
                                          in /settings on the Model row."
                    .to_owned(),
                ModelSwitch::SettingsNextTurn => "Choose a downloaded model in /settings on the \
                    Model row. Once the engine lists it, chats without their own model use it on \
                    the next turn."
                    .to_owned(),
                _ => format!(
                    "To run a model on Quip's managed engine, `{setup}` sets the engine up with \
                     it, downloading it if needed."
                ),
            }
        )?;
        if available
            .iter()
            .any(|model| model.state == ModelState::EarlierInstall)
        {
            let reuse = match switch {
                ModelSwitch::Setup | ModelSwitch::SettingsNextTurn => format!("`{setup}` verifies"),
                _ => "choosing the model in /settings on the Model row verifies".to_owned(),
            };
            writeln!(
                output,
                "A model in the earlier install needs no download: {reuse} and reuses its files."
            )?;
        }
        Ok(())
    }

    fn write_available_table(
        &self,
        available: &[&ModelRecord],
        output: &mut impl Write,
    ) -> io::Result<()> {
        let rows = available
            .iter()
            .map(|model| {
                let state = match &model.state {
                    ModelState::Installed => unreachable!("installed models are left out"),
                    ModelState::NotDownloaded => "not downloaded".to_owned(),
                    ModelState::Partial(bytes) => {
                        format!("partial, {} present", human_bytes(*bytes))
                    }
                    ModelState::Unverified => "downloaded, not verified".to_owned(),
                    ModelState::EarlierInstall => "in the earlier install".to_owned(),
                    ModelState::Unknown(reason) => {
                        format!("could not check: {}", crate::terminal_safe(reason))
                    }
                };
                // A job that downloads or verifies says how far it is; the
                // files of a queued, checking or paused one are as found.
                let state = match self.job(model) {
                    Some(job)
                        if matches!(
                            job.phase,
                            ModelJobPhase::Downloading | ModelJobPhase::Verifying
                        ) =>
                    {
                        crate::terminal_safe(&format!(
                            "{}, {}",
                            job.short_state(),
                            job.progress_line()
                        ))
                    }
                    Some(job) => format!("{}, {state}", job.phase.as_str()),
                    None => state,
                };
                [
                    model.entry.id.to_owned(),
                    model.name.to_owned(),
                    human_bytes(model.size_bytes),
                    state,
                    crate::terminal_safe(&self.download_command(model.entry)),
                ]
            })
            .collect();
        write_table(
            ["id", "name", "size", "state", "install with"],
            rows,
            output,
        )
    }
}

/// Only the overview treats a complete earlier copy or an alternate GGUF
/// tier as local. The download catalog still requires a private destination
/// and describes the default tier until a receipt matches.
fn show_unverified_copy(platform: Platform, model: &mut ModelRecord) {
    use quip_models::catalog::{linux_ladder, linux_tier_manifest};
    let Some(directory) = &model.location else {
        return;
    };
    if matches!(model.state, ModelState::Unknown(_))
        && platform
            .manifest(model.entry)
            .is_some_and(|manifest| complete_copy(&manifest, directory))
    {
        model.state = ModelState::Unverified;
        return;
    }
    if platform != Platform::LinuxGguf
        || !matches!(
            model.state,
            ModelState::Partial(_) | ModelState::NotDownloaded | ModelState::Unknown(_)
        )
    {
        return;
    }
    for tier in linux_ladder(model.entry)
        .iter()
        .filter(|tier| tier.downloadable() && tier.id != linux_setup_tier(model.entry).id)
    {
        let Ok(manifest) = linux_tier_manifest(model.entry, tier) else {
            continue;
        };
        if complete_copy(&manifest, directory) {
            model.name = linux_tier_name(model.entry, tier.id);
            model.size_bytes = manifest.total_bytes();
            model.quantization = Some(tier.id);
            model.state = ModelState::Unverified;
            return;
        }
    }
}

const UNSUPPORTED: &str = "Quip offers no curated models on this platform: its managed engines \
                           need an Apple Silicon Mac or x86_64 Linux.";

/// What `quip model download` says first on a platform where Quip manages
/// no engine, where it still downloads the files `target_os` picks.
pub(crate) fn download_notice(platform: Option<Platform>) -> Option<&'static str> {
    platform.is_none().then_some(
        "Notice: Quip manages no inference engine on this platform, which needs an Apple Silicon \
         Mac or x86_64 Linux, so `quip model list` and /model will not list these files. \
         Downloading them anyway.",
    )
}

fn write_json(value: &Value, mut output: impl Write) -> io::Result<()> {
    serde_json::to_writer_pretty(&mut output, value)?;
    writeln!(output)?;
    output.flush()
}

/// Left-aligned columns two spaces apart, as `quip --list-models` prints.
fn write_table<const N: usize>(
    header: [&str; N],
    rows: Vec<[String; N]>,
    output: &mut impl Write,
) -> io::Result<()> {
    let header = header.map(str::to_owned);
    let mut widths = [0; N];
    for row in std::iter::once(&header).chain(&rows) {
        for (width, cell) in widths.iter_mut().zip(row) {
            *width = (*width).max(cell.chars().count());
        }
    }
    for row in std::iter::once(&header).chain(&rows) {
        let cells: Vec<String> = row
            .iter()
            .zip(widths)
            .map(|(cell, width)| format!("{cell:<width$}"))
            .collect();
        writeln!(output, "{}", cells.join("  ").trim_end())?;
    }
    output.flush()
}

#[test]
fn overview_offers_offline_verification_for_complete_owner_controlled_copies() {
    use quip_runtime::models::storage::prepare_destination;
    use std::os::unix::fs::PermissionsExt;

    for platform in [Platform::MacMlx, Platform::LinuxGguf] {
        let root = tempfile::tempdir().unwrap();
        let config = prepare_destination(&root.path().join(".quip")).unwrap();
        let host = Host {
            platform: Some(platform),
            legacy: None,
            defaults: Some(RuntimePaths::new(root.path().join("state"), &config).unwrap()),
        };
        let entry = &MODEL_CATALOG[0];
        let directory = config.join("models").join(entry.id);
        match platform {
            Platform::MacMlx => omlx::sparse_verified_fixture(&config, entry.id, &directory),
            Platform::LinuxGguf => {
                llama_weights::sparse_verified_fixture(&config, entry.id, &directory)
            }
        }
        let manifest = platform.manifest(entry).unwrap();
        let file = directory.join(manifest.artifacts()[0].path());
        fs::set_permissions(&directory, fs::Permissions::from_mode(0o755)).unwrap();
        // Changing a file's mode invalidates the receipt while leaving all bytes in place.
        fs::set_permissions(&file, fs::Permissions::from_mode(0o644)).unwrap();
        let overview = || {
            let inventory = inventory(&config, &host);
            let mut output = Vec::new();
            inventory.write_overview(true, &mut output).unwrap();
            serde_json::from_slice::<Value>(&output).unwrap()
        };
        let shown = overview();
        assert_eq!(shown["installed"][0]["id"], entry.id);
        assert_eq!(shown["installed"][0]["verification"], "unverified");
        assert!(
            shown["available"]
                .as_array()
                .unwrap()
                .iter()
                .all(|row| row["id"] != entry.id)
        );
        assert!(prepare_destination(&directory).is_err());
        assert_eq!(
            inventory(&config, &host).models[0].state,
            ModelState::Unknown("not a private directory".into())
        );

        fs::set_permissions(&directory, fs::Permissions::from_mode(0o775)).unwrap();
        assert_eq!(overview()["installed"], json!([]));
        fs::set_permissions(&directory, fs::Permissions::from_mode(0o755)).unwrap();
        fs::set_permissions(&file, fs::Permissions::from_mode(0o666)).unwrap();
        assert_eq!(overview()["installed"], json!([]));
        fs::remove_file(&file).unwrap();
        assert_eq!(overview()["installed"], json!([]));
    }
}

#[cfg(test)]
mod tests;
