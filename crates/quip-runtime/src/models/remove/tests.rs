use super::*;
use crate::models::storage::platform_manifest;
use crate::settings::{ExecutionSettings, ManagedLlamaSettings};
use quip_types::fault::{Action, Errno, FaultPlan};
use std::os::unix::fs::{PermissionsExt, symlink};

const ID: &str = "qwen4-standard";
const OTHER: &str = "qwen4-abliterated";

fn entry() -> &'static CatalogEntry {
    catalog_entry(ID).unwrap()
}

struct Fixture {
    _home: tempfile::TempDir,
    paths: RuntimePaths,
    weights: PathBuf,
    files: Vec<PathBuf>,
}

impl Fixture {
    fn new(mut settings: Settings, legacy: bool) -> Self {
        let home = tempfile::tempdir().unwrap();
        let root = home.path().canonicalize().unwrap();
        let paths = RuntimePaths::new(root.join("state dir"), root.join("config dir")).unwrap();
        Directory::create(&paths.state).unwrap();
        Directory::create(&paths.config).unwrap();
        if legacy {
            let earlier = root.join("earlier install").join("models").join(ID);
            settings.model_storage.locations.insert(ID.into(), earlier);
        }
        let weights = settings
            .model_storage
            .destination(&paths.config, ID)
            .unwrap();
        SettingsStore::open(&paths.config)
            .unwrap()
            .initialize(settings)
            .unwrap();
        platform_weights::sparse_verified_fixture(&paths.config, ID, &weights);
        let files = platform_manifest(entry())
            .unwrap()
            .artifacts()
            .iter()
            .map(|item| weights.join(item.path()))
            .collect();
        Self {
            _home: home,
            paths,
            weights,
            files,
        }
    }

    /// Replace only the fixture's sparse files with a fresh verified set.
    fn reinstall(&self) {
        for path in &self.files {
            fs::remove_file(path).unwrap();
        }
        platform_weights::sparse_verified_fixture(&self.paths.config, ID, &self.weights);
        assert!(self.verified());
    }

    fn marker(&self) -> PathBuf {
        self.weights.join(STAGING).join(MARKER)
    }

    fn verified(&self) -> bool {
        platform_weights::verified_model_path(&self.paths.config, ID, &self.weights).is_ok()
    }

    fn owned(&self) -> Owned {
        Owned::open(&self.paths.config, &ModelStorage::default(), ID).unwrap()
    }

    fn records(&self) -> Directory {
        Directory::open(&self.paths.config).unwrap().unwrap()
    }

    fn set_other_location(&self, path: Option<PathBuf>) {
        let store = SettingsStore::open(&self.paths.config).unwrap();
        let mut saved = store.load().unwrap();
        let locations = &mut saved.settings.model_storage.locations;
        if let Some(path) = path {
            locations.insert(OTHER.into(), path);
        } else {
            locations.remove(OTHER);
        }
        store.update(&saved.stamp, saved.settings).unwrap();
    }
}

// These storage fixtures have no service jobs.
fn apply(
    paths: &RuntimePaths,
    entry: &CatalogEntry,
    action: Removal,
    local: Option<&ActiveStore>,
) -> RemovalResult<ModelReply> {
    super::apply(paths, entry, action, local, |_| Ok(()))
}

fn begin_removal(
    paths: &RuntimePaths,
    records: &Directory,
    id: &str,
    weights: &Directory,
) -> io::Result<Retirement> {
    retire_with_notice(paths, id, || Retirement::begin(records, id, weights))
}

fn remove(
    paths: &RuntimePaths,
    entry: &CatalogEntry,
    keep_files: bool,
    local: Option<&ActiveStore>,
) -> RemovalResult<ModelReply> {
    apply(paths, entry, Removal::Direct { keep_files }, local)
}

fn recover(paths: &RuntimePaths) {
    let _ = recover_pending(paths, MODEL_CATALOG.iter().collect());
}

#[tokio::test]
async fn startup_retries_adoption_and_cleanup_after_setup_releases_its_locks() {
    use std::time::Duration;

    let f = Fixture::new(Settings::default(), false);
    drop(crate::StateGuard::acquire(&f.paths).unwrap());
    let other = f.weights.parent().unwrap().join(OTHER);
    platform_weights::sparse_verified_fixture(&f.paths.config, OTHER, &other);
    adopt_verified(&f.paths.config, OTHER);
    let owned = Owned::open(&f.paths.config, &ModelStorage::default(), OTHER).unwrap();
    begin_removal(&f.paths, &f.records(), OTHER, &owned.weights).unwrap();
    // Setup cannot release either lock until the daemon signals readiness.
    let store = SettingsStore::open(&f.paths.config).unwrap();
    let download = store.lock_model_download(ID).unwrap();
    let activation = store.lock_activation().unwrap();
    let (ready, started) = tokio::sync::oneshot::channel();
    let options = crate::ServeOptions {
        on_ready: Some(Box::new(move |_| {
            ready.send(()).unwrap();
            Ok(())
        })),
        ..Default::default()
    };
    let daemon = crate::serve_with_options(f.paths.clone(), options, async {
        started.await.unwrap();
        assert!(other.join(STAGING).join(MARKER).is_file());
        assert!(!f.marker().exists());
        drop(activation);
        // The interrupted deletion can finish while setup still holds
        // its own model's download lock. Only that model needs a retry.
        while other.join(STAGING).join(MARKER).exists() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert!(!f.marker().exists());
        drop(download);
        while !f.marker().exists() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    });
    tokio::time::timeout(Duration::from_secs(10), daemon)
        .await
        .unwrap()
        .unwrap();
    assert!(f.verified());
    assert!(
        Retirement::resume(&f.records(), OTHER, &owned.weights)
            .unwrap()
            .is_none()
    );
    remove(&f.paths, entry(), false, None).unwrap();
    assert!(f.files.iter().all(|file| !file.exists()));
}

#[test]
fn keeping_a_reinstall_clears_verified_old_trash_and_allows_a_later_delete() {
    let f = Fixture::new(Settings::default(), false);
    recover(&f.paths);
    let owned = f.owned();
    let trash = owned.trash(ID).unwrap();
    begin_removal(&f.paths, &f.records(), ID, &owned.weights).unwrap();
    for path in &f.files {
        fs::rename(path, trash.path().join(path.file_name().unwrap())).unwrap();
    }
    platform_weights::sparse_verified_fixture(&f.paths.config, ID, &f.weights);
    remove(&f.paths, entry(), true, None).unwrap();
    recover(&f.paths);
    assert!(!f.verified());
    assert!(fs::read_dir(trash.path()).unwrap().next().is_none());
    assert!(f.files.iter().all(|file| file.is_file()));
    f.reinstall();
    remove(&f.paths, entry(), false, None).unwrap();
    assert!(f.files.iter().all(|file| !file.exists()));
    assert!(fs::read_dir(trash.path()).unwrap().next().is_none());
}

