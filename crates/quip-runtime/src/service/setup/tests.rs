mod failure_matrix;

use super::*;
use crate::{
    service::update::tests::Fixture,
    settings::{MAX_SETTINGS_BYTES, SettingsSnapshot},
};
use ownership::{MAX_MANIFEST_BYTES, MAX_SETUP_RECORD_BYTES};
use serde_json::json;
use std::{fs, os::unix::fs::PermissionsExt};

const SETTINGS: &str = r#"schema_version = 1
revision = 0

[execution]
mode = "external_qwen"
endpoint = "http://127.0.0.1:8000/v1/chat/completions"
model = "local-qwen4"
context_tokens = 1048576
output_tokens = 32768
"#;

/// A 6 MiB document, or the largest one settings allow when that is less,
/// keeping room for the edit setup makes.
fn large_document_bytes() -> usize {
    (6 * 1024 * 1024).min(MAX_SETTINGS_BYTES - 4 * 1024)
}

/// Save a large settings document and return it with the edit setup applies.
/// The document ends in a long comment of quotes and backslashes, which JSON
/// escapes, so a setup record holding it before and after the edit is about
/// four times the size of one document.
fn large_settings(fixture: &Fixture) -> (SettingsStore, SettingsSnapshot, Settings) {
    let store = SettingsStore::open(&fixture.daemon.layout.identity.config).unwrap();
    let initial = store
        .initialize(Settings::from_toml(SETTINGS).unwrap())
        .unwrap();
    let filler = "\"\\".repeat((large_document_bytes() - SETTINGS.len()) / 2);
    let before = store
        .update_document(&initial.stamp, &format!("{SETTINGS}# {filler}\n"))
        .unwrap();
    let mut desired = before.settings.clone();
    desired.auto_update = false;
    (store, before, desired)
}

/// Take the steps `activate_prepared` takes before it installs the new
/// service: save the record, stop the original daemon and write the desired
/// document. Setup is interrupted there. Returns the original daemon.
async fn interrupted_large_setup() -> (Fixture, SettingsStore, SettingsSnapshot, DaemonIdentity) {
    let fixture = Fixture::new(true).await;
    let layout = &fixture.daemon.layout;
    let (store, before, desired) = large_settings(&fixture);
    let settings = store.lock_activation().unwrap();
    let prepared = settings.prepare(Some(&before.stamp), desired).unwrap();
    let original = fixture.manager.status().await.unwrap().daemon.unwrap();
    let pending = PendingSetup {
        version: 1,
        before: ownership::read(layout).unwrap(),
        daemon_before: Some(original.clone()),
        executable: ownership::stage_executable(layout, &fixture.manager.spec.executable).unwrap(),
        settings: prepared,
        restoring: false,
        legacy: None,
        linux_upgrade: None,
    };
    ownership::save_setup(layout, &pending).unwrap();
    let mut manifest = fixture.manifest();
    fixture
        .manager
        .stop_with_transition_wait(layout, &mut manifest)
        .await
        .unwrap();
    settings.apply(&pending.settings).unwrap();
    drop(settings);
    (fixture, store, before, original)
}

#[tokio::test]
async fn interrupted_setup_with_a_large_record_rolls_back() {
    let (fixture, store, before, original) = interrupted_large_setup().await;
    let layout = &fixture.daemon.layout;
    let record = layout.directory.join("setup.json");
    let bytes = fs::read(&record).unwrap().len();
    assert!(
        bytes > MAX_MANIFEST_BYTES && bytes <= MAX_SETUP_RECORD_BYTES,
        "setup record is {bytes} bytes"
    );
    let status = fixture.manager.status().await.unwrap();
    assert_eq!(status.pending.as_deref(), Some("setting_up"));
    assert_eq!(status.daemon, None);

    // The error a build that reads setup records with the manifest limit
    // reports for this one. Every command returns it before changing anything.
    let Err(error) = ownership::read_setup_within(layout, MAX_MANIFEST_BYTES) else {
        panic!("the manifest limit accepted a {bytes} byte record");
    };
    assert_eq!(
        error.to_string(),
        "service ownership check failed: service file exceeds its size limit"
    );

    fixture.manager.recover_setup().await.unwrap();

    assert!(!record.exists());
    let restored = store.load().unwrap();
    assert_eq!(
        restored.toml,
        before.toml.replacen("revision = 1\n", "revision = 3\n", 1)
    );
    assert!(restored.settings.auto_update);
    // The original daemon had stopped, so recovery restored its registration
    // and started a new daemon from the original executable.
    let recovered = fixture.manager.status().await.unwrap();
    assert_eq!(recovered.pending, None);
    assert!(recovered.enabled && !recovered.inhibited);
    let daemon = recovered.daemon.unwrap();
    assert_ne!(daemon.instance_id, original.instance_id);
    assert_eq!(daemon.executable, original.executable);
}

