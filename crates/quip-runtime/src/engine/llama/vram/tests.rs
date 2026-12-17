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

/// The `vram-loads.json` reader and writer of a build that records one GPU
/// only, as of `be2f533c`, frozen with their own types and constants, so a
/// change to the file that such a build would read as missing, and then
/// overwrite, fails the test below.
mod one_gpu_build {
    use crate::settings::filesystem::Directory;
    use quip_types::TimestampMs;
    use serde::{Deserialize, Serialize};
    use std::path::Path;

    const RECORDS_FILE: &str = "vram-loads.json";
    const VERSION: u32 = 1;
    const MAX_RECORDS: usize = 16;
    const MAX_FILE_BYTES: usize = 64 * 1024;

    #[derive(Serialize, Deserialize)]
    #[serde(deny_unknown_fields)]
    struct RecordsFile {
        version: u32,
        loads: Vec<Record>,
    }

    #[derive(Clone, Serialize, Deserialize)]
    #[serde(deny_unknown_fields)]
    pub struct Record {
        pub preset: String,
        pub context_tokens: u32,
        pub worker_mib: u64,
        pub free_after_mib: u64,
        pub recorded_at_ms: TimestampMs,
    }

    pub enum Stored {
        Missing,
        Current(Vec<Record>),
        Newer,
    }

    pub fn read(directory: &Path) -> Stored {
        let Ok(Some(directory)) = Directory::open(directory) else {
            return Stored::Missing;
        };
        let Ok(Some(bytes)) = directory.read(RECORDS_FILE, MAX_FILE_BYTES) else {
            return Stored::Missing;
        };
        #[derive(Deserialize)]
        struct Version {
            version: u32,
        }
        match serde_json::from_slice::<Version>(&bytes) {
            Ok(Version { version }) if version > VERSION => Stored::Newer,
            _ => serde_json::from_slice::<RecordsFile>(&bytes)
                .ok()
                .filter(|file| file.version == VERSION)
                .map_or(Stored::Missing, |file| Stored::Current(file.loads)),
        }
    }

    pub fn write(directory: &Path, record: Record) -> Result<(), String> {
        let mut loads = match read(directory) {
            Stored::Current(loads) => loads,
            Stored::Missing => Vec::new(),
            Stored::Newer => return Ok(()),
        };
        loads.retain(|old| {
            (&old.preset, old.context_tokens) != (&record.preset, record.context_tokens)
        });
        loads.insert(0, record);
        loads.sort_by_key(|load| std::cmp::Reverse(load.recorded_at_ms));
        loads.truncate(MAX_RECORDS);
        let bytes = serde_json::to_vec(&RecordsFile {
            version: VERSION,
            loads,
        })
        .map_err(|error| error.to_string())?;
        let directory = Directory::open(directory)
            .map_err(|error| error.to_string())?
            .ok_or("the engine lease directory is missing")?;
        directory
            .write(RECORDS_FILE, &bytes, || Ok(()))
            .map_err(|error| error.to_string())
    }
}

/// The record keys a build that records one GPU only reads in the file, or
/// `None` when it reads the file as missing or newer and would overwrite or
/// skip it.
fn read_by_one_gpu_build(directory: &Path) -> Option<Vec<String>> {
    let one_gpu_build::Stored::Current(records) = one_gpu_build::read(directory) else {
        return None;
    };
    let mut presets: Vec<String> = records.into_iter().map(|record| record.preset).collect();
    presets.sort();
    Some(presets)
}

/// Rolling back to a build that records one GPU only keeps a split's
/// records: that build reads the file, writes its own loads beside them,
/// one of them under the split's preset, without dropping any, and this
/// build then still finds the split's group and each one-GPU record. A
/// later split load here keeps that build's records in turn.
#[tokio::test]
async fn a_build_that_records_one_gpu_rewrites_a_splits_records_without_losing_any() {
    let root = private_temp();
    ExpectedVram::open(root.path(), PRESET.into(), CONTEXT, 2)
        .record(SPLIT.to_vec())
        .await;
    assert_eq!(
        read_by_one_gpu_build(root.path()).unwrap(),
        ["preset-a#cuda0", "preset-a#cuda1"]
    );

    // The older build records a load of another preset, and later one of
    // the split's preset on one GPU.
    for (preset, recorded_at_ms) in [("preset-b", 1), (PRESET, 2)] {
        one_gpu_build::write(
            root.path(),
            one_gpu_build::Record {
                preset: preset.into(),
                context_tokens: CONTEXT,
                worker_mib: LOAD.worker_mib,
                free_after_mib: LOAD.free_after_mib,
                recorded_at_ms: crate::now_ms() + recorded_at_ms,
            },
        )
        .unwrap();
    }
    assert_eq!(
        read_by_one_gpu_build(root.path()).unwrap(),
        ["preset-a", "preset-a#cuda0", "preset-a#cuda1", "preset-b"]
    );
    assert_eq!(
        ExpectedVram::open(root.path(), PRESET.into(), CONTEXT, 2).last(),
        Some(SPLIT.to_vec())
    );
    for preset in [PRESET, "preset-b"] {
        assert_eq!(
            ExpectedVram::open(root.path(), preset.into(), CONTEXT, 1).last(),
            Some(vec![LOAD]),
            "{preset}"
        );
    }

    // A later split load here replaces only its own records.
    let later = [SPLIT[1], SPLIT[0]];
    ExpectedVram::open(root.path(), PRESET.into(), CONTEXT, 2)
        .record(later.to_vec())
        .await;
    assert_eq!(
        read_by_one_gpu_build(root.path()).unwrap(),
        ["preset-a", "preset-a#cuda0", "preset-a#cuda1", "preset-b"]
    );
    assert_eq!(
        ExpectedVram::open(root.path(), PRESET.into(), CONTEXT, 2).last(),
        Some(later.to_vec())
    );
}

