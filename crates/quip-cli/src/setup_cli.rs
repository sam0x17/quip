use crate::{
    asset_download::{self, ModelFetch, ProgressDisplay},
    migration_cli::SourceArgs,
    model_cli::{
        check_model_destination, model_name, platform_manifest, platform_weights, verify_model,
    },
};
use clap::{
    Args,
    builder::{OsStringValueParser, PossibleValuesParser, TypedValueParser},
};
use quip_models::{
    catalog::{CatalogEntry, DEFAULT_MODEL_ID, MODEL_CATALOG, catalog_entry},
    download::{ArtifactManifest, DownloadCancellation, DownloadError},
};
use quip_runtime::{
    RuntimePaths,
    migration::{
        AGENT_DIR, ChatImportSelection, InventoryLimits, LegacyPreferences, LegacySource,
        ReviewedChatBatch, SettingsImportReview,
    },
    service::{ChatImportReport, Linger, ServiceManager, ServiceSpec, SystemCommandRunner},
    settings::{ExecutionSettings, Settings, SettingsError, SettingsStore},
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

use provision::{ProvisionError, ProvisionProgress};
#[cfg(target_os = "linux")]
use quip_runtime::engine::linux_provision::{
    self as provision, LinuxEnvironment as PlatformEnvironment,
};
#[cfg(not(target_os = "linux"))]
use quip_runtime::engine::omlx::provision::{self, OmlxEnvironment as PlatformEnvironment};
#[cfg(target_os = "linux")]
const ENVIRONMENT_DIRECTORY: &str = "llama-environments";
#[cfg(not(target_os = "linux"))]
const ENVIRONMENT_DIRECTORY: &str = "omlx-environments";

mod lightpanda;
mod providers;

type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;

#[derive(Args)]
pub(crate) struct SetupArgs {
    /// Install the experimental NVIDIA RTX 4090 candidate on x86_64 Linux.
    #[arg(long)]
    linux_candidate: bool,
    /// Prepare and activate this model. Defaults to the saved model.
    #[arg(long, value_parser = PossibleValuesParser::new(MODEL_CATALOG.map(|entry| entry.id)))]
    model: Option<String>,
    /// Review the settings of your previous setup and apply compatible preferences during setup.
    #[arg(long)]
    import_legacy: bool,
    /// Hand control of the legacy oMLX port to Quip after verifying the old service is idle.
    #[arg(long, requires = "import_legacy")]
    cutover: bool,
    /// Select a reviewed legacy chat. Repeat to import multiple chats after setup.
    #[arg(
        long = "import-chat",
        value_name = "PATH=SHA256[:EXPECTED_REVISION]",
        requires = "import_legacy",
        value_parser = OsStringValueParser::new().try_map(parse_chat_argument)
    )]
    import_chats: Vec<ChatImportArgument>,
    /// Print the import review and exit without installing or saving anything.
    #[arg(long, requires = "import_legacy")]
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
    preferences: LegacyPreferences,
    chats: Option<ReviewedChatBatch>,
    cutover: bool,
}