#[tokio::test]
async fn interrupted_setup_with_a_large_record_finishes_once_applied() {
    let (fixture, store, before, original) = interrupted_large_setup().await;
    let layout = &fixture.daemon.layout;
    // Setup goes on to install and start the new service, which applies the
    // desired document, and is interrupted before it removes the record.
    fixture.manager.install_inner(layout).await.unwrap();
    let mut manifest = fixture.manifest();
    let daemon = fixture
        .manager
        .start_inner(layout, &mut manifest)
        .await
        .unwrap()
        .daemon
        .unwrap();
    assert_ne!(daemon.instance_id, original.instance_id);
    let desired = store.load().unwrap();
    assert!(desired.toml.len() > before.toml.len());
    store
        .record_applied(
            &layout.identity.state,
            Some(&desired),
            &desired.settings,
            &daemon,
            1,
        )
        .unwrap();
    let record = layout.directory.join("setup.json");
    assert!(fs::metadata(&record).unwrap().len() > MAX_MANIFEST_BYTES as u64);

    fixture.manager.recover_setup().await.unwrap();

    assert!(!record.exists());
    let finished = store.load().unwrap();
    assert_eq!(finished.toml, desired.toml);
    assert!(!finished.settings.auto_update);
    let status = fixture.manager.status().await.unwrap();
    assert_eq!(status.pending, None);
    assert_eq!(status.daemon, Some(daemon));
}

#[tokio::test]
async fn setup_with_large_documents_rolls_back_when_the_daemon_does_not_apply_them() {
    let fixture = Fixture::new(true).await;
    let layout = &fixture.daemon.layout;
    let (store, before, desired) = large_settings(&fixture);
    let original = fixture.manager.status().await.unwrap().daemon.unwrap();

    // The fake daemon never records applied settings, so setup starts it,
    // finds the desired document unapplied and rolls everything back.
    let error = fixture
        .manager
        .activate_setup(Some(&before.stamp), desired)
        .await
        .unwrap_err();

    assert_eq!(
        error.to_string(),
        "service lifecycle request failed: daemon did not apply the prepared settings snapshot"
    );
    assert!(!layout.directory.join("setup.json").exists());
    let restored = store.load().unwrap();
    assert_eq!(
        restored.toml,
        before.toml.replacen("revision = 1\n", "revision = 3\n", 1)
    );
    let status = fixture.manager.status().await.unwrap();
    assert_eq!(status.pending, None);
    let daemon = status.daemon.unwrap();
    assert_ne!(daemon.instance_id, original.instance_id);
    assert_eq!(daemon.executable, original.executable);
}

#[tokio::test]
async fn setup_records_over_their_limit_are_refused_without_changes() {
    let fixture = Fixture::new(false).await;
    let layout = &fixture.daemon.layout;
    let record = |desired: String| PendingSetup {
        version: 1,
        before: None,
        daemon_before: None,
        executable: "/fixture/quip".into(),
        settings: serde_json::from_value(json!({ "before": null, "desired": desired })).unwrap(),
        restoring: false,
        legacy: None,
        linux_upgrade: None,
    };
    let overhead = serde_json::to_vec(&record(String::new())).unwrap().len();
    let room = MAX_SETUP_RECORD_BYTES - overhead;
    let path = layout.directory.join("setup.json");
    let listing = || {
        let mut names: Vec<_> = fs::read_dir(&layout.directory)
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect();
        names.sort();
        names
    };

    ownership::save_setup(layout, &record("x".repeat(room))).unwrap();
    let saved = fs::read(&path).unwrap();
    assert_eq!(saved.len(), MAX_SETUP_RECORD_BYTES);
    assert!(ownership::read_setup(layout).unwrap().is_some());
    let entries = listing();

    let error = ownership::save_setup(layout, &record("x".repeat(room + 1))).unwrap_err();

    assert_eq!(
        error.to_string(),
        "invalid service configuration: service setup record exceeds size limit"
    );
    assert_eq!(fs::read(&path).unwrap(), saved);
    assert_eq!(listing(), entries);
}

#[tokio::test]
async fn service_commands_detect_a_setup_record_without_reading_it() {
    let fixture = Fixture::new(true).await;
    let layout = &fixture.daemon.layout;
    let path = layout.directory.join("setup.json");
    // Only setup reads the record, so the others never see that this one is
    // over the limit.
    fs::File::create(&path)
        .unwrap()
        .set_len(MAX_SETUP_RECORD_BYTES as u64 + 1)
        .unwrap();
    fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();

    let status = fixture.manager.status().await.unwrap();
    assert_eq!(status.pending.as_deref(), Some("setting_up"));
    assert!(status.daemon.is_some());
    let error = fixture.manager.stop(false).await.unwrap_err();
    assert_eq!(
        error.to_string(),
        "service operation requires recovery: rerun quip setup to recover a pending activation"
    );
    let error = fixture.manager.recover_setup().await.unwrap_err();
    assert_eq!(
        error.to_string(),
        "service ownership check failed: service file exceeds its size limit"
    );

    fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).unwrap();
    let error = fixture.manager.status().await.unwrap_err();
    assert_eq!(
        error.to_string(),
        "service ownership check failed: service file is not a private regular file owned by this user"
    );
}
