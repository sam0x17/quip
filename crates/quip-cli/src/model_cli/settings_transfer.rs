use super::{
    asset_download, check_model_destination, existing_location, platform_manifest, platform_weights,
};
use crate::asset_download::{COUNTDOWN, Countdown, ModelFetch, Route, countdown_line, fetch_on};
use quip_models::{
    catalog::{CatalogEntry, catalog_entry},
    download::{ArtifactManifest, DownloadCancellation, DownloadError, DownloadProgress},
    mirror::{Fallback, FetchOptions, FetchUpdate, NoticeDecision, SwarmNotice},
};
use quip_runtime::{
    RuntimePaths, SettingsError, SettingsStore,
    migration::{ExistingModel, LegacySource},
    settings::Settings,
};
use quip_tui::settings::{DownloadFailure, DownloadFuture, SaveControl, TerminalDownload};
use rustix::fs::{Mode, OFlags};
use serde::Deserialize;
use std::{
    fs::{self, File},
    io::{self, Read},
    os::unix::fs::MetadataExt,
    path::{Path, PathBuf},
};

/// What `/model` shows while it downloads in this terminal.
#[derive(Debug)]
pub(crate) enum Stage {
    /// Progress of the named phase: verifying, downloading, or downloading
    /// from Pirate Face.
    Progress(&'static str, DownloadProgress),
    /// A message for the rest of the transfer.
    Notice(String),
    /// The countdown cannot start until this notice has a frame.
    Privacy(String, tokio::sync::watch::Sender<bool>),
    /// The detail line until the next progress, such as the countdown.
    Detail(String),
}

pub(crate) const DOWNLOADING: &str = "Downloading";
pub(crate) const DOWNLOADING_FROM_PIRATE_FACE: &str = "Downloading from Pirate Face";

impl TerminalDownload for crate::settings_tui::SettingsSource {
    fn download(
        &self,
        paths: &RuntimePaths,
        model: &str,
        destination: &Path,
        control: SaveControl,
    ) -> DownloadFuture {
        let paths = paths.clone();
        let model = model.to_owned();
        let destination = destination.to_owned();
        Box::pin(async move {
            super::jobs::check_terminal_install(&paths).map_err(|error| error.to_string())?;
            // Jobs can be listed through another configuration. Only a
            // terminal bound to the original service can take over a job,
            // including when the daemon has exited since the last poll.
            if !matches!(
                quip_runtime::binding::check(&paths),
                quip_runtime::binding::BindingCheck::Bound
            ) {
                return Err(DownloadFailure::Failed(
                    "Open /model with the service’s state and config directories to continue this download.".into(),
                ));
            }
            let progress = control.clone();
            download_here(
                &paths.config,
                &model,
                &destination,
                control.cancellation(),
                move |stage| match stage {
                    Stage::Progress(phase, sample) => {
                        let (percent, detail) = asset_download::progress_summary(sample);
                        progress.transfer(phase, percent, detail);
                    }
                    Stage::Notice(text) => progress.notice(&text),
                    Stage::Privacy(text, shown) => {
                        progress.privacy_notice(&text, countdown_line(COUNTDOWN.seconds), shown)
                    }
                    Stage::Detail(text) => progress.detail(text),
                },
            )
            .await
        })
    }
}

/// Hold the same model lock as the service and `quip model download` from
/// reading the destination through verifying the last byte. Neither the
/// destination nor the default model is written into settings here.
async fn download_here(
    config: &Path,
    id: &str,
    expected: &Path,
    cancellation: &DownloadCancellation,
    progress: impl Fn(Stage) + Clone + Send + Sync + 'static,
) -> Result<PathBuf, DownloadFailure> {
    check_cancelled(cancellation)?;
    let store = SettingsStore::open(config).map_err(|error| error.to_string())?;
    let _lock = store.lock_model_download(id).map_err(|error| match error {
        SettingsError::Io(error) if error.kind() == io::ErrorKind::WouldBlock => {
            format!("Another Quip process is downloading {id}. Check /model and try again.")
        }
        error => error.to_string(),
    })?;
    let settings = match store.load() {
        Ok(snapshot) => snapshot.settings,
        Err(SettingsError::Missing) => Settings::default(),
        Err(error) => return Err(error.to_string().into()),
    };
    let verified = stage_model(config, &settings, id, expected, cancellation, progress).await?;
    quip_runtime::models::remove::adopt_verified(config, id);
    Ok(verified)
}

/// Only the configured model directory can be resumed. Legacy locations
/// remain protected and are still adopted by setup.
async fn stage_model(
    config: &Path,
    settings: &Settings,
    id: &str,
    expected: &Path,
    cancellation: &DownloadCancellation,
    progress: impl Fn(Stage) + Clone + Send + Sync + 'static,
) -> Result<PathBuf, DownloadFailure> {
    check_cancelled(cancellation)?;
    let model = catalog_entry(id).ok_or_else(|| "Unknown managed model.".to_owned())?;
    let requested = settings
        .model_storage
        .destination(config, model.id)
        .map_err(|error| error.to_string())?;
    // The service already created this directory and recorded its canonical
    // path. Resolve only the current setting, never redirect the recorded path.
    if !matches!(fs::canonicalize(&requested), Ok(path) if path == expected) {
        return Err(DownloadFailure::DestinationChanged);
    }
    check_model_destination(settings, config, model.id, &requested)
        .map_err(|error| error.to_string())?;
    if let Ok(verified) = platform_weights::ready_model_path(config, model.id, &requested) {
        check_cancelled(cancellation)?;
        return Ok(verified);
    }

    quip_runtime::models::storage::check_default_download(config, model, &requested)
        .map_err(|error| error.to_string())?;
    let manifest = platform_manifest(model).map_err(|error| error.to_string())?;
    let legacy = legacy_sources().map_err(|error| error.to_string())?;

    let resolved = existing_location(&requested).map_err(|error| error.to_string())?;
    let protected = protected_model_path(config, &resolved, legacy.as_ref())
        .map_err(|error| error.to_string())?;
    if protected || has_all_artifacts(&manifest, &requested) {
        let verified = verify(config, model.id, &requested, cancellation, progress.clone()).await;
        check_cancelled(cancellation)?;
        match verified {
            Ok(path) => return Ok(path),
            Err(error) if protected => {
                return Err(format!(
                    "Could not verify the existing model in {}. Choose another location with `quip model download {} --destination DIRECTORY`. {}",
                    requested.display(),
                    model.id,
                    error,
                ).into());
            }
            Err(_) => {}
        }
    }

    check_cancelled(cancellation)?;
    let destination =
        asset_download::prepare_destination(&requested).map_err(|error| error.to_string())?;
    if destination != expected {
        return Err(DownloadFailure::DestinationChanged);
    }
    // Recheck the canonical path returned after creation before writing files.
    check_model_destination(settings, config, model.id, &destination)
        .map_err(|error| error.to_string())?;
    if protected_model_path(config, &destination, legacy.as_ref())
        .map_err(|error| error.to_string())?
    {
        return Err(format!(
            "The download destination {} is an existing model location. Choose a separate location for {}.",
            destination.display(),
            model.id,
        ).into());
    }
    download(
        &Route::Public,
        model,
        &manifest,
        &destination,
        settings,
        cancellation,
        progress.clone(),
    )
    .await?;
    verify(config, model.id, &destination, cancellation, progress)
        .await
        .map_err(Into::into)
}

async fn verify(
    config: &Path,
    model: &'static str,
    directory: &Path,
    cancellation: &DownloadCancellation,
    progress: impl Fn(Stage) + Send + 'static,
) -> Result<PathBuf, String> {
    check_cancelled(cancellation)?;
    let config = config.to_owned();
    let directory = directory.to_owned();
    let token = cancellation.clone();
    let result = tokio::task::spawn_blocking(move || {
        platform_weights::verify_model_for_setup(&config, model, &directory, &token, |sample| {
            progress(Stage::Progress("Verifying", sample));
        })
    })
    .await
    .map_err(|error| error.to_string())?;
    check_cancelled(cancellation)?;
    result.map_err(|error| error.to_string())
}

/// Download `model` into `destination` through `route` as `settings` allow,
/// with the five-second countdown after the privacy notice.
async fn download(
    route: &Route,
    model: &CatalogEntry,
    manifest: &ArtifactManifest,
    destination: &Path,
    settings: &Settings,
    cancellation: &DownloadCancellation,
    progress: impl Fn(Stage) + Clone + Send + Sync + 'static,
) -> Result<(), String> {
    let free = available_disk_bytes(destination).map_err(|error| error.to_string())?;
    if free < manifest.total_bytes() {
        let manifest = manifest.clone();
        let directory = destination.to_owned();
        let token = cancellation.clone();
        let needed =
            tokio::task::spawn_blocking(move || manifest.additional_disk_bytes(&directory, &token))
                .await
                .map_err(|error| error.to_string())?
                .map_err(|error| error.to_string())?;
        let free = available_disk_bytes(destination).map_err(|error| error.to_string())?;
        if needed > free {
            return Err(format!(
                "{} needs {needed} more bytes, with {free} free in {}",
                super::model_name(model),
                destination.display()
            ));
        }
    }

    let fetch = ModelFetch::for_settings(settings, model, manifest, destination);
    fetch_staged(route, fetch, COUNTDOWN, cancellation, progress).await
}

/// Fetch a model for `/model`: Pirate Face's messages become notices
/// above the bar, and the countdown after the privacy notice runs in the
/// detail line. Cancelling during the countdown ends the download
/// before any swarm contact.
pub(crate) async fn fetch_staged(
    route: &Route,
    fetch: ModelFetch<'_>,
    countdown: Countdown,
    cancellation: &DownloadCancellation,
    progress: impl Fn(Stage) + Clone + Send + Sync + 'static,
) -> Result<(), String> {
    let gate = progress.clone();
    let fallback = if fetch.fallback {
        Fallback::On(move |notice: &SwarmNotice| {
            announce(gate.clone(), notice.to_string(), countdown)
        })
    } else {
        Fallback::Off
    };
    let options = FetchOptions::new(fetch.label, fallback);
    let on_update = move |update: FetchUpdate| match update {
        FetchUpdate::Progress(sample) => {
            let phase = if sample.swarm.is_some() {
                DOWNLOADING_FROM_PIRATE_FACE
            } else {
                DOWNLOADING
            };
            progress(Stage::Progress(phase, sample));
        }
        FetchUpdate::Notice(notice) => progress(Stage::Notice(notice.to_string())),
    };
    let result = fetch_on(route, &fetch, options, cancellation, on_update).await;
    check_cancelled(cancellation)?;
    result.map(|_| ()).map_err(|error| error.to_string())
}

/// The terminal notice gate: the notice above the bar, then the
/// countdown in the detail line.
async fn announce(
    progress: impl Fn(Stage),
    notice: String,
    countdown: Countdown,
) -> NoticeDecision {
    let (shown, mut rendered) = tokio::sync::watch::channel(false);
    progress(Stage::Privacy(notice, shown));
    'display: loop {
        if rendered.wait_for(|visible| *visible).await.is_err() {
            return NoticeDecision::Cancel;
        }
        for left in (1..=countdown.seconds).rev() {
            progress(Stage::Detail(countdown_line(left)));
            tokio::select! {
                biased;
                // A resize or a hidden panel invalidates the entire interval,
                // even when visibility changed twice between ticks.
                change = rendered.changed() => {
                    if change.is_err() {
                        return NoticeDecision::Cancel;
                    }
                    progress(Stage::Detail(countdown_line(countdown.seconds)));
                    continue 'display;
                }
                _ = tokio::time::sleep(countdown.tick) => {}
            }
        }
        return NoticeDecision::Proceed;
    }
}

