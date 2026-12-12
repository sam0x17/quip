//! What `quip model list`, `quip model available` and `/model` show: each
//! curated model this platform offers and where its files stand. "Installed"
//! means what `quip model download` and the daemon mean by it: the files in
//! the model's storage directory match their verification receipt. Only
//! receipts and file metadata are read, never the weights, so a check takes
//! milliseconds, and what cannot be read is a model's state, not an error.

use quip_models::{
    catalog::{
        CatalogEntry, MODEL_CATALOG, ModelVariant, linux_download_manifest, mac_download_manifest,
    },
    download::ArtifactManifest,
    mirror::fetch::human_bytes,
};
use quip_runtime::{
    engine::{llama_weights, omlx},
    settings::{ExecutionSettings, Settings, SettingsError, SettingsStore},
};
use quip_tui::settings::{CatalogModel, CatalogModelState, ModelCatalog};
use serde_json::{Value, json};
use std::{
    io::{self, Write},
    path::{Path, PathBuf},
};

/// The platforms with a managed engine and the artifacts it runs.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Platform {
    /// Apple Silicon macOS: the 8-bit MLX snapshots oMLX serves.
    MacMlx,
    /// x86_64 Linux: the Q3_K_M GGUF candidates llama.cpp serves.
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

    /// Whether `location` holds `model`'s files as its receipt under
    /// `config` records them, without rereading the weights.
    fn verified(self, config: &Path, model: &str, location: &Path) -> bool {
        match self {
            Self::MacMlx => omlx::verified_model_path(config, model, location).is_ok(),
            Self::LinuxGguf => llama_weights::verified_model_path(config, model, location).is_ok(),
        }
    }

    pub(crate) fn model_name(self, entry: &CatalogEntry) -> &'static str {
        match (self, entry.variant) {
            (Self::MacMlx, _) => entry.name,
            (Self::LinuxGguf, ModelVariant::Abliterated) => "Qwen4 35B A3B Uncensored (Q3_K_M)",
            (Self::LinuxGguf, ModelVariant::Standard) => "Qwen4 35B A3B Standard (Q3_K_M)",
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
    /// No engine yet: journal-only, no settings, or settings Quip cannot read.
    NotSetUp,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum ModelState {
    /// The files match their verification receipt.
    Installed,
    NotDownloaded,
    /// Bytes are present, from a stopped download or files not verified yet.
    Partial(u64),
    /// A short reason, such as `permission denied`.
    Unknown(String),
}

#[derive(Clone, Debug)]
pub(crate) struct ModelRecord {
    pub(crate) entry: &'static CatalogEntry,
    pub(crate) name: &'static str,
    pub(crate) size_bytes: u64,
    /// Where `quip model download` puts it; `None` when the settings that
    /// say so cannot be read.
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
}

/// Every curated model `platform` offers, in catalog order, with its state
/// under the config directory `config`.
pub(crate) fn inventory(config: &Path, platform: Option<Platform>) -> Inventory {
    let config = absolute(config);
    let settings = match SettingsStore::open(&config).and_then(|store| store.load()) {
        Ok(snapshot) => Ok(snapshot.settings),
        Err(SettingsError::Missing) => Ok(Settings::default()),
        Err(_) => Err("settings.toml could not be read"),
    };
    let backend = match &settings {
        Ok(settings) => match &settings.execution {
            ExecutionSettings::ManagedOmlx(managed) => Backend::Managed(managed.model.clone()),
            ExecutionSettings::ManagedLlamaCpp(managed) => Backend::Managed(managed.model.clone()),
            ExecutionSettings::ExternalQwen(_) => Backend::ExternalEndpoint,
            ExecutionSettings::JournalOnly => Backend::NotSetUp,
        },
        Err(_) => Backend::NotSetUp,
    };
    let Some(platform) = platform else {
        return Inventory {
            platform,
            backend,
            models: Vec::new(),
        };
    };
    let models = MODEL_CATALOG
        .iter()
        .filter_map(|entry| {
            let manifest = platform.manifest(entry)?;
            let location = settings
                .as_ref()
                .ok()
                .and_then(|settings| settings.model_storage.destination(&config, entry.id).ok());
            let state = match (&settings, &location) {
                (Err(reason), _) => ModelState::Unknown((*reason).into()),
                (Ok(_), None) => ModelState::Unknown("its saved location is invalid".into()),
                (Ok(_), Some(location)) => state(platform, &config, entry, &manifest, location),
            };
            Some(ModelRecord {
                entry,
                name: platform.model_name(entry),
                size_bytes: manifest.total_bytes(),
                location,
                state,
            })
        })
        .collect();
    Inventory {
        platform: Some(platform),
        backend,
        models,
    }
}

fn state(
    platform: Platform,
    config: &Path,
    entry: &CatalogEntry,
    manifest: &ArtifactManifest,
    location: &Path,
) -> ModelState {
    if platform.verified(config, entry.id, location) {
        return ModelState::Installed;
    }
    match manifest.present_bytes(location) {
        Ok(0) => ModelState::NotDownloaded,
        Ok(bytes) => ModelState::Partial(bytes),
        Err(error) => ModelState::Unknown(error.kind().to_string()),
    }
}

fn absolute(path: &Path) -> PathBuf {
    if path.is_absolute() {
        return path.to_owned();
    }
    std::env::current_dir().map_or_else(|_| path.to_owned(), |cwd| cwd.join(path))
}

impl Inventory {
    fn in_use(&self, id: &str) -> bool {
        matches!(&self.backend, Backend::Managed(model) if model == id)
    }

    /// What `/model` lists: `None` where Quip manages no engine.
    pub(crate) fn catalog(&self) -> Option<ModelCatalog> {
        self.platform?;
        if self.backend == Backend::ExternalEndpoint {
            return Some(ModelCatalog::ExternalEndpoint);
        }
        Some(ModelCatalog::Managed(
            self.models
                .iter()
                .map(|model| CatalogModel {
                    id: model.entry.id.into(),
                    name: model.name.into(),
                    size: human_bytes(model.size_bytes),
                    state: match &model.state {
                        ModelState::Installed => CatalogModelState::Installed,
                        ModelState::NotDownloaded => CatalogModelState::NotDownloaded,
                        ModelState::Partial(bytes) => {
                            CatalogModelState::Partial(human_bytes(*bytes))
                        }
                        ModelState::Unknown(reason) => CatalogModelState::Unknown(reason.clone()),
                    },
                })
                .collect(),
        ))
    }

    /// `quip model list`: the installed curated models.
    pub(crate) fn write_list(&self, json: bool, mut output: impl Write) -> io::Result<()> {
        let installed: Vec<_> = self
            .models
            .iter()
            .filter(|model| model.state == ModelState::Installed)
            .collect();
        if json {
            let models: Vec<Value> = installed
                .iter()
                .map(|model| {
                    json!({
                        "id": model.entry.id,
                        "name": model.name,
                        "size_bytes": model.size_bytes,
                        "location": model.location,
                        "verification": "verified",
                        "in_use": self.in_use(model.entry.id),
                    })
                })
                .collect();
            return write_json(
                &json!({ "platform": self.platform.map(Platform::label), "models": models }),
                output,
            );
        }
        if self.platform.is_none() {
            return writeln!(output, "{UNSUPPORTED}");
        }
        if installed.is_empty() {
            return writeln!(
                output,
                "No curated models are installed. `quip model available` lists the models to download."
            );
        }
        let rows = installed
            .iter()
            .map(|model| {
                let state = if self.in_use(model.entry.id) {
                    "verified, in use"
                } else {
                    "verified"
                };
                [
                    model.entry.id.to_owned(),
                    model.name.to_owned(),
                    human_bytes(model.size_bytes),
                    state.to_owned(),
                    model
                        .location
                        .as_ref()
                        .map(|path| crate::terminal_safe(&path.display().to_string()))
                        .unwrap_or_default(),
                ]
            })
            .collect();
        write_table(
            ["id", "name", "size", "state", "location"],
            rows,
            &mut output,
        )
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
                .map(|model| {
                    let (state, present, reason) = match &model.state {
                        ModelState::Installed => unreachable!("installed models are left out"),
                        ModelState::NotDownloaded => ("not_downloaded", 0, None),
                        ModelState::Partial(bytes) => ("partial", *bytes, None),
                        ModelState::Unknown(reason) => ("unknown", 0, Some(reason)),
                    };
                    let mut record = json!({
                        "id": model.entry.id,
                        "name": model.name,
                        "size_bytes": model.size_bytes,
                        "state": state,
                        "present_bytes": present,
                        "location": model.location,
                        "command": download_command(model.entry),
                    });
                    if let Some(reason) = reason {
                        record["reason"] = json!(reason);
                    }
                    record
                })
                .collect();
            return write_json(
                &json!({
                    "platform": self.platform.map(Platform::label),
                    "external_endpoint": external,
                    "models": models,
                }),
                output,
            );
        }
        if self.platform.is_none() {
            return writeln!(output, "{UNSUPPORTED}");
        }
        if external {
            writeln!(
                output,
                "Models are managed by your inference server. These downloads are for Quip's \
                 managed engine."
            )?;
        }
        if available.is_empty() {
            return writeln!(
                output,
                "Every curated model for this platform is installed. `quip model list` shows where."
            );
        }
        let rows = available
            .iter()
            .map(|model| {
                let state = match &model.state {
                    ModelState::Installed => unreachable!("installed models are left out"),
                    ModelState::NotDownloaded => "not downloaded".to_owned(),
                    ModelState::Partial(bytes) => {
                        format!("partial, {} present", human_bytes(*bytes))
                    }
                    ModelState::Unknown(reason) => {
                        format!("could not check: {}", crate::terminal_safe(reason))
                    }
                };
                [
                    model.entry.id.to_owned(),
                    model.name.to_owned(),
                    human_bytes(model.size_bytes),
                    state,
                    download_command(model.entry),
                ]
            })
            .collect();
        write_table(
            ["id", "name", "size", "state", "install with"],
            rows,
            &mut output,
        )?;
        writeln!(
            output,
            "\nA download stages and verifies the files, and resumes a partial one. To switch \
             every chat to a downloaded model, choose it in /settings under Model for all Quip \
             agents."
        )
    }
}

