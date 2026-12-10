//! `PinnedStorage` against real partial slots, without a session: which
//! calls fail plainly, which set the abort cell, and what survives `take()`.

use super::super::storage::{PinnedShared, PinnedStorage, StorageAbort};
use super::{content, sha256_hex};
use crate::download::{Artifact, Cache, SwarmSlot};
use librqbit::storage::TorrentStorage;
use std::{
    fs,
    os::unix::fs::{FileExt, MetadataExt, PermissionsExt},
    path::PathBuf,
    sync::Arc,
    time::Duration,
};
use tokio::sync::Notify;

const SIZE: usize = 100;
/// The selected file's index in a three-file torrent.
const SELECTED: usize = 1;

struct Fixture {
    _destination: tempfile::TempDir,
    shared: Arc<PinnedShared>,
    slot: Arc<SwarmSlot>,
    wake: Arc<Notify>,
}

fn fixture() -> Fixture {
    let destination = tempfile::Builder::new()
        .permissions(fs::Permissions::from_mode(0o700))
        .tempdir()
        .unwrap();
    let bytes = content(1, SIZE);
    let artifact = Artifact::new(
        "model.bin",
        "https://huggingface.co/org/model/resolve/main/model.bin",
        SIZE as u64,
        &sha256_hex(&bytes),
    )
    .unwrap();
    let cache = Arc::new(Cache::open(destination.path()).unwrap());
    let slot = Arc::new(cache.swarm_slot(&artifact).unwrap());
    let wake = Arc::new(Notify::new());
    let shared = Arc::new(PinnedShared::new(
        3,
        [(SELECTED, 0, SIZE as u64, Arc::clone(&slot))],
        Arc::clone(&wake),
    ));
    Fixture {
        _destination: destination,
        shared,
        slot,
        wake,
    }
}

impl Fixture {
    fn storage(&self) -> PinnedStorage {
        PinnedStorage::new(Arc::clone(&self.shared))
    }

    fn slot_bytes(&self) -> Vec<u8> {
        let length = self.slot.file().metadata().unwrap().len() as usize;
        let mut bytes = vec![0; length];
        self.slot.file().read_exact_at(&mut bytes, 0).unwrap();
        bytes
    }

    async fn woken(&self) -> bool {
        tokio::time::timeout(Duration::from_secs(1), self.wake.notified())
            .await
            .is_ok()
    }

    /// The sidecars in staging.
    fn sidecars(&self) -> Vec<PathBuf> {
        fs::read_dir(self._destination.path().join(".quip-download"))
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .filter(|path| {
                path.extension()
                    .is_some_and(|extension| extension == "json")
            })
            .collect()
    }
}

#[tokio::test]
async fn reads_of_unselected_files_fail_without_giving_up_on_the_torrent() {
    let fixture = fixture();
    let storage = fixture.storage();
    let mut buffer = [0; 4];
    assert!(storage.pread_exact(0, 0, &mut buffer).is_err());
    assert!(storage.pread_exact(2, 0, &mut buffer).is_err());
    assert!(storage.pread_exact(3, 0, &mut buffer).is_err());
    // librqbit's initial check reads every file; a failure only marks it missing.
    assert_eq!(fixture.shared.aborted(), None);
    assert!(!fixture.woken().await);
}

#[tokio::test]
async fn empty_buffers_succeed_for_every_file() {
    let fixture = fixture();
    let storage = fixture.storage();
    for file in 0..3 {
        storage.pread_exact(file, 0, &mut []).unwrap();
        storage.pwrite_all(file, 0, &[]).unwrap();
        let empty = [std::io::IoSlice::new(&[]), std::io::IoSlice::new(&[])];
        assert_eq!(storage.pwrite_all_vectored(file, 0, empty).unwrap(), 0);
    }
    assert_eq!(fixture.shared.aborted(), None);
    assert!(storage.pwrite_all(3, 0, &[]).is_err());
}

