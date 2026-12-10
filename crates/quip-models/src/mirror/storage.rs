//! librqbit storage over Quip's partial slots.
//!
//! `PinnedStorage` is the only writer during a swarm transfer. It maps each
//! selected torrent file to the partial slot of its pin and nothing else:
//! torrent paths are never used on disk, and pad and unselected files have no
//! storage at all.
//!
//! - Reads of an unmapped file fail plainly. librqbit's initial check reads
//!   every file of the torrent and treats such a failure as a missing file
//!   whose pieces it does not need.
//! - Writes and length changes of an unmapped file, writes past a pin's size,
//!   and writes or length changes of a sealed (verified) file fail and set the
//!   abort cell. The transfer then drops the torrent as untrustworthy.
//! - The state is shared through an [`Arc`], so librqbit's storage swaps on
//!   pause and initialization ([`TorrentStorage::take`]) keep seals and the
//!   abort cell.

use crate::download::SwarmSlot;
use librqbit::{
    ManagedTorrentShared, TorrentMetadata,
    storage::{BoxStorageFactory, StorageFactory, StorageFactoryExt, TorrentStorage},
};
use librqbit_core::lengths::ValidPieceIndex;
use std::{
    fmt,
    os::unix::fs::FileExt,
    path::Path,
    sync::{Arc, OnceLock, RwLock},
};
use tokio::sync::Notify;

/// Why a torrent's storage refused a write and gave up on the torrent.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StorageAbort {
    /// A write or length change of a file that is not one of the pins.
    WroteOutsidePins,
    /// A write past the pinned size of a file.
    WrotePastEnd,
    /// A write to a file after it was verified.
    WroteVerifiedFile,
    /// A length change of a file after it was verified, or to another length
    /// than the pin's.
    ResizedFile,
}

impl fmt::Display for StorageAbort {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::WroteOutsidePins => "torrent wrote outside its pinned files",
            Self::WrotePastEnd => "torrent wrote past the end of a pinned file",
            Self::WroteVerifiedFile => "torrent wrote to a verified file",
            Self::ResizedFile => "torrent changed the length of a pinned file",
        })
    }
}

/// One selected torrent file and its pin's slot.
pub(crate) struct Mapped {
    /// The pin's index in the transfer.
    pub pin: usize,
    pub size: u64,
    slot: Arc<SwarmSlot>,
    /// Writers hold the read side for the whole write, so once [`seal`]
    /// returns no write is in progress and none can start.
    ///
    /// [`seal`]: PinnedShared::seal
    sealed: RwLock<bool>,
}

/// State that outlives every storage swap of one torrent.
pub(crate) struct PinnedShared {
    /// One entry per torrent file, pads included; `None` when not selected.
    files: Vec<Option<Mapped>>,
    aborted: OnceLock<(StorageAbort, Option<usize>)>,
    /// Wakes the transfer's aggregator. Shared by every torrent of a session.
    wake: Arc<Notify>,
}

impl PinnedShared {
    /// `files` has one entry per torrent file; each selected file maps to the
    /// pin index and slot it is fetched into.
    pub(crate) fn new(
        file_count: usize,
        selected: impl IntoIterator<Item = (usize, usize, u64, Arc<SwarmSlot>)>,
        wake: Arc<Notify>,
    ) -> Self {
        let mut files: Vec<Option<Mapped>> = (0..file_count).map(|_| None).collect();
        for (file_index, pin, size, slot) in selected {
            files[file_index] = Some(Mapped {
                pin,
                size,
                slot,
                sealed: RwLock::new(false),
            });
        }
        Self {
            files,
            aborted: OnceLock::new(),
            wake,
        }
    }

    /// Why the storage gave up on the torrent, and the torrent file index the
    /// refused operation named, if any.
    pub(crate) fn aborted(&self) -> Option<(StorageAbort, Option<usize>)> {
        self.aborted.get().copied()
    }

    /// Refuse every later write or length change of a file. Waits for a write
    /// in progress. Reads keep working, so peers can still be served.
    pub(crate) fn seal(&self, file_index: usize) {
        if let Some(Some(mapped)) = self.files.get(file_index) {
            *mapped
                .sealed
                .write()
                .unwrap_or_else(|error| error.into_inner()) = true;
        }
    }

    /// Seal every selected file, when the torrent is dropped: no write
    /// through this storage can reach a slot afterwards.
    pub(crate) fn seal_all(&self) {
        for file_index in 0..self.files.len() {
            self.seal(file_index);
        }
    }

    pub(crate) fn mapped(&self, file_index: usize) -> Option<&Mapped> {
        self.files.get(file_index).and_then(Option::as_ref)
    }

    fn abort(&self, cause: StorageAbort, file_index: usize) -> anyhow::Error {
        let index = (file_index < self.files.len()).then_some(file_index);
        let _ = self.aborted.set((cause, index));
        self.wake.notify_one();
        anyhow::anyhow!("{cause}")
    }

    fn file(&self, file_index: usize) -> anyhow::Result<Option<&Mapped>> {
        match self.files.get(file_index) {
            Some(mapped) => Ok(mapped.as_ref()),
            None => anyhow::bail!("torrent file {file_index} does not exist"),
        }
    }

    fn read(&self, file_index: usize, offset: u64, buf: &mut [u8]) -> anyhow::Result<()> {
        let mapped = self.file(file_index)?;
        // librqbit passes empty buffers for files a chunk only touches at
        // their end, selected or not.
        if buf.is_empty() {
            return Ok(());
        }
        let Some(mapped) = mapped else {
            anyhow::bail!("torrent file {file_index} is not selected");
        };
        if offset.saturating_add(buf.len() as u64) > mapped.size {
            anyhow::bail!("read past the end of a pinned file");
        }
        mapped.slot.file().read_exact_at(buf, offset)?;
        Ok(())
    }

