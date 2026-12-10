use super::*;
use crate::{
    service::update::tests::Fixture,
    settings::{MAX_SETTINGS_BYTES, SettingsSnapshot},
};
use ownership::{MAX_MANIFEST_BYTES, MAX_SETUP_RECORD_BYTES};
use serde_json::json;
use std::fs;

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

/// Leave the record and settings that a setup interrupted after writing the
/// desired document leaves behind. Both documents end in a long comment of
/// quotes and backslashes, which JSON escapes, so the record is about four
/// times the size of one document.
async fn interrupted_large_setup() -> (Fixture, SettingsStore, SettingsSnapshot) {
    let fixture = Fixture::new(true).await;
    let layout = &fixture.daemon.layout;
    let store = SettingsStore::open(&layout.identity.config).unwrap();
    let initial = store
        .initialize(Settings::from_toml(SETTINGS).unwrap())
        .unwrap();
    let filler = "\"\\".repeat((large_document_bytes() - SETTINGS.len()) / 2);
    let before = store
        .update_document(&initial.stamp, &format!("{SETTINGS}# {filler}\n"))
        .unwrap();
    let mut desired = before.settings.clone();
    desired.auto_update = false;

    let settings = store.lock_activation().unwrap();
    let prepared = settings.prepare(Some(&before.stamp), desired).unwrap();
    let baseline = fixture.manager.status().await.unwrap();
    let pending = PendingSetup {
        version: 1,
        before: ownership::read(layout).unwrap(),
        daemon_before: baseline.daemon,
        executable: ownership::stage_executable(layout, &fixture.manager.spec.executable).unwrap(),
        settings: prepared,
        restoring: false,
        legacy: None,
    };
    ownership::save_setup(layout, &pending).unwrap();
    settings.apply(&pending.settings).unwrap();
    drop(settings);
    (fixture, store, before)
}

#[tokio::test]
async fn interrupted_setup_with_a_large_record_rolls_back() {
    let (fixture, store, before) = interrupted_large_setup().await;
    let layout = &fixture.daemon.layout;
    let record = layout.directory.join("setup.json");
    let bytes = fs::read(&record).unwrap();
    assert!(
        bytes.len() > MAX_MANIFEST_BYTES && bytes.len() <= MAX_SETUP_RECORD_BYTES,
        "setup record is {} bytes",
        bytes.len()
    );
    let status = fixture.manager.status().await.unwrap();
    assert_eq!(status.pending.as_deref(), Some("setting_up"));

    // A build that reads setup records with the manifest limit refuses this one
    // and leaves it for a build that can recover it.
    let Err(error) = ownership::read_setup_within(layout, MAX_MANIFEST_BYTES) else {
        panic!("the manifest limit accepted a {} byte record", bytes.len());
    };
    assert_eq!(
        error.to_string(),
        "service ownership check failed: service file exceeds its size limit"
    );
    assert_eq!(fs::read(&record).unwrap(), bytes);

    fixture.manager.recover_setup().await.unwrap();

    assert!(!record.exists());
    let restored = store.load().unwrap();
    assert_eq!(
        restored.toml,
        before.toml.replacen("revision = 1\n", "revision = 3\n", 1)
    );
    assert!(restored.settings.auto_update);
    let recovered = fixture.manager.status().await.unwrap();
    assert_eq!(recovered.pending, None);
    assert_eq!(recovered.daemon, status.daemon);
}

#[tokio::test]
async fn interrupted_setup_with_a_large_record_finishes_once_applied() {
    let (fixture, store, before) = interrupted_large_setup().await;
    let layout = &fixture.daemon.layout;
    let record = layout.directory.join("setup.json");
    assert!(fs::metadata(&record).unwrap().len() > MAX_MANIFEST_BYTES as u64);
    let desired = store.load().unwrap();
    assert!(desired.toml.len() > before.toml.len());
    let daemon = fixture.manager.status().await.unwrap().daemon.unwrap();
    store
        .record_applied(
            &layout.identity.state,
            Some(&desired),
            &desired.settings,
            &daemon,
            1,
        )
        .unwrap();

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
