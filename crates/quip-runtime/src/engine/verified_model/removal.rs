//! Retire the receipt before moving any weights. Its exact file identities
//! double as a durable deletion plan. Recovery can finish a move or an
//! unlink without trusting a filename in a trash directory.

use super::{Directory, FileStamp, Inode, MAX_RECEIPT_BYTES, READ_FLAGS, Receipt, receipt_name};
use quip_models::{catalog, download::ArtifactManifest};
use rustix::fs::{AtFlags, Mode, RenameFlags};
use std::{collections::BTreeSet, fs::File, io, path::Path};

const FORMAT: &str = if cfg!(target_os = "linux") {
    "llama-gguf"
} else {
    "omlx"
};

fn invalid() -> io::Error {
    io::Error::other("the model files changed during removal")
}

/// Generation leases are keyed by the directory inode, not by a state or
/// configuration path. Independent daemons and aliases therefore contend
/// for the same lock without writing into a legacy store.
#[derive(Clone)]
pub(crate) struct Serving(std::sync::Arc<File>);

impl Serving {
    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    pub(crate) fn holds_directory(&self, directory: &Path) -> io::Result<bool> {
        Ok(Inode::of(&self.0.metadata()?) == Inode::of(&directory.metadata()?))
    }

    pub(crate) fn acquire(path: &Path) -> io::Result<Self> {
        let directory = File::from(rustix::fs::open(
            path.canonicalize()?,
            READ_FLAGS | rustix::fs::OFlags::DIRECTORY,
            Mode::empty(),
        )?);
        fs2::FileExt::try_lock_shared(&directory)?;
        Ok(Self(std::sync::Arc::new(directory)))
    }

    /// Keep the same flock in a backend that survives its controller. The
    /// originals stay close-on-exec. Only these duplicates are inheritable,
    /// and only while other launches are excluded by the process-wide lock.
    pub(crate) fn spawn<'a>(
        command: &mut tokio::process::Command,
        stores: impl IntoIterator<Item = &'a Self>,
    ) -> io::Result<tokio::process::Child> {
        quip_types::spawning::exclusive(|| {
            let _inherited = stores
                .into_iter()
                .map(|store| rustix::io::dup(&*store.0))
                .collect::<Result<Vec<_>, _>>()?;
            command.spawn()
        })
    }

    fn covers(&self, directory: &Directory) -> io::Result<bool> {
        Ok(Inode::of(&self.0.metadata()?) == Inode::of(&directory.descriptor().metadata()?))
    }
}

/// Keep this inside the destination lock, which serializes upgrades. The
/// controller also excludes local requests while its idle alias is retired.
/// A failed flock conversion may release the shared lock, so restore it
/// before letting the next writer enter, even on an unsuccessful upgrade.
pub(crate) struct Exclusive<'a> {
    file: &'a File,
    restore: bool,
}

impl Drop for Exclusive<'_> {
    fn drop(&mut self) {
        if self.restore {
            let _ = fs2::FileExt::lock_shared(self.file);
        } else {
            let _ = fs2::FileExt::unlock(self.file);
        }
    }
}

pub(crate) fn exclusive<'a>(
    weights: &'a Directory,
    serving: Option<&'a Serving>,
) -> io::Result<Exclusive<'a>> {
    let permit = match serving {
        Some(local) if local.covers(weights)? => Exclusive {
            file: &local.0,
            restore: true,
        },
        _ => Exclusive {
            file: weights.descriptor(),
            restore: false,
        },
    };
    fs2::FileExt::try_lock_exclusive(permit.file)?;
    Ok(permit)
}

