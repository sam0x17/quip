use crate::asset_download::{self, ModelFetch, ProgressDisplay};
use clap::{Args, Subcommand, builder::PossibleValuesParser};
#[cfg(target_os = "linux")]
pub(crate) use quip_models::catalog::linux_download_manifest as platform_manifest;
#[cfg(not(target_os = "linux"))]
pub(crate) use quip_models::catalog::mac_download_manifest as platform_manifest;
use quip_models::catalog::{
    CatalogEntry, DEFAULT_MODEL_ID, MODEL_CATALOG, PinnedArtifact, catalog_entry,
};
use quip_models::download::{DownloadCancellation, DownloadError};
#[cfg(target_os = "linux")]
pub(crate) use quip_runtime::engine::llama_weights as platform_weights;
#[cfg(not(target_os = "linux"))]
pub(crate) use quip_runtime::engine::omlx as platform_weights;
use quip_runtime::settings::{Settings, SettingsError, SettingsStore};
use std::{
    fs, io,
    path::{Path, PathBuf},
};

mod inventory;
#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
mod settings_transfer;
pub(crate) use inventory::{Host, Platform, inventory};
#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
pub(crate) use settings_transfer::{Stage, stage_settings_model};

pub(crate) fn model_name(entry: &CatalogEntry) -> &'static str {
    if cfg!(target_os = "linux") {
        Platform::LinuxGguf.model_name(entry)
    } else {
        Platform::MacMlx.model_name(entry)
    }
}

/// The catalog pin of `entry` on this platform. Pirate Face is asked for its
/// repository first when a download falls back.
pub(crate) fn platform_source(entry: &CatalogEntry) -> &PinnedArtifact {
    if cfg!(target_os = "linux") {
        &entry.linux_candidate.model_artifact
    } else {
        &entry.mac_artifact
    }
}

type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;

#[derive(Subcommand)]
pub(crate) enum ModelAction {
    /// Download a pinned model for this platform into its private storage directory.
    Download(ModelDownload),
    /// List the curated models installed on this host, where they are, and whether their files
    /// match their verification receipt.
    List(ModelListing),
    /// List the curated models for this platform that are not installed, with their size and the
    /// command that downloads each.
    Available(ModelListing),
}

#[derive(Args)]
pub(crate) struct ModelListing {
    /// Print one JSON object instead of a table.
    #[arg(long)]
    json: bool,
}

#[derive(Args)]
pub(crate) struct ModelDownload {
    /// Model variant to download. Defaults to qwen4-abliterated.
    #[arg(value_parser = PossibleValuesParser::new(MODEL_CATALOG.map(|entry| entry.id)))]
    model: Option<String>,
    /// Select the model by name instead of the positional argument.
    #[arg(long = "model", value_name = "MODEL", conflicts_with = "model",
          value_parser = PossibleValuesParser::new(MODEL_CATALOG.map(|entry| entry.id)))]
    model_flag: Option<String>,
    /// Save and use an override directory for this model.
    #[arg(long, value_name = "DIRECTORY")]
    destination: Option<PathBuf>,
}

pub(crate) async fn run(config: &Path, action: &ModelAction) -> Result<()> {
    let args = match action {
        ModelAction::Download(args) => args,
        ModelAction::List(listing) | ModelAction::Available(listing) => {
            let inventory = inventory(config, &Host::current());
            let output = io::stdout().lock();
            let written = if matches!(action, ModelAction::List(_)) {
                inventory.write_list(listing.json, output)
            } else {
                inventory.write_available(listing.json, output)
            };
            // A reader that hangs up early, such as `head`, is not an error.
            return match written {
                Err(error) if error.kind() == io::ErrorKind::BrokenPipe => Ok(()),
                result => Ok(result?),
            };
        }
    };
    let id = args
        .model
        .as_deref()
        .or(args.model_flag.as_deref())
        .unwrap_or(DEFAULT_MODEL_ID);
    let model = catalog_entry(id).ok_or("unknown model variant")?;
    let manifest = platform_manifest(model)?;
    if let Some(notice) = inventory::download_notice(Platform::current()) {
        eprintln!("{notice}");
    }
    let config = absolute(config)?;
    let store = SettingsStore::open(&config)?;
    let _download_lock = match store.lock_model_download(model.id) {
        Ok(lock) => lock,
        Err(SettingsError::Io(error)) if error.kind() == io::ErrorKind::WouldBlock => {
            return Err(DownloadError::Busy.into());
        }
        Err(error) => return Err(error.into()),
    };
    let (destination, settings) = destination(&store, &config, model, args.destination.as_deref())?;
    if platform_weights::verified_model_path(&config, model.id, &destination).is_err() {
        let fetch = ModelFetch::for_settings(&settings, model, &manifest, &destination);
        let token = DownloadCancellation::new();
        let operation = async {
            asset_download::run_model_fetch(fetch, &token).await?;
            let shown = destination.display().to_string();
            verify_model(
                &config,
                model,
                (&destination, &shown),
                manifest.total_bytes(),
                &token,
            )
            .await
        };
        tokio::pin!(operation);
        tokio::select! {
            biased;
            result = &mut operation => { result?; }
            signal = tokio::signal::ctrl_c() => {
                token.cancel();
                // Let workers checkpoint partial files and join verification.
                let _ = operation.await;
                signal?;
                return Err(DownloadError::Cancelled.into());
            }
        }
    }
    println!("Model files ready in {}", destination.display());
    Ok(())
}