pub(crate) async fn preflight(args: &SetupArgs) -> Result<()> {
    if args.review_import {
        return Ok(());
    }
    if cfg!(target_os = "linux") {
        if args.cutover {
            return Err(
                "the service cutover from your previous setup requires the macOS oMLX controller"
                    .into(),
            );
        }
        if !args.linux_candidate {
            return Err("managed Linux inference is in hardware qualification; use quip setup --linux-candidate to install the RTX 4090 candidate".into());
        }
        tokio::task::spawn_blocking(quip_runtime::engine::check_candidate_host).await??;
    } else {
        if args.linux_candidate {
            return Err("--linux-candidate requires x86_64 Linux with an NVIDIA RTX 4090".into());
        }
        quip_runtime::engine::omlx::provision::probe_host()?;
    }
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
    let (paths, imported) = if args.import_legacy {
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
            return Err(
                "no settings, chats, or model directories of a previous setup were found".into(),
            );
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
    source: &LegacySource,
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
    source: &LegacySource,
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
    } else if settings.execution.managed_model().is_none()
        && (source.config.join("settings.toml").is_file()
            || source.runtime.join(AGENT_DIR).is_dir())
    {
        eprintln!(
            "Found data from your previous setup. Run `quip setup --import-legacy --review-import` to review its settings and chats."
        );
    }
    let model = selected_model(
        &settings,
        requested_model
            .as_deref()
            .or_else(|| imported.and_then(LegacyPreferences::model)),
    )?;
    validate_instances(&settings.execution, imported)?;
    let _model = busy_lock(store.lock_model_download(model.id))?;
    let existing = service.status().await?;
    let environment = prepare_environment(&paths.state.join(ENVIRONMENT_DIRECTORY), token).await?;
    #[cfg(target_os = "linux")]
    environment.check_host_libraries().await?;
    let protected_model = if existing.daemon.is_some() {
        settings
            .execution
            .managed_model()
            .map(|active| settings.model_storage.destination(&paths.config, active))
            .transpose()?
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
    settings.execution = configure_engine(settings.execution, &environment, model.id, imported);
    if let Some(notice) = capacity_notice(&settings.execution) {
        eprintln!("Notice: {notice}");
    }
    #[cfg(target_os = "linux")]
    quip_runtime::engine::ManagedLlamaPlan::preflight(&settings, &paths, executable)?;
    #[cfg(not(target_os = "linux"))]
    settings.managed_omlx_plan(&paths.config, executable)?;
    check_cancelled(token)?;
    if let Some(imported) = imported {
        imported.verify_sources(source)?;
    }
    settings.providers = external_models(settings.providers, token).await?;

    eprintln!("Starting the Quip user service");
    let expected = snapshot.as_ref().map(|snapshot| &snapshot.stamp);
    let activated = if import.as_ref().is_some_and(|import| import.cutover) {
        let activated = service
            .activate_setup_cutover(expected, settings, &source.runtime)
            .await?;
        eprintln!(
            "Quip now manages the legacy oMLX port. To restore your previous setup, run `quip migration rollback`."
        );
        activated
    } else {
        service.activate_setup(expected, settings).await?
    };
    if let Some(notice) = service.linger().await.and_then(Linger::notice) {
        eprintln!("Notice: {notice}");
    }
    if let Some(chats) = import.and_then(|import| import.chats) {
        check_cancelled(token)?;
        eprintln!("Importing the reviewed chats");
        let report = service.import_reviewed_chats(&activated, chats).await?;
        return finish_chat_import(&report);
    }
    println!("Quip is ready. Run `quip` to start a chat.");
    Ok(())
}

/// The external models step (EP §8.3), on its own thread: a question
/// waits for a line on standard input, which Ctrl+C can't interrupt, so a
/// cancelled setup returns without waiting for the answer.
async fn external_models(
    saved: quip_runtime::settings::ProvidersSettings,
    token: &DownloadCancellation,
) -> Result<quip_runtime::settings::ProvidersSettings> {
    use std::io::IsTerminal;
    let (sender, receiver) = tokio::sync::oneshot::channel();
    std::thread::spawn(move || {
        let env = quip_runtime::providers::EnvView::from_vars(std::env::vars_os());
        let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("/"));
        let found = providers::survey(&env, &cwd, &saved);
        let interactive = io::stdin().is_terminal() && io::stderr().is_terminal();
        let mut input = io::stdin().lock();
        let result = providers::step(
            &found,
            &saved,
            interactive.then_some(&mut input as &mut dyn io::BufRead),
            &mut io::stderr().lock(),
        );
        let _ = sender.send(result);
    });
    tokio::select! {
        result = receiver => Ok(result.map_err(|_| "the external models step stopped")??),
        () = token.cancelled() => Err(DownloadError::Cancelled.into()),
    }
}

/// Setup keeps saved capacities. It explains how to replace the earlier
/// 8,192-token default, which cannot hold Quip's prompt and tools.
fn capacity_notice(execution: &ExecutionSettings) -> Option<String> {
    match execution {
        ExecutionSettings::ManagedLlamaCpp(managed) => managed.previous_default_context_notice(),
        _ => None,
    }
}

fn selected_model(settings: &Settings, requested: Option<&str>) -> Result<&'static CatalogEntry> {
    let id = requested
        .or_else(|| settings.execution.managed_model())
        .unwrap_or(DEFAULT_MODEL_ID);
    catalog_entry(id).ok_or_else(|| "unknown managed model".into())
}

fn validate_instances(
    execution: &ExecutionSettings,
    imported: Option<&LegacyPreferences>,
) -> Result<()> {
    let instances = imported
        .and_then(LegacyPreferences::instances)
        .or(match execution {
            ExecutionSettings::ManagedOmlx(active) => Some(active.instances),
            _ => None,
        });
    if let Some(instances) = instances {
        if cfg!(target_os = "linux") {
            if instances.get() > 1 {
                return Err("the RTX 4090 candidate supports one model instance".into());
            }
        } else if instances.get() > quip_runtime::engine::omlx::maximum_instances()? {
            return Err("the saved oMLX instance count exceeds this Mac's memory budget".into());
        }
    }
    Ok(())
}

