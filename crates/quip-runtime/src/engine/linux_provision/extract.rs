use super::{
    ProvisionError,
    pins::{Format, Member, Package},
};
use flate2::read::GzDecoder;
use quip_models::download::DownloadCancellation;
use sha2::{Digest, Sha256};
use std::{
    collections::BTreeSet,
    fs::{File, OpenOptions},
    io::{self, BufReader, Read, Write},
    os::unix::fs::OpenOptionsExt,
    path::Path,
};

const MAX_ARCHIVE_ENTRIES: usize = 2048;
const MAX_TAR_BYTES: u64 = 2 << 30;
const XZ_MEMORY_KIB: u32 = 128 << 10;

pub(super) fn unpack(
    package: &Package,
    assets: &Path,
    app: &Path,
    cancel: &DownloadCancellation,
) -> Result<(), ProvisionError> {
    let source = File::from(
        rustix::fs::open(
            assets.join(&package.cache_name),
            rustix::fs::OFlags::RDONLY
                | rustix::fs::OFlags::NOFOLLOW
                | rustix::fs::OFlags::NONBLOCK,
            rustix::fs::Mode::empty(),
        )
        .map_err(io::Error::from)?,
    );
    let metadata = source.metadata()?;
    if !metadata.is_file() || metadata.len() != package.bytes {
        return Err(ProvisionError::Invalid(
            "CUDA archive changed after download",
        ));
    }
    let input = BufReader::new(source);
    match package.kind {
        Format::Oci | Format::Release => unpack_tar(GzDecoder::new(input), package, app, cancel),
        Format::File => copy_member(input, &package.members[0], app, cancel),
        Format::Deb => {
            let mut deb = ar::Archive::new(input);
            while let Some(entry) = deb.next_entry() {
                let entry = entry?;
                if entry.header().identifier() == b"data.tar.xz" {
                    let data = lzma_rust2::XzReader::new_mem_limit(entry, false, XZ_MEMORY_KIB);
                    return unpack_tar(data, package, app, cancel);
                }
            }
            Err(ProvisionError::Invalid("missing CUDA Debian data archive"))
        }
    }
}

fn unpack_tar(
    reader: impl Read,
    package: &Package,
    app: &Path,
    cancel: &DownloadCancellation,
) -> Result<(), ProvisionError> {
    let mut archive = tar::Archive::new(reader.take(MAX_TAR_BYTES));
    let mut found = BTreeSet::new();
    for (index, entry) in archive.entries()?.enumerate() {
        super::check_cancelled(cancel)?;
        if index >= MAX_ARCHIVE_ENTRIES {
            return Err(ProvisionError::Invalid("too many CUDA archive members"));
        }
        let entry = entry?;
        // Archive paths and symlinks never choose a filesystem destination.
        // Install only the exact regular members pinned for this package.
        let path = entry.path()?;
        let path = path.strip_prefix(".").unwrap_or(&path);
        if let Some(member) = package
            .members
            .iter()
            .find(|m| Path::new(&m.member) == path)
        {
            if !entry.header().entry_type().is_file()
                || entry.size() != member.bytes
                || !found.insert(&member.name)
            {
                return Err(ProvisionError::Invalid(
                    "invalid or duplicate CUDA archive member",
                ));
            }
            copy_member(entry, member, app, cancel)?;
        }
    }
    if found.len() != package.members.len() {
        return Err(ProvisionError::Invalid(
            "missing pinned CUDA archive member",
        ));
    }
    super::check_cancelled(cancel)
}

fn copy_member(
    mut reader: impl Read,
    member: &Member,
    app: &Path,
    cancel: &DownloadCancellation,
) -> Result<(), ProvisionError> {
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(if member.name == "llama-server" {
            0o700
        } else {
            0o600
        })
        .open(app.join(&member.name))?;
    let mut hash = Sha256::new();
    let mut buffer = vec![0; 128 * 1024];
    let mut total = 0;
    loop {
        super::check_cancelled(cancel)?;
        let count = reader.read(&mut buffer)?;
        if count == 0 {
            break;
        }
        total += count as u64;
        if total > member.bytes {
            return Err(ProvisionError::Invalid(
                "expanded CUDA file exceeds its pinned size",
            ));
        }
        hash.update(&buffer[..count]);
        file.write_all(&buffer[..count])?;
    }
    if total != member.bytes || super::pins::hex(&hash.finalize()) != member.sha256 {
        return Err(ProvisionError::Invalid(
            "expanded CUDA file differs from its pin",
        ));
    }
    file.sync_all()?;
    Ok(())
}
