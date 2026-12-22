use crate::asset_download::{self, ModelFetch, ProgressDisplay};
use clap::{Args, Subcommand, builder::PossibleValuesParser};
use quip_models::catalog::{
    CatalogEntry, DEFAULT_MODEL_ID, MODEL_CATALOG, PinnedArtifact, catalog_entry,
};
use quip_models::download::{DownloadCancellation, DownloadError};
pub(crate) use quip_runtime::models::storage::existing_location;
use quip_runtime::models::storage::{self, model_destination};
pub(crate) use quip_runtime::models::storage::{platform_manifest, platform_weights};
use quip_runtime::{
    RuntimePaths,
    settings::{Settings, SettingsError, SettingsStore},
};
use std::{
    io,
    path::{Path, PathBuf},
};

mod inventory;
pub(crate) mod jobs;
mod settings_transfer;
mod verify;
pub(crate) use inventory::{Host, ModelState, Platform, catalog_commands, inventory};

pub(crate) fn model_name(entry: &CatalogEntry) -> &'static str {
    storage::model_name(entry)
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
    /// Rehash local files against the catalog and refresh valid receipts offline.
    Verify(ModelVerify),
    /// List the curated models installed on this host, where they are, whether their files match
    /// their verification receipt, and any unfinished install job.
    List(ModelListing),
    /// List the curated models for this platform that are not installed, with their size, any
    /// unfinished install job and its progress, and the command that downloads each.
    Available(ModelListing),
    /// Install a curated model through the Quip service, which keeps downloading when this command
    /// stops. Without a running service the model downloads in this terminal.
    Install(ModelInstall),
    /// List the Quip service's model install jobs, newest first, with their state and next step.
    Jobs(ModelListing),
    /// Stop a model install job. Its downloaded files are kept for the next install.
    Cancel(ModelJobTarget),
    /// Pause a model install job: it keeps its downloaded files, lets the next job download, and
    /// stays paused, also when the Quip service restarts, until quip model resume.
    Pause(ModelJobTarget),
    /// Continue a paused model install job from its downloaded files.
    Resume(ModelJobTarget),
    /// Remove an installed model. Files outside Quip's store are always kept.
    Remove(ModelRemoval),
}

impl ModelAction {
    /// Whether the command works with the Quip service's model jobs, and so
    /// needs the state directory as well as the config directory.
    pub(crate) fn uses_service(&self) -> bool {
        matches!(
            self,
            Self::Install(_)
                | Self::Jobs(_)
                | Self::Cancel(_)
                | Self::Pause(_)
                | Self::Resume(_)
                | Self::Remove(_)
        )
    }
}

#[derive(Args)]
pub(crate) struct ModelRemoval {
    /// Installed catalog model. Run quip model list to see the choices.
    model: String,
    /// Remove the registration but leave the model files in place.
    #[arg(long)]
    keep_files: bool,
    /// Print the removal result as a single JSON object.
    #[arg(long)]
    json: bool,
}

#[derive(Args)]
pub(crate) struct ModelInstall {
    /// Curated model to install, such as qwen4-standard; quip model available lists them.
    model: String,
    /// Save an override directory for this model before the service installs it there.
    #[arg(long, value_name = "DIRECTORY")]
    destination: Option<PathBuf>,
    /// Start the job and return at once instead of following it.
    #[arg(long)]
    detach: bool,
}

#[derive(Args)]
pub(crate) struct ModelJobTarget {
    /// The job: its ID, a unique start or end of its ID, or a model with an unfinished job.
    job: String,
}

#[derive(Args)]
pub(crate) struct ModelListing {
    /// Print one JSON object instead of a table.
    #[arg(long)]
    json: bool,
}

#[derive(Args)]
pub(crate) struct ModelVerify {
    /// Catalog ID to verify and register. Without an ID, check all local
    /// models and leave unregistered optional copies unregistered.
    #[arg(value_parser = PossibleValuesParser::new(MODEL_CATALOG.iter().map(|entry| entry.id)))]
    model: Option<String>,
}

