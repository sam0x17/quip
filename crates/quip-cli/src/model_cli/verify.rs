//! Offline verification must also work while the service is unable to start.
//! Never call the downloader, create a model directory or change a saved location.

use super::*;
use std::{fs, io::Write};

pub(super) async fn run(config: &Path, selected: Option<&str>) -> Result<()> {
    let config = absolute(config)?;
    let selected = selected.map(str::to_owned);
    let token = DownloadCancellation::new();
    let cancellation = token.clone();
    let mut operation = tokio::task::spawn_blocking(move || {
        verify_all(&config, selected.as_deref(), &cancellation, io::stdout())
            .map_err(|error| error.to_string())
    });
    tokio::select! {
        biased;
        result = &mut operation => {
            result??;
            Ok(())
        },
        signal = tokio::signal::ctrl_c() => {
            token.cancel();
            // Keep the model lock until the hashing worker stops.
            let _ = operation.await;
            signal?;
            Err(DownloadError::Cancelled.into())
        }
    }
}

fn model_command(config: &Path, register: Option<&str>) -> String {
    let flag = inventory::config_flag(config, &Host::current());
    let command = match register {
        Some(id) => format!("quip models verify {id}{flag}"),
        None => format!("quip models{flag}"),
    };
    crate::terminal_safe(&command)
}

fn verify_all(
    config: &Path,
    selected: Option<&str>,
    token: &DownloadCancellation,
    mut output: impl Write,
) -> Result<()> {
    let store = SettingsStore::open(config)?;
    let mut verified = 0;
    let mut failed = 0;
    for model in MODEL_CATALOG {
        if selected.is_some_and(|id| id != model.id) {
            continue;
        }
        if token.is_cancelled() {
            return Err(DownloadError::Cancelled.into());
        }
        let result = verify_one(&store, config, model, selected.is_some(), token);
        if token.is_cancelled() {
            return Err(DownloadError::Cancelled.into());
        }
        match result {
            Ok(None) => {}
            Ok(Some(path)) => {
                verified += 1;
                writeln!(
                    output,
                    "Verified {} in {}",
                    model.id,
                    crate::terminal_safe(&path.display().to_string())
                )?;
            }
            Err(error) => {
                failed += 1;
                eprintln!(
                    "{} failed verification: {}",
                    model.id,
                    crate::terminal_safe(&error.to_string())
                );
            }
        }
    }
    if failed != 0 {
        return Err(
            format!("Model verification failed ({failed} failed, {verified} verified).").into(),
        );
    }
    if verified == 0 {
        writeln!(
            output,
            "No local models to verify. Run `{}` to see available downloads.",
            model_command(config, None)
        )?;
    }
    Ok(())
}

fn verify_one(
    store: &SettingsStore,
    config: &Path,
    model: &CatalogEntry,
    explicit: bool,
    token: &DownloadCancellation,
) -> Result<Option<PathBuf>> {
    // Do not create a config directory just to discover an empty installation.
    if !config.try_exists()? {
        return if explicit {
            Err("no local installation".into())
        } else {
            Ok(None)
        };
    }
    let _lock = match store.lock_model_download(model.id) {
        Ok(lock) => lock,
        Err(SettingsError::Io(error)) if error.kind() == io::ErrorKind::WouldBlock => {
            return Err(
                "another process is updating this model. Try again when it finishes.".into(),
            );
        }
        Err(error) => return Err(error.into()),
    };
    let settings = match store.load() {
        Ok(snapshot) => snapshot.settings,
        Err(SettingsError::Missing) => Settings::default(),
        Err(error) => return Err(error.into()),
    };
    let directory = settings.model_storage.destination(config, model.id)?;
    let required = explicit
        || settings.execution.managed_model() == Some(model.id)
        || platform_weights::has_model_receipt(config, model.id, &existing_location(&directory)?);
    if !has_files(model, &directory)? {
        if required {
            return Err(format!("no model files in {}", directory.display()).into());
        }
        return Ok(None);
    }
    eprintln!(
        "Verifying {} in {}",
        model.id,
        crate::terminal_safe(&directory.display().to_string())
    );
    // Linux may have a different GGUF tier than the default download.
    // Use the selected manifest's total from the first progress event.
    let mut display = None;
    let progress = |sample: quip_models::download::DownloadProgress| {
        display
            .get_or_insert_with(|| ProgressDisplay::new("Verify", sample.total_bytes))
            .update(sample);
    };
    let result = if required {
        platform_weights::reverify_model_for_setup(config, model.id, &directory, token, progress)
    } else {
        // This may be a model removed with --keep-files. Only an explicit
        // ID or the configured default can create a missing registration.
        platform_weights::verify_unregistered_model(model.id, &directory, token, progress)
    };
    if let Some(display) = display {
        display.finish(result.is_ok());
    }
    let verified = result?;
    if !required {
        eprintln!(
            "{} remains unregistered. Run `{}` to register it.",
            model.id,
            model_command(config, Some(model.id))
        );
    }
    Ok(Some(verified))
}

