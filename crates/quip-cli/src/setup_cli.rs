use crate::{
    asset_download::{self, ProgressDisplay},
    migration_cli::SourceArgs,
    model_cli::{check_model_destination, verify_model},
};
use clap::{
    Args,
    builder::{OsStringValueParser, PossibleValuesParser, TypedValueParser},
};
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
    migration::{
        ChatImportSelection, InventoryLimits, QwenPiPreferences, QwenPiSource, ReviewedChatBatch,
        SettingsImportReview,
    },
    service::{ChatImportReport, ServiceManager, ServiceSpec, SystemCommandRunner},
    settings::{ExecutionSettings, ManagedOmlxSettings, Settings, SettingsError, SettingsStore},
};
use quip_types::Revision;
use serde::Serialize;
use std::{
    ffi::OsString,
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
    /// Hand control of the legacy oMLX port to Quip after verifying the old service is idle.
    #[arg(long, requires = "import_qwen_pi")]
    cutover: bool,
    /// Select a reviewed legacy chat. Repeat to import multiple chats after setup.
    #[arg(
        long = "import-chat",
        value_name = "PATH=SHA256[:EXPECTED_REVISION]",
        requires = "import_qwen_pi",
        value_parser = OsStringValueParser::new().try_map(parse_chat_argument)
    )]
    import_chats: Vec<ChatImportArgument>,
    /// Print the import review and exit without installing or saving anything.
    #[arg(long, requires = "import_qwen_pi")]
    review_import: bool,
    #[command(flatten)]
    source: SourceArgs,
}

#[derive(Clone, Serialize)]
struct ChatImportArgument {
    path: PathBuf,
    sha256: String,
    expected_revision: Option<Revision>,
}

fn parse_chat_argument(value: OsString) -> std::result::Result<ChatImportArgument, &'static str> {
    let value = value
        .into_string()
        .map_err(|_| "the chat selection must be UTF-8")?;
    let (path, digest) = value
        .rsplit_once('=')
        .filter(|(path, _)| !path.is_empty())
        .ok_or("use PATH=SHA256[:EXPECTED_REVISION] from the import review")?;
    let (sha256, expected_revision) = match digest.split_once(':') {
        Some((sha256, revision)) => {
            if revision.is_empty() || !revision.bytes().all(|byte| byte.is_ascii_digit()) {
                return Err("expected revision must be a nonnegative integer");
            }
            let revision = revision
                .parse()
                .map_err(|_| "expected revision is out of range")?;
            (sha256, Some(revision))
        }
        None => (digest, None),
    };
    if sha256.len() != 64
        || !sha256
            .bytes()
            .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
    {
        return Err("use a lowercase SHA-256 digest from the import review");
    }
    Ok(ChatImportArgument {
        path: path.into(),
        sha256: sha256.into(),
        expected_revision,
    })
}

impl From<&ChatImportArgument> for ChatImportSelection {
    fn from(argument: &ChatImportArgument) -> Self {
        Self {
            path: argument.path.clone(),
            sha256: argument.sha256.clone(),
            expected_revision: argument.expected_revision,
        }
    }
}

#[derive(Serialize)]
struct SetupReview<'a> {
    #[serde(flatten)]
    settings: &'a SettingsImportReview,
    #[serde(skip_serializing_if = "<[_]>::is_empty")]
    selected_chats: &'a [ChatImportArgument],
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    cutover: bool,
}

struct ReviewedImport {
    preferences: QwenPiPreferences,
    chats: Option<ReviewedChatBatch>,
    cutover: bool,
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
    if !args.review_import
        && let Some(report) = user_service(paths.clone(), std::env::current_exe()?)?
            .recover_chat_import()
            .await?
    {
        return finish_chat_import(&report);
    }
    let source = args.source.resolve()?;
    let (paths, imported) = if args.import_qwen_pi {
        let imported = {
            let source = source.clone();
            let chats = args.import_chats.clone();
            let cutover = args.cutover;
            tokio::task::spawn_blocking(move || review_import(&source, &chats, cutover))
                .await?
                .map_err(|error| -> Box<dyn std::error::Error> { error })?
        };
        let preferences = &imported.preferences;
        let paths = preferences.destination(&paths)?;
        let review = SetupReview {
            settings: &preferences.review,
            selected_chats: &args.import_chats,
            cutover: imported.cutover,
        };
        if args.review_import {
            return write_json(io::stdout().lock(), &review);
        }
        write_json(io::stderr().lock(), &review)?;
        if preferences.review.inventory.settings.is_empty()
            && preferences.review.inventory.sessions.is_empty()
            && preferences.review.inventory.models.is_empty()
        {
            return Err("no qwen-pi settings, chats, or model directories were found".into());
        }
        preferences.verify_sources(&source)?;
        (paths, Some(imported))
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
    let result = run_setup(paths, args.model, &source, imported, &token).await;
    signal.abort();
    result
}

fn review_import(
    source: &QwenPiSource,
    selected_chats: &[ChatImportArgument],
    cutover: bool,
) -> std::result::Result<ReviewedImport, Box<dyn std::error::Error + Send + Sync>> {
    let inventory = source.inventory(InventoryLimits::default())?;
    let chats = if selected_chats.is_empty() {
        None
    } else {
        let selections = selected_chats
            .iter()
            .map(ChatImportSelection::from)
            .collect();
        Some(source.review_chat_imports(&inventory, selections)?)
    };
    let preferences = source.review_preferences(inventory)?;
    Ok(ReviewedImport {
        preferences,
        chats,
        cutover,
    })
}

fn write_json(mut output: impl Write, report: &impl Serialize) -> Result<()> {
    serde_json::to_writer_pretty(&mut output, report)?;
    writeln!(output)?;
    output.flush()?;
    Ok(())
}

fn finish_chat_import(report: &ChatImportReport) -> Result<()> {
    write_json(io::stdout().lock(), report)?;
    if report.failure.is_some() {
        return Err("Quip restarted after chat import stopped. Review the failure and rerun setup with the chats you still want to import.".into());
    }
    eprintln!("Run `quip resume` to open an imported chat.");
    Ok(())
}

pub(crate) fn user_service(paths: RuntimePaths, executable: PathBuf) -> Result<ServiceManager> {
    let home = std::env::var_os("HOME")
        .map(PathBuf::from)
        .ok_or("HOME is required for the Quip user service")?;
    Ok(ServiceManager::new(
        ServiceSpec::for_current_user(paths, executable, home)?,
        Arc::new(SystemCommandRunner),
    )?)
}

async fn run_setup(
    paths: RuntimePaths,
    requested_model: Option<String>,
    source: &QwenPiSource,
    import: Option<ReviewedImport>,
    token: &DownloadCancellation,
) -> Result<()> {
    let executable = std::env::current_exe()?;
    let service = user_service(paths.clone(), executable.clone())?;
    let imported = import.as_ref().map(|import| &import.preferences);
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
    let expected = snapshot.as_ref().map(|snapshot| &snapshot.stamp);
    let activated = if import.as_ref().is_some_and(|import| import.cutover) {
        let activated = service
            .activate_setup_cutover(expected, settings, &source.runtime)
            .await?;
        eprintln!(
            "Quip now manages the legacy oMLX port. To restore qwen-pi, run `quip migration rollback`."
        );
        activated
    } else {
        service.activate_setup(expected, settings).await?
    };
    if let Some(chats) = import.and_then(|import| import.chats) {
        check_cancelled(token)?;
        eprintln!("Importing the reviewed chats");
        let report = service.import_reviewed_chats(&activated, chats).await?;
        return finish_chat_import(&report);
    }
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