fn available_disk_bytes(directory: &Path) -> io::Result<u64> {
    let free = rustix::fs::statvfs(directory)?;
    Ok(free.f_frsize.saturating_mul(free.f_bavail))
}

fn has_all_artifacts(manifest: &ArtifactManifest, directory: &Path) -> bool {
    manifest.artifacts().iter().all(|artifact| {
        fs::symlink_metadata(directory.join(artifact.path()))
            .is_ok_and(|metadata| metadata.is_file() && metadata.len() == artifact.size())
    })
}

fn check_cancelled(cancellation: &DownloadCancellation) -> Result<(), String> {
    if cancellation.is_cancelled() {
        return Err(DownloadError::Cancelled.to_string());
    }
    Ok(())
}

fn legacy_sources() -> Result<Option<(LegacySource, Vec<ExistingModel>)>, String> {
    let source = match LegacySource::from_environment(None, None) {
        Ok(source) => source,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error.to_string()),
    };
    let candidates = source
        .model_candidates()
        .map_err(|error| error.to_string())?;
    Ok(Some((source, candidates)))
}

fn protected_model_path(
    config: &Path,
    destination: &Path,
    legacy: Option<&(LegacySource, Vec<ExistingModel>)>,
) -> io::Result<bool> {
    if let Some((source, candidates)) = legacy {
        for path in [&source.runtime, &source.config] {
            if overlaps(destination, &existing_location(path)?) {
                return Ok(true);
            }
        }
        if candidates
            .iter()
            .any(|model| overlaps(destination, &model.canonical_directory))
        {
            return Ok(true);
        }
    }

    // A stale receipt can still identify weights in use by a daemon running
    // a prior settings revision. Protect its location even when activation
    // would currently reject its contents.
    for entry in fs::read_dir(config)? {
        let entry = entry?;
        let name = entry.file_name();
        if name.to_str().is_some_and(|name| {
            (name.starts_with("verified-omlx-") || name.starts_with("verified-llama-gguf-"))
                && name.ends_with(".json")
        }) {
            let path = receipt_location(&entry.path())?;
            if overlaps(destination, &existing_location(&path)?) {
                return Ok(true);
            }
        }
    }
    Ok(false)
}