/// The directory `model` downloads into, and the settings it was chosen
/// under: the settings file as it is when the download starts, with any
/// override saved into it, or the defaults without one. The download follows
/// these settings, `pirate_face_fallback` included.
fn destination(
    store: &SettingsStore,
    config: &Path,
    model: &CatalogEntry,
    override_path: Option<&Path>,
) -> Result<(PathBuf, Settings)> {
    let override_path = override_path.map(absolute).transpose()?;
    // An unrelated settings edit may win the first write. Re-read its fields
    // and validate the destination against the new snapshot before saving.
    for _ in 0..4 {
        let snapshot = match store.load() {
            Ok(snapshot) => Some(snapshot),
            Err(SettingsError::Missing) => None,
            Err(error) => return Err(error.into()),
        };
        let mut settings = snapshot
            .as_ref()
            .map(|snapshot| snapshot.settings.clone())
            .unwrap_or_default();
        let selected = match &override_path {
            Some(path) => path.clone(),
            None => settings.model_storage.destination(config, model.id)?,
        };
        check_model_destination(&settings, config, model.id, &selected)?;

        let selected = match platform_weights::verified_model_path(config, model.id, &selected) {
            Ok(verified) => verified,
            Err(_) => asset_download::prepare_destination(&selected)?,
        };
        if override_path.is_none()
            || settings.model_storage.locations.get(model.id) == Some(&selected)
        {
            return Ok((selected, settings));
        }
        settings
            .model_storage
            .locations
            .insert(model.id.into(), selected.clone());
        let result = match snapshot {
            Some(snapshot) => store.update(&snapshot.stamp, settings),
            None => store.initialize(settings),
        };
        match result {
            Ok(saved) => return Ok((selected, saved.settings)),
            Err(SettingsError::AlreadyExists | SettingsError::Conflict) => continue,
            Err(error) => return Err(error.into()),
        }
    }
    Err(SettingsError::Conflict.into())
}

/// Verify `model` in `directory`, which the progress line names as `shown`.
pub(crate) async fn verify_model(
    config: &Path,
    model: &CatalogEntry,
    (directory, shown): (&Path, &str),
    total_bytes: u64,
    token: &DownloadCancellation,
) -> Result<PathBuf> {
    eprintln!("Verifying {} in {shown}", model_name(model));
    let config = config.to_path_buf();
    let model = model.id;
    let directory = directory.to_path_buf();
    let cancellation = token.clone();
    let verified = tokio::task::spawn_blocking(move || {
        let mut display = ProgressDisplay::new("Verify", total_bytes);
        let result = platform_weights::verify_model_for_setup(
            &config,
            model,
            &directory,
            &cancellation,
            |sample| {
                display.update(sample);
            },
        );
        display.finish(result.is_ok());
        result
    })
    .await?;
    if token.is_cancelled() {
        return Err(DownloadError::Cancelled.into());
    }
    Ok(verified?)
}

pub(crate) fn check_model_destination(
    settings: &quip_runtime::settings::Settings,
    config: &Path,
    model: &str,
    destination: &Path,
) -> Result<()> {
    let selected_location = existing_location(destination)?;
    for other in MODEL_CATALOG.iter().filter(|entry| entry.id != model) {
        let other_path = existing_location(&settings.model_storage.destination(config, other.id)?)?;
        if selected_location.starts_with(&other_path) || other_path.starts_with(&selected_location)
        {
            return Err(format!("model destination overlaps the location for {}", other.id).into());
        }
    }
    Ok(())
}

fn absolute(path: &Path) -> io::Result<PathBuf> {
    if path.as_os_str().is_empty() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "directory path is empty",
        ));
    }
    if path.is_absolute() {
        Ok(path.to_owned())
    } else {
        Ok(std::env::current_dir()?.join(path))
    }
}