#[derive(Args)]
pub(crate) struct ModelDownload {
    /// Model variant to download. Defaults to qwen4-abliterated.
    #[arg(value_parser = PossibleValuesParser::new(MODEL_CATALOG.iter().map(|entry| entry.id)))]
    model: Option<String>,
    /// Select the model by name instead of the positional argument.
    #[arg(long = "model", value_name = "MODEL", conflicts_with = "model",
          value_parser = PossibleValuesParser::new(MODEL_CATALOG.iter().map(|entry| entry.id)))]
    model_flag: Option<String>,
    /// Save and use an override directory for this model.
    #[arg(long, value_name = "DIRECTORY")]
    destination: Option<PathBuf>,
}

/// Run a model command that works without the service. `service` names the
/// directories of the Quip service, which `download` asks which job holds
/// the model's lock when it cannot take it, and `list` and `available` ask
/// for its install jobs.
pub(crate) async fn run(
    config: &Path,
    service: Option<&RuntimePaths>,
    action: Option<&ModelAction>,
    overview_json: bool,
) -> Result<()> {
    let args = match action {
        Some(ModelAction::Download(args)) => args,
        Some(ModelAction::Verify(args)) => return verify::run(config, args.model.as_deref()).await,
        Some(
            ModelAction::Install(_)
            | ModelAction::Jobs(_)
            | ModelAction::Cancel(_)
            | ModelAction::Pause(_)
            | ModelAction::Remove(_)
            | ModelAction::Resume(_),
        ) => unreachable!("model jobs need the state directory"),
        _ => {
            // The service's jobs when it answers, its records otherwise.
            let jobs = match service {
                Some(paths) => jobs::listing_jobs(paths).await,
                None => inventory::ServiceJobs::default(),
            };
            let host = Host::current();
            let inventory = match service {
                Some(paths) => host.inventory_for(paths),
                None => inventory(config, &host),
            }
            .with_jobs(jobs);
            let output = io::stdout().lock();
            let written = match action {
                None => inventory.write_overview(overview_json, output),
                Some(ModelAction::List(listing)) => inventory.write_list(listing.json, output),
                Some(ModelAction::Available(listing)) => {
                    inventory.write_available(listing.json, output)
                }
                _ => unreachable!("expected a listing"),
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
            return Err(jobs::lock_holder(service, model).await.into());
        }
        Err(error) => return Err(error.into()),
    };
    let (destination, settings) = destination(&store, &config, model, args.destination.as_deref())?;
    // A stale receipt downloads again. So does reviewed remote code that no
    // longer hashes to its pins under a receipt that still matches, a change
    // that kept the files' identities; either way the download repairs it.
    if platform_weights::ready_model_path(&config, model.id, &destination).is_err() {
        storage::check_default_download(&config, model, &destination)?;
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
    quip_runtime::models::remove::adopt_verified(&config, model.id);
    println!("Model files ready in {}", destination.display());
    Ok(())
}

/// The directory `model` downloads into, and the settings it was chosen
/// under: the settings file as it is when the download starts, with any
/// override saved into it, or the defaults without one. The download follows
/// these settings, `pirate_face_fallback` included. The daemon's install jobs
/// choose theirs with the same function.
fn destination(
    store: &SettingsStore,
    config: &Path,
    model: &CatalogEntry,
    override_path: Option<&Path>,
) -> Result<(PathBuf, Settings)> {
    let override_path = override_path.map(absolute).transpose()?;
    Ok(model_destination(
        store,
        config,
        model,
        override_path.as_deref(),
    )?)
}

/// Save `destination` as `model`'s location for `quip model install`,
/// under the model's lock, as `quip model download --destination` saves
/// it. The service never writes the settings, so its job takes the saved
/// location when it runs. A location saved already is left as it is, so
/// naming it again follows a running job instead of waiting for its lock.
pub(crate) async fn save_location(
    paths: &RuntimePaths,
    model: &CatalogEntry,
    destination: &Path,
) -> Result<()> {
    let config = absolute(&paths.config)?;
    let store = SettingsStore::open(&config)?;
    let saved = match store.load() {
        Ok(snapshot) => Some(snapshot.settings),
        Err(SettingsError::Missing) => None,
        Err(error) => return Err(error.into()),
    };
    if let Some(settings) = &saved
        && let Ok(current) = settings.model_storage.destination(&config, model.id)
        && let (Ok(current), Ok(wanted)) =
            (existing_location(&current), existing_location(destination))
        && current == wanted
    {
        return Ok(());
    }
    let _lock = match store.lock_model_download(model.id) {
        Ok(lock) => lock,
        Err(SettingsError::Io(error)) if error.kind() == io::ErrorKind::WouldBlock => {
            return Err(jobs::lock_holder(Some(paths), model).await.into());
        }
        Err(error) => return Err(error.into()),
    };
    model_destination(&store, &config, model, Some(destination))?;
    Ok(())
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
    Ok(storage::check_model_destination(
        settings,
        config,
        model,
        destination,
    )?)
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Action, Arguments};
    use clap::Parser;
    use quip_runtime::settings::{ModelStorage, Settings};

    #[test]
    fn model_and_models_allow_an_overview_and_offline_verification() {
        for spelling in ["model", "models"] {
            let args = Arguments::try_parse_from(["quip", spelling]).unwrap();
            assert!(matches!(
                args.command,
                Some(Action::Model {
                    command: None,
                    json: false
                })
            ));
            let args = Arguments::try_parse_from(["quip", spelling, "--json"]).unwrap();
            assert!(matches!(
                args.command,
                Some(Action::Model {
                    command: None,
                    json: true
                })
            ));
            let args = Arguments::try_parse_from(["quip", spelling, "verify"]).unwrap();
            let Some(Action::Model {
                command: Some(command),
                ..
            }) = args.command
            else {
                panic!("expected a model command");
            };
            assert!(!command.uses_service());
            assert!(matches!(
                command,
                ModelAction::Verify(ModelVerify { model: None })
            ));
            let args = Arguments::try_parse_from([
                "quip",
                spelling,
                "--config-dir",
                "/test",
                "verify",
                DEFAULT_MODEL_ID,
            ])
            .unwrap();
            assert!(matches!(args.command, Some(Action::Model {
                command: Some(ModelAction::Verify(ModelVerify { model: Some(id) })), ..
            }) if id == DEFAULT_MODEL_ID));
            assert!(Arguments::try_parse_from(["quip", spelling, "verify", "unknown"]).is_err());
            for command in ["download", "install", "list", "available", "jobs"] {
                let mut args = vec!["quip", spelling, command];
                if matches!(command, "download" | "install") {
                    args.push(DEFAULT_MODEL_ID);
                } else {
                    args.push("--json");
                }
                assert!(Arguments::try_parse_from(args).is_ok());
            }
        }
    }

    #[test]
    fn accepts_the_positional_model_without_a_destination() {
        let arguments =
            Arguments::try_parse_from(["quip", "model", "download", "qwen4-standard"]).unwrap();
        let Some(Action::Model {
            command: Some(ModelAction::Download(args)),
            ..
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

    /// `quip model install --destination` saves the location itself,
    /// under the model's lock, before it asks the service, which never
    /// writes the settings. Naming the saved location again needs no lock,
    /// so it follows a running job; another one waits for nobody and says
    /// who holds the lock.
    #[tokio::test]
    async fn an_install_saves_its_location_first_and_a_saved_one_needs_no_lock() {
        let root = tempfile::tempdir().unwrap();
        let home = root.path().canonicalize().unwrap();
        let paths = RuntimePaths::new(home.join("state"), home.join(".quip")).unwrap();
        let store = SettingsStore::open(&paths.config).unwrap();
        let model = catalog_entry(DEFAULT_MODEL_ID).unwrap();
        let wanted = home.join("models here");
        save_location(&paths, model, &wanted).await.unwrap();
        assert!(wanted.is_dir());
        let saved = store.load().unwrap().settings;
        assert_eq!(saved.model_storage.locations.get(model.id), Some(&wanted));

        // A running job holds the lock.
        let held = store.lock_model_download(model.id).unwrap();
        save_location(&paths, model, &wanted).await.unwrap();
        let elsewhere = home.join("elsewhere");
        let error = save_location(&paths, model, &elsewhere).await.unwrap_err();
        let exit = error.downcast_ref::<crate::exit::CliExit>().unwrap();
        assert_eq!(exit.code(), crate::exit::ExitCode::Blocked);
        assert!(
            exit.to_string()
                .starts_with("Another Quip process is downloading "),
            "{exit}"
        );
        assert!(!elsewhere.exists());
        assert!(store.load().unwrap().settings == saved, "nothing is saved");
        drop(held);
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