#[tokio::test]
async fn a_write_to_an_unselected_file_gives_up_on_the_torrent() {
    let fixture = fixture();
    let storage = fixture.storage();
    assert!(storage.pwrite_all(0, 0, b"neighbour").is_err());
    assert_eq!(
        fixture.shared.aborted(),
        Some((StorageAbort::WroteOutsidePins, Some(0)))
    );
    assert!(fixture.woken().await);
    // The first cause is kept.
    assert!(storage.pwrite_all(SELECTED, SIZE as u64, b"x").is_err());
    assert_eq!(
        fixture.shared.aborted(),
        Some((StorageAbort::WroteOutsidePins, Some(0)))
    );
    assert!(fixture.slot_bytes().is_empty());
}

#[tokio::test]
async fn a_write_past_the_pinned_size_gives_up_on_the_torrent() {
    let fixture = fixture();
    let storage = fixture.storage();
    storage.pwrite_all(SELECTED, 96, b"last").unwrap();
    assert_eq!(fixture.shared.aborted(), None);
    assert!(storage.pwrite_all(SELECTED, 97, b"last").is_err());
    assert_eq!(
        fixture.shared.aborted(),
        Some((StorageAbort::WrotePastEnd, Some(SELECTED)))
    );
    assert_eq!(fixture.slot_bytes().len(), SIZE);
}

#[tokio::test]
async fn a_sealed_file_is_read_but_never_written_again() {
    let fixture = fixture();
    let storage = fixture.storage();
    let bytes = content(1, SIZE);
    storage.ensure_file_length(SELECTED, SIZE as u64).unwrap();
    storage.pwrite_all(SELECTED, 0, &bytes).unwrap();
    fixture.shared.seal(SELECTED);

    let mut read = vec![0; SIZE];
    storage.pread_exact(SELECTED, 0, &mut read).unwrap();
    assert_eq!(read, bytes);
    assert_eq!(fixture.shared.aborted(), None);

    // A length check of the right length is a no-op.
    storage.ensure_file_length(SELECTED, SIZE as u64).unwrap();
    assert_eq!(fixture.shared.aborted(), None);

    assert!(storage.pwrite_all(SELECTED, 0, b"late").is_err());
    assert_eq!(
        fixture.shared.aborted(),
        Some((StorageAbort::WroteVerifiedFile, Some(SELECTED)))
    );
    assert_eq!(fixture.slot_bytes(), bytes);
}

#[tokio::test]
async fn a_sealed_file_whose_length_changed_is_refused() {
    let fixture = fixture();
    let storage = fixture.storage();
    storage.pwrite_all(SELECTED, 0, &content(1, SIZE)).unwrap();
    fixture.shared.seal(SELECTED);
    fixture.slot.file().set_len(SIZE as u64 - 1).unwrap();
    assert!(storage.ensure_file_length(SELECTED, SIZE as u64).is_err());
    assert_eq!(
        fixture.shared.aborted(),
        Some((StorageAbort::ResizedFile, Some(SELECTED)))
    );
}

#[tokio::test]
async fn lengths_are_checked_only_for_selected_files_and_never_padded() {
    let fixture = fixture();
    let storage = fixture.storage();
    storage.ensure_file_length(SELECTED, SIZE as u64).unwrap();
    // Pieces extend the slot as they are written; the length check leaves an
    // empty or partial file as it is, so an HTTP prefix stays resumable.
    assert!(fixture.slot_bytes().is_empty());
    fixture.slot.file().write_all_at(b"prefix", 0).unwrap();
    storage.ensure_file_length(SELECTED, SIZE as u64).unwrap();
    assert_eq!(fixture.slot_bytes(), b"prefix");
    // Bytes past the pin, left by another version of the file, are cut off.
    fixture
        .slot
        .file()
        .write_all_at(&[7; SIZE + 20], 0)
        .unwrap();
    storage.ensure_file_length(SELECTED, SIZE as u64).unwrap();
    assert_eq!(fixture.slot_bytes(), vec![7; SIZE]);
    assert_eq!(fixture.shared.aborted(), None);
    // None of this binds the slot to the swarm.
    assert!(fixture.sidecars().is_empty());

    let other = fixture_with_length_change(SIZE as u64 + 1);
    assert_eq!(other, Some((StorageAbort::ResizedFile, Some(SELECTED))));
    let other = fixture_with_unselected_length();
    assert_eq!(other, Some((StorageAbort::WroteOutsidePins, Some(2))));
}