fn existing_location(path: &Path) -> io::Result<PathBuf> {
    let mut existing = path;
    let mut missing = Vec::new();
    loop {
        match fs::canonicalize(existing) {
            Ok(mut canonical) => {
                canonical.extend(missing.into_iter().rev());
                return Ok(canonical);
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                missing.push(existing.file_name().ok_or_else(|| {
                    io::Error::new(io::ErrorKind::InvalidInput, "unusable model directory path")
                })?);
                existing = existing.parent().ok_or(error)?;
            }
            Err(error) => return Err(error),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Action, Arguments};
    use clap::Parser;
    use quip_runtime::settings::{ModelStorage, Settings};

    #[test]
    fn accepts_the_positional_model_without_a_destination() {
        let arguments =
            Arguments::try_parse_from(["quip", "model", "download", "qwen4-standard"]).unwrap();
        let Some(Action::Model {
            command: ModelAction::Download(args),
        }) = arguments.command
        else {
            panic!("expected a model download");
        };
        assert_eq!(args.model.as_deref(), Some("qwen4-standard"));
        assert!(args.destination.is_none());
        assert!(
            Arguments::try_parse_from(["quip", "model", "download", "--model", "qwen4-standard"])
                .is_ok()
        );
        assert!(
            Arguments::try_parse_from([
                "quip",
                "model",
                "download",
                "qwen4-standard",
                "--model",
                "qwen4-abliterated"
            ])
            .is_err()
        );
    }

    /// `run` builds its fetch from the settings `destination` returns, so a
    /// stored `pirate_face_fallback = false` keeps the download off the swarm.
    #[test]
    fn downloads_follow_the_fallback_setting_in_the_settings_file() {
        let root = tempfile::tempdir().unwrap();
        let home = root.path().canonicalize().unwrap();
        let config = home.join(".quip");
        let store = SettingsStore::open(&config).unwrap();
        let model = catalog_entry(DEFAULT_MODEL_ID).unwrap();
        let manifest = platform_manifest(model).unwrap();
        let fallback = |override_path: Option<&Path>| {
            let (destination, settings) =
                destination(&store, &config, model, override_path).unwrap();
            let fetch = ModelFetch::for_settings(&settings, model, &manifest, &destination);
            // Each platform falls back to the repository it downloads from.
            assert_eq!(*fetch.source, *platform_source(model));
            fetch.fallback
        };
        // No settings file yet: the default, on.
        assert!(fallback(None));
        assert!(!config.join("settings.toml").exists());
        let initial = store.initialize(Settings::default()).unwrap();
        assert!(fallback(None));
        let document = initial.toml.replace(
            "revision = 0\n",
            "revision = 0\npirate_face_fallback = false\n",
        );
        assert!(
            document.contains("pirate_face_fallback = false"),
            "{document}"
        );
        store.update_document(&initial.stamp, &document).unwrap();
        assert!(!fallback(None));
        // A destination saved with the download keeps the setting off.
        assert!(!fallback(Some(&home.join("elsewhere"))));
        let saved = store.load().unwrap().settings;
        assert!(!saved.pirate_face_fallback);
        assert_eq!(
            saved.model_storage.locations.get(model.id),
            Some(&home.join("elsewhere"))
        );
        if cfg!(target_os = "linux") {
            assert_eq!(
                *platform_source(model),
                model.linux_candidate.model_artifact
            );
        } else {
            assert_eq!(*platform_source(model), model.mac_artifact);
        }
    }

    #[test]
    fn creates_private_model_directories_under_a_fresh_config_home() {
        let root = tempfile::tempdir().unwrap();
        let config = root.path().canonicalize().unwrap().join(".quip");
        let store = SettingsStore::open(&config).unwrap();
        let model = catalog_entry(DEFAULT_MODEL_ID).unwrap();
        let _lock = store.lock_model_download(model.id).unwrap();
        let expected = config.join("models").join(model.id);
        assert_eq!(
            destination(&store, &config, model, None).unwrap().0,
            expected
        );
        assert!(expected.is_dir());
        assert!(!config.join("settings.toml").exists());
    }

    #[test]
    fn an_override_persists_for_one_model_and_keeps_the_configured_root() {
        let root = tempfile::tempdir().unwrap();
        let home = root.path().canonicalize().unwrap();
        let config = home.join(".quip");
        let store = SettingsStore::open(&config).unwrap();
        let shared = home.join("shared-models");
        let override_path = home.join("separate").join("standard");
        let settings = Settings {
            system_prompt: "Keep the original prompt.".into(),
            model_storage: ModelStorage {
                directory: Some(shared.clone()),
                ..ModelStorage::default()
            },
            ..Settings::default()
        };
        store.initialize(settings).unwrap();
        let standard = catalog_entry("qwen4-standard").unwrap();
        let default = catalog_entry(DEFAULT_MODEL_ID).unwrap();

        assert_eq!(
            destination(&store, &config, standard, Some(&override_path))
                .unwrap()
                .0,
            override_path,
        );
        let saved = SettingsStore::open(&config).unwrap();
        assert_eq!(
            destination(&saved, &config, standard, None).unwrap().0,
            override_path
        );
        assert_eq!(
            destination(&saved, &config, default, None).unwrap().0,
            shared.join(default.id)
        );
        assert_eq!(
            saved.load().unwrap().settings.system_prompt,
            "Keep the original prompt."
        );
        assert!(destination(&saved, &config, default, Some(&override_path)).is_err());
        let alias = home.join("alias");
        std::os::unix::fs::symlink(&override_path, &alias).unwrap();
        assert!(destination(&saved, &config, default, Some(&alias.join("child"))).is_err());
        assert_eq!(saved.load().unwrap().settings.revision, 1);
    }
}
