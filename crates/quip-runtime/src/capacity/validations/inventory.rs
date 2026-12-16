//! The checked launch publishes one inventory across all its aliases. An
//! interrupted restore must not leave a worker looking at a new receipt
//! beside the previous history, or only some of its companion receipts.
//!
//! Keep the exact old and intended bytes until every replacement is durable.
//! Removing the undo record commits the set. Each retry undoes only its own
//! replacements. A later measurement must survive even an interrupted undo.

use super::*;
use crate::capacity::{MAX_CAPACITY_RECEIPT_BYTES, records::MAX_APPLIED_MODELS, settings_io};
use crate::settings::filesystem::Directory;
use quip_models::catalog::catalog_entry;

const UNDO: &str = ".worker-restore.json";
const BACKEND: &str = "llama.cpp";
// Two snapshots per model, plus JSON escaping and the file identities.
const MAX_UNDO: usize =
    (MAX_APPLIED_MODELS + 1) * (4 * (MAX_CAPACITY_RECEIPT_BYTES + MAX_VALIDATIONS_BYTES) + 1024);

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Undo {
    schema: u32,
    files: Vec<Change>,
    checksum: String,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Change {
    model: String,
    kind: Kind,
    before: Option<String>,
    after: String,
}

#[derive(Clone, Copy, Serialize, Deserialize)]
enum Kind {
    Receipt,
    History,
}

fn invalid() -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidData,
        "invalid worker restoration record",
    )
}

impl Kind {
    fn name(self, model: &str) -> String {
        match self {
            Self::Receipt => format!("{}.json", profile_file_stem(BACKEND, model)),
            Self::History => file_name(BACKEND, model),
        }
    }

    fn limit(self) -> usize {
        match self {
            Self::Receipt => MAX_CAPACITY_RECEIPT_BYTES,
            Self::History => MAX_VALIDATIONS_BYTES,
        }
    }

    fn check(self, model: &str, bytes: &[u8]) -> io::Result<()> {
        if bytes.len() > self.limit() {
            return Err(invalid());
        }
        let matches =
            |profile: &CapacityProfile| profile.backend == BACKEND && profile.model == model;
        let valid = match self {
            Self::Receipt => {
                let receipt: CapacityReceipt =
                    serde_json::from_slice(bytes).map_err(|_| invalid())?;
                receipt.validate().is_ok() && matches(&receipt.profile)
            }
            Self::History => {
                let file = decode_record(bytes, ValidationsFile::validate)?;
                file.entries.iter().all(|entry| matches(&entry.profile))
            }
        };
        valid.then_some(()).ok_or_else(invalid)
    }
}

impl Undo {
    fn new() -> Self {
        Self {
            schema: 1,
            files: vec![],
            checksum: String::new(),
        }
    }

    fn checksum(&self) -> io::Result<String> {
        let data = serde_json::to_string(&self.files)?;
        Ok(crate::capacity::digest(&["worker-restore-v1", &data]))
    }

    fn encode(&mut self) -> io::Result<Vec<u8>> {
        self.validate()?;
        self.checksum = self.checksum()?;
        let bytes = serde_json::to_vec(self)?;
        if bytes.len() > MAX_UNDO {
            return Err(invalid());
        }
        Ok(bytes)
    }

    fn add(
        &mut self,
        directory: &Directory,
        model: &str,
        kind: Kind,
        bytes: Vec<u8>,
    ) -> io::Result<()> {
        let previous = directory
            .read(&kind.name(model), kind.limit())
            .map_err(settings_io)?;
        if previous.as_deref() != Some(bytes.as_slice()) {
            self.files.push(Change {
                model: model.to_owned(),
                kind,
                before: previous
                    .map(String::from_utf8)
                    .transpose()
                    .map_err(|_| invalid())?,
                after: String::from_utf8(bytes).map_err(|_| invalid())?,
            });
        }
        Ok(())
    }

    fn validate(&self) -> io::Result<()> {
        if self.schema != 1
            || self.files.is_empty()
            || self.files.len() > 2 * (MAX_APPLIED_MODELS + 1)
        {
            return Err(invalid());
        }
        let mut names = BTreeSet::new();
        for file in &self.files {
            // Never accept a file name from a recovery record.
            if catalog_entry(&file.model).is_none() || !names.insert(file.kind.name(&file.model)) {
                return Err(invalid());
            }
            file.kind.check(&file.model, file.after.as_bytes())?;
            if let Some(previous) = &file.before {
                file.kind.check(&file.model, previous.as_bytes())?;
            }
        }
        Ok(())
    }

