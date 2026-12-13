use super::{BlobRef, Read, Result, StoreError, check_cancelled, copy_blob};
use std::{
    collections::HashMap,
    sync::{Arc, Mutex},
};

pub(super) struct MemoryBlobs {
    max_bytes: u64,
    max_entries: usize,
    // A single bounded upload buffer per store. Readers of published blobs
    // can proceed independently, including while the input stream is blocked.
    upload: Mutex<()>,
    contents: Mutex<Contents>,
}

#[derive(Default)]
struct Contents {
    data: HashMap<String, Arc<[u8]>>,
    bytes: u64,
}

impl MemoryBlobs {
    pub(super) fn new(max_bytes: u64, max_entries: usize) -> Self {
        Self {
            max_bytes,
            max_entries,
            upload: Mutex::new(()),
            contents: Mutex::new(Contents::default()),
        }
    }

    pub(super) fn put(
        &self,
        reader: impl Read,
        media_type: &str,
        max_bytes: u64,
        cancelled: &mut impl FnMut() -> bool,
    ) -> Result<BlobRef> {
        let _upload = self
            .upload
            .lock()
            .map_err(|_| StoreError::Corrupt("blob upload lock poisoned".into()))?;
        let mut bytes = Vec::new();
        let reference = copy_blob(
            reader,
            &mut bytes,
            media_type,
            max_bytes.min(self.max_bytes),
            cancelled,
            None,
        )?;
        let mut contents = self
            .contents
            .lock()
            .map_err(|_| StoreError::Corrupt("blob contents lock poisoned".into()))?;
        check_cancelled(cancelled)?;
        if contents.data.contains_key(&reference.sha256) {
            return Ok(reference);
        }
        if contents.data.len() >= self.max_entries
            || reference.byte_length > self.max_bytes - contents.bytes
        {
            return Err(StoreError::Invalid(
                "ephemeral blob store capacity exceeded".into(),
            ));
        }
        contents.bytes += reference.byte_length;
        contents.data.insert(reference.sha256.clone(), bytes.into());
        Ok(reference)
    }

    pub(super) fn get(&self, reference: &BlobRef) -> Result<Arc<[u8]>> {
        let contents = self
            .contents
            .lock()
            .map_err(|_| StoreError::Corrupt("blob contents lock poisoned".into()))?;
        let bytes = contents
            .data
            .get(&reference.sha256)
            .ok_or_else(|| StoreError::NotFound {
                kind: "blob",
                id: reference.sha256.clone(),
            })?;
        if bytes.len() as u64 != reference.byte_length {
            return Err(StoreError::Corrupt(
                "blob length does not match reference".into(),
            ));
        }
        Ok(bytes.clone())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::blobs::{Backend, BlobStore};
    use std::io::{self, Seek, SeekFrom};

    fn bounded(bytes: u64, entries: usize) -> BlobStore {
        BlobStore {
            backend: Backend::Memory(MemoryBlobs::new(bytes, entries)),
        }
    }

    #[test]
    fn memory_blobs_are_private_seekable_and_publish_only_on_success() {
        let store = bounded(9, 2);
        let independent = BlobStore::in_memory();
        let first = store.put(&b"private"[..], "text/plain", 7).unwrap();
        let typed = store
            .put(&b"private"[..], "application/octet-stream", 7)
            .unwrap();
        assert_eq!(typed.sha256, first.sha256);
        assert_ne!(typed.media_type, first.media_type);
        assert!(store.put(&b"large"[..], "text/plain", 9).is_err());
        let mut cancelled = 0;
        let result = store.put_with_cancel(&b"x"[..], "text/plain", 9, || {
            cancelled += 1;
            cancelled == 4 // after EOF and immediately before publication
        });
        assert!(
            matches!(result, Err(StoreError::Io(err)) if err.kind() == io::ErrorKind::Interrupted)
        );
        let cancelled_reference = independent.put(&b"x"[..], "text/plain", 1).unwrap();
        assert!(matches!(
            store.open_reader(&cancelled_reference),
            Err(StoreError::NotFound { .. })
        ));

        let second = store.put(&b"ok"[..], "text/plain", 2).unwrap();
        assert_eq!(store.read_range(&second, 1, 8).unwrap(), b"k");
        assert_eq!(store.put(&b"ok"[..], "text/plain", 2).unwrap(), second);
        assert!(
            store.put(&b""[..], "text/plain", 0).is_err(),
            "entry cap must apply even to an empty blob"
        );
        let mut bad_ref = first.clone();
        bad_ref.byte_length -= 1;
        assert!(matches!(
            store.open_reader(&bad_ref),
            Err(StoreError::Corrupt(_))
        ));
        assert!(matches!(
            independent.open_reader(&first),
            Err(StoreError::NotFound { .. })
        ));

        let mut reader = store.open_reader(&first).unwrap();
        drop(store);
        reader.seek(SeekFrom::Start(2)).unwrap();
        let mut prefix = [0; 3];
        reader.read_exact_at(&mut prefix, 0).unwrap();
        assert_eq!(&prefix, b"pri");
        assert!(reader.read_exact_at(&mut prefix, u64::MAX).is_err());
        let mut suffix = String::new();
        reader.read_to_string(&mut suffix).unwrap();
        assert_eq!(suffix, "ivate");
    }
}