fn fixture_with_length_change(length: u64) -> Option<(StorageAbort, Option<usize>)> {
    let fixture = fixture();
    assert!(
        fixture
            .storage()
            .ensure_file_length(SELECTED, length)
            .is_err()
    );
    assert!(fixture.slot_bytes().is_empty());
    fixture.shared.aborted()
}

fn fixture_with_unselected_length() -> Option<(StorageAbort, Option<usize>)> {
    let fixture = fixture();
    assert!(fixture.storage().ensure_file_length(2, 10).is_err());
    fixture.shared.aborted()
}

#[tokio::test]
async fn take_moves_the_shared_state_and_leaves_a_storage_that_fails() {
    let fixture = fixture();
    let storage = fixture.storage();
    let bytes = content(1, SIZE);
    storage.ensure_file_length(SELECTED, SIZE as u64).unwrap();
    storage.pwrite_all(SELECTED, 0, &bytes).unwrap();
    fixture.shared.seal(SELECTED);

    let taken = storage.take().unwrap();
    let mut read = vec![0; SIZE];
    assert!(storage.pread_exact(SELECTED, 0, &mut read).is_err());
    assert!(storage.pwrite_all(SELECTED, 0, &[]).is_err());
    assert!(storage.ensure_file_length(SELECTED, SIZE as u64).is_err());
    assert!(storage.take().is_err());
    // The dummy's failures are not the torrent's fault.
    assert_eq!(fixture.shared.aborted(), None);

    // The seal survives the swap.
    taken.pread_exact(SELECTED, 0, &mut read).unwrap();
    assert_eq!(read, bytes);
    taken.ensure_file_length(SELECTED, SIZE as u64).unwrap();
    assert!(taken.pwrite_all(SELECTED, 0, b"late").is_err());
    assert_eq!(
        fixture.shared.aborted(),
        Some((StorageAbort::WroteVerifiedFile, Some(SELECTED)))
    );
    assert_eq!(fixture.slot_bytes(), bytes);
}

#[tokio::test]
async fn removals_never_touch_the_disk() {
    let fixture = fixture();
    let storage = fixture.storage();
    storage.pwrite_all(SELECTED, 0, &content(1, SIZE)).unwrap();
    let staging = fixture._destination.path().join(".quip-download");
    let before = fs::read_dir(&staging).unwrap().count();
    storage.remove_file(SELECTED, &staging).unwrap();
    storage.remove_directory_if_empty(&staging).unwrap();
    assert_eq!(fs::read_dir(&staging).unwrap().count(), before);
    assert_eq!(fixture.slot_bytes().len(), SIZE);
}

#[tokio::test]
async fn the_first_write_binds_the_slot_to_the_swarm_and_nothing_before_it_does() {
    let fixture = fixture();
    let storage = fixture.storage();
    // Reads, length checks, empty writes and refused writes leave the
    // sidecar as the HTTP path left it: here, absent.
    let mut buffer = [0; 4];
    assert!(storage.pread_exact(SELECTED, 0, &mut buffer).is_err());
    storage.ensure_file_length(SELECTED, SIZE as u64).unwrap();
    storage.pwrite_all(SELECTED, 0, &[]).unwrap();
    assert!(storage.pwrite_all(SELECTED, SIZE as u64, b"x").is_err());
    assert!(fixture.sidecars().is_empty());

    let fixture = self::fixture();
    let storage = fixture.storage();
    storage.pwrite_all(SELECTED, 4, b"data").unwrap();
    let sidecars = fixture.sidecars();
    assert_eq!(sidecars.len(), 1);
    let record = fs::read_to_string(&sidecars[0]).unwrap();
    assert!(record.contains(r#""etag":null"#), "{record}");
    let bound = fs::metadata(&sidecars[0]).unwrap().ino();
    // Later writes find the slot bound and leave the sidecar alone.
    storage.pwrite_all(SELECTED, 0, b"more").unwrap();
    assert_eq!(fs::metadata(&sidecars[0]).unwrap().ino(), bound);
    assert_eq!(&fixture.slot_bytes()[..8], b"moredata");
}
