use crate::{
    asset_download::{self, ProgressDisplay},
    migration_cli::SourceArgs,
    model_cli::{check_model_destination, verify_model},
};
use clap::{Args, builder::PossibleValuesParser};
use quip_models::{
    catalog::{
        CatalogEntry, DEFAULT_MODEL_ID, MODEL_CATALOG, catalog_entry, mac_download_manifest,
    },
    download::{ArtifactManifest, DownloadCancellation, DownloadError},
};
use quip_runtime::{
    RuntimePaths,
    engine::omlx::{
        self,
        provision::{self, ProvisionError, ProvisionProgress},
    },
    migration::{InventoryLimits, QwenPiPreferences, QwenPiSource},
    service::{ServiceManager, ServiceSpec, SystemCommandRunner},
    settings::{ExecutionSettings, ManagedOmlxSettings, Settings, SettingsError, SettingsStore},
};
use std::{
    fs,
    io::{self, Write},
    path::{Path, PathBuf},
    sync::Arc,
};

mod lightpanda;

type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;

#[derive(Args)]
pub(crate) struct SetupArgs {
    /// Prepare and activate this Mac model. Defaults to the saved model.
    #[arg(long, value_parser = PossibleValuesParser::new(MODEL_CATALOG.map(|entry| entry.id)))]
    model: Option<String>,
    /// Review qwen-pi settings and apply compatible preferences during setup.
    #[arg(long)]
    import_qwen_pi: bool,
    /// Print the import review and exit without installing or saving anything.
    #[arg(long, requires = "import_qwen_pi")]
    review_import: bool,
    #[command(flatten)]
    source: SourceArgs,
}

pub(crate) fn preflight(args: &SetupArgs) -> Result<()> {
    if args.review_import {
        return Ok(());
    }
    if cfg!(target_os = "linux") {
        return Err("managed NVIDIA/Linux inference is still being qualified; quip setup currently supports native Apple Silicon macOS 15 or newer".into());
    }
    provision::probe_host()?;
    Ok(())
}

pub(crate) async fn run(paths: RuntimePaths, args: SetupArgs) -> Result<()> {
    let source = args.source.resolve()?;
    let (paths, preferences) = if args.import_qwen_pi {
        let preferences = {
            let source = source.clone();
            tokio::task::spawn_blocking(move || {
                let inventory = source.inventory(InventoryLimits::default())?;
                source.review_preferences(inventory)
            })
            .await??
        };
        let paths = preferences.destination(&paths)?;
        if args.review_import {
            write_review(io::stdout().lock(), &preferences)?;
            return Ok(());
        }
        write_review(io::stderr().lock(), &preferences)?;
        if preferences.review.inventory.settings.is_empty()
            && preferences.review.inventory.sessions.is_empty()
            && preferences.review.inventory.models.is_empty()
        {
            return Err("no qwen-pi settings, chats, or model directories were found".into());
        }
        preferences.verify_sources(&source)?;
        (paths, Some(preferences))
    } else {
        (paths, None)
    };
    let token = DownloadCancellation::new();
    let signal = tokio::spawn({
        let token = token.clone();
        async move {
            if tokio::signal::ctrl_c().await.is_ok() {
                token.cancel();
            }
        }
    });
    let result = run_setup(paths, args.model, &source, preferences.as_ref(), &token).await;
    signal.abort();
    result
}

fn write_review(mut output: impl Write, preferences: &QwenPiPreferences) -> Result<()> {
    serde_json::to_writer_pretty(&mut output, &preferences.review)?;
    writeln!(output)?;
    output.flush()?;
    Ok(())
}

