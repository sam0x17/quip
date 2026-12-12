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
    let expected = ExpectedVram::open(root.path(), PRESET.into(), CONTEXT, 1);
    assert_eq!(expected.last(), None);
    expected.record(vec![LOAD]).await;
    assert_eq!(expected.last(), Some(vec![LOAD]));

    let reopened = ExpectedVram::open(root.path(), PRESET.into(), CONTEXT, 1);
    assert_eq!(reopened.last(), Some(vec![LOAD]));
    let mode = fs::metadata(root.path().join(RECORDS_FILE))
        .unwrap()
        .permissions()
        .mode();
    assert_eq!(mode & 0o777, 0o600);
}

#[tokio::test]
async fn records_are_kept_apart_by_preset_and_context() {
    let root = private_temp();
    ExpectedVram::open(root.path(), PRESET.into(), CONTEXT, 1)
        .record(vec![LOAD])
        .await;
    let smaller = FullLoad {
        worker_mib: 12_000,
        free_after_mib: 12_000,
    };
    ExpectedVram::open(root.path(), PRESET.into(), 65_536, 1)
        .record(vec![smaller])
        .await;

    assert_eq!(
        ExpectedVram::open(root.path(), PRESET.into(), CONTEXT, 1).last(),
        Some(vec![LOAD])
    );
    assert_eq!(
        ExpectedVram::open(root.path(), PRESET.into(), 65_536, 1).last(),
        Some(vec![smaller])
    );
    assert_eq!(
        ExpectedVram::open(root.path(), "preset-b".into(), CONTEXT, 1).last(),
        None
    );
}

#[tokio::test]
async fn a_later_full_load_replaces_the_record() {
    let root = private_temp();
    let expected = ExpectedVram::open(root.path(), PRESET.into(), CONTEXT, 1);
    expected.record(vec![LOAD]).await;
    let later = FullLoad {
        worker_mib: 22_900,
        free_after_mib: 1_160,
    };
    expected.record(vec![later]).await;
    assert_eq!(expected.last(), Some(vec![later]));
    assert_eq!(
        ExpectedVram::open(root.path(), PRESET.into(), CONTEXT, 1).last(),
        Some(vec![later])
    );
    let file: RecordsFile =
        serde_json::from_slice(&fs::read(root.path().join(RECORDS_FILE)).unwrap()).unwrap();
    assert_eq!(file.loads.len(), 1);
}

#[tokio::test]
async fn only_the_most_recent_records_are_kept() {
    let root = private_temp();
    for context in 0..(MAX_RECORDS as u32 + 4) {
        ExpectedVram::open(root.path(), PRESET.into(), context, 1)
            .record(vec![LOAD])
            .await;
    }
    let file: RecordsFile =
        serde_json::from_slice(&fs::read(root.path().join(RECORDS_FILE)).unwrap()).unwrap();
    assert_eq!(file.loads.len(), MAX_RECORDS);
    let newest = MAX_RECORDS as u32 + 3;
    assert_eq!(
        ExpectedVram::open(root.path(), PRESET.into(), newest, 1).last(),
        Some(vec![LOAD])
    );
}

#[tokio::test]
async fn an_unreadable_file_is_ignored_and_replaced() {
    let root = private_temp();
    write_private(root.path(), b"{not json");
    let expected = ExpectedVram::open(root.path(), PRESET.into(), CONTEXT, 1);
    assert_eq!(expected.last(), None);
    expected.record(vec![LOAD]).await;
    assert_eq!(
        ExpectedVram::open(root.path(), PRESET.into(), CONTEXT, 1).last(),
        Some(vec![LOAD])
    );
}

#[tokio::test]
async fn a_file_from_a_newer_format_is_left_untouched() {
    let root = private_temp();
    let newer = br#"{"version":2,"loads":[],"extra":true}"#;
    write_private(root.path(), newer);
    let expected = ExpectedVram::open(root.path(), PRESET.into(), CONTEXT, 1);
    assert_eq!(expected.last(), None);
    expected.record(vec![LOAD]).await;
    // The engine still uses its own measurement.
    assert_eq!(expected.last(), Some(vec![LOAD]));
    assert_eq!(fs::read(root.path().join(RECORDS_FILE)).unwrap(), newer);
}

#[tokio::test]
async fn a_missing_lease_directory_keeps_the_measurement_in_memory() {
    let root = private_temp();
    let missing = root.path().join("missing");
    let expected = ExpectedVram::open(&missing, PRESET.into(), CONTEXT, 1);
    expected.record(vec![LOAD]).await;
    assert_eq!(expected.last(), Some(vec![LOAD]));
    assert!(!missing.exists());
}

/// GPU 0's and GPU 1's share of a split load.
const SPLIT: [FullLoad; 2] = [
    FullLoad {
        worker_mib: 22_880,
        free_after_mib: 1_130,
    },
    FullLoad {
        worker_mib: 22_150,
        free_after_mib: 2_060,
    },
];

fn stored(directory: &Path) -> RecordsFile {
    serde_json::from_slice(&fs::read(directory.join(RECORDS_FILE)).unwrap()).unwrap()
}