#[cfg(not(target_os = "linux"))]
fn configure_engine(
    execution: ExecutionSettings,
    environment: &PlatformEnvironment,
    model: &str,
    imported: Option<&LegacyPreferences>,
) -> ExecutionSettings {
    use quip_runtime::settings::ManagedOmlxSettings;
    let mut managed = ManagedOmlxSettings::new(environment.python().into());
    match execution {
        ExecutionSettings::ManagedOmlx(previous) => managed = previous,
        ExecutionSettings::ExternalQwen(previous) => {
            managed.max_active_runs = previous.max_active_runs;
            managed.replay_thinking = previous.replay_thinking;
        }
        ExecutionSettings::ManagedLlamaCpp(previous) => {
            managed.max_active_runs = previous.max_active_runs;
            managed.replay_thinking = previous.replay_thinking;
            managed.idle_timeout_seconds = previous.idle_timeout_seconds;
        }
        ExecutionSettings::JournalOnly => {}
    }
    managed.python = environment.python().into();
    managed.model = model.into();
    if let Some(imported) = imported {
        imported.apply_engine(&mut managed);
    }
    ExecutionSettings::ManagedOmlx(managed)
}

#[cfg(target_os = "linux")]
fn configure_engine(
    execution: ExecutionSettings,
    _: &PlatformEnvironment,
    model: &str,
    imported: Option<&LegacyPreferences>,
) -> ExecutionSettings {
    linux_settings(
        execution,
        model,
        imported.and_then(LegacyPreferences::idle_timeout_seconds),
    )
}

#[cfg(any(target_os = "linux", test))]
fn linux_settings(
    execution: ExecutionSettings,
    model: &str,
    imported_timeout: Option<u32>,
) -> ExecutionSettings {
    let mut managed = quip_runtime::settings::ManagedLlamaSettings::default();
    match execution {
        ExecutionSettings::ManagedLlamaCpp(previous) => managed = previous,
        ExecutionSettings::ManagedOmlx(previous) => {
            managed.max_active_runs = previous.max_active_runs;
            managed.replay_thinking = previous.replay_thinking;
            managed.idle_timeout_seconds = previous.idle_timeout_seconds;
        }
        ExecutionSettings::ExternalQwen(previous) => {
            managed.max_active_runs = previous.max_active_runs;
            managed.replay_thinking = previous.replay_thinking;
        }
        ExecutionSettings::JournalOnly => {}
    }
    managed.model = model.into();
    if let Some(seconds) = imported_timeout {
        managed.idle_timeout_seconds = seconds;
    }
    ExecutionSettings::ManagedLlamaCpp(managed)
}