/// A removed model can leave an empty download cache behind. Count staged
/// bytes and even truncated files, which never count as finished downloads.
fn has_files(model: &CatalogEntry, directory: &Path) -> Result<bool> {
    match fs::symlink_metadata(directory) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(false),
        Err(error) => return Err(error.into()),
        Ok(_) => {}
    }
    for entry in fs::read_dir(directory)? {
        let name = entry?.file_name();
        if name != ".quip-download" && name != ".cache" && name != ".DS_Store" {
            return Ok(true);
        }
    }
    Ok(platform_manifest(model)?.present_bytes(directory)? != 0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use quip_runtime::settings::{ExecutionSettings, ManagedLlamaSettings};

    fn home() -> (tempfile::TempDir, PathBuf) {
        let root = tempfile::tempdir().unwrap();
        let config = root.path().canonicalize().unwrap().join(".quip");
        (root, config)
    }

    #[test]
    fn no_installs_need_no_config_or_service_but_an_explicit_id_must_exist() {
        let (_root, config) = home();
        let token = DownloadCancellation::new();
        let mut output = Vec::new();
        verify_all(&config, None, &token, &mut output).unwrap();
        assert!(
            String::from_utf8(output)
                .unwrap()
                .contains("No local models")
        );
        assert!(verify_all(&config, Some(DEFAULT_MODEL_ID), &token, io::sink()).is_err());
        assert!(!config.exists());
    }

    #[test]
    fn verification_hints_keep_the_selected_profile() {
        let (root, _) = home();
        let config = root.path().join("Sam's other profile");
        let path = config.to_str().unwrap();
        let mut output = Vec::new();
        verify_all(&config, None, &DownloadCancellation::new(), &mut output).unwrap();
        let output = String::from_utf8(output).unwrap();
        let listing = output.split('`').nth(1).unwrap();
        assert_eq!(
            shell_words::split(listing).unwrap(),
            ["quip", "models", "--config-dir", path]
        );
        let register = model_command(&config, Some(DEFAULT_MODEL_ID));
        assert_eq!(
            shell_words::split(&register).unwrap(),
            [
                "quip",
                "models",
                "verify",
                DEFAULT_MODEL_ID,
                "--config-dir",
                path
            ]
        );
        assert!(!config.exists());
    }

    #[test]
    fn missing_files_of_a_previous_install_fail_even_without_settings() {
        let (_root, config) = home();
        storage::prepare_destination(&config).unwrap();
        let weights = config.join("models").join(DEFAULT_MODEL_ID);
        platform_weights::sparse_verified_fixture(&config, DEFAULT_MODEL_ID, &weights);
        fs::remove_dir_all(&weights).unwrap();
        let token = DownloadCancellation::new();
        assert!(verify_all(&config, None, &token, io::sink()).is_err());
        assert!(!weights.exists());
        assert!(platform_weights::has_model_receipt(
            &config,
            DEFAULT_MODEL_ID,
            &weights
        ));
        assert!(!config.join("settings.toml").exists());
    }

    #[test]
    fn a_missing_default_and_partial_override_are_both_reported_without_writes() {
        let (root, config) = home();
        let store = SettingsStore::open(&config).unwrap();
        let standard = catalog_entry("qwen4-standard").unwrap();
        let mut settings = Settings {
            execution: ExecutionSettings::ManagedLlamaCpp(ManagedLlamaSettings::default()),
            ..Settings::default()
        };
        assert_eq!(settings.execution.managed_model(), Some(DEFAULT_MODEL_ID));
        let path = storage::prepare_destination(&root.path().join("custom model")).unwrap();
        settings
            .model_storage
            .locations
            .insert(standard.id.to_owned(), path.clone());
        let saved = store.initialize(settings).unwrap();
        let manifest = platform_manifest(standard).unwrap();
        let file = path.join(manifest.artifacts()[0].path());
        fs::write(&file, b"truncated").unwrap();
        let token = DownloadCancellation::new();
        let error = verify_all(&config, None, &token, io::sink()).unwrap_err();
        assert!(error.to_string().contains("2 failed"), "{error}");
        let error = verify_all(&config, Some(standard.id), &token, io::sink()).unwrap_err();
        assert!(error.to_string().contains("1 failed"), "{error}");
        assert_eq!(fs::read(file).unwrap(), b"truncated");
        assert_eq!(store.load().unwrap().toml, saved.toml);
        assert!(!config.join("models").exists());
        assert!(!platform_weights::has_model_receipt(
            &config,
            standard.id,
            &path
        ));
    }

    #[test]
    fn verification_honors_the_model_lock_and_ignores_empty_download_caches() {
        let (_root, config) = home();
        let store = SettingsStore::open(&config).unwrap();
        let token = DownloadCancellation::new();
        let model = catalog_entry(DEFAULT_MODEL_ID).unwrap();
        let cache = config.join("models").join(model.id).join(".quip-download");
        storage::prepare_destination(&cache).unwrap();
        let lock = store.lock_model_download(model.id).unwrap();
        let error = verify_one(&store, &config, model, false, &token).unwrap_err();
        assert!(error.to_string().contains("another process"));
        drop(lock);
        assert_eq!(
            verify_one(&store, &config, model, false, &token).unwrap(),
            None
        );
        assert!(verify_one(&store, &config, model, true, &token).is_err());
    }
}