const UNSUPPORTED: &str = "Quip offers no curated models on this platform: its managed engines \
                           need an Apple Silicon Mac or x86_64 Linux.";

pub(crate) fn download_command(entry: &CatalogEntry) -> String {
    format!("quip model download {}", entry.id)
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

#[cfg(test)]
mod tests {
    use super::*;
    use quip_models::catalog::catalog_entry;
    use quip_runtime::settings::{ExternalQwenSettings, ManagedLlamaSettings};
    use std::{
        fs,
        os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt},
    };

    /// A throwaway home with a private `.quip`, canonical so receipts name
    /// the paths the checks see.
    fn home() -> (tempfile::TempDir, PathBuf) {
        let root = tempfile::tempdir().unwrap();
        let config = root.path().canonicalize().unwrap().join(".quip");
        fs::DirBuilder::new().mode(0o700).create(&config).unwrap();
        (root, config)
    }

    /// Sparse files of the pinned sizes with a receipt that records them,
    /// as a finished `quip model download` leaves them.
    fn install(platform: Platform, config: &Path, model: &str) {
        let weights = config.join("models").join(model);
        match platform {
            Platform::MacMlx => omlx::sparse_verified_fixture(config, model, &weights),
            Platform::LinuxGguf => {
                llama_weights::sparse_verified_fixture(config, model, &weights);
            }
        }
    }

    /// The first pinned file of `model` in place at its full size, and no
    /// receipt: a download that stopped after one file. Returns its size.
    fn start_download(platform: Platform, config: &Path, model: &str) -> u64 {
        let manifest = platform.manifest(catalog_entry(model).unwrap()).unwrap();
        let artifact = &manifest.artifacts()[0];
        let path = config.join("models").join(model).join(artifact.path());
        fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(path.parent().unwrap())
            .unwrap();
        fs::OpenOptions::new()
            .create_new(true)
            .write(true)
            .mode(0o600)
            .open(&path)
            .unwrap()
            .set_len(artifact.size())
            .unwrap();
        artifact.size()
    }

    fn text(write: impl FnOnce(&mut Vec<u8>) -> io::Result<()>) -> String {
        let mut output = Vec::new();
        write(&mut output).unwrap();
        String::from_utf8(output).unwrap()
    }

    /// A table row's cells, which are two or more spaces apart.
    fn cells(row: &str) -> Vec<&str> {
        row.split("  ")
            .map(str::trim)
            .filter(|cell| !cell.is_empty())
            .collect()
    }

    fn json(write: impl FnOnce(&mut Vec<u8>) -> io::Result<()>) -> Value {
        serde_json::from_str(&text(write)).unwrap()
    }

    /// A fresh home has nothing installed and offers both curated models,
    /// each with its size and the command that downloads it, and writes no
    /// file to find that out.
    #[test]
    fn a_fresh_home_lists_both_curated_models_as_available() {
        for platform in [Platform::MacMlx, Platform::LinuxGguf] {
            let (_root, config) = home();
            let inventory = inventory(&config, Some(platform));
            assert_eq!(inventory.backend, Backend::NotSetUp);
            assert_eq!(
                text(|output| inventory.write_list(false, output)),
                "No curated models are installed. `quip model available` lists the models to \
                 download.\n"
            );
            assert_eq!(
                json(|output| inventory.write_list(true, output)),
                json!({ "platform": platform.label(), "models": [] })
            );
            let shown = text(|output| inventory.write_available(false, output));
            let lines: Vec<&str> = shown.lines().collect();
            assert_eq!(
                lines[0].split_whitespace().collect::<Vec<_>>(),
                ["id", "name", "size", "state", "install", "with"]
            );
            let standard = catalog_entry("qwen4-standard").unwrap();
            let size = platform.manifest(standard).unwrap().total_bytes();
            assert_eq!(
                cells(lines[2]),
                [
                    "qwen4-standard",
                    platform.model_name(standard),
                    &human_bytes(size),
                    "not downloaded",
                    "quip model download qwen4-standard",
                ],
                "{shown}"
            );
            assert!(lines[1].starts_with("qwen4-abliterated  "), "{shown}");
            assert!(
                shown.ends_with(
                    "\nA download stages and verifies the files, and resumes a partial one. To \
                     switch every chat to a downloaded model, choose it in /settings under Model \
                     for all Quip agents.\n"
                ),
                "{shown}"
            );
            let listed = json(|output| inventory.write_available(true, output));
            assert_eq!(listed["platform"], platform.label());
            assert_eq!(listed["external_endpoint"], false);
            assert_eq!(
                listed["models"][1],
                json!({
                    "id": "qwen4-standard",
                    "name": platform.model_name(standard),
                    "size_bytes": size,
                    "state": "not_downloaded",
                    "present_bytes": 0,
                    "location": config.join("models/qwen4-standard"),
                    "command": "quip model download qwen4-standard",
                })
            );
            assert_eq!(fs::read_dir(&config).unwrap().count(), 0, "nothing written");
        }
    }

    /// A model whose files match their receipt is installed, and one whose
    /// download stopped is available with the bytes it has, on each
    /// platform's own artifacts; `/model` gets the same states.
    #[test]
    fn receipts_make_a_model_installed_and_present_files_partial() {
        for platform in [Platform::MacMlx, Platform::LinuxGguf] {
            let (_root, config) = home();
            install(platform, &config, "qwen4-abliterated");
            let present = start_download(platform, &config, "qwen4-standard");
            let inventory = inventory(&config, Some(platform));
            let states: Vec<_> = inventory
                .models
                .iter()
                .map(|model| (model.entry.id, model.state.clone()))
                .collect();
            assert_eq!(
                states,
                [
                    ("qwen4-abliterated", ModelState::Installed),
                    ("qwen4-standard", ModelState::Partial(present)),
                ]
            );

            let abliterated = catalog_entry("qwen4-abliterated").unwrap();
            let location = config.join("models/qwen4-abliterated");
            let shown = text(|output| inventory.write_list(false, output));
            let lines: Vec<&str> = shown.lines().collect();
            assert_eq!(lines.len(), 2, "{shown}");
            assert_eq!(
                cells(lines[1]),
                [
                    "qwen4-abliterated",
                    platform.model_name(abliterated),
                    &human_bytes(platform.manifest(abliterated).unwrap().total_bytes()),
                    "verified",
                    &location.display().to_string(),
                ]
            );
            let listed = json(|output| inventory.write_list(true, output));
            assert_eq!(listed["models"][0]["id"], "qwen4-abliterated");
            assert_eq!(listed["models"][0]["verification"], "verified");
            assert_eq!(listed["models"][0]["in_use"], false);
            assert_eq!(listed["models"][0]["location"], json!(location));
            assert_eq!(listed["models"].as_array().unwrap().len(), 1);

            let shown = text(|output| inventory.write_available(false, output));
            assert!(!shown.contains("qwen4-abliterated"), "{shown}");
            assert!(
                shown.contains(&format!(
                    "partial, {} present  quip model download qwen4-standard",
                    human_bytes(present)
                )),
                "{shown}"
            );
            let available = json(|output| inventory.write_available(true, output));
            assert_eq!(available["models"].as_array().unwrap().len(), 1);
            assert_eq!(available["models"][0]["state"], "partial");
            assert_eq!(available["models"][0]["present_bytes"], present);

            let Some(ModelCatalog::Managed(catalog)) = inventory.catalog() else {
                panic!("a managed catalog");
            };
            assert_eq!(catalog[0].state, CatalogModelState::Installed);
            assert_eq!(
                catalog[1].state,
                CatalogModelState::Partial(human_bytes(present))
            );
            assert_eq!(catalog[1].id, "qwen4-standard");

            // A file changed after verification no longer matches the
            // receipt, so the model is not installed.
            let manifest = platform.manifest(abliterated).unwrap();
            let file = location.join(manifest.artifacts()[0].path());
            fs::set_permissions(&file, fs::Permissions::from_mode(0o644)).unwrap();
            let inventory = super::inventory(&config, Some(platform));
            assert_eq!(
                inventory.models[0].state,
                ModelState::Partial(manifest.total_bytes())
            );
        }
    }

    /// The engine the settings choose decides "in use" and whether `/model`
    /// offers downloads at all; settings Quip cannot read make every state
    /// unknown rather than an error.
    #[test]
    fn the_saved_engine_marks_the_model_in_use_or_hands_models_to_the_server() {
        let (_root, config) = home();
        let store = SettingsStore::open(&config).unwrap();
        let saved = store
            .initialize(Settings {
                execution: ExecutionSettings::ManagedLlamaCpp(ManagedLlamaSettings::default()),
                ..Settings::default()
            })
            .unwrap();
        install(Platform::LinuxGguf, &config, "qwen4-abliterated");
        let inventory = inventory(&config, Some(Platform::LinuxGguf));
        assert_eq!(
            inventory.backend,
            Backend::Managed("qwen4-abliterated".into())
        );
        let shown = text(|output| inventory.write_list(false, output));
        assert!(shown.contains("  verified, in use  "), "{shown}");
        assert_eq!(
            json(|output| inventory.write_list(true, output))["models"][0]["in_use"],
            true
        );

        store
            .update(
                &saved.stamp,
                Settings {
                    execution: ExecutionSettings::ExternalQwen(ExternalQwenSettings::default()),
                    ..Settings::default()
                },
            )
            .unwrap();
        let inventory = super::inventory(&config, Some(Platform::LinuxGguf));
        assert_eq!(inventory.catalog(), Some(ModelCatalog::ExternalEndpoint));
        let shown = text(|output| inventory.write_available(false, output));
        assert!(
            shown.starts_with(
                "Models are managed by your inference server. These downloads are for Quip's \
                 managed engine.\n"
            ),
            "{shown}"
        );
        assert_eq!(
            json(|output| inventory.write_available(true, output))["external_endpoint"],
            true
        );

        fs::write(config.join("settings.toml"), "schema_version = [").unwrap();
        let inventory = super::inventory(&config, Some(Platform::LinuxGguf));
        assert!(
            inventory.models.iter().all(|model| model.state
                == ModelState::Unknown("settings.toml could not be read".into()))
        );
        let shown = text(|output| inventory.write_available(false, output));
        assert!(
            shown.contains("could not check: settings.toml could not be read"),
            "{shown}"
        );
    }

    /// A storage directory Quip cannot read is a short state.
    #[test]
    fn an_unreadable_model_directory_is_a_state_not_an_error() {
        let (_root, config) = home();
        let models = config.join("models");
        fs::DirBuilder::new().mode(0o700).create(&models).unwrap();
        start_download(Platform::MacMlx, &config, "qwen4-standard");
        fs::set_permissions(&models, fs::Permissions::from_mode(0o000)).unwrap();
        let inventory = inventory(&config, Some(Platform::MacMlx));
        fs::set_permissions(&models, fs::Permissions::from_mode(0o700)).unwrap();
        assert_eq!(
            inventory.models[1].state,
            ModelState::Unknown("permission denied".into())
        );
        let Some(ModelCatalog::Managed(catalog)) = inventory.catalog() else {
            panic!("a managed catalog");
        };
        assert_eq!(
            catalog[1].state,
            CatalogModelState::Unknown("permission denied".into())
        );
    }

    /// Where Quip manages no engine there are no curated models to list.
    #[test]
    fn an_unsupported_platform_lists_nothing() {
        let (_root, config) = home();
        let inventory = inventory(&config, None);
        assert!(inventory.models.is_empty());
        assert_eq!(inventory.catalog(), None);
        assert_eq!(
            text(|output| inventory.write_available(false, output)),
            format!("{UNSUPPORTED}\n")
        );
        assert_eq!(
            json(|output| inventory.write_list(true, output)),
            json!({ "platform": null, "models": [] })
        );
    }
}