/// Bind a confirmation to the exact verified receipt. It names the
/// directory and records the identity of every pinned weight.
pub(crate) fn receipt_digest(config: &Directory, model: &str, path: &Path) -> io::Result<[u8; 32]> {
    use sha2::{Digest, Sha256};
    // Keeping and then re-registering unchanged weights produces identical
    // receipt bytes. Bind the preview to this publication as well, using
    // metadata taken from the same open descriptor as the verified bytes.
    let (key, bytes) = config
        .read_unless(
            &receipt_name(FORMAT, model, path),
            MAX_RECEIPT_BYTES,
            |_| false,
        )
        .map_err(io::Error::other)?
        .ok_or_else(invalid)?;
    let mut digest = Sha256::new();
    digest.update(key.dev.to_le_bytes());
    digest.update(key.ino.to_le_bytes());
    digest.update(key.ctime.0.to_le_bytes());
    digest.update(key.ctime.1.to_le_bytes());
    digest.update(key.mtime.0.to_le_bytes());
    digest.update(key.mtime.1.to_le_bytes());
    digest.update(bytes.ok_or_else(invalid)?);
    Ok(digest.finalize().into())
}

pub(crate) fn registered(config: &Directory, model: &str, path: &Path) -> io::Result<bool> {
    config
        .read(&receipt_name(FORMAT, model, path), MAX_RECEIPT_BYTES)
        .map(|record| record.is_some())
        .map_err(io::Error::other)
}

/// A kept receipt is a record of unfinished bookkeeping only. It can
/// never authorize a move or deletion, even after a subsequent install.
pub(crate) fn kept(model: &str, path: &Path) -> String {
    format!("kept-{}", receipt_name(FORMAT, model, path))
}

pub(crate) fn pending_keep(config: &Directory, model: &str, path: &Path) -> io::Result<bool> {
    let Some(bytes) = config
        .read(&kept(model, path), MAX_RECEIPT_BYTES)
        .map_err(io::Error::other)?
    else {
        return Ok(false);
    };
    let saved: Receipt = serde_json::from_slice(&bytes)?;
    if saved.model != model
        || saved.version != super::RECEIPT_VERSION
        || saved.canonical_path != path
    {
        return Err(invalid());
    }
    Ok(true)
}

/// Withdraw a verified model without authorizing deletion. The rename
/// commits the withdrawal. A failed sync leaves the record for recovery.
pub(crate) fn forget(config: &Directory, model: &str, path: &Path) -> io::Result<bool> {
    // Never let an interrupted deletion become active upon withdrawal.
    if Retirement::exists(config, model, path)? {
        return Err(invalid());
    }
    config.descriptor().sync_all()?;
    let name = kept(model, path);
    rustix::fs::renameat_with(
        config.descriptor(),
        receipt_name(FORMAT, model, path),
        config.descriptor(),
        &name,
        RenameFlags::NOREPLACE,
    )?;
    Ok(sync_withdrawal(config, &name).is_ok())
}

fn sync_withdrawal(config: &Directory, name: &str) -> io::Result<()> {
    quip_types::fault_io!("settings.write.after_rename", name, scope = config.path());
    config.descriptor().sync_all()
}

/// Only a receipt retired by a removal can authorize trash cleanup. A
/// fresh install at the same location wins over an interrupted removal.
pub(crate) struct Retirement {
    name: String,
    saved: Receipt,
    manifest: ArtifactManifest,
}

/// An active receipt can still identify a damaged installation after its
/// weights file disappears. The projector alone cannot distinguish tiers.
/// Never use this check as evidence that any live file is verified.
pub(crate) fn registered_alternate(
    config: &Directory,
    model: &str,
    destination: &Path,
) -> io::Result<bool> {
    let path = match destination.canonicalize() {
        Ok(path) => path,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(false),
        Err(error) => return Err(error),
    };
    let Some(bytes) = config
        .read(&receipt_name(FORMAT, model, &path), MAX_RECEIPT_BYTES)
        .map_err(io::Error::other)?
    else {
        return Ok(false);
    };
    let Ok(saved) = serde_json::from_slice::<Receipt>(&bytes) else {
        // An unreadable format cannot establish an earlier tier. Keep
        // ordinary repair available for a corrupt default receipt.
        return Ok(false);
    };
    if saved.version != super::RECEIPT_VERSION
        || saved.model != model
        || saved.canonical_path != path
        || saved.directory != Inode::of(&path.symlink_metadata()?)
        || !matches!(&saved.format, Some(super::ReceiptFormat::Gguf { weights_quantization, .. })
            if catalog::catalog_entry(model).is_some_and(|entry| weights_quantization != catalog::linux_setup_tier(entry).id))
    {
        return Ok(false);
    }
    pinned_manifest(&saved).map_err(|_| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            "the GGUF receipt disagrees with the catalog",
        )
    })?;
    Ok(true)
}