#[test]
fn a_failed_receipt_rename_restores_the_previous_notice() {
    let f = Fixture::new(Settings::default(), false);
    let state = Directory::open(&f.paths.state).unwrap().unwrap();
    let name = notice_file(ID);
    for old in [None, Some(br#"["seen"]"#.to_vec())] {
        if let Some(bytes) = &old {
            state.write(&name, bytes, || Ok(())).unwrap();
        }
        let result: io::Result<()> = retire_with_notice(&f.paths, ID, || {
            assert_eq!(state.read(&name, 100).unwrap().unwrap(), b"[]");
            Err(io::ErrorKind::PermissionDenied.into())
        });
        assert_eq!(result.unwrap_err().kind(), io::ErrorKind::PermissionDenied);
        assert_eq!(state.read(&name, 100).unwrap(), old);
        assert!(f.verified());
    }
}

#[test]
fn a_notice_write_error_after_rename_restores_the_original_state() {
    for (legacy, keep) in [(false, false), (false, true), (true, false)] {
        let f = Fixture::new(Settings::default(), legacy);
        recover(&f.paths);
        let state = Directory::open(&f.paths.state).unwrap().unwrap();
        let name = notice_file(ID);
        for old in [None, Some(br#"["seen"]"#.to_vec())] {
            if let Some(bytes) = &old {
                state.write(&name, bytes, || Ok(())).unwrap();
            }
            let guard = FaultPlan::new()
                .at(
                    &format!("settings.write.after_rename/{name}"),
                    Action::Error(Errno::Eio),
                )
                .on_hit(1)
                .scoped(state.path())
                .install();
            assert!(remove(&f.paths, entry(), keep, None).is_err());
            assert!(guard.hits("settings.write.after_rename") > 0);
            assert_eq!(state.read(&name, 100).unwrap(), old);
            assert!(f.verified());
            assert!(f.files.iter().all(|file| file.is_file()));
        }
    }
}

#[test]
fn a_failed_retirement_sync_preserves_measurements_and_weights_until_recovery() {
    let f = Fixture::new(Settings::default(), false);
    recover(&f.paths);
    let capacity = Directory::create(&f.paths.state.join("capacity")).unwrap();
    let backend = if cfg!(target_os = "linux") {
        "llama.cpp"
    } else {
        "omlx"
    };
    let profile = format!("{}.json", profile_file_stem(backend, ID));
    capacity.write(&profile, b"measurement", || Ok(())).unwrap();
    let pending = Retirement::pending(ID, &f.weights);
    let guard = FaultPlan::new()
        .at(
            &format!("settings.write.after_rename/{pending}"),
            Action::Error(Errno::Eio),
        )
        .scoped(&f.paths.config)
        .install();
    let result = remove(&f.paths, entry(), false, None).unwrap();
    let check_pending = || {
        assert!(!f.verified());
        assert!(f.paths.config.join(&pending).is_file());
        assert_eq!(
            fs::read(f.paths.state.join(notice_file(ID))).unwrap(),
            b"[]"
        );
        assert_eq!(
            capacity.read(&profile, 100).unwrap().unwrap(),
            b"measurement"
        );
        assert!(f.files.iter().all(|file| file.is_file()));
    };
    check_pending();
    assert!(matches!(result, ModelReply::Removed {
        removed_bytes: 0, kept_files: true, message, ..
    } if message.contains("could not sync")));
    recover(&f.paths);
    check_pending();
    assert_eq!(guard.hits("settings.write.after_rename"), 2);
    drop(guard);
    recover(&f.paths);
    assert!(!f.paths.config.join(&pending).exists());
    assert!(capacity.read(&profile, 100).unwrap().is_none());
    assert!(f.files.iter().all(|file| !file.exists()));
}

#[tokio::test]
async fn a_shared_store_stays_kept_after_retirement_and_a_settings_change() {
    for confirm in [false, true] {
        let f = Fixture::new(Settings::default(), false);
        recover(&f.paths);
        let alias = f.paths.state.join("other model");
        symlink(&f.weights, &alias).unwrap();
        f.set_other_location(Some(if confirm { alias } else { f.weights.clone() }));
        let action = if confirm {
            let preview = plan(&f);
            assert!(preview.owned);
            assert_eq!(preview.removable_bytes, 0);
            assert_eq!(preview.kept_files.len(), f.files.len());
            Removal::Confirm(preview.revision)
        } else {
            Removal::Direct { keep_files: false }
        };
        let kept = weight_removal::kept(ID, &f.weights);
        let guard = FaultPlan::new()
            .at(
                &format!("settings.write.after_rename/{kept}"),
                Action::Error(Errno::Eio),
            )
            .scoped(&f.paths.config)
            .install();
        let result = apply(&f.paths, entry(), action, None).unwrap();
        assert_eq!(guard.hits("settings.write.after_rename"), 1);
        drop(guard);
        assert!(matches!(result, ModelReply::Removed {
            removed_bytes: 0, kept_files: true, message, ..
        } if message.contains("could not sync")));
        assert!(weight_removal::pending_keep(&f.records(), ID, &f.weights).unwrap());
        assert!(!Retirement::exists(&f.records(), ID, &f.weights).unwrap());
        assert!(!f.verified());
        f.set_other_location(None);
        for _ in 0..2 {
            Recovery::start(&f.paths).await.unwrap();
            assert!(!weight_removal::pending_keep(&f.records(), ID, &f.weights).unwrap());
            assert!(!f.verified());
            assert!(f.files.iter().all(|path| path.is_file()));
        }
    }
}

#[tokio::test]
async fn recovery_protects_a_store_that_became_shared_after_retirement() {
    let f = Fixture::new(Settings::default(), false);
    recover(&f.paths);
    let original = plan(&f);
    f.set_other_location(Some(f.weights.clone()));
    let shared = plan(&f);
    assert_eq!(shared.removable_bytes, 0);
    assert_eq!(
        apply(&f.paths, entry(), Removal::Confirm(original.revision), None)
            .unwrap_err()
            .code,
        ErrorCode::Conflict
    );
    f.set_other_location(None);
    assert_eq!(
        apply(&f.paths, entry(), Removal::Confirm(shared.revision), None)
            .unwrap_err()
            .code,
        ErrorCode::Conflict
    );
    assert!(f.verified());
    begin_removal(&f.paths, &f.records(), ID, &f.owned().weights).unwrap();
    f.set_other_location(Some(f.weights.clone()));
    Recovery::start(&f.paths).await.unwrap();
    assert!(!Retirement::exists(&f.records(), ID, &f.weights).unwrap());
    f.set_other_location(None);
    Recovery::start(&f.paths).await.unwrap();
    assert!(f.files.iter().all(|path| path.is_file()));
}

#[test]
fn a_refused_keep_preserves_the_measurement_and_seen_notice() {
    for (legacy, keep) in [(false, true), (true, false)] {
        let f = Fixture::new(Settings::default(), legacy);
        recover(&f.paths);
        let state = Directory::open(&f.paths.state).unwrap().unwrap();
        let notice = notice_file(ID);
        let seen = br#"["seen"]"#;
        state.write(&notice, seen, || Ok(())).unwrap();
        let capacity = Directory::create(&f.paths.state.join("capacity")).unwrap();
        let backend = if cfg!(target_os = "linux") {
            "llama.cpp"
        } else {
            "omlx"
        };
        let profile = format!("{}.json", profile_file_stem(backend, ID));
        capacity.write(&profile, b"measurement", || Ok(())).unwrap();
        for invalid in [
            f.paths.config.join(Retirement::pending(ID, &f.weights)),
            capacity.path().join(format!("report-{profile}")),
            f.paths.config.join(weight_removal::kept(ID, &f.weights)),
        ] {
            fs::create_dir(&invalid).unwrap();
            assert!(remove(&f.paths, entry(), keep, None).is_err());
            assert!(f.verified());
            assert_eq!(
                capacity.read(&profile, 100).unwrap().unwrap(),
                b"measurement"
            );
            assert_eq!(state.read(&notice, 100).unwrap().unwrap(), seen);
            assert!(f.files.iter().all(|file| file.is_file()));
            fs::remove_dir(invalid).unwrap();
        }
    }
}

#[test]
fn a_busy_receipt_writer_keeps_deregistration_on_the_startup_retry_list() {
    let f = Fixture::new(Settings::default(), false);
    recover(&f.paths);
    assert!(weight_removal::forget(&f.records(), ID, &f.weights).unwrap());
    let guard = crate::capacity::ReceiptGuard::acquire(&f.paths.state).unwrap();
    let pending = recover_pending(&f.paths, vec![entry()]);
    assert_eq!(pending.len(), 1);
    assert!(weight_removal::pending_keep(&f.records(), ID, &f.weights).unwrap());
    drop(guard);
    assert!(recover_pending(&f.paths, pending).is_empty());
    assert!(!weight_removal::pending_keep(&f.records(), ID, &f.weights).unwrap());
    assert!(f.files.iter().all(|file| file.is_file()));
}

#[test]
fn a_kept_receipt_only_retries_bookkeeping_and_yields_to_a_fresh_installation() {
    for legacy in [false, true] {
        for reinstall in [false, true] {
            let f = Fixture::new(Settings::default(), legacy);
            recover(&f.paths);
            let capacity = Directory::create(&f.paths.state.join("capacity")).unwrap();
            let backend = if cfg!(target_os = "linux") {
                "llama.cpp"
            } else {
                "omlx"
            };
            let profile = format!("{}.json", profile_file_stem(backend, ID));
            assert!(weight_removal::forget(&f.records(), ID, &f.weights).unwrap());
            if reinstall {
                f.reinstall();
            }
            capacity.write(&profile, b"measurement", || Ok(())).unwrap();
            assert!(weight_removal::pending_keep(&f.records(), ID, &f.weights).unwrap());
            recover(&f.paths);
            recover(&f.paths);
            assert!(!weight_removal::pending_keep(&f.records(), ID, &f.weights).unwrap());
            assert_eq!(f.verified(), reinstall);
            assert_eq!(capacity.read(&profile, 100).unwrap().is_some(), reinstall);
            assert!(f.files.iter().all(|file| file.is_file()));
        }
    }
}

#[test]
fn a_new_removal_can_follow_an_interrupted_deletion_and_reinstall() {
    let f = Fixture::new(Settings::default(), false);
    recover(&f.paths);
    let owned = f.owned();
    let trash = owned.trash(ID).unwrap();
    begin_removal(&f.paths, &f.records(), ID, &owned.weights).unwrap();
    for path in &f.files {
        fs::rename(path, trash.path().join(path.file_name().unwrap())).unwrap();
    }
    // A repair replaced the missing files before startup could finish
    // cleaning the previous installation's trash.
    platform_weights::sparse_verified_fixture(&f.paths.config, ID, &f.weights);
    assert!(f.verified());
    let result = remove(&f.paths, entry(), false, None).unwrap();
    assert!(matches!(
        result,
        ModelReply::Removed {
            kept_files: false,
            ..
        }
    ));
    assert!(fs::read_dir(trash.path()).unwrap().next().is_none());
    assert!(f.files.iter().all(|file| !file.exists()));
    assert!(!f.verified());
    assert!(
        Retirement::resume(&f.records(), ID, &owned.weights)
            .unwrap()
            .is_none()
    );
}

#[test]
fn refusing_a_stale_removal_preserves_the_live_receipt_capacity_and_notice() {
    let f = Fixture::new(Settings::default(), false);
    recover(&f.paths);
    let owned = f.owned();
    let records = f.records();
    let pending = Retirement::pending(ID, &f.weights);
    records
        .write(&pending, b"unrecognised plan", || Ok(()))
        .unwrap();
    let state = Directory::open(&f.paths.state).unwrap().unwrap();
    let notice = notice_file(ID);
    let seen = br#"["seen"]"#;
    state.write(&notice, seen, || Ok(())).unwrap();
    let capacity = Directory::create(&f.paths.state.join("capacity")).unwrap();
    let backend = if cfg!(target_os = "linux") {
        "llama.cpp"
    } else {
        "omlx"
    };
    let profile = format!("{}.json", profile_file_stem(backend, ID));
    capacity.write(&profile, b"measurement", || Ok(())).unwrap();
    assert!(remove(&f.paths, entry(), false, None).is_err());
    assert_eq!(
        capacity.read(&profile, 100).unwrap().unwrap(),
        b"measurement"
    );
    assert_eq!(state.read(&notice, 100).unwrap().unwrap(), seen);
    assert_eq!(
        records.read(&pending, 100).unwrap().unwrap(),
        b"unrecognised plan"
    );
    assert!(f.verified());
    assert!(owned.metadata.read(MARKER, 16384).unwrap().is_some());
    assert!(f.files.iter().all(|file| file.is_file()));
}

#[test]
fn adoption_is_idempotent_and_only_verified_owned_files_are_removed() {
    let f = Fixture::new(Settings::default(), false);
    assert!(!f.marker().exists());
    recover(&f.paths);
    let inode = fs::metadata(f.marker()).unwrap().ino();
    recover(&f.paths);
    assert_eq!(inode, fs::metadata(f.marker()).unwrap().ino());
    assert!(f.verified());
    let scratch = f.weights.join(".DS_Store");
    fs::write(&scratch, "other data").unwrap();
    let result = remove(&f.paths, entry(), false, None).unwrap();
    assert!(
        matches!(result, ModelReply::Removed { kept_files: false, removed_bytes, .. } if removed_bytes == platform_manifest(entry()).unwrap().total_bytes())
    );
    assert!(!f.marker().exists());
    assert!(!f.verified());
    assert!(f.files.iter().all(|path| !path.exists()));
    assert_eq!(fs::read_to_string(scratch).unwrap(), "other data");
    assert_eq!(
        remove(&f.paths, entry(), false, None).unwrap_err().code,
        ErrorCode::NotFound
    );
}

#[test]
fn unmarked_legacy_and_explicitly_kept_files_survive_deregistration() {
    for (legacy, adopt, keep) in [
        (true, true, false),
        (false, false, false),
        (false, true, true),
    ] {
        let f = Fixture::new(Settings::default(), legacy);
        if adopt {
            recover(&f.paths);
        }
        assert_eq!(f.marker().exists(), adopt && !legacy);
        let reply = remove(&f.paths, entry(), keep, None).unwrap();
        let ModelReply::Removed {
            kept_files: true,
            removed_bytes: 0,
            message,
            ..
        } = reply
        else {
            panic!("expected to keep unmarked or explicitly retained files");
        };
        assert_eq!(message.contains("could not verify ownership"), !keep);
        assert_eq!(message.contains("as requested"), keep);
        assert!(!f.verified());
        assert!(f.files.iter().all(|path| path.is_file()));
        recover(&f.paths);
        assert!(f.files.iter().all(|path| path.is_file()));
    }
}

#[test]
fn a_link_or_a_foreign_marker_never_confers_ownership() {
    for link in [true, false] {
        let f = Fixture::new(Settings::default(), false);
        let metadata = f.weights.join(STAGING);
        let foreign = f.paths.state.join("foreign");
        fs::write(&foreign, "unrelated").unwrap();
        Directory::create(&metadata).unwrap();
        if link {
            symlink(&foreign, f.marker()).unwrap();
        } else {
            fs::write(f.marker(), "wrong store").unwrap();
            fs::set_permissions(f.marker(), fs::Permissions::from_mode(0o600)).unwrap();
        }
        recover(&f.paths);
        assert!(matches!(
            remove(&f.paths, entry(), false, None).unwrap(),
            ModelReply::Removed {
                kept_files: true,
                ..
            }
        ));
        assert_eq!(fs::read_to_string(&foreign).unwrap(), "unrelated");
        assert!(f.files.iter().all(|path| path.is_file()));
    }
}

#[test]
fn a_default_a_download_and_an_unsafe_trash_are_refused_without_side_effects() {
    let default = Settings {
        execution: ExecutionSettings::ManagedLlamaCpp(ManagedLlamaSettings {
            model: ID.into(),
            ..Default::default()
        }),
        ..Default::default()
    };
    let f = Fixture::new(default, false);
    let refusal = remove(&f.paths, entry(), false, None).unwrap_err();
    assert!(refusal.message.contains("Choose another default first"));
    assert!(f.verified());

    let f = Fixture::new(Settings::default(), false);
    recover(&f.paths);
    let lock = SettingsStore::open(&f.paths.config)
        .unwrap()
        .lock_model_download(ID)
        .unwrap();
    assert_eq!(
        remove(&f.paths, entry(), false, None).unwrap_err().code,
        ErrorCode::Busy
    );
    drop(lock);
    let transfer = lock_destination(&f.weights).unwrap();
    assert_eq!(
        remove(&f.paths, entry(), false, None).unwrap_err().code,
        ErrorCode::Busy
    );
    drop(transfer);
    symlink(&f.paths.state, f.weights.parent().unwrap().join(TRASH)).unwrap();
    assert!(remove(&f.paths, entry(), false, None).is_err());
    assert!(f.verified());
    assert!(!f.paths.state.join(ID).exists());
}

#[test]
fn a_changed_weight_or_directory_alias_never_redirects_removal() {
    let f = Fixture::new(Settings::default(), false);
    recover(&f.paths);
    let real = f.paths.state.join("weight");
    fs::rename(&f.files[0], &real).unwrap();
    symlink(&real, &f.files[0]).unwrap();
    assert!(remove(&f.paths, entry(), false, None).is_err());
    assert!(real.is_file());
    assert!(
        inspect(&f.paths)
            .iter()
            .any(|check| matches!(check, StoreCheck::Failed(_)))
    );

    let f = Fixture::new(Settings::default(), false);
    let alias = f.paths.state.join("legacy");
    fs::rename(&f.weights, &alias).unwrap();
    symlink(&alias, &f.weights).unwrap();
    recover(&f.paths);
    assert!(!f.marker().exists());
    assert!(remove(&f.paths, entry(), false, None).is_err());
    assert!(f.files.iter().all(|path| path.is_file()));
}

#[test]
fn recovery_finishes_both_sides_of_a_rename_and_ignores_unrelated_trash() {
    let f = Fixture::new(Settings::default(), false);
    recover(&f.paths);
    let owned = f.owned();
    let trash = owned.trash(ID).unwrap();
    Retirement::begin(&f.records(), ID, &owned.weights).unwrap();
    let first = trash.path().join(f.files[0].file_name().unwrap());
    fs::rename(&f.files[0], &first).unwrap();
    let keep = trash.path().join("other");
    fs::write(&keep, "preserved").unwrap();
    assert!(
        inspect(&f.paths)
            .iter()
            .any(|check| matches!(check, StoreCheck::Notice(detail) if detail.contains("trash")))
    );
    recover(&f.paths);
    recover(&f.paths);
    assert!(!first.exists());
    assert!(f.files.iter().all(|path| !path.exists()));
    assert_eq!(fs::read_to_string(keep).unwrap(), "preserved");
    assert!(!f.marker().exists());
    assert!(
        Retirement::resume(&f.records(), ID, &owned.weights)
            .unwrap()
            .is_none()
    );
}

#[test]
fn recovery_will_not_delete_a_replacement_or_a_link_in_trash() {
    let f = Fixture::new(Settings::default(), false);
    recover(&f.paths);
    let owned = f.owned();
    let trash = owned.trash(ID).unwrap();
    Retirement::begin(&f.records(), ID, &owned.weights).unwrap();
    let link = trash.path().join(f.files[0].file_name().unwrap());
    symlink(&f.files[0], &link).unwrap();
    recover(&f.paths);
    assert!(link.is_symlink());
    assert!(f.files[0].is_file());
    fs::remove_file(&link).unwrap();
    fs::write(&f.files[0], "replacement").unwrap();
    recover(&f.paths);
    assert_eq!(fs::read_to_string(&f.files[0]).unwrap(), "replacement");
}

#[test]
fn a_shared_projector_survives_the_last_move_of_an_unshared_weight() {
    let f = Fixture::new(Settings::default(), false);
    recover(&f.paths);
    let owned = f.owned();
    let trash = owned.trash(ID).unwrap();
    let mut storage = ModelStorage::default();
    storage.locations.insert(OTHER.into(), f.weights.clone());
    let manifest = platform_manifest(entry()).unwrap();
    let mut shared = shared_files(
        &f.paths.config,
        &storage,
        entry(),
        &owned.weights,
        &manifest,
    )
    .unwrap();
    assert!(!shared.is_empty());
    // The two catalog models currently pin separate Linux projectors.
    // Stand in a second tier naming the last file of this manifest.
    let projector = manifest.artifacts().last().unwrap();
    shared.clear();
    shared.insert(projector.path().to_owned());
    let bytes = Retirement::begin(&f.records(), ID, &owned.weights)
        .unwrap()
        .finish(&f.records(), &owned.weights, &trash, &shared)
        .unwrap();
    assert_eq!(bytes, manifest.total_bytes() - projector.size());
    assert!(f.weights.join(projector.path()).is_file());
    assert!(!f.files[0].exists());
}

#[test]
fn doctor_suggests_a_clean_directory_for_unpinned_entries() {
    let f = Fixture::new(Settings::default(), false);
    let extra = f.weights.join("extra.txt");
    fs::write(&extra, "unrelated").unwrap();
    let checks = inspect(&f.paths);
    assert!(
        checks.iter().any(|check| matches!(
            check,
            StoreCheck::Failed(text) if text.contains("unpinned entry")
                && text.contains(&format!("quip model download {ID} --destination DIRECTORY"))
                && !text.contains("to repair it")
        )),
        "{checks:?}"
    );
    assert_eq!(fs::read(&extra).unwrap(), b"unrelated");
    fs::remove_file(extra).unwrap();
    assert!(f.verified());
}

#[test]
fn doctor_reports_orphans_without_marking_the_store() {
    let f = Fixture::new(Settings::default(), false);
    let metadata = Directory::create(&f.weights.join(STAGING)).unwrap();
    metadata.write("lost.part", b"partial", || Ok(())).unwrap();
    weight_removal::forget(&f.records(), ID, &f.weights).unwrap();
    let checks = inspect(&f.paths);
    for expected in ["partial downloads", "without a verification receipt"] {
        assert!(
            checks.iter().any(
                |check| matches!(check, StoreCheck::Notice(detail) if detail.contains(expected))
            ),
            "{checks:?}"
        );
    }
    assert!(!f.marker().exists());
}

#[test]
fn a_new_install_wins_over_a_pending_removal() {
    let f = Fixture::new(Settings::default(), false);
    recover(&f.paths);
    let owned = f.owned();
    Retirement::begin(&f.records(), ID, &owned.weights).unwrap();
    // An in-process repair found the same files intact and wrote the
    // same receipt again. Its files still match the retirement plan.
    let intent = Retirement::pending(ID, &f.weights);
    let bytes = f.records().read(&intent, 65536).unwrap().unwrap();
    f.records()
        .write(intent.strip_prefix("removing-").unwrap(), &bytes, || Ok(()))
        .unwrap();
    recover(&f.paths);
    assert!(f.verified());
    assert!(f.marker().is_file());
    assert!(f.files.iter().all(|path| path.is_file()));
    assert!(
        Retirement::resume(&f.records(), ID, &owned.weights)
            .unwrap()
            .is_none()
    );
}

#[test]
fn removal_and_recovery_preserve_newer_and_unidentifiable_large_validations() {
    let backend = if cfg!(target_os = "linux") {
        "llama.cpp"
    } else {
        "omlx"
    };
    let profile = profile_file_stem(backend, ID);
    let name = format!("{profile}.validations.json");
    let full = format!("full-report-{profile}.json");
    let newer = br#"{"schema_version":3}"#;
    let mut large = newer.to_vec();
    large.resize(MAX_CAPACITY_REPORT_BYTES + 1, b' ');
    let unknown = vec![b'x'; MAX_CAPACITY_REPORT_BYTES + 1];
    let mut malformed = br#"{"schema_version":2}"#.to_vec();
    malformed.resize(MAX_CAPACITY_REPORT_BYTES + 1, b' ');
    for (bytes, preserve) in [
        (newer.as_slice(), true),
        (large.as_slice(), true),
        (unknown.as_slice(), true),
        (
            br#"{"schema_version":3,"schema_version":2,"entries":[]}"#.as_slice(),
            true,
        ),
        (malformed.as_slice(), false),
        (br#"{"schema_version":2,"entries":[]}"#.as_slice(), false),
        (br#"{"schema_version":1,"entries":[]}"#.as_slice(), false),
    ] {
        for interrupted in [false, true] {
            let f = Fixture::new(Settings::default(), false);
            recover(&f.paths);
            let capacity = Directory::create(&f.paths.state.join("capacity")).unwrap();
            capacity.write(&name, bytes, || Ok(())).unwrap();
            capacity.write(&full, b"{}", || Ok(())).unwrap();
            if interrupted {
                begin_removal(&f.paths, &f.records(), ID, &f.owned().weights).unwrap();
                recover(&f.paths);
                assert!(f.files.iter().all(|file| !file.exists()));
            } else {
                remove(&f.paths, entry(), true, None).unwrap();
            }
            assert!(!f.verified());
            assert_eq!(
                capacity.read(&name, bytes.len()).unwrap().as_deref(),
                preserve.then_some(bytes)
            );
            assert!(capacity.read(&full, 100).unwrap().is_none());
        }
    }
}

#[test]
fn mac_recheck_cleanup_preserves_unknown_records_and_other_platforms() {
    let name = format!("recheck-{}.json", profile_file_stem("omlx", ID));
    for interrupted in [false, true] {
        for version in [1, 2] {
            let f = Fixture::new(Settings::default(), false);
            recover(&f.paths);
            let capacity = Directory::create(&f.paths.state.join("capacity")).unwrap();
            let bytes = serde_json::to_vec(&serde_json::json!({
                "schema_version": version,
                "probe_version": crate::capacity::probe::search::PROBE_VERSION,
                "model": ID,
                "original_run": "earlier",
                "measured_at_ms": 100,
                "failed": 524_288,
                "passed": 458_752,
                "profile": format!("sha256:{}", "a".repeat(64)),
                "receipt": format!("sha256:{}", "b".repeat(64)),
            }))
            .unwrap();
            capacity.write(&name, &bytes, || Ok(())).unwrap();
            if interrupted {
                begin_removal(&f.paths, &f.records(), ID, &f.owned().weights).unwrap();
                recover(&f.paths);
            } else {
                remove(&f.paths, entry(), true, None).unwrap();
            }
            assert!(!f.verified());
            let keep = cfg!(target_os = "linux") || version != 1;
            assert_eq!(
                capacity.read(&name, bytes.len()).unwrap(),
                keep.then_some(bytes)
            );
        }
    }
}

#[test]
fn removal_forgets_only_this_models_capacity_and_keeps_history() {
    let f = Fixture::new(Settings::default(), false);
    recover(&f.paths);
    let capacity = Directory::create(&f.paths.state.join("capacity")).unwrap();
    let backend = if cfg!(target_os = "linux") {
        "llama.cpp"
    } else {
        "omlx"
    };
    let profile = profile_file_stem(backend, ID);
    let other = profile_file_stem(backend, OTHER);
    let discard = [
        format!("{profile}.json"),
        format!("{profile}.validations.json"),
        format!("report-{profile}.json"),
        format!("full-report-{profile}.json"),
    ];
    let keep = [
        format!("{other}.json"),
        format!("{other}.validations.json"),
        format!("full-report-{other}.json"),
        "applied.json".into(),
        "history.json".into(),
    ];
    for name in discard.iter().chain(&keep) {
        capacity.write(name, b"{}", || Ok(())).unwrap();
    }
    let guard = crate::capacity::ReceiptGuard::acquire(&f.paths.state).unwrap();
    assert_eq!(
        forget_capacity(&f.paths.state, ID).unwrap_err().kind(),
        io::ErrorKind::WouldBlock
    );
    for name in &discard {
        assert!(capacity.read(name, 100).unwrap().is_some());
    }
    drop(guard);
    remove(&f.paths, entry(), false, None).unwrap();
    for name in discard {
        assert!(capacity.read(&name, 100).unwrap().is_none());
    }
    for name in keep {
        assert!(capacity.read(&name, 100).unwrap().is_some());
    }
}

#[test]
fn keep_after_reinstall_disarms_an_interrupted_deletion_even_when_startup_was_busy() {
    let f = Fixture::new(Settings::default(), false);
    recover(&f.paths);
    let owned = f.owned();
    Retirement::begin(&f.records(), ID, &owned.weights).unwrap();
    let pending = Retirement::pending(ID, &f.weights);
    let bytes = f.records().read(&pending, 65536).unwrap().unwrap();
    f.records()
        .write(
            pending.strip_prefix("removing-").unwrap(),
            &bytes,
            || Ok(()),
        )
        .unwrap();
    let transfer = lock_destination(&f.weights).unwrap();
    recover(&f.paths);
    assert!(
        Retirement::resume(&f.records(), ID, &owned.weights)
            .unwrap()
            .is_some()
    );
    drop(transfer);
    assert!(f.verified());
    remove(&f.paths, entry(), true, None).unwrap();
    assert!(!f.verified());
    assert!(
        Retirement::resume(&f.records(), ID, &owned.weights)
            .unwrap()
            .is_none()
    );
    for _ in 0..2 {
        recover(&f.paths);
        assert!(f.files.iter().all(|file| file.is_file()));
    }
}

#[test]
fn an_interrupted_retirement_replays_notice_and_cleanup_before_losing_its_plan() {
    let f = Fixture::new(Settings::default(), false);
    recover(&f.paths);
    let owned = f.owned();
    let capacity = Directory::create(&f.paths.state.join("capacity")).unwrap();
    let backend = if cfg!(target_os = "linux") {
        "llama.cpp"
    } else {
        "omlx"
    };
    let report = format!("{}.json", profile_file_stem(backend, ID));
    capacity.write(&report, b"{}", || Ok(())).unwrap();
    Retirement::begin(&f.records(), ID, &owned.weights).unwrap();
    recover(&f.paths);
    assert!(capacity.read(&report, 100).unwrap().is_none());
    assert_eq!(
        fs::read(f.paths.state.join(notice_file(ID))).unwrap(),
        b"[]"
    );
    assert!(
        Retirement::resume(&f.records(), ID, &owned.weights)
            .unwrap()
            .is_none()
    );
    assert!(f.files.iter().all(|file| !file.exists()));
}

#[test]
fn an_interrupted_removal_has_a_notice_even_when_startup_cannot_take_a_lock() {
    let f = Fixture::new(Settings::default(), false);
    recover(&f.paths);
    let owned = f.owned();
    let store = SettingsStore::open(&f.paths.config).unwrap();
    begin_removal(&f.paths, &f.records(), ID, &owned.weights).unwrap();
    assert!(!f.verified());
    let notice = f.paths.state.join(notice_file(ID));
    {
        let _download = store.lock_model_download(ID).unwrap();
        recover(&f.paths);
        assert_eq!(fs::read(&notice).unwrap(), b"[]");
        assert!(f.files.iter().all(|file| file.is_file()));
    }
    {
        let _activation = store.lock_activation().unwrap();
        recover(&f.paths);
        assert_eq!(fs::read(&notice).unwrap(), b"[]");
        assert!(f.files.iter().all(|file| file.is_file()));
    }
    recover(&f.paths);
    assert!(f.files.iter().all(|file| !file.exists()));
}

#[test]
fn failure_to_publish_the_fallback_notice_keeps_the_model_registered() {
    let f = Fixture::new(Settings::default(), false);
    recover(&f.paths);
    fs::create_dir(f.paths.state.join(notice_file(ID))).unwrap();
    assert!(remove(&f.paths, entry(), false, None).is_err());
    assert!(f.verified());
    assert!(f.files.iter().all(|file| file.is_file()));
    assert!(
        Retirement::resume(&f.records(), ID, &f.owned().weights)
            .unwrap()
            .is_none()
    );
}

#[test]
fn a_changed_model_directory_requires_a_restart_even_between_generations() {
    let f = Fixture::new(Settings::default(), false);
    recover(&f.paths);
    let active = ActiveStore {
        storage: ModelStorage::default(),
        replacement: None,
        lease: None,
    };
    let next = f.paths.config.join("new-store").join(ID);
    platform_weights::sparse_verified_fixture(&f.paths.config, ID, &next);
    let store = SettingsStore::open(&f.paths.config).unwrap();
    let mut saved = store.load().unwrap();
    saved
        .settings
        .model_storage
        .locations
        .insert(ID.into(), next.clone());
    let saved = store.update(&saved.stamp, saved.settings).unwrap();

    for keep in [false, true] {
        let refusal = remove(&f.paths, entry(), keep, Some(&active)).unwrap_err();
        assert_eq!(refusal.code, ErrorCode::Busy);
        assert!(refusal.message.contains("Restart"));
        assert!(f.verified());
        assert!(platform_weights::verified_model_path(&f.paths.config, ID, &next).is_ok());
        assert!(!f.paths.state.join(notice_file(ID)).exists());
    }

    let mut fallback = ActiveStore {
        storage: saved.settings.model_storage.clone(),
        replacement: Some(OTHER.into()),
        lease: None,
    };
    fallback
        .storage
        .locations
        .insert(OTHER.into(), f.paths.config.join("previous"));
    let refusal = remove(&f.paths, entry(), false, Some(&fallback)).unwrap_err();
    assert!(refusal.message.contains(OTHER));
    assert!(f.verified());
    assert!(platform_weights::verified_model_path(&f.paths.config, ID, &next).is_ok());

    let restarted = ActiveStore {
        storage: saved.settings.model_storage,
        replacement: None,
        lease: None,
    };
    remove(&f.paths, entry(), true, Some(&restarted)).unwrap();
    assert!(platform_weights::verified_model_path(&f.paths.config, ID, &next).is_err());
    assert!(f.verified());
}

#[test]
fn a_second_engine_prevents_deleting_its_store_even_during_an_upgrade() {
    let f = Fixture::new(Settings::default(), false);
    recover(&f.paths);
    let own = ActiveStore {
        storage: ModelStorage::default(),
        replacement: None,
        lease: Some(weight_removal::Serving::acquire(&f.weights).unwrap()),
    };
    let alias = f.paths.state.join("alternate-location");
    symlink(&f.weights, &alias).unwrap();
    let other = weight_removal::Serving::acquire(&alias).unwrap();
    assert_eq!(
        remove(&f.paths, entry(), false, Some(&own))
            .unwrap_err()
            .code,
        ErrorCode::Busy
    );
    assert!(f.verified());
    drop(other);
    // A failed upgrade must not abandon the original shared lease.
    assert_eq!(
        remove(&f.paths, entry(), false, None).unwrap_err().code,
        ErrorCode::Busy
    );
    assert!(f.files.iter().all(|path| path.is_file()));
    remove(&f.paths, entry(), false, Some(&own)).unwrap();
    assert!(f.files.iter().all(|path| !path.exists()));
}

#[test]
fn recovery_waits_for_another_engine_using_the_same_files() {
    let f = Fixture::new(Settings::default(), false);
    recover(&f.paths);
    let owned = f.owned();
    Retirement::begin(&f.records(), ID, &owned.weights).unwrap();
    let lease = weight_removal::Serving::acquire(&f.weights).unwrap();
    recover(&f.paths);
    assert!(
        Retirement::resume(&f.records(), ID, &owned.weights)
            .unwrap()
            .is_some()
    );
    assert!(f.files.iter().all(|path| path.is_file()));
    assert_eq!(
        fs::read(f.paths.state.join(notice_file(ID))).unwrap(),
        b"[]"
    );
    drop(lease);
    recover(&f.paths);
    assert!(f.files.iter().all(|path| !path.exists()));
}

#[test]
fn a_remover_excludes_a_concurrent_launch_until_its_transition_ends() {
    let f = Fixture::new(Settings::default(), false);
    recover(&f.paths);
    let owned = f.owned();
    let _transfer = lock_destination(&f.weights).unwrap();
    let exclusive = weight_removal::exclusive(&owned.weights, None).unwrap();
    assert!(weight_removal::Serving::acquire(&f.weights).is_err());
    drop(exclusive);
    assert!(weight_removal::Serving::acquire(&f.weights).is_ok());
}

#[tokio::test]
async fn a_backend_keeps_all_store_leases_after_losing_its_controller() {
    use std::process::Stdio;
    use weight_removal::Serving;

    let first = Fixture::new(Settings::default(), false);
    let second = Fixture::new(Settings::default(), false);
    let stores = [&first, &second];
    let leases = stores.map(|store| {
        recover(&store.paths);
        Serving::acquire(&store.weights).unwrap()
    });
    // Dropping all parent handles models a daemon crash during launch.
    // Use a real exec so a descriptor left close-on-exec fails this test.
    let mut command = tokio::process::Command::new("/bin/sleep");
    command.arg("60").stdin(Stdio::null()).kill_on_drop(true);
    let mut backend = Serving::spawn(&mut command, &leases).unwrap();
    drop(leases);
    for store in stores {
        assert_eq!(
            remove(&store.paths, entry(), false, None).unwrap_err().code,
            ErrorCode::Busy
        );
        assert!(store.verified());
    }
    backend.kill().await.unwrap();
    for store in stores {
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(2);
        loop {
            match remove(&store.paths, entry(), false, None) {
                Ok(_) => break,
                // A concurrent fork can retain descriptors until exec.
                Err(error)
                    if error.code == ErrorCode::Busy && tokio::time::Instant::now() < deadline =>
                {
                    tokio::time::sleep(std::time::Duration::from_millis(10)).await;
                }
                Err(error) => panic!("the store stayed locked after exit: {error:?}"),
            }
        }
    }
}

fn plan(f: &Fixture) -> Box<RemovalPreview> {
    let ModelReply::RemovalPreview(plan) =
        apply(&f.paths, entry(), Removal::Preview, None).unwrap()
    else {
        panic!("expected a removal preview");
    };
    plan
}

#[test]
fn a_removal_preview_never_withdraws_a_receipt_or_changes_ownership() {
    for legacy in [false, true] {
        let f = Fixture::new(Settings::default(), legacy);
        let initial = plan(&f);
        assert_eq!(initial.location, f.weights);
        assert!(!initial.owned);
        assert_eq!(initial.removable_bytes, 0);
        assert_eq!(initial.kept_files.len(), f.files.len());
        for name in &initial.kept_files {
            assert!(f.files.contains(&f.weights.join(name)));
        }
        assert!(!f.marker().exists());
        assert!(f.verified());
        assert_eq!(initial, plan(&f));
        assert!(!f.paths.state.join(notice_file(ID)).exists());
        assert!(!f.weights.parent().unwrap().join(TRASH).exists());
        recover(&f.paths);
        let result = apply(&f.paths, entry(), Removal::Confirm(initial.revision), None);
        if legacy {
            assert!(matches!(
                result.unwrap(),
                ModelReply::Removed {
                    kept_files: true,
                    removed_bytes: 0,
                    ..
                }
            ));
            assert!(!f.verified());
        } else {
            assert_eq!(result.unwrap_err().code, ErrorCode::Conflict);
            assert!(f.verified());
            assert!(plan(&f).owned);
        }
        assert!(f.files.iter().all(|file| file.is_file()));
    }
}

#[test]
fn registering_the_same_kept_weights_invalidates_an_earlier_removal_preview() {
    let f = Fixture::new(Settings::default(), false);
    recover(&f.paths);
    let original = plan(&f);
    let name = weight_removal::kept(ID, &f.weights);
    let name = name.strip_prefix("kept-").unwrap();
    let receipt = f.records().read(name, 65536).unwrap().unwrap();
    remove(&f.paths, entry(), true, None).unwrap();
    assert!(!f.verified());
    assert!(f.files.iter().all(|path| path.exists()));
    // Re-verification of the very same artifacts publishes identical bytes.
    f.records().write(name, &receipt, || Ok(())).unwrap();
    assert!(f.verified());
    let fresh = plan(&f);
    assert_eq!(original.removable_bytes, fresh.removable_bytes);
    assert_ne!(original.revision, fresh.revision);
    assert_eq!(
        apply(&f.paths, entry(), Removal::Confirm(original.revision), None)
            .unwrap_err()
            .code,
        ErrorCode::Conflict
    );
    assert!(f.verified());
    assert!(f.files.iter().all(|path| path.exists()));
    assert_eq!(plan(&f).revision, fresh.revision);
}

#[test]
fn a_reinstall_or_changed_plan_invalidates_the_removal_confirmation() {
    let f = Fixture::new(Settings::default(), false);
    recover(&f.paths);
    let original = plan(&f);
    let manifest = platform_manifest(entry()).unwrap();
    assert!(original.owned);
    assert_eq!(original.removable_bytes, manifest.total_bytes());
    assert!(original.kept_files.is_empty());
    let last = manifest.artifacts().last().unwrap();
    let shared = BTreeSet::from([last.path().to_owned()]);
    let receipt = weight_removal::receipt_digest(&f.records(), ID, &f.weights).unwrap();
    let elsewhere = f.paths.config.join("another copy");
    let moved = preview(ID, &elsewhere, receipt, &manifest, true, &BTreeSet::new()).unwrap();
    assert_eq!(moved.location, elsewhere);
    assert_ne!(original.revision, moved.revision);
    let partial = preview(ID, &f.weights, receipt, &manifest, true, &shared).unwrap();
    assert_eq!(partial.kept_files, [last.path()]);
    assert_eq!(
        partial.removable_bytes,
        manifest.total_bytes() - last.size()
    );
    assert_ne!(original.revision, partial.revision);
    f.reinstall();
    let current = plan(&f);
    assert_ne!(original.revision, current.revision);
    for stale in [partial.revision, original.revision] {
        assert_eq!(
            apply(&f.paths, entry(), Removal::Confirm(stale), None)
                .unwrap_err()
                .code,
            ErrorCode::Conflict
        );
        assert!(f.verified());
        assert!(!f.paths.state.join(notice_file(ID)).exists());
    }
    let reply = apply(&f.paths, entry(), Removal::Confirm(current.revision), None).unwrap();
    assert!(
        matches!(reply, ModelReply::Removed { removed_bytes, .. } if removed_bytes == current.removable_bytes)
    );
    assert!(f.files.iter().all(|path| !path.exists()));
}

#[cfg(target_os = "linux")]
mod tiers {
    use super::*;
    use quip_models::catalog::{find_tier, linux_ladder, linux_tier_manifest};

    fn manifest(model: &CatalogEntry, tier: &str) -> ArtifactManifest {
        linux_tier_manifest(model, find_tier(linux_ladder(model), tier).unwrap()).unwrap()
    }

    fn q4() -> Fixture {
        let mut f = Fixture::new(Settings::default(), false);
        for file in &f.files {
            fs::remove_file(file).unwrap();
        }
        platform_weights::sparse_tier_fixture(&f.paths.config, ID, &f.weights, "Q4_K_M");
        f.files = manifest(entry(), "Q4_K_M")
            .artifacts()
            .iter()
            .map(|item| f.weights.join(item.path()))
            .collect();
        recover(&f.paths);
        f
    }

    #[test]
    fn removal_previews_and_withdraws_each_verified_tier_including_text_only() {
        let f = q4();
        for model in MODEL_CATALOG.iter().filter(|model| model.id != ID) {
            let other = f.weights.parent().unwrap().join(model.id);
            platform_weights::sparse_tier_fixture(
                &f.paths.config,
                model.id,
                &other,
                linux_ladder(model)[0].id,
            );
        }
        recover(&f.paths);
        for model in MODEL_CATALOG {
            let pinned = manifest(model, linux_ladder(model)[0].id);
            let ModelReply::RemovalPreview(view) =
                apply(&f.paths, model, Removal::Preview, None).unwrap()
            else {
                panic!("expected a removal preview");
            };
            assert_eq!(view.removable_bytes, pinned.total_bytes());
            assert!(view.kept_files.is_empty());
            let location = view.location;
            let reply = apply(&f.paths, model, Removal::Confirm(view.revision), None).unwrap();
            assert!(
                matches!(reply, ModelReply::Removed { kept_files: false, removed_bytes, .. } if removed_bytes == pinned.total_bytes())
            );
            assert!(
                pinned
                    .artifacts()
                    .iter()
                    .all(|item| !location.join(item.path()).exists())
            );
        }
    }

    #[test]
    fn recovery_uses_the_retired_tier_after_a_partial_move_or_new_sharing() {
        for shared in [false, true] {
            let f = q4();
            let owned = f.owned();
            let trash = owned.trash(ID).unwrap();
            if shared {
                f.set_other_location(Some(f.weights.clone()));
                let preview = plan(&f);
                assert_eq!(preview.removable_bytes, 0);
                assert_eq!(preview.kept_files.len(), f.files.len());
                assert!(
                    preview
                        .kept_files
                        .iter()
                        .all(|name| f.files.contains(&f.weights.join(name)))
                );
                f.set_other_location(None);
            }
            Retirement::begin(&f.records(), ID, &owned.weights).unwrap();
            if shared {
                f.set_other_location(Some(f.weights.clone()));
            } else {
                let first = &f.files[0];
                fs::rename(first, trash.path().join(first.file_name().unwrap())).unwrap();
            }
            recover(&f.paths);
            assert!(!Retirement::exists(&f.records(), ID, &f.weights).unwrap());
            assert!(fs::read_dir(trash.path()).unwrap().next().is_none());
            assert!(f.files.iter().all(|file| file.is_file() == shared));
        }
    }

    #[test]
    fn a_reinstall_of_another_tier_does_not_change_the_pending_trash_manifest() {
        for (old, new) in [("Q3_K_M", "Q4_K_M"), ("Q4_K_M", "Q3_K_M")] {
            for keep in [None, Some(true), Some(false)] {
                let f = if old == "Q3_K_M" {
                    Fixture::new(Settings::default(), false)
                } else {
                    q4()
                };
                recover(&f.paths);
                let owned = f.owned();
                let trash = owned.trash(ID).unwrap();
                Retirement::begin(&f.records(), ID, &owned.weights).unwrap();
                for file in &f.files {
                    fs::rename(file, trash.path().join(file.file_name().unwrap())).unwrap();
                }
                platform_weights::sparse_tier_fixture(&f.paths.config, ID, &f.weights, new);
                assert!(f.verified());
                if let Some(keep) = keep {
                    remove(&f.paths, entry(), keep, None).unwrap();
                }
                recover(&f.paths);
                assert_eq!(f.verified(), keep.is_none());
                for item in manifest(entry(), new).artifacts() {
                    assert_eq!(f.weights.join(item.path()).is_file(), keep.unwrap_or(true));
                }
                assert!(fs::read_dir(trash.path()).unwrap().next().is_none());
                assert!(!Retirement::exists(&f.records(), ID, &f.weights).unwrap());
            }
        }
    }

    #[test]
    fn reject_an_unknown_or_inconsistent_retired_tier_before_the_first_move() {
        let f = q4();
        let owned = f.owned();
        Retirement::begin(&f.records(), ID, &owned.weights).unwrap();
        let intent = Retirement::pending(ID, &f.weights);
        let original = f.records().read(&intent, 65536).unwrap().unwrap();
        let last = f
            .files
            .last()
            .unwrap()
            .file_name()
            .unwrap()
            .to_str()
            .unwrap();
        let last_digest = format!("/artifacts/{last}/sha256");
        let last_size = format!("/artifacts/{last}/identity/size");
        for (key, replacement) in [
            ("/format/weights_quantization", "unknown".into()),
            ("/format/weights_quantization", "Q3_K_M".into()),
            ("/format/projector_quantization", "other".into()),
            ("/repository", "other".into()),
            ("/revision", "other".into()),
            (last_digest.as_str(), "altered".into()),
            (last_size.as_str(), 1.into()),
        ] {
            let mut saved: serde_json::Value = serde_json::from_slice(&original).unwrap();
            *saved.pointer_mut(key).unwrap() = replacement;
            f.records()
                .write(&intent, &serde_json::to_vec(&saved).unwrap(), || Ok(()))
                .unwrap();
            assert!(Retirement::resume(&f.records(), ID, &owned.weights).is_err());
            recover(&f.paths);
            assert!(f.files.iter().all(|file| file.is_file()));
        }
    }
}