    fn write(&self, file_index: usize, offset: u64, buf: &[u8]) -> anyhow::Result<()> {
        let mapped = self.file(file_index)?;
        if buf.is_empty() {
            return Ok(());
        }
        let Some(mapped) = mapped else {
            return Err(self.abort(StorageAbort::WroteOutsidePins, file_index));
        };
        if offset.saturating_add(buf.len() as u64) > mapped.size {
            return Err(self.abort(StorageAbort::WrotePastEnd, file_index));
        }
        let sealed = mapped
            .sealed
            .read()
            .unwrap_or_else(|error| error.into_inner());
        if *sealed {
            return Err(self.abort(StorageAbort::WroteVerifiedFile, file_index));
        }
        mapped.slot.claim().map_err(|error| {
            anyhow::anyhow!("could not record the partial file as the swarm's: {error}")
        })?;
        mapped.slot.file().write_all_at(buf, offset)?;
        Ok(())
    }

    fn ensure_length(&self, file_index: usize, length: u64) -> anyhow::Result<()> {
        let Some(mapped) = self.file(file_index)? else {
            return Err(self.abort(StorageAbort::WroteOutsidePins, file_index));
        };
        if length != mapped.size {
            return Err(self.abort(StorageAbort::ResizedFile, file_index));
        }
        let sealed = mapped
            .sealed
            .read()
            .unwrap_or_else(|error| error.into_inner());
        let file = mapped.slot.file();
        let current = file.metadata()?.len();
        if *sealed {
            if current == length {
                return Ok(());
            }
            return Err(self.abort(StorageAbort::ResizedFile, file_index));
        }
        // Never extended: pieces extend the file as they are written, and a
        // part left as the HTTP path wrote it stays resumable over HTTP if
        // the swarm sends nothing. Bytes past the pin, left by another
        // version of the file, could never be published; the HTTP path
        // ignores such a part, so cutting them off costs it nothing.
        if current > length {
            file.set_len(length)?;
        }
        Ok(())
    }
}

/// Creates [`PinnedStorage`] for one torrent.
#[derive(Clone)]
pub(crate) struct PinnedStorageFactory {
    shared: Arc<PinnedShared>,
}

impl PinnedStorageFactory {
    pub(crate) fn new(shared: Arc<PinnedShared>) -> Self {
        Self { shared }
    }
}

impl StorageFactory for PinnedStorageFactory {
    type Storage = PinnedStorage;

    fn create(
        &self,
        _: &ManagedTorrentShared,
        _: &TorrentMetadata,
    ) -> anyhow::Result<PinnedStorage> {
        Ok(PinnedStorage::new(Arc::clone(&self.shared)))
    }

    fn clone_box(&self) -> BoxStorageFactory {
        self.clone().boxed()
    }
}

/// librqbit's view of one torrent's slots. After [`TorrentStorage::take`] it
/// is a dummy that fails every call.
pub(crate) struct PinnedStorage {
    shared: RwLock<Option<Arc<PinnedShared>>>,
}

impl PinnedStorage {
    pub(crate) fn new(shared: Arc<PinnedShared>) -> Self {
        Self {
            shared: RwLock::new(Some(shared)),
        }
    }

    fn shared(&self) -> anyhow::Result<Arc<PinnedShared>> {
        self.shared
            .read()
            .unwrap_or_else(|error| error.into_inner())
            .clone()
            .ok_or_else(|| anyhow::anyhow!("storage was replaced"))
    }
}

impl TorrentStorage for PinnedStorage {
    fn init(&mut self, _: &ManagedTorrentShared, metadata: &TorrentMetadata) -> anyhow::Result<()> {
        let shared = self.shared()?;
        if metadata.file_infos.len() != shared.files.len() {
            anyhow::bail!("torrent file list differs from the plan");
        }
        for (info, mapped) in metadata.file_infos.iter().zip(&shared.files) {
            if let Some(mapped) = mapped
                && (info.len != mapped.size || info.attrs.padding)
            {
                anyhow::bail!("torrent file differs from its pin");
            }
        }
        Ok(())
    }

    fn pread_exact(&self, file_id: usize, offset: u64, buf: &mut [u8]) -> anyhow::Result<()> {
        self.shared()?.read(file_id, offset, buf)
    }

    fn pwrite_all(&self, file_id: usize, offset: u64, buf: &[u8]) -> anyhow::Result<()> {
        self.shared()?.write(file_id, offset, buf)
    }

    fn remove_file(&self, _: usize, _: &Path) -> anyhow::Result<()> {
        Ok(())
    }

    fn remove_directory_if_empty(&self, _: &Path) -> anyhow::Result<()> {
        Ok(())
    }

    fn ensure_file_length(&self, file_id: usize, length: u64) -> anyhow::Result<()> {
        self.shared()?.ensure_length(file_id, length)
    }

    fn take(&self) -> anyhow::Result<Box<dyn TorrentStorage>> {
        let shared = self
            .shared
            .write()
            .unwrap_or_else(|error| error.into_inner())
            .take()
            .ok_or_else(|| anyhow::anyhow!("storage was replaced"))?;
        Ok(Box::new(Self::new(shared)))
    }

    fn on_piece_completed(&self, _: ValidPieceIndex) -> anyhow::Result<()> {
        // A hint only: librqbit calls this for pieces finished during the
        // transfer, never for pieces its initial check found.
        if let Ok(shared) = self.shared() {
            shared.wake.notify_one();
        }
        Ok(())
    }
}