/// Resolve a pinned installation from its receipt. The live directory
/// can already contain another tier, or only part of the old installation.
fn pinned_manifest(saved: &Receipt) -> io::Result<ArtifactManifest> {
    let entry = catalog::catalog_entry(&saved.model).ok_or_else(invalid)?;
    #[cfg(target_os = "linux")]
    let (pin, manifest) = {
        let Some(super::ReceiptFormat::Gguf {
            weights_quantization,
            projector_quantization,
        }) = &saved.format
        else {
            return Err(invalid());
        };
        let tier = catalog::find_tier(catalog::linux_ladder(entry), weights_quantization)
            .ok_or_else(invalid)?;
        if projector_quantization
            != tier
                .linux_files()
                .ok_or_else(invalid)?
                .projector_quantization()
        {
            return Err(invalid());
        }
        (
            entry.linux_candidate.model_artifact,
            catalog::linux_tier_manifest(entry, tier),
        )
    };
    #[cfg(not(target_os = "linux"))]
    let (pin, manifest) = {
        if saved.format.is_some() {
            return Err(invalid());
        }
        (entry.mac_artifact, catalog::mac_download_manifest(entry))
    };
    let manifest = manifest.map_err(io::Error::other)?;
    // Validate the whole set before the first move, even if some files
    // are already in trash or shared with another installation.
    if saved.repository != pin.repository
        || saved.revision != pin.revision
        || saved.artifacts.len() != manifest.artifacts().len()
        || !manifest.artifacts().iter().all(|artifact| {
            saved.artifacts.get(artifact.path()).is_some_and(|file| {
                file.sha256 == artifact.sha256() && file.identity.size == artifact.size()
            })
        })
    {
        return Err(invalid());
    }
    Ok(manifest)
}

impl Retirement {
    pub(crate) fn pending(model: &str, path: &Path) -> String {
        format!("removing-{}", receipt_name(FORMAT, model, path))
    }

    pub(crate) fn exists(config: &Directory, model: &str, path: &Path) -> io::Result<bool> {
        Ok(config
            .read(&Self::pending(model, path), MAX_RECEIPT_BYTES)
            .map_err(io::Error::other)?
            .is_some())
    }

    pub(crate) fn resume(
        config: &Directory,
        model: &str,
        weights: &Directory,
    ) -> io::Result<Option<Self>> {
        let name = Self::pending(model, weights.path());
        let Some(bytes) = config
            .read(&name, MAX_RECEIPT_BYTES)
            .map_err(io::Error::other)?
        else {
            return Ok(None);
        };
        Self::checked(name, model, weights, &bytes).map(Some)
    }

    fn checked(name: String, model: &str, weights: &Directory, bytes: &[u8]) -> io::Result<Self> {
        let saved: Receipt = serde_json::from_slice(bytes)?;
        if saved.model != model
            || saved.version != super::RECEIPT_VERSION
            || saved.canonical_path != weights.path()
            || saved.directory != Inode::of(&weights.descriptor().metadata()?)
        {
            return Err(invalid());
        }
        let manifest = pinned_manifest(&saved)?;
        Ok(Self {
            name,
            saved,
            manifest,
        })
    }

    pub(crate) fn manifest(&self) -> &ArtifactManifest {
        &self.manifest
    }

