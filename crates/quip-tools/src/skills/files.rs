use super::{DiscoveryLimits, Invocation, LoadedSkill, SkillDescriptor, SkillError, metadata};
use sha2::{Digest, Sha256};
use std::{
    fs::{self, File, Metadata, OpenOptions},
    io::{BufReader, Read},
    os::unix::fs::{MetadataExt, OpenOptionsExt},
    path::Path,
};

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Fingerprint {
    device: u64,
    inode: u64,
    length: u64,
    modified: (i64, i64),
    changed: (i64, i64),
}

impl Fingerprint {
    pub fn new(meta: &Metadata) -> Self {
        Self {
            device: meta.dev(),
            inode: meta.ino(),
            length: meta.len(),
            modified: (meta.mtime(), meta.mtime_nsec()),
            changed: (meta.ctime(), meta.ctime_nsec()),
        }
    }
}

pub(super) fn open(path: &Path) -> Result<File, SkillError> {
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(rustix::fs::OFlags::NONBLOCK.bits() as i32)
        .open(path)?;
    if !file.metadata()?.is_file() {
        return Err(SkillError::Invalid("skill source must be a regular file"));
    }
    Ok(file)
}

pub(super) fn digest(bytes: &[u8]) -> String {
    Sha256::digest(bytes)
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

pub(super) fn bounded_read(path: &Path, limit: usize) -> Result<Vec<u8>, SkillError> {
    let file = open(path)?;
    let before = Fingerprint::new(&file.metadata()?);
    if before.length > limit as u64 {
        return Err(SkillError::Limit("skill source exceeds its byte limit"));
    }
    let mut bytes = Vec::new();
    (&file).take(limit as u64 + 1).read_to_end(&mut bytes)?;
    if bytes.len() > limit {
        return Err(SkillError::Limit("skill source exceeds its byte limit"));
    }
    if before != Fingerprint::new(&file.metadata()?) {
        return Err(SkillError::Changed);
    }
    Ok(bytes)
}

/// Whether the files at `first` and `second` hold the same bytes. A file
/// over `limit` bytes, or one that cannot be read or changes while it is
/// read, counts as different.
pub(super) fn same_bytes(first: &Path, second: &Path, limit: usize) -> bool {
    match (bounded_read(first, limit), bounded_read(second, limit)) {
        (Ok(first), Ok(second)) => first == second,
        _ => false,
    }
}

/// Reads the skill file at `path`, whose name, when its frontmatter gives
/// none, is `fallback_name`: the name of the directory discovery found it
/// in, which `None` reports as not UTF-8.
pub(super) fn inspect(
    path: &Path,
    fallback_name: Option<&str>,
    limit: usize,
) -> Result<(metadata::Metadata, Fingerprint, String), SkillError> {
    let file = open(path)?;
    let before = Fingerprint::new(&file.metadata()?);
    let header = metadata::header(&mut BufReader::new(&file), limit)?;
    let metadata = metadata::parse(header.yaml(), fallback_name)?;
    if before != Fingerprint::new(&file.metadata()?) {
        return Err(SkillError::Changed);
    }
    Ok((metadata, before, digest(&header.source)))
}

pub(super) fn load(
    skill: &SkillDescriptor,
    limits: &DiscoveryLimits,
    invocation: Invocation,
) -> Result<LoadedSkill, SkillError> {
    if fs::canonicalize(&skill.origin).map_err(|_| SkillError::Changed)? != skill.path {
        return Err(SkillError::Changed);
    }
    let file = open(&skill.path)?;
    if Fingerprint::new(&file.metadata()?) != skill.fingerprint {
        return Err(SkillError::Changed);
    }
    if skill.fingerprint.length > limits.max_skill_bytes as u64 {
        return Err(SkillError::Limit("skill body exceeds its byte limit"));
    }
    let mut bytes = Vec::new();
    (&file)
        .take(limits.max_skill_bytes as u64 + 1)
        .read_to_end(&mut bytes)?;
    if bytes.len() > limits.max_skill_bytes {
        return Err(SkillError::Limit("skill body exceeds its byte limit"));
    }
    if Fingerprint::new(&file.metadata()?) != skill.fingerprint
        || fs::canonicalize(&skill.origin).map_err(|_| SkillError::Changed)? != skill.path
        || Fingerprint::new(&fs::metadata(&skill.path)?) != skill.fingerprint
    {
        return Err(SkillError::Changed);
    }
    let header = metadata::header(&mut bytes.as_slice(), limits.max_frontmatter_bytes)?;
    if digest(&header.source) != skill.header_digest {
        return Err(SkillError::Changed);
    }
    let sha256 = digest(&bytes);
    let markdown = match String::from_utf8(bytes) {
        Ok(markdown) => markdown,
        // Node's UTF-8 decoder, which the reference agent reads the file
        // with, writes U+FFFD for each invalid sequence where
        // `from_utf8_lossy` does.
        Err(error) if invocation == Invocation::User => {
            String::from_utf8_lossy(error.as_bytes()).into_owned()
        }
        Err(_) => return Err(SkillError::Invalid("skill body is not UTF-8")),
    };
    Ok(LoadedSkill {
        skill: skill.clone(),
        markdown,
        sha256,
    })
}
