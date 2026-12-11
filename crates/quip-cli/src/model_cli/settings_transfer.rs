use super::{asset_download, check_model_destination, existing_location};
use crate::asset_download::{COUNTDOWN, Countdown, ModelFetch, Route, countdown_line, fetch_on};
use quip_models::{
    catalog::{CatalogEntry, catalog_entry, mac_download_manifest},
    download::{ArtifactManifest, DownloadCancellation, DownloadError, DownloadProgress},
    mirror::{Fallback, FetchOptions, FetchUpdate, NoticeDecision, SwarmNotice},
};
use quip_runtime::{
    engine::omlx::{verified_model_path, verify_model_for_setup},
    migration::{ExistingModel, QwenPiSource},
    settings::{ExecutionSettings, Settings},
};
use rustix::fs::{Mode, OFlags};
use serde::Deserialize;
use std::{
    fs::{self, File},
    io::{self, Read},
    os::unix::fs::MetadataExt,
    path::{Path, PathBuf},
};

/// What `/settings` shows while it stages a model.
#[derive(Clone, Debug)]
pub(crate) enum Stage {
    /// Progress of the named phase: verifying, downloading, or downloading
    /// from Pirate Face.
    Progress(&'static str, DownloadProgress),
    /// A message for the rest of the transfer, such as the privacy notice.
    Notice(String),
    /// The detail line until the next progress, such as the countdown.
    Detail(String),
}

pub(crate) const DOWNLOADING: &str = "Downloading";
pub(crate) const DOWNLOADING_FROM_PIRATE_FACE: &str = "Downloading from Pirate Face";

/// Stage the selected Mac model. The caller owns setup and model locks, and
/// publishes any returned legacy location with the settings transaction. The
/// download continues from the Pirate Face swarm when `settings` allow it,
/// after the privacy notice and a five-second countdown that cancelling the
/// save ends.
pub(crate) async fn stage_settings_model(
    config: &Path,
    settings: &Settings,
    id: &str,
    cancellation: &DownloadCancellation,
    progress: impl Fn(Stage) + Clone + Send + Sync + 'static,
) -> Result<PathBuf, String> {
    check_cancelled(cancellation)?;
    if !matches!(settings.execution, ExecutionSettings::ManagedOmlx(_)) {
        return Err("Model transfer requires managed oMLX settings.".into());
    }
    let model = catalog_entry(id).ok_or_else(|| "Unknown managed model.".to_owned())?;
    let requested = settings
        .model_storage
        .destination(config, model.id)
        .map_err(|error| error.to_string())?;
    check_model_destination(settings, config, model.id, &requested)
        .map_err(|error| error.to_string())?;
    if let Ok(verified) = verified_model_path(config, model.id, &requested) {
        check_cancelled(cancellation)?;
        return Ok(verified);
    }

    let manifest = mac_download_manifest(model).map_err(|error| error.to_string())?;
    let legacy = legacy_sources().map_err(|error| error.to_string())?;
    let explicit_location = settings.model_storage.directory.is_some()
        || settings.model_storage.locations.contains_key(model.id);
    if !explicit_location
        && !requested.try_exists().map_err(|error| error.to_string())?
        && let Some(candidate) = legacy
            .as_ref()
            .and_then(|(_, models)| models.iter().find(|entry| entry.id == model.id))
    {
        check_model_destination(settings, config, model.id, &candidate.canonical_directory)
            .map_err(|error| error.to_string())?;
        let result = verify(
            config,
            model.id,
            &candidate.canonical_directory,
            cancellation,
            progress.clone(),
        )
        .await;
        check_cancelled(cancellation)?;
        if let Ok(available) = result {
            return Ok(available);
        }
    }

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
                ));
            }
            Err(_) => {}
        }
    }

    check_cancelled(cancellation)?;
    let destination =
        asset_download::prepare_destination(&requested).map_err(|error| error.to_string())?;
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
        ));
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
    verify(config, model.id, &destination, cancellation, progress).await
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
        verify_model_for_setup(&config, model, &directory, &token, |sample| {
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
                model.name,
                destination.display()
            ));
        }
    }

    let fetch = ModelFetch::for_settings(settings, model, manifest, destination);
    fetch_staged(route, fetch, COUNTDOWN, cancellation, progress).await
}

