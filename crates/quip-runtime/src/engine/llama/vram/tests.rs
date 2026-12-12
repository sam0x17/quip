use super::*;
use std::{fs, os::unix::fs::PermissionsExt};

const PRESET: &str = "preset-a";
const CONTEXT: u32 = 184_320;
const LOAD: FullLoad = FullLoad {
    worker_mib: 22_944,
    free_after_mib: 1_122,
};

fn private_temp() -> tempfile::TempDir {
    tempfile::Builder::new()
        .permissions(fs::Permissions::from_mode(0o700))
        .tempdir()
        .unwrap()
}

fn write_private(directory: &Path, bytes: &[u8]) {
    let path = directory.join(RECORDS_FILE);
    fs::write(&path, bytes).unwrap();
    fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
}

#[tokio::test]
async fn a_full_load_is_recorded_and_used_by_the_next_engine() {
    let root = private_temp();
    let expected = ExpectedVram::open(root.path(), PRESET.into(), CONTEXT);
    assert_eq!(expected.last(), None);
    expected.record(LOAD).await;
    assert_eq!(expected.last(), Some(LOAD));

    let reopened = ExpectedVram::open(root.path(), PRESET.into(), CONTEXT);
    assert_eq!(reopened.last(), Some(LOAD));
    let mode = fs::metadata(root.path().join(RECORDS_FILE))
        .unwrap()
        .permissions()
        .mode();
    assert_eq!(mode & 0o777, 0o600);
}

#[tokio::test]
async fn records_are_kept_apart_by_preset_and_context() {
    let root = private_temp();
    ExpectedVram::open(root.path(), PRESET.into(), CONTEXT)
        .record(LOAD)
        .await;
    let smaller = FullLoad {
        worker_mib: 12_000,
        free_after_mib: 12_000,
    };
    ExpectedVram::open(root.path(), PRESET.into(), 65_536)
        .record(smaller)
        .await;

    assert_eq!(
        ExpectedVram::open(root.path(), PRESET.into(), CONTEXT).last(),
        Some(LOAD)
    );
    assert_eq!(
        ExpectedVram::open(root.path(), PRESET.into(), 65_536).last(),
        Some(smaller)
    );
    assert_eq!(
        ExpectedVram::open(root.path(), "preset-b".into(), CONTEXT).last(),
        None
    );
}

#[tokio::test]
async fn a_later_full_load_replaces_the_record() {
    let root = private_temp();
    let expected = ExpectedVram::open(root.path(), PRESET.into(), CONTEXT);
    expected.record(LOAD).await;
    let later = FullLoad {
        worker_mib: 22_900,
        free_after_mib: 1_160,
    };
    expected.record(later).await;
    assert_eq!(expected.last(), Some(later));
    assert_eq!(
        ExpectedVram::open(root.path(), PRESET.into(), CONTEXT).last(),
        Some(later)
    );
    let file: RecordsFile =
        serde_json::from_slice(&fs::read(root.path().join(RECORDS_FILE)).unwrap()).unwrap();
    assert_eq!(file.loads.len(), 1);
}

#[tokio::test]
async fn only_the_most_recent_records_are_kept() {
    let root = private_temp();
    for context in 0..(MAX_RECORDS as u32 + 4) {
        ExpectedVram::open(root.path(), PRESET.into(), context)
            .record(LOAD)
            .await;
    }
    let file: RecordsFile =
        serde_json::from_slice(&fs::read(root.path().join(RECORDS_FILE)).unwrap()).unwrap();
    assert_eq!(file.loads.len(), MAX_RECORDS);
    let newest = MAX_RECORDS as u32 + 3;
    assert_eq!(
        ExpectedVram::open(root.path(), PRESET.into(), newest).last(),
        Some(LOAD)
    );
}

#[tokio::test]
async fn an_unreadable_file_is_ignored_and_replaced() {
    let root = private_temp();
    write_private(root.path(), b"{not json");
    let expected = ExpectedVram::open(root.path(), PRESET.into(), CONTEXT);
    assert_eq!(expected.last(), None);
    expected.record(LOAD).await;
    assert_eq!(
        ExpectedVram::open(root.path(), PRESET.into(), CONTEXT).last(),
        Some(LOAD)
    );
}

#[tokio::test]
async fn a_file_from_a_newer_format_is_left_untouched() {
    let root = private_temp();
    let newer = br#"{"version":2,"loads":[],"extra":true}"#;
    write_private(root.path(), newer);
    let expected = ExpectedVram::open(root.path(), PRESET.into(), CONTEXT);
    assert_eq!(expected.last(), None);
    expected.record(LOAD).await;
    // The engine still uses its own measurement.
    assert_eq!(expected.last(), Some(LOAD));
    assert_eq!(fs::read(root.path().join(RECORDS_FILE)).unwrap(), newer);
}

#[tokio::test]
async fn a_missing_lease_directory_keeps_the_measurement_in_memory() {
    let root = private_temp();
    let missing = root.path().join("missing");
    let expected = ExpectedVram::open(&missing, PRESET.into(), CONTEXT);
    expected.record(LOAD).await;
    assert_eq!(expected.last(), Some(LOAD));
    assert!(!missing.exists());
}

#[test]
fn the_digest_separates_its_parts() {
    assert_eq!(digest(&["ab", "c"]).len(), 64);
    assert_ne!(digest(&["ab", "c"]), digest(&["a", "bc"]));
    assert_eq!(digest(&["ab", "c"]), digest(&["ab", "c"]));
}