    fn rollback(&self, guard: &ReceiptGuard) -> io::Result<()> {
        let mut superseded = false;
        for file in self.files.iter().rev() {
            let name = file.kind.name(&file.model);
            let current = read_record_bytes(guard.directory.path(), &name, file.kind.limit())?;
            let bytes = match &current {
                RecordBytes::Read(bytes) => Some(bytes.as_slice()),
                RecordBytes::Missing => None,
                RecordBytes::Oversize => {
                    superseded = true;
                    continue;
                }
            };
            if bytes == file.before.as_ref().map(String::as_bytes) {
                continue;
            }
            if bytes != Some(file.after.as_bytes()) {
                superseded = true;
                continue;
            }
            match &file.before {
                Some(previous) => guard.replace_verified(&name, previous.as_bytes())?,
                None => guard
                    .directory
                    .remove(&name, || Ok(()))
                    .map_err(settings_io)?,
            }
        }
        guard.forget_undo()?;
        if superseded {
            return Err(io::Error::new(
                io::ErrorKind::WouldBlock,
                "a newer measurement superseded the interrupted launch",
            ));
        }
        Ok(())
    }

    fn apply(&mut self, guard: &ReceiptGuard) -> io::Result<()> {
        if self.files.is_empty() {
            return Ok(());
        }
        guard.replace_verified(UNDO, &self.encode()?)?;
        for file in &self.files {
            let name = file.kind.name(&file.model);
            if let Err(error) = guard.replace_verified(&name, file.after.as_bytes()) {
                self.rollback(guard)?;
                return Err(error);
            }
        }
        guard.forget_undo()
    }
}

impl ReceiptGuard {
    /// A failed directory barrier can leave the replacement visible. In
    /// that case establish the barrier under the same lock before allowing
    /// the caller to use a new approval revision or measurement.
    pub(in crate::capacity) fn replace_verified(&self, name: &str, bytes: &[u8]) -> io::Result<()> {
        if let Err(error) = self.directory.write(name, bytes, || Ok(())) {
            if !matches!(self.directory.read(name, bytes.len()), Ok(Some(current)) if current.as_slice() == bytes)
            {
                return Err(settings_io(error));
            }
            self.directory.descriptor().sync_all()?;
        }
        Ok(())
    }

    fn forget_undo(&self) -> io::Result<()> {
        if let Err(error) = self.directory.remove(UNDO, || Ok(())) {
            if self
                .directory
                .read(UNDO, MAX_UNDO)
                .map_err(settings_io)?
                .is_some()
            {
                return Err(settings_io(error));
            }
            self.directory.descriptor().sync_all()?;
        }
        Ok(())
    }

    pub(in crate::capacity) fn recover_inventory(&self) -> io::Result<()> {
        let Some(bytes) = self.directory.read(UNDO, MAX_UNDO).map_err(settings_io)? else {
            return Ok(());
        };
        let undo: Undo = serde_json::from_slice(&bytes).map_err(|_| invalid())?;
        undo.validate()?;
        if undo.checksum != undo.checksum()? {
            return Err(invalid());
        }
        undo.rollback(self)
    }

    pub(crate) fn before_launch(state: &Path) -> io::Result<()> {
        if let Some(dir) = Directory::open(&state.join(RECEIPT_DIRECTORY)).map_err(settings_io)?
            && dir
                .read_unless(UNDO, MAX_UNDO, |_| true)
                .map_err(settings_io)?
                .is_some()
        {
            // An undo that preserved a newer measurement rejects a pending
            // writer. This launch has no snapshot yet, so it can retry the
            // lock once and resolve from the recovered files.
            match Self::acquire(state) {
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                    drop(Self::acquire(state)?)
                }
                result => drop(result?),
            }
        }
        Ok(())
    }

    /// The publisher already checked every alias and its exact approval
    /// under this guard. Merge both history edits before replacing any file.
    pub(crate) fn apply_inventory(
        &self,
        measurements: &[(CapacityTarget, Earlier)],
        facts: &[HostFact],
    ) -> io::Result<()> {
        let mut undo = Undo::new();
        for (target, earlier) in measurements {
            let model = &target.profile.model;
            let keep = earlier
                .keep
                .as_ref()
                .and_then(|(receipt, old, used)| measurement(facts, receipt, old, Some(used)));
            let restored = earlier.restored();
            if let Some(receipt) = restored {
                undo.add(
                    &self.directory,
                    model,
                    Kind::Receipt,
                    serde_json::to_vec_pretty(receipt)?,
                )?;
            }
            let used = target.gpus.known().map(|set| set.used.as_slice());
            let current = restored.and_then(|r| measurement(facts, r, facts, used));
            if keep.is_none() && current.is_none() {
                continue;
            }
            let mut entries = match read_validations(self.validation_state(), BACKEND, model) {
                Stored::Newer(_) | Stored::Oversize => continue,
                Stored::Unreadable(error) => return Err(error),
                stored => stored.entries(),
            };
            let kept = keep.is_some_and(|entry| merge(&mut entries, entry, false));
            let saved = current.is_some_and(|entry| merge(&mut entries, entry, true));
            if kept || saved {
                undo.add(
                    &self.directory,
                    model,
                    Kind::History,
                    encode_validations(entries)?,
                )?;
            }
        }
        undo.apply(self)
    }
}

#[cfg(test)]
mod tests;