#[tokio::test]
async fn a_split_records_each_gpu_as_its_own_version_1_record_with_one_timestamp() {
    let root = private_temp();
    let expected = ExpectedVram::open(root.path(), PRESET.into(), CONTEXT, 2);
    assert_eq!(expected.last(), None);
    // A load that does not cover every GPU is not recorded.
    expected.record(vec![SPLIT[0]]).await;
    assert_eq!(expected.last(), None);
    assert!(!root.path().join(RECORDS_FILE).exists());
    expected.record(SPLIT.to_vec()).await;
    assert_eq!(expected.last(), Some(SPLIT.to_vec()));
    assert_eq!(
        ExpectedVram::open(root.path(), PRESET.into(), CONTEXT, 2).last(),
        Some(SPLIT.to_vec())
    );

    // The file keeps the format an older build reads, which sees the
    // records as presets it never matches.
    let file = stored(root.path());
    assert_eq!(file.version, VERSION);
    let presets: Vec<&str> = file.loads.iter().map(|load| load.preset.as_str()).collect();
    assert_eq!(presets, ["preset-a#cuda0", "preset-a#cuda1"]);
    assert_eq!(file.loads[0].recorded_at_ms, file.loads[1].recorded_at_ms);
    assert_eq!(
        ExpectedVram::open(root.path(), PRESET.into(), CONTEXT, 1).last(),
        None
    );
    // A split over more GPUs never reads a smaller split's records.
    assert_eq!(
        ExpectedVram::open(root.path(), PRESET.into(), CONTEXT, 3).last(),
        None
    );
}

#[tokio::test]
async fn a_one_gpu_record_and_a_splits_records_are_kept_side_by_side() {
    let root = private_temp();
    ExpectedVram::open(root.path(), PRESET.into(), CONTEXT, 2)
        .record(SPLIT.to_vec())
        .await;
    ExpectedVram::open(root.path(), PRESET.into(), CONTEXT, 1)
        .record(vec![LOAD])
        .await;
    assert_eq!(stored(root.path()).loads.len(), 3);
    assert_eq!(
        ExpectedVram::open(root.path(), PRESET.into(), CONTEXT, 2).last(),
        Some(SPLIT.to_vec())
    );
    assert_eq!(
        ExpectedVram::open(root.path(), PRESET.into(), CONTEXT, 1).last(),
        Some(vec![LOAD])
    );

    // A later split load replaces only its own records.
    let later = [SPLIT[1], SPLIT[0]];
    ExpectedVram::open(root.path(), PRESET.into(), CONTEXT, 2)
        .record(later.to_vec())
        .await;
    assert_eq!(stored(root.path()).loads.len(), 3);
    assert_eq!(
        ExpectedVram::open(root.path(), PRESET.into(), CONTEXT, 2).last(),
        Some(later.to_vec())
    );
    assert_eq!(
        ExpectedVram::open(root.path(), PRESET.into(), CONTEXT, 1).last(),
        Some(vec![LOAD])
    );
}

#[tokio::test]
async fn a_split_whose_records_are_incomplete_or_from_different_loads_has_none() {
    let record = |gpu: usize, recorded_at_ms: u64| {
        serde_json::json!({
            "preset": format!("{PRESET}#cuda{gpu}"),
            "context_tokens": CONTEXT,
            "worker_mib": SPLIT[gpu].worker_mib,
            "free_after_mib": SPLIT[gpu].free_after_mib,
            "recorded_at_ms": recorded_at_ms,
        })
    };
    let root = private_temp();
    for (loads, why) in [
        (vec![record(0, 1_000)], "GPU 1 is missing"),
        (vec![record(1, 1_000)], "GPU 0 is missing"),
        (
            vec![record(0, 1_000), record(1, 2_000)],
            "two loads' records",
        ),
    ] {
        let bytes = serde_json::to_vec(&serde_json::json!({"version": 1, "loads": loads})).unwrap();
        write_private(root.path(), &bytes);
        assert_eq!(
            ExpectedVram::open(root.path(), PRESET.into(), CONTEXT, 2).last(),
            None,
            "{why}"
        );
    }
    // The same records written together are a full load.
    let bytes = serde_json::to_vec(&serde_json::json!({
        "version": 1,
        "loads": [record(1, 2_000), record(0, 2_000)],
    }))
    .unwrap();
    write_private(root.path(), &bytes);
    let expected = ExpectedVram::open(root.path(), PRESET.into(), CONTEXT, 2);
    assert_eq!(expected.last(), Some(SPLIT.to_vec()));
    // A new full load replaces both.
    let later = [SPLIT[1], SPLIT[0]];
    expected.record(later.to_vec()).await;
    let file = stored(root.path());
    assert_eq!(file.loads.len(), 2);
    assert!(file.loads.iter().all(|load| load.recorded_at_ms > 2_000));
}

#[test]
fn the_digest_separates_its_parts() {
    assert_eq!(digest(&["ab", "c"]).len(), 64);
    assert_ne!(digest(&["ab", "c"]), digest(&["a", "bc"]));
    assert_eq!(digest(&["ab", "c"]), digest(&["ab", "c"]));
}
