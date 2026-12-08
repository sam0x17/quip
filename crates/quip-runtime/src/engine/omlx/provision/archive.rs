use super::{ProvisionError, check_cancelled};
use flate2::read::GzDecoder;
use quip_models::download::DownloadCancellation;
use std::{
    fs::{self, File},
    path::{Component, Path},
};

const MAX_ENTRIES: usize = 40_000;
const MAX_UNPACKED_BYTES: u64 = 512 * 1024 * 1024;

/// Expand a verified upstream archive into a new private directory.
pub(super) async fn unpack(
    archive: &Path,
    destination: &Path,
    cancellation: &DownloadCancellation,
) -> Result<(), ProvisionError> {
    let archive = archive.to_path_buf();
    let destination = destination.to_path_buf();
    let cancellation = cancellation.clone();
    tokio::task::spawn_blocking(move || unpack_blocking(&archive, &destination, &cancellation))
        .await
        .map_err(|_| ProvisionError::Invalid("oMLX archive worker stopped unexpectedly"))?
}

fn unpack_blocking(
    source: &Path,
    destination: &Path,
    cancellation: &DownloadCancellation,
) -> Result<(), ProvisionError> {
    let mut archive = tar::Archive::new(GzDecoder::new(File::open(source)?));
    let mut total_bytes = 0_u64;
    for (count, entry) in archive.entries()?.enumerate() {
        check_cancelled(cancellation)?;
        let mut entry = entry?;
        total_bytes = total_bytes.saturating_add(entry.size());
        if count >= MAX_ENTRIES || total_bytes > MAX_UNPACKED_BYTES {
            return Err(ProvisionError::Invalid(
                "oMLX archive exceeds extraction bounds",
            ));
        }
        let entry_type = entry.header().entry_type();
        // Git's commit archives start with a global PAX metadata record.
        if entry_type.is_pax_global_extensions() {
            continue;
        }
        if !entry_type.is_file() && !entry_type.is_dir() && !entry_type.is_symlink() {
            return Err(ProvisionError::Invalid(
                "unsupported oMLX archive entry type",
            ));
        }
        if entry_type.is_symlink() {
            let path = entry.path()?;
            let target = entry.link_name()?.ok_or(ProvisionError::Invalid(
                "oMLX archive symlink is missing its target",
            ))?;
            require_local_symlink(&path, &target)?;
        }
        // The tar library also checks that previously extracted symlinks
        // cannot send another entry outside the destination.
        if !entry.unpack_in(destination)? {
            return Err(ProvisionError::Invalid(
                "oMLX archive path escapes its destination",
            ));
        }
    }
    check_cancelled(cancellation)?;
    Ok(())
}

fn require_local_symlink(path: &Path, target: &Path) -> Result<(), ProvisionError> {
    let mut depth = path.parent().map_or(0, |parent| {
        parent
            .components()
            .filter(|p| matches!(p, Component::Normal(_)))
            .count()
    });
    for component in target.components() {
        match component {
            Component::Normal(_) => depth += 1,
            Component::CurDir => {}
            Component::ParentDir if depth > 0 => depth -= 1,
            _ => {
                return Err(ProvisionError::Invalid(
                    "oMLX archive symlink escapes its destination",
                ));
            }
        }
    }
    Ok(())
}

pub(super) fn single_source(directory: &Path) -> Result<std::path::PathBuf, ProvisionError> {
    let entries = fs::read_dir(directory)?.collect::<Result<Vec<_>, _>>()?;
    match entries.as_slice() {
        [entry] if entry.file_type()?.is_dir() && entry.path().join("pyproject.toml").is_file() => {
            Ok(entry.path())
        }
        _ => Err(ProvisionError::Invalid(
            "unexpected oMLX source archive layout",
        )),
    }
}