fn overlaps(path: &Path, other: &Path) -> bool {
    path.starts_with(other) || other.starts_with(path)
}

fn receipt_location(path: &Path) -> io::Result<PathBuf> {
    #[derive(Deserialize)]
    struct Location {
        canonical_path: PathBuf,
    }
    const MAX_RECEIPT_BYTES: u64 = 64 * 1024;

    let open = OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::CLOEXEC | OFlags::NONBLOCK;
    let file = File::from(rustix::fs::open(path, open, Mode::empty())?);
    let metadata = file.metadata()?;
    if !metadata.is_file() || metadata.uid() != rustix::process::geteuid().as_raw() {
        return Err(io::Error::other(
            "could not inspect a model verification receipt",
        ));
    }
    let mut bytes = Vec::new();
    file.take(MAX_RECEIPT_BYTES + 1).read_to_end(&mut bytes)?;
    if bytes.len() as u64 > MAX_RECEIPT_BYTES {
        return Err(io::Error::other(
            "model verification receipt exceeds its byte limit",
        ));
    }
    let location: Location = serde_json::from_slice(&bytes).map_err(io::Error::other)?;
    if !location.canonical_path.is_absolute() {
        return Err(io::Error::other(
            "model verification receipt path must be absolute",
        ));
    }
    Ok(location.canonical_path)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::asset_download::tests::{
        LABEL, LONG, Model, QUICK, SERIAL, SOURCE, private_directory, refused_notice,
    };
    use quip_models::mirror::testing::{LoopbackMirror, Seeder, Seeding};
    use quip_runtime::settings::{ExecutionSettings, ManagedOmlxSettings};
    use std::{
        os::unix::fs::symlink,
        sync::{Arc, Mutex},
        time::{Duration, Instant},
    };

    fn managed_settings() -> Settings {
        Settings {
            execution: ExecutionSettings::ManagedOmlx(ManagedOmlxSettings::new(PathBuf::from(
                "/tmp/quip-fixture-python",
            ))),
            ..Settings::default()
        }
    }

    #[tokio::test]
    async fn the_terminal_host_refuses_a_busy_model_without_writing_settings_or_partials() {
        let root = tempfile::tempdir().unwrap();
        let config = root.path().canonicalize().unwrap().join("config");
        let paths = RuntimePaths::new(root.path().join("state"), config.clone()).unwrap();
        let store = SettingsStore::open(&config).unwrap();
        drop(quip_runtime::StateGuard::acquire(&paths).unwrap());
        let _lock = store.lock_model_download("qwen4-standard").unwrap();
        let (control, progress) = SaveControl::new();
        let error = crate::settings_tui::SettingsSource
            .download(
                &paths,
                "qwen4-standard",
                &config.join("models/qwen4-standard"),
                control,
            )
            .await
            .unwrap_err();
        assert!(
            matches!(error, DownloadFailure::Failed(reason) if reason.contains("Another Quip process is downloading"))
        );
        assert_eq!(
            *progress.borrow(),
            quip_tui::settings::SaveStatus::Preparing
        );
        assert!(!config.join("settings.toml").exists());
        assert!(!config.join("models").exists());
    }

    #[tokio::test]
    async fn a_terminal_handoff_requires_the_bound_configuration_even_for_shared_weights() {
        let root = private_directory();
        let root = root.path().canonicalize().unwrap();
        let state = root.join("state");
        let id = "qwen4-standard";
        let original = RuntimePaths::new(state.clone(), root.join("a")).unwrap();
        let other = RuntimePaths::new(state.clone(), root.join("b")).unwrap();
        let shared = root.join("weights");
        fs::create_dir(&shared).unwrap();
        let mut settings = Settings::default();
        settings
            .model_storage
            .locations
            .insert(id.into(), shared.clone());
        for paths in [&original, &other] {
            SettingsStore::open(&paths.config)
                .unwrap()
                .initialize(settings.clone())
                .unwrap();
        }
        let accept = |paths: &RuntimePaths| {
            let (control, _) = SaveControl::new();
            crate::settings_tui::SettingsSource.download(paths, id, &shared, control)
        };
        let refused = |err: DownloadFailure| {
            assert!(
                matches!(err, DownloadFailure::Failed(reason) if reason.contains("state and config"))
            );
        };
        refused(accept(&other).await.unwrap_err());
        drop(quip_runtime::StateGuard::acquire(&original).unwrap());
        fs::create_dir_all(original.config.join("service")).unwrap();
        fs::write(original.config.join("service/update.json"), b"{}").unwrap();
        refused(accept(&other).await.unwrap_err());
        assert_eq!(fs::read_dir(&shared).unwrap().count(), 0);
        assert!(!fs::read_dir(&other.config).unwrap().any(|e| {
            e.unwrap()
                .file_name()
                .to_string_lossy()
                .starts_with("verified-")
        }));
        fs::remove_file(original.config.join("service/update.json")).unwrap();
        symlink(&original.config, root.join("alias")).unwrap();
        let alias = RuntimePaths::new(state, root.join("alias")).unwrap();
        let _lock = SettingsStore::open(&original.config)
            .unwrap()
            .lock_model_download(id)
            .unwrap();
        assert!(
            matches!(accept(&alias).await, Err(DownloadFailure::Failed(why)) if why.contains("Another Quip process"))
        );
    }

    #[tokio::test]
    async fn a_changed_destination_stops_before_checking_files_or_downloading() {
        let root = private_directory();
        let config = root.path().canonicalize().unwrap();
        let paths = RuntimePaths::new(config.join("state"), config.clone()).unwrap();
        let id = "qwen4-standard";
        let expected = config.join("models").join(id);
        let other = config.join("new store").join(id);
        for directory in [&expected, &other] {
            fs::create_dir_all(directory).unwrap();
            fs::write(directory.join("partial"), b"keep").unwrap();
        }
        let (control, progress) = SaveControl::new();
        drop(quip_runtime::StateGuard::acquire(&paths).unwrap());
        let transfer = crate::settings_tui::SettingsSource.download(&paths, id, &expected, control);
        let store = SettingsStore::open(&config).unwrap();
        let mut settings = Settings::default();
        settings
            .model_storage
            .locations
            .insert(id.into(), other.clone());
        store.initialize(settings).unwrap();
        assert!(matches!(
            transfer.await,
            Err(DownloadFailure::DestinationChanged)
        ));
        assert_eq!(
            *progress.borrow(),
            quip_tui::settings::SaveStatus::Preparing
        );
        for directory in [expected, other] {
            assert_eq!(fs::read(directory.join("partial")).unwrap(), b"keep");
            assert_eq!(fs::read_dir(directory).unwrap().count(), 1);
        }
        assert!(store.lock_model_download(id).is_ok());
    }

    // The sparse GGUF receipt verifies without a fetch. Sparse Mac
    // fixtures lack the reviewed repository code required for readiness.
    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn terminal_download_reuses_verified_files_without_initializing_settings() {
        let root = private_directory();
        let config = root.path().canonicalize().unwrap();
        let id = "qwen4-standard";
        let weights = config.join("models").join(id);
        platform_weights::sparse_verified_fixture(&config, id, &weights);
        platform_weights::ready_model_path(&config, id, &weights).unwrap();
        let verified = download_here(&config, id, &weights, &DownloadCancellation::new(), |_| {
            panic!("unexpected transfer")
        })
        .await
        .unwrap();
        assert_eq!(verified, weights);
        assert!(!config.join("settings.toml").exists());
        let store = SettingsStore::open(&config).unwrap();
        assert!(store.lock_model_download(id).is_ok());
    }

    #[tokio::test]
    async fn cancelled_transfer_does_not_create_the_selected_destination() {
        let root = tempfile::tempdir().unwrap();
        let config = root.path().join("config");
        let token = DownloadCancellation::new();
        token.cancel();
        let error = stage_model(
            &config,
            &managed_settings(),
            "qwen4-standard",
            &config.join("models/qwen4-standard"),
            &token,
            |_| panic!("cancelled transfer emitted progress"),
        )
        .await
        .unwrap_err();
        assert!(
            matches!(error, DownloadFailure::Failed(reason) if reason == DownloadError::Cancelled.to_string())
        );
        assert!(!config.exists());
    }

    #[tokio::test]
    async fn cannot_stage_into_an_alias_of_the_other_configured_model() {
        let root = tempfile::tempdir().unwrap();
        let active = root.path().join("active");
        let alias = root.path().join("alias");
        fs::create_dir(&active).unwrap();
        fs::write(active.join("config.json"), b"active").unwrap();
        symlink(&active, &alias).unwrap();
        let mut settings = managed_settings();
        settings
            .model_storage
            .locations
            .insert("qwen4-abliterated".into(), active.clone());
        settings
            .model_storage
            .locations
            .insert("qwen4-standard".into(), alias);
        let error = stage_model(
            root.path(),
            &settings,
            "qwen4-standard",
            &active.canonicalize().unwrap(),
            &DownloadCancellation::new(),
            |_| panic!("unsafe transfer emitted progress"),
        )
        .await
        .unwrap_err();
        assert!(
            matches!(error, DownloadFailure::Failed(reason) if reason.contains("overlaps the location for qwen4-abliterated"))
        );
        assert_eq!(fs::read(active.join("config.json")).unwrap(), b"active");
        assert_eq!(fs::read_dir(active).unwrap().count(), 1);
    }

    /// The stages the terminal saw, as text.
    fn staged(stages: &Mutex<Vec<Stage>>) -> Vec<String> {
        stages
            .lock()
            .unwrap()
            .iter()
            .map(|stage| match stage {
                Stage::Progress(phase, sample) => format!(
                    "progress {phase}: {}",
                    crate::asset_download::progress_summary(*sample).1
                ),
                Stage::Notice(text) | Stage::Privacy(text, _) => format!("notice {text}"),
                Stage::Detail(text) => format!("detail {text}"),
            })
            .collect()
    }

    fn displayed(stage: Stage) -> Stage {
        if let Stage::Privacy(_, shown) = &stage {
            shown.send(true).unwrap();
        }
        stage
    }

    #[tokio::test]
    async fn the_countdown_waits_for_visibility_and_restarts_after_a_resize() {
        let (tx, mut stages) = tokio::sync::mpsc::unbounded_channel();
        let decision = tokio::spawn(announce(
            move |stage| tx.send(stage).unwrap(),
            "privacy notice".into(),
            QUICK,
        ));
        let Some(Stage::Privacy(_, shown)) = stages.recv().await else {
            panic!("missing privacy notice");
        };
        let interval = QUICK.tick * 6;
        assert!(tokio::time::timeout(interval, stages.recv()).await.is_err());
        shown.send(true).unwrap();
        for left in [5, 4] {
            assert!(
                matches!(stages.recv().await, Some(Stage::Detail(line)) if line == countdown_line(left))
            );
        }
        shown.send(false).unwrap();
        assert!(
            matches!(stages.recv().await, Some(Stage::Detail(line)) if line == countdown_line(5))
        );
        assert!(tokio::time::timeout(interval, stages.recv()).await.is_err());
        shown.send(true).unwrap();
        for left in (1..=5).rev() {
            assert!(
                matches!(stages.recv().await, Some(Stage::Detail(line)) if line == countdown_line(left))
            );
        }
        assert_eq!(decision.await.unwrap(), NoticeDecision::Proceed);
    }

    #[tokio::test]
    async fn a_lost_notice_cancels_before_the_countdown() {
        let decision = announce(
            |stage| assert!(matches!(stage, Stage::Privacy(..))),
            "privacy notice".into(),
            QUICK,
        )
        .await;
        assert_eq!(decision, NoticeDecision::Cancel);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn staging_shows_the_notice_and_countdown_then_downloads_from_pirate_face() {
        let _serial = SERIAL.lock().await;
        let model = Model::served_with(403).await;
        let site = model.listed().await;
        let seeder = Seeder::start(&model.torrent, Seeding::Complete).await;
        let mirror = LoopbackMirror::new(&site, &[seeder.addr], LONG);
        let destination = private_directory();
        let stages = Arc::new(Mutex::new(Vec::new()));
        let seen = Arc::clone(&stages);
        let fetch = ModelFetch {
            manifest: &model.manifest,
            source: &SOURCE,
            destination: destination.path(),
            label: LABEL,
            fallback: true,
        };
        fetch_staged(
            &Route::Loopback(mirror.clone()),
            fetch,
            QUICK,
            &DownloadCancellation::new(),
            move |stage| seen.lock().unwrap().push(displayed(stage)),
        )
        .await
        .unwrap();
        assert!(model.installed(destination.path()));
        assert_eq!(mirror.sessions(), 1);

        let stages = staged(&stages);
        let position = |text: &str| {
            stages
                .iter()
                .position(|stage| stage == text)
                .unwrap_or_else(|| panic!("missing {text:?} in {stages:#?}"))
        };
        let looking = position(&format!(
            "notice Hugging Face refused access to this model (HTTP 403). Looking for {LABEL} on Pirate Face…"
        ));
        let notice = position(&format!("notice {}", refused_notice(&model).join("\n")));
        let countdown = position("detail Starting in 5 s. Press Ctrl-C to cancel.");
        let last = position("detail Starting in 1 s. Press Ctrl-C to cancel.");
        let swarm = stages
            .iter()
            .position(|stage| {
                stage.starts_with("progress Downloading from Pirate Face: Pirate Face:")
            })
            .expect("swarm progress");
        assert!(looking < notice && notice < countdown && countdown < last && last < swarm);
        assert!(
            stages[..looking]
                .iter()
                .all(|stage| stage.starts_with("progress Downloading: ")),
            "{stages:#?}"
        );
        seeder.stop().await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn cancelling_the_save_during_the_countdown_joins_no_swarm() {
        let _serial = SERIAL.lock().await;
        let model = Model::served_with(403).await;
        let site = model.listed().await;
        let seeder = Seeder::start(&model.torrent, Seeding::Complete).await;
        let mirror = LoopbackMirror::new(&site, &[seeder.addr], LONG);
        let destination = private_directory();
        let token = DownloadCancellation::new();
        let cancel = token.clone();
        let stages = Arc::new(Mutex::new(Vec::new()));
        let seen = Arc::clone(&stages);
        let fetch = ModelFetch {
            manifest: &model.manifest,
            source: &SOURCE,
            destination: destination.path(),
            label: LABEL,
            fallback: true,
        };
        let slow = Countdown {
            seconds: 5,
            tick: Duration::from_secs(30),
        };
        // Escape in the panel cancels the save's token at the first count.
        let error = fetch_staged(
            &Route::Loopback(mirror.clone()),
            fetch,
            slow,
            &token,
            move |stage| {
                if matches!(&stage, Stage::Detail(_)) {
                    cancel.cancel();
                }
                seen.lock().unwrap().push(displayed(stage));
            },
        )
        .await
        .unwrap_err();
        assert_eq!(error, DownloadError::Cancelled.to_string());
        assert_eq!(mirror.sessions(), 0);
        tokio::time::sleep(Duration::from_millis(500)).await;
        assert_eq!(seeder.peers_seen(), 0);
        assert!(!model.installed(destination.path()));
        assert!(
            !staged(&stages)
                .iter()
                .any(|stage| stage.contains("Starting in 4 s"))
        );
        seeder.stop().await;
    }

    /// Staging follows the saved settings: with `pirate_face_fallback =
    /// false`, Hugging Face's 403 ends the save and Pirate Face is never
    /// asked.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn staging_with_the_setting_off_reports_the_hugging_face_error() {
        let model = Model::served_with(403).await;
        let entry = catalog_entry("qwen4-standard").unwrap();
        let site = model
            .listed_as(crate::model_cli::platform_source(entry).repository)
            .await;
        let mirror = LoopbackMirror::new(&site, &[], LONG);
        let destination = private_directory();
        let settings = Settings {
            pirate_face_fallback: false,
            ..managed_settings()
        };
        let error = download(
            &Route::Loopback(mirror.clone()),
            entry,
            &model.manifest,
            destination.path(),
            &settings,
            &DownloadCancellation::new(),
            |stage| {
                assert!(
                    matches!(stage, Stage::Progress(DOWNLOADING, _)),
                    "{stage:?}"
                )
            },
        )
        .await
        .unwrap_err();
        assert!(error.contains("HTTP 403"), "{error}");
        assert!(
            error.ends_with("Pirate Face fallback is off (pirate_face_fallback = false)."),
            "{error}"
        );
        assert!(site.requests().is_empty());
        assert_eq!(mirror.sessions(), 0);
        assert!(!model.installed(destination.path()));
    }

    /// With the default settings, staging falls back to the model's own
    /// repository and counts down five seconds, one a second, in the detail
    /// line; cancelling at the last count joins no swarm.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn staging_with_the_default_settings_counts_down_five_seconds() {
        let model = Model::served_with(403).await;
        let entry = catalog_entry("qwen4-standard").unwrap();
        let site = model
            .listed_as(crate::model_cli::platform_source(entry).repository)
            .await;
        let mirror = LoopbackMirror::new(&site, &[], LONG);
        let destination = private_directory();
        let token = DownloadCancellation::new();
        let cancel = token.clone();
        let stages = Arc::new(Mutex::new(Vec::new()));
        let seen = Arc::clone(&stages);
        let counts = Arc::new(Mutex::new(Vec::new()));
        let timed = Arc::clone(&counts);
        let error = download(
            &Route::Loopback(mirror.clone()),
            entry,
            &model.manifest,
            destination.path(),
            &managed_settings(),
            &token,
            move |stage| {
                if let Stage::Detail(text) = &stage {
                    timed.lock().unwrap().push(Instant::now());
                    if *text == countdown_line(1) {
                        cancel.cancel();
                    }
                }
                seen.lock().unwrap().push(displayed(stage));
            },
        )
        .await
        .unwrap_err();
        assert_eq!(error, DownloadError::Cancelled.to_string());
        assert_eq!(mirror.sessions(), 0);
        assert!(!model.installed(destination.path()));

        let stages = staged(&stages);
        let details: Vec<&String> = stages
            .iter()
            .filter(|stage| stage.starts_with("detail "))
            .collect();
        let expected: Vec<String> = (1..=5)
            .rev()
            .map(|left| format!("detail {}", countdown_line(left)))
            .collect();
        assert_eq!(details, expected.iter().collect::<Vec<_>>(), "{stages:#?}");
        let counts = counts.lock().unwrap();
        let elapsed = counts[4].duration_since(counts[0]);
        assert!(elapsed >= Duration::from_millis(3_900), "{elapsed:?}");
        // The notice named the model and came before the countdown.
        let notice = stages
            .iter()
            .position(|stage| {
                stage.starts_with(&format!(
                    "notice Hugging Face refused access to this model (HTTP 403), so Quip is downloading {} (",
                    crate::model_cli::model_name(entry)
                ))
            })
            .unwrap_or_else(|| panic!("no privacy notice in {stages:#?}"));
        assert!(
            notice
                < stages
                    .iter()
                    .position(|stage| stage.starts_with("detail "))
                    .unwrap()
        );
        assert_eq!(
            site.listing_requests(),
            vec![(
                crate::model_cli::platform_source(entry)
                    .repository
                    .to_owned(),
                None
            )]
        );
    }

    #[test]
    fn protects_stale_receipts_and_legacy_directories_outside_the_runtime() {
        let root = tempfile::tempdir().unwrap();
        let config = root.path().canonicalize().unwrap();
        let active = config.join("old-active");
        let legacy_weights = config.join("external-legacy-weights");
        let legacy = (
            LegacySource {
                runtime: config.join("legacy-runtime"),
                config: config.join("legacy-config"),
            },
            vec![ExistingModel {
                id: "qwen4-standard",
                canonical_directory: legacy_weights.clone(),
            }],
        );
        let receipt = config.join("verified-omlx-qwen4-abliterated-stale.json");
        fs::write(
            receipt,
            serde_json::to_vec(&serde_json::json!({"canonical_path": active})).unwrap(),
        )
        .unwrap();
        for protected in [
            active,
            legacy_weights,
            legacy.0.runtime.join("models/model-weights"),
        ] {
            assert!(protected_model_path(&config, &protected, Some(&legacy)).unwrap());
        }
        assert!(
            !protected_model_path(&config, &config.join("new-destination"), Some(&legacy)).unwrap()
        );
    }
}