    /// Commit point for a removal. A lost reply cannot turn a retry into a
    /// second deletion, and a competing receipt is never overwritten.
    pub(crate) fn begin(config: &Directory, model: &str, weights: &Directory) -> io::Result<Self> {
        let old = receipt_name(FORMAT, model, weights.path());
        let name = Self::pending(model, weights.path());
        let bytes = config
            .read(&old, MAX_RECEIPT_BYTES)
            .map_err(io::Error::other)?
            .ok_or_else(invalid)?;
        let plan = Self::checked(name, model, weights, &bytes)?;
        rustix::fs::renameat_with(
            config.descriptor(),
            &old,
            config.descriptor(),
            &plan.name,
            RenameFlags::NOREPLACE,
        )?;
        Ok(plan)
    }

    /// The new name is already visible. Make it durable before discarding
    /// any measurement, even when startup resumes an interrupted removal.
    pub(crate) fn sync(&self, config: &Directory) -> io::Result<()> {
        sync_withdrawal(config, &self.name)
    }

    /// Iterate the pinned manifest, never arbitrary paths from the record.
    /// A crash after rename changes ctime, so a file already in trash is
    /// matched by inode, size, mode and mtime. A source must still match
    /// every field including ctime.
    pub(crate) fn finish(
        self,
        config: &Directory,
        weights: &Directory,
        trash: &Directory,
        shared: &BTreeSet<String>,
    ) -> io::Result<u64> {
        let reinstalled = registered(config, &self.saved.model, weights.path())?;
        self.cleanup(config, trash, (!reinstalled).then_some((weights, shared)))
    }

    /// A keep can clear old trash, but it never supplies a source from
    /// which to move weights.
    pub(crate) fn finish_trash(self, config: &Directory, trash: &Directory) -> io::Result<u64> {
        self.cleanup(config, trash, None)
    }

    fn cleanup(
        self,
        config: &Directory,
        trash: &Directory,
        source: Option<(&Directory, &BTreeSet<String>)>,
    ) -> io::Result<u64> {
        // No weight may move until the retirement plan is durable.
        config.descriptor().sync_all()?;
        let mut bytes = 0;
        for artifact in self.manifest.artifacts() {
            let name = artifact.path();
            if name.contains('/') || matches!(name, "." | "..") {
                return Err(invalid());
            }
            let expected = self.saved.artifacts.get(name).ok_or_else(invalid)?;
            if stamp(trash, name, artifact.size())?.is_none() {
                let Some((weights, shared)) = source else {
                    continue;
                };
                if shared.contains(name) {
                    continue;
                }
                let Some(source) = stamp(weights, name, artifact.size())? else {
                    continue;
                };
                if source != expected.identity {
                    return Err(invalid());
                }
                move_file(weights, name, trash, name)?;
            }
            let mut moved = stamp(trash, name, artifact.size())?.ok_or_else(invalid)?;
            moved.changed = expected.identity.changed;
            if moved != expected.identity {
                return Err(invalid());
            }
            rustix::fs::unlinkat(trash.descriptor(), name, AtFlags::empty())?;
            bytes += artifact.size();
        }
        trash.descriptor().sync_all()?;
        config
            .remove(&self.name, || Ok(()))
            .map_err(io::Error::other)?;
        Ok(bytes)
    }
}

fn stamp(directory: &Directory, name: &str, size: u64) -> io::Result<Option<FileStamp>> {
    match rustix::fs::openat(directory.descriptor(), name, READ_FLAGS, Mode::empty()) {
        Ok(file) => FileStamp::checked(&File::from(file).metadata()?, size).map(Some),
        Err(rustix::io::Errno::NOENT) => Ok(None),
        Err(error) => Err(error.into()),
    }
}

fn move_file(from: &Directory, old: &str, to: &Directory, new: &str) -> io::Result<()> {
    rustix::fs::renameat_with(
        from.descriptor(),
        old,
        to.descriptor(),
        new,
        RenameFlags::NOREPLACE,
    )?;
    to.descriptor().sync_all()?;
    from.descriptor().sync_all()
}