async fn prepare_environment(
    root: &Path,
    token: &DownloadCancellation,
) -> Result<PlatformEnvironment> {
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
    source: &LegacySource,
    imported: Option<&LegacyPreferences>,
    token: &DownloadCancellation,
) -> Result<Option<PathBuf>> {
    let destination = settings.model_storage.destination(config, model.id)?;
    check_model_destination(settings, config, model.id, &destination)?;
    let manifest = platform_manifest(model)?;
    if let Ok(ready) = platform_weights::verified_model_path(config, model.id, &destination) {
        // A location saved by an earlier setup can be in the earlier install.
        eprintln!(
            "Using verified model files in {}",
            source.shown_path(&ready)
        );
        return Ok(None);
    }

    let explicit_location = settings.model_storage.directory.is_some()
        || settings.model_storage.locations.contains_key(model.id);
    if !cfg!(target_os = "linux") && !explicit_location && !destination.try_exists()? {
        let candidates = match imported {
            Some(preferences) => preferences.review.inventory.models.clone(),
            None => source.model_candidates()?,
        };
        if let Some(legacy) = candidates.into_iter().find(|entry| entry.id == model.id) {
            check_model_destination(settings, config, model.id, &legacy.canonical_directory)?;
            let shown = legacy.shown_directory();
            match verify_model(
                config,
                model,
                (&legacy.canonical_directory, &shown),
                manifest.total_bytes(),
                token,
            )
            .await
            {
                Ok(directory) => {
                    eprintln!("Using verified model files from your previous setup in {shown}");
                    return Ok(Some(directory));
                }
                Err(error) if token.is_cancelled() => return Err(error),
                Err(error) => {
                    eprintln!("Could not verify the model of your previous setup: {error}")
                }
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
            return Err("the running model directory is incomplete; choose a separate `quip model download --destination` before setup".into());
        }
        let destination = asset_download::prepare_destination(&destination)?;
        let free = rustix::fs::statvfs(&destination)?;
        let available = free.f_frsize.saturating_mul(free.f_bavail);
        if available < missing {
            return Err(format!(
                "{} needs {missing} more bytes, with {available} free in {}",
                model_name(model),
                destination.display()
            )
            .into());
        }
        let fetch = ModelFetch::for_settings(settings, model, &manifest, &destination);
        asset_download::run_model_fetch(fetch, token).await?;
    }
    let shown = destination.display().to_string();
    verify_model(
        config,
        model,
        (&destination, &shown),
        manifest.total_bytes(),
        token,
    )
    .await?;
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

#[cfg(test)]
mod linux_tests {
    use super::*;
    use quip_runtime::settings::{ExternalQwenSettings, ManagedLlamaSettings};

    #[test]
    fn linux_setup_preserves_the_saved_model_capacity_and_imports_only_the_timeout() {
        let settings = Settings {
            execution: ExecutionSettings::ManagedLlamaCpp(ManagedLlamaSettings {
                model: "qwen4-standard".into(),
                context_tokens: 16_384,
                output_tokens: 2_048,
                max_active_runs: 3,
                replay_thinking: false,
                ..ManagedLlamaSettings::default()
            }),
            ..Settings::default()
        };
        assert_eq!(
            selected_model(&settings, None).unwrap().id,
            "qwen4-standard"
        );
        assert_eq!(
            selected_model(&settings, Some(DEFAULT_MODEL_ID))
                .unwrap()
                .id,
            DEFAULT_MODEL_ID
        );
        let ExecutionSettings::ManagedLlamaCpp(managed) =
            linux_settings(settings.execution, "qwen4-standard", Some(180))
        else {
            panic!("expected managed Linux")
        };
        assert_eq!(managed.model, "qwen4-standard");
        assert_eq!(
            (managed.context_tokens, managed.output_tokens),
            (16_384, 2_048)
        );
        assert_eq!(
            (managed.max_active_runs, managed.replay_thinking),
            (3, false)
        );
        assert_eq!(managed.idle_timeout_seconds, 180);
    }

    #[test]
    fn linux_setup_carries_shared_external_preferences_into_the_candidate_profile() {
        let execution = ExecutionSettings::ExternalQwen(ExternalQwenSettings {
            max_active_runs: 2,
            replay_thinking: false,
            ..Default::default()
        });
        let settings = Settings {
            execution: linux_settings(execution, DEFAULT_MODEL_ID, None),
            ..Settings::default()
        };
        let ExecutionSettings::ManagedLlamaCpp(managed) = &settings.execution else {
            panic!("expected managed Linux")
        };
        assert_eq!(managed.model, DEFAULT_MODEL_ID);
        assert_eq!(managed.context_tokens, 32_768);
        assert_eq!(managed.output_tokens, 1_024);
        assert_eq!(managed.max_active_runs, 2);
        assert!(!managed.replay_thinking);
        assert!(settings.validate().is_ok());
        assert_eq!(capacity_notice(&settings.execution), None);
    }

    #[test]
    fn linux_setup_keeps_a_saved_previous_default_context_and_explains_the_change() {
        // Earlier setup releases saved the old default explicitly. The saved
        // value cannot show whether the user chose it, so setup keeps it.
        let previous = Settings::from_toml(
            "schema_version = 1\nrevision = 3\n\n[execution]\nmode = \"managed_llama_cpp\"\n\
             model = \"qwen4-abliterated\"\nidle_timeout_seconds = 900\ncontext_tokens = 8192\n\
             output_tokens = 1024\nmax_active_runs = 64\nreplay_thinking = true\n",
        )
        .unwrap();
        let execution = linux_settings(previous.execution, DEFAULT_MODEL_ID, None);
        let ExecutionSettings::ManagedLlamaCpp(managed) = &execution else {
            panic!("expected managed Linux")
        };
        assert_eq!(
            (managed.context_tokens, managed.output_tokens),
            (8_192, 1_024)
        );
        let notice = capacity_notice(&execution).unwrap();
        for expected in [
            "8,192",
            "32,768",
            "`quip settings edit`",
            "`context_tokens = 8192`",
            "`quip setup --linux-candidate`",
        ] {
            assert!(notice.contains(expected), "{notice}");
        }

        // A file without a context value never chose one and uses the current default.
        let unchosen = Settings::from_toml(
            "schema_version = 1\nrevision = 3\n\n[execution]\nmode = \"managed_llama_cpp\"\n",
        )
        .unwrap();
        let execution = linux_settings(unchosen.execution, DEFAULT_MODEL_ID, None);
        let ExecutionSettings::ManagedLlamaCpp(managed) = &execution else {
            panic!("expected managed Linux")
        };
        assert_eq!(managed.context_tokens, 32_768);
        assert_eq!(capacity_notice(&execution), None);

        for chosen in [4_096, 16_384, 65_536] {
            let execution = linux_settings(
                ExecutionSettings::ManagedLlamaCpp(ManagedLlamaSettings {
                    context_tokens: chosen,
                    ..ManagedLlamaSettings::default()
                }),
                DEFAULT_MODEL_ID,
                None,
            );
            let ExecutionSettings::ManagedLlamaCpp(managed) = &execution else {
                panic!("expected managed Linux")
            };
            assert_eq!(managed.context_tokens, chosen);
            assert_eq!(capacity_notice(&execution), None);
        }
    }
}
