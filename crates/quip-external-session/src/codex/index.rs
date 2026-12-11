//! `session_index.jsonl`: rows of `{id, thread_name, updated_at}` that name
//! threads. Quip only reads it. A later row for the same id wins, and an
//! empty name clears the title.

use crate::{one_line, scan::open_regular};
use serde::Deserialize;
use std::{collections::HashMap, io, os::unix::fs::FileExt, path::Path};

/// At most this much of the end of the index is read.
pub const MAX_INDEX_BYTES: u64 = 16 * 1024 * 1024;

/// Thread names are kept to this many characters.
pub const MAX_NAME_CHARS: usize = 512;

#[derive(Deserialize)]
struct Row {
    id: Option<String>,
    thread_name: Option<String>,
}

/// Thread id to name.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SessionIndex {
    names: HashMap<String, String>,
    /// The index was larger than [`MAX_INDEX_BYTES`]; older rows were not read.
    pub truncated: bool,
}

impl SessionIndex {
    pub fn name(&self, thread_id: &str) -> Option<&str> {
        self.names.get(thread_id).map(String::as_str)
    }

    pub fn len(&self) -> usize {
        self.names.len()
    }

    pub fn is_empty(&self) -> bool {
        self.names.is_empty()
    }
}

/// Reads the index. A missing file is an empty index; unparsable rows are
/// skipped.
pub fn load(path: &Path) -> io::Result<SessionIndex> {
    let (file, metadata) = match open_regular(path) {
        Ok(opened) => opened,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(SessionIndex::default()),
        Err(error) => return Err(error),
    };
    let size = metadata.len();
    let start = size.saturating_sub(MAX_INDEX_BYTES);
    let mut bytes = vec![0; (size - start) as usize];
    let mut filled = 0;
    while filled < bytes.len() {
        match file.read_at(&mut bytes[filled..], start + filled as u64) {
            Ok(0) => break,
            Ok(read) => filled += read,
            Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
            Err(error) => return Err(error),
        }
    }
    bytes.truncate(filled);
    Ok(parse(&bytes, start > 0))
}

/// Parses index bytes. When `cut` the first segment began before the bytes
/// and is dropped.
pub fn parse(bytes: &[u8], cut: bool) -> SessionIndex {
    let mut index = SessionIndex {
        truncated: cut,
        ..SessionIndex::default()
    };
    let mut lines = bytes.split(|byte| *byte == b'\n');
    if cut {
        lines.next();
    }
    for line in lines {
        let Ok(row) = serde_json::from_slice::<Row>(line) else {
            continue;
        };
        let Some(id) = row.id else { continue };
        let name = row
            .thread_name
            .map(|name| one_line(&name, MAX_NAME_CHARS))
            .filter(|name| !name.is_empty());
        match name {
            Some(name) => {
                index.names.insert(id, name);
            }
            None => {
                index.names.remove(&id);
            }
        }
    }
    index
}