/// Fetch a model for `/settings`: Pirate Face's messages become notices
/// above the bar, and the countdown after the privacy notice runs in the
/// detail line. Cancelling the save during the countdown ends the download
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

/// The `/settings` notice gate: the notice above the bar, then the
/// countdown in the detail line.
async fn announce(
    progress: impl Fn(Stage),
    notice: String,
    countdown: Countdown,
) -> NoticeDecision {
    progress(Stage::Notice(notice));
    for left in (1..=countdown.seconds).rev() {
        progress(Stage::Detail(countdown_line(left)));
        tokio::time::sleep(countdown.tick).await;
    }
    NoticeDecision::Proceed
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

fn legacy_sources() -> Result<Option<(QwenPiSource, Vec<ExistingModel>)>, String> {
    let source = match QwenPiSource::from_environment(None, None) {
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
    legacy: Option<&(QwenPiSource, Vec<ExistingModel>)>,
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
        if name
            .to_str()
            .is_some_and(|name| name.starts_with("verified-omlx-") && name.ends_with(".json"))
        {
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
            "could not inspect an oMLX verification receipt",
        ));
    }
    let mut bytes = Vec::new();
    file.take(MAX_RECEIPT_BYTES + 1).read_to_end(&mut bytes)?;
    if bytes.len() as u64 > MAX_RECEIPT_BYTES {
        return Err(io::Error::other(
            "oMLX verification receipt exceeds its byte limit",
        ));
    }
    let location: Location = serde_json::from_slice(&bytes).map_err(io::Error::other)?;
    if !location.canonical_path.is_absolute() {
        return Err(io::Error::other(
            "oMLX verification receipt path must be absolute",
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
    use quip_runtime::settings::ManagedOmlxSettings;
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
    async fn cancelled_transfer_does_not_create_the_selected_destination() {
        let root = tempfile::tempdir().unwrap();
        let config = root.path().join("config");
        let token = DownloadCancellation::new();
        token.cancel();
        let error = stage_settings_model(
            &config,
            &managed_settings(),
            "qwen4-standard",
            &token,
            |_| panic!("cancelled transfer emitted progress"),
        )
        .await
        .unwrap_err();
        assert_eq!(error, DownloadError::Cancelled.to_string());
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
        let error = stage_settings_model(
            root.path(),
            &settings,
            "qwen4-standard",
            &DownloadCancellation::new(),
            |_| panic!("unsafe transfer emitted progress"),
        )
        .await
        .unwrap_err();
        assert!(error.contains("overlaps the location for qwen4-abliterated"));
        assert_eq!(fs::read(active.join("config.json")).unwrap(), b"active");
        assert_eq!(fs::read_dir(active).unwrap().count(), 1);
    }

    /// The stages `/settings` saw, as text.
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
                Stage::Notice(text) => format!("notice {text}"),
                Stage::Detail(text) => format!("detail {text}"),
            })
            .collect()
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
            move |stage| seen.lock().unwrap().push(stage),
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
                seen.lock().unwrap().push(stage);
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
        let site = model.listed_as(entry.mac_artifact.repository).await;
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
    /// line; cancelling the save at the last count joins no swarm.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn staging_with_the_default_settings_counts_down_five_seconds() {
        let model = Model::served_with(403).await;
        let entry = catalog_entry("qwen4-standard").unwrap();
        let site = model.listed_as(entry.mac_artifact.repository).await;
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
                seen.lock().unwrap().push(stage);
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
                    entry.name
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
            vec![(entry.mac_artifact.repository.to_owned(), None)]
        );
    }

    #[test]
    fn protects_stale_receipts_and_legacy_directories_outside_the_runtime() {
        let root = tempfile::tempdir().unwrap();
        let config = root.path().canonicalize().unwrap();
        let active = config.join("old-active");
        let legacy_weights = config.join("external-legacy-weights");
        let legacy = (
            QwenPiSource {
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