async fn run_setup(
    paths: RuntimePaths,
    requested_model: Option<String>,
    source: &QwenPiSource,
    imported: Option<&QwenPiPreferences>,
    token: &DownloadCancellation,
) -> Result<()> {
    let home = std::env::var_os("HOME")
        .map(PathBuf::from)
        .ok_or("HOME is required for the Quip user service")?;
    let executable = std::env::current_exe()?;
    let service = ServiceManager::new(
        ServiceSpec::for_current_user(paths.clone(), executable.clone(), home)?,
        Arc::new(SystemCommandRunner),
    )?;
    // Recover and bind the owned runtime before creating any backend files.
    // Creating a config leaf first would prevent binding a nested state path.
    service.recover_setup().await?;
    let store = SettingsStore::open(&paths.config)?;
    let _setup = busy_lock(store.lock_setup())?;
    let snapshot = match store.load() {
        Ok(snapshot) => Some(snapshot),
        Err(SettingsError::Missing) => None,
        Err(error) => return Err(error.into()),
    };
    let mut settings = snapshot
        .as_ref()
        .map(|current| current.settings.clone())
        .unwrap_or_default();
    if let Some(imported) = imported {
        imported.apply_global(&mut settings)?;
    } else if !matches!(settings.execution, ExecutionSettings::ManagedOmlx(_))
        && (source.config.join("settings.toml").is_file() || source.runtime.join("pi").is_dir())
    {
        eprintln!(
            "Found qwen-pi data. Run `quip setup --import-qwen-pi --review-import` to review its settings and chats."
        );
    }
    let model = selected_model(
        &settings,
        requested_model
            .as_deref()
            .or_else(|| imported.and_then(QwenPiPreferences::model)),
    )?;
    let instances = imported
        .and_then(QwenPiPreferences::instances)
        .or(match &settings.execution {
            ExecutionSettings::ManagedOmlx(active) => Some(active.instances),
            _ => None,
        });
    if let Some(instances) = instances
        && instances.get() > omlx::maximum_instances()?
    {
        return Err("the saved oMLX instance count exceeds this Mac's memory budget".into());
    }
    let _model = busy_lock(store.lock_model_download(model.id))?;
    let existing = service.status().await?;

    let environment = prepare_environment(&paths.state.join("omlx-environments"), token).await?;
    let protected_model = if existing.daemon.is_some() {
        match &settings.execution {
            ExecutionSettings::ManagedOmlx(active) => Some(
                settings
                    .model_storage
                    .destination(&paths.config, &active.model)?,
            ),
            _ => None,
        }
    } else {
        None
    };
    if let Some(legacy) = prepare_model(
        &settings,
        &paths.config,
        model,
        protected_model.as_deref(),
        source,
        imported,
        token,
    )
    .await?
    {
        settings
            .model_storage
            .locations
            .insert(model.id.into(), legacy);
    }
    if settings.lightpanda {
        let browser = match settings.lightpanda_executable.take() {
            Some(browser) => browser,
            None => lightpanda::prepare(&paths.state, token).await?,
        };
        lightpanda::smoke(&browser, token).await?;
        settings.lightpanda_executable = Some(browser);
    }
    let mut managed = managed_settings(settings.execution, environment.python().into(), model.id);
    if let Some(imported) = imported {
        imported.apply_engine(&mut managed);
    }
    settings.execution = ExecutionSettings::ManagedOmlx(managed);
    settings.managed_omlx_plan(&paths.config, executable)?;
    check_cancelled(token)?;
    if let Some(imported) = imported {
        imported.verify_sources(source)?;
    }

    eprintln!("Starting the Quip user service");
    service
        .activate_setup(snapshot.as_ref().map(|snapshot| &snapshot.stamp), settings)
        .await?;
    println!("Quip is ready. Run `quip` to start a chat.");
    Ok(())
}

fn selected_model(settings: &Settings, requested: Option<&str>) -> Result<&'static CatalogEntry> {
    let id = requested
        .or(match &settings.execution {
            ExecutionSettings::ManagedOmlx(managed) => Some(managed.model.as_str()),
            _ => None,
        })
        .unwrap_or(DEFAULT_MODEL_ID);
    catalog_entry(id).ok_or_else(|| "unknown model for the managed Mac backend".into())
}

fn managed_settings(
    execution: ExecutionSettings,
    python: PathBuf,
    model: &str,
) -> ManagedOmlxSettings {
    let mut managed = match execution {
        ExecutionSettings::ManagedOmlx(current) => current,
        ExecutionSettings::ExternalQwen(external) => ManagedOmlxSettings {
            max_active_runs: external.max_active_runs,
            replay_thinking: external.replay_thinking,
            ..ManagedOmlxSettings::new(python.clone())
        },
        ExecutionSettings::JournalOnly => ManagedOmlxSettings::new(python.clone()),
    };
    managed.python = python;
    managed.model = model.to_owned();
    managed
}