#[test]
fn the_digest_separates_its_parts() {
    assert_eq!(digest(&["ab", "c"]).len(), 64);
    assert_ne!(digest(&["ab", "c"]), digest(&["a", "bc"]));
    assert_eq!(digest(&["ab", "c"]), digest(&["ab", "c"]));
}

#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
#[tokio::test]
async fn cancelling_simultaneous_writers_keeps_both_records_and_the_lease_until_commit() {
    use crate::engine::llama::{LlamaError, engine_lease};
    use std::{sync::Arc, time::Duration};
    use tokio::time::timeout;

    let root = private_temp();
    let lock = engine_lease(root.path()).unwrap();
    let writers = WriteOrder::new(lock);
    let held = writers.last.lock().await;
    let a = ExpectedVram::open(root.path(), PRESET.into(), CONTEXT, 1);
    let b = ExpectedVram::open(root.path(), "preset-b".into(), CONTEXT, 1);
    let stale = ExpectedVram::open(root.path(), "expired".into(), CONTEXT, 1);
    for expected in [&a, &b, &stale] {
        expected.share_writes(&writers);
    }
    let other = FullLoad {
        free_after_mib: 2000,
        ..LOAD
    };
    {
        let mut one = Box::pin(a.record(vec![LOAD]));
        let mut two = Box::pin(b.record(vec![other]));
        tokio::select! {biased;
            () = &mut one => panic!("writer escaped the lock"),
            () = &mut two => panic!("writer escaped the lock"),
            () = std::future::ready(()) => {}
        }
        assert_eq!(Arc::strong_count(&writers), 3);
    }
    assert_eq!(Arc::strong_count(&writers), 3);
    assert!(matches!(
        engine_lease(root.path()),
        Err(LlamaError::PreviousEngineAlive)
    ));
    drop(held);
    drop(writers);
    let _next = timeout(Duration::from_secs(5), async {
        loop {
            match engine_lease(root.path()) {
                Ok(lock) => break lock,
                Err(LlamaError::PreviousEngineAlive) => tokio::task::yield_now().await,
                Err(error) => panic!("{error}"),
            }
        }
    })
    .await
    .unwrap();
    stale.record(vec![LOAD]).await;
    let last = |id: &str| ExpectedVram::open(root.path(), id.into(), CONTEXT, 1).last();
    assert_eq!(last(PRESET), Some(vec![LOAD]));
    assert_eq!(last("preset-b"), Some(vec![other]));
    assert_eq!(last("expired"), None);
}

#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
#[test]
fn a_delayed_writer_cannot_replace_a_newer_measurement_of_the_same_preset() {
    let root = private_temp();
    let writers = WriteOrder::new(crate::engine::llama::engine_lease(root.path()).unwrap());
    let first = writers.sequence();
    let second = writers.sequence();
    let record = |worker_mib| Record {
        preset: PRESET.into(),
        context_tokens: CONTEXT,
        worker_mib,
        free_after_mib: LOAD.free_after_mib,
        recorded_at_ms: crate::now_ms(),
    };
    let stale = record(LOAD.worker_mib - 1024);
    let newer = Record {
        worker_mib: LOAD.worker_mib,
        ..stale.clone()
    };
    writers.commit(second, root.path(), vec![newer]).unwrap();
    writers.commit(first, root.path(), vec![stale]).unwrap();
    assert_eq!(
        ExpectedVram::open(root.path(), PRESET.into(), CONTEXT, 1).last(),
        Some(vec![LOAD])
    );
}

#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
#[tokio::test]
async fn repeating_the_stored_measurement_supersedes_a_cancelled_older_write() {
    use std::time::Duration;
    let root = private_temp();
    let writers = WriteOrder::new(crate::engine::llama::engine_lease(root.path()).unwrap());
    let open = || {
        let value = ExpectedVram::open(root.path(), PRESET.into(), CONTEXT, 1);
        value.share_writes(&writers);
        value
    };
    let old = open();
    old.record(vec![LOAD]).await;
    let held = writers.last.lock().await;
    {
        let changed = FullLoad {
            worker_mib: LOAD.worker_mib - 1024,
            ..LOAD
        };
        let mut earlier = Box::pin(old.record(vec![changed]));
        tokio::select! {biased;
            ()=&mut earlier=>panic!("writer escaped the lock"),
            ()=std::future::ready(())=>{}
        }
    }
    let next = open();
    assert_eq!(next.last(), Some(vec![LOAD]));
    let mut current = Box::pin(next.record(vec![LOAD]));
    tokio::select! {biased;
        ()=&mut current=>panic!("replacement skipped the shared order"),
        ()=std::future::ready(())=>{}
    }
    drop(held);
    tokio::time::timeout(Duration::from_secs(5), async {
        current.await;
        while std::sync::Arc::strong_count(&writers) > 1 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    assert_eq!(open().last(), Some(vec![LOAD]));
}