async fn prepare_environment(
    root: &Path,
    token: &DownloadCancellation,
) -> Result<provision::OmlxEnvironment> {
    let mut display = None;
    let result = provision::provision(root, token, |event| match event {
        ProvisionProgress::Download(sample) => {
            display
                .get_or_insert_with(|| ProgressDisplay::new("Download", sample.total_bytes))
                .update(sample);
        }
        ProvisionProgress::Step(step) => {
            if let Some(display) = display.take() {
                display.finish(true);
            }
            eprintln!("{step}");
        }
    })
    .await;
    if let Some(display) = display {
        display.finish(result.is_ok());
    }
    match result {
        Err(ProvisionError::Cancelled) => Err(DownloadError::Cancelled.into()),
        result => Ok(result?),
    }
}

async fn prepare_model(
    settings: &Settings,
    config: &Path,
    model: &CatalogEntry,
    protected_model: Option<&Path>,
    source: &QwenPiSource,
    imported: Option<&QwenPiPreferences>,
    token: &DownloadCancellation,
) -> Result<Option<PathBuf>> {
    let destination = settings.model_storage.destination(config, model.id)?;
    check_model_destination(settings, config, model.id, &destination)?;
    let manifest = mac_download_manifest(model)?;
    if let Ok(ready) = omlx::verified_model_path(config, model.id, &destination) {
        eprintln!("Using verified model files in {}", ready.display());
        return Ok(None);
    }

    let explicit_location = settings.model_storage.directory.is_some()
        || settings.model_storage.locations.contains_key(model.id);
    if !explicit_location && !destination.try_exists()? {
        let candidates = match imported {
            Some(preferences) => preferences.review.inventory.models.clone(),
            None => source.model_candidates()?,
        };
        if let Some(legacy) = candidates.into_iter().find(|entry| entry.id == model.id) {
            check_model_destination(settings, config, model.id, &legacy.canonical_directory)?;
            match verify_model(
                config,
                model,
                &legacy.canonical_directory,
                manifest.total_bytes(),
                token,
            )
            .await
            {
                Ok(directory) => {
                    eprintln!(
                        "Using verified qwen-pi model files in {}",
                        directory.display()
                    );
                    return Ok(Some(directory));
                }
                Err(error) if token.is_cancelled() => return Err(error),
                Err(error) => eprintln!("Could not verify the existing qwen-pi model: {error}"),
            }
        }
    }

    let missing = missing_model_bytes(&manifest, &destination)?;
    if missing > 0 {
        if let Some(imported) = imported {
            imported.protect_source_model(&destination)?;
        }
        if let Some(protected) = protected_model
            && fs::canonicalize(protected)
                .ok()
                .zip(fs::canonicalize(&destination).ok())
                .is_some_and(|(protected, selected)| protected == selected)
        {
            return Err("the running oMLX model directory is incomplete; choose a separate `quip model download --destination` before setup".into());
        }
        let destination = asset_download::prepare_destination(&destination)?;
        let free = rustix::fs::statvfs(&destination)?;
        let available = free.f_frsize.saturating_mul(free.f_bavail);
        if available < missing {
            return Err(format!(
                "{} needs {missing} more bytes, with {available} free in {}",
                model.name,
                destination.display()
            )
            .into());
        }
        asset_download::run_cancellable(&manifest, &destination, model.name, token).await?;
    }
    verify_model(config, model, &destination, manifest.total_bytes(), token).await?;
    Ok(None)
}

fn missing_model_bytes(manifest: &ArtifactManifest, destination: &Path) -> io::Result<u64> {
    manifest
        .artifacts()
        .iter()
        .try_fold(0_u64, |bytes, artifact| {
            match fs::symlink_metadata(destination.join(artifact.path())) {
                Ok(metadata) if metadata.is_file() && metadata.len() == artifact.size() => {
                    Ok(bytes)
                }
                Ok(_) => Ok(bytes + artifact.size()),
                Err(error) if error.kind() == io::ErrorKind::NotFound => {
                    Ok(bytes + artifact.size())
                }
                Err(error) => Err(error),
            }
        })
}

fn check_cancelled(token: &DownloadCancellation) -> Result<()> {
    if token.is_cancelled() {
        Err(DownloadError::Cancelled.into())
    } else {
        Ok(())
    }
}

fn busy_lock<T>(result: std::result::Result<T, SettingsError>) -> Result<T> {
    match result {
        Ok(value) => Ok(value),
        Err(SettingsError::Io(error)) if error.kind() == io::ErrorKind::WouldBlock => {
            Err(DownloadError::Busy.into())
        }
        Err(error) => Err(error.into()),
    }
}
