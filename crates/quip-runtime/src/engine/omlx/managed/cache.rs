//! Only the managed SSD caches are disposable. Generation directories next
//! to them contain links to the weights and are never walked here.
use super::{CatalogEntry, MODEL_CATALOG, OmlxError, Release, engine_lease};
use rustix::fs::{AtFlags, Dir, FileType, Mode, OFlags, openat, statat, unlinkat};
use std::{
    fs::{self, File},
    io,
    os::unix::fs::MetadataExt,
    path::{Path, PathBuf},
};

pub(super) fn name(model: &CatalogEntry, release: Release) -> String {
    format!(
        "cache-{}-{}-{}",
        release.version(),
        model.id,
        model.mac_artifact.revision
    )
}

// After setup upgrades the engine, the old cache is still eligible for
// backup exclusion and explicit cleaning. Never share it with the new pin.
fn names() -> impl Iterator<Item = String> {
    [Release::Previous, Release::Current]
        .into_iter()
        .flat_map(|release| {
            MODEL_CATALOG
                .iter()
                .filter(move |model| release.check_model(model).is_ok())
                .map(move |model| name(model, release))
        })
}

const INVALID: OmlxError = OmlxError::Invalid("refusing an unsafe or unrecognized oMLX cache");
const DIRECTORY: OFlags = OFlags::RDONLY
    .union(OFlags::DIRECTORY)
    .union(OFlags::NOFOLLOW)
    .union(OFlags::CLOEXEC);

fn private(path: &Path) -> Result<Option<fs::Metadata>, OmlxError> {
    match path.symlink_metadata() {
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Ok(m)
            if m.is_dir()
                && m.uid() == rustix::process::geteuid().as_raw()
                && m.mode() & 0o077 == 0
                && path.canonicalize()? == path =>
        {
            Ok(Some(m))
        }
        Ok(_) => Err(INVALID),
        Err(e) => Err(e.into()),
    }
}

fn hex(s: &str, len: usize) -> bool {
    s.len() == len && s.bytes().all(|b| b.is_ascii_hexdigit())
}

#[derive(Clone, Copy)]
enum Layout {
    Root,
    Vision,
    Shards,
    Blocks,
    Snapshots(u8),
    Promotions,
    Responses,
}

impl Layout {
    fn child(self, name: &str) -> Result<Self, OmlxError> {
        match (self, name) {
            (Self::Root, "_gdn_sidecars") => Ok(Self::Shards),
            (Self::Root, "_boundary_snapshots") => Ok(Self::Snapshots(0)),
            (Self::Root, "vision_features") => Ok(Self::Vision),
            (Self::Root, "response-state") => Ok(Self::Responses),
            (Self::Root | Self::Vision, bucket) if hex(bucket, 1) => Ok(Self::Blocks),
            (Self::Shards, signature) if hex(signature, 64) => Ok(Self::Blocks),
            (Self::Snapshots(0), "_promote") => Ok(Self::Promotions),
            (Self::Snapshots(depth), _) if depth < 2 => Ok(Self::Snapshots(depth + 1)),
            _ => Err(INVALID),
        }
    }

    fn block(self, name: &str) -> bool {
        let Some(stem) = name.strip_suffix(".safetensors") else {
            return false;
        };
        match self {
            Self::Blocks => {
                hex(stem, 64)
                    || stem
                        .split_once("_tmp_")
                        .is_some_and(|(key, tmp)| hex(key, 64) && hex(tmp, 8))
            }
            Self::Snapshots(1 | 2) => hex(stem, 32) || stem.parse::<u64>().is_ok(),
            Self::Promotions => {
                // Older servers used a single UUID. 0.8.9 includes the
                // process and session that detached the snapshot.
                hex(stem, 32)
                    || stem.split_once('-').is_some_and(|(pid, ids)| {
                        pid.parse::<u32>().is_ok()
                            && ids
                                .split_once('-')
                                .is_some_and(|(session, file)| hex(session, 32) && hex(file, 32))
                    })
            }
            _ => false,
        }
    }
}

// The lease excludes other Quip engines and cleaners. Validate every root
// before deleting anything. Repeat validation on the removal pass and use
// relative operations on open directories so links cannot redirect a walk.
fn walk(dir: &File, layout: Layout, remove: bool) -> Result<(), OmlxError> {
    let root = rustix::fs::fstat(dir).map_err(io::Error::from)?;
    let entries = Dir::read_from(dir)
        .map_err(io::Error::from)?
        .collect::<Result<Vec<_>, _>>()
        .map_err(io::Error::from)?;
    for entry in entries {
        let name = entry.file_name().to_str().map_err(|_| INVALID)?;
        if matches!(name, "." | "..") {
            continue;
        }
        let info = statat(dir, name, AtFlags::SYMLINK_NOFOLLOW).map_err(io::Error::from)?;
        if info.st_uid != root.st_uid || info.st_dev != root.st_dev {
            return Err(INVALID);
        }
        let flags = match FileType::from_raw_mode(info.st_mode) {
            FileType::Directory => {
                let next = layout.child(name)?;
                let child = File::from(
                    openat(dir, name, DIRECTORY, Mode::empty()).map_err(io::Error::from)?,
                );
                let child_info = rustix::fs::fstat(&child).map_err(io::Error::from)?;
                if (child_info.st_dev, child_info.st_ino) != (root.st_dev, info.st_ino) {
                    return Err(INVALID);
                }
                walk(&child, next, remove)?;
                AtFlags::REMOVEDIR
            }
            FileType::RegularFile if info.st_nlink == 1 && layout.block(name) => AtFlags::empty(),
            _ => return Err(INVALID),
        };
        if remove {
            unlinkat(dir, name, flags).map_err(io::Error::from)?;
        }
    }
    Ok(())
}

fn roots(root: &Path) -> Result<Vec<PathBuf>, OmlxError> {
    let Some(parent) = private(root)? else {
        return Ok(Vec::new());
    };
    let mut paths = Vec::new();
    for label in names() {
        let path = root.join(label);
        if let Some(m) = private(&path)? {
            if m.dev() != parent.dev() {
                return Err(INVALID);
            }
            paths.push(path);
        }
    }
    Ok(paths)
}

/// Mark idle caches from older installations even if the next engine
/// launch will use a different default model.
#[cfg(target_os = "macos")]
pub fn exclude_existing_caches(state: &Path) {
    use crate::capacity::host::mac::{cache_is_excluded, exclude_cache_from_backup};
    let root = state.join("managed-omlx");
    let Ok(caches) = roots(&root) else { return };
    if caches.iter().all(|path| cache_is_excluded(path)) || !root.join("engine.lock").is_file() {
        return;
    }
    let Ok(_lease) = engine_lease(&root) else {
        return;
    };
    for path in caches {
        if let Ok(directory) = rustix::fs::open(&path, DIRECTORY, Mode::empty())
            && walk(&directory.into(), Layout::Root, false).is_ok()
        {
            exclude_cache_from_backup(&path);
        }
    }
}

/// Check for catalog caches without starting the daemon or creating state.
pub fn has_cache(state: &Path) -> Result<bool, OmlxError> {
    Ok(!roots(&state.join("managed-omlx"))?.is_empty())
}

/// A missing socket alone does not exclude a starting or stopping daemon.
/// Keep the state lock and its validated binding through the entire walk.
pub fn clean_offline_cache(paths: &crate::RuntimePaths) -> crate::Result<()> {
    let guard =
        crate::StateGuard::offline(paths, "Quip is changing state. Retry quip clean when idle.")?;
    clean_cache(&guard.paths.state).map_err(super::engine_error)?;
    Ok(())
}

fn same(dir: &File, expected: &fs::Metadata) -> Result<(), OmlxError> {
    let found = dir.metadata()?;
    if (
        expected.dev(),
        expected.ino(),
        expected.uid(),
        expected.mode(),
    ) != (found.dev(), found.ino(), found.uid(), found.mode())
    {
        return Err(INVALID);
    }
    Ok(())
}

/// Clear the pinned oMLX caches while the managed server is absent. A live
/// engine owns the same lock even when it is between model requests.
pub(crate) fn clean_cache(state: &Path) -> Result<usize, OmlxError> {
    let root = state.join("managed-omlx");
    let Some(expected) = private(&root)? else {
        return Ok(0);
    };
    let parent =
        File::from(rustix::fs::open(&root, DIRECTORY, Mode::empty()).map_err(io::Error::from)?);
    same(&parent, &expected)?;
    if !has_cache(state)? {
        return Ok(0);
    }
    // A managed cache is always created after acquiring the process lock.
    let lock = root.join("engine.lock").symlink_metadata()?;
    if !lock.is_file() {
        return Err(INVALID);
    }
    let lease = engine_lease(&root)?;
    same(&lease, &lock)?;
    same(&parent, &private(&root)?.ok_or(INVALID)?)?;
    let mut verified = Vec::new();
    for label in names() {
        let path = root.join(&label);
        let Some(m) = private(&path)? else { continue };
        if m.dev() != expected.dev() {
            return Err(INVALID);
        }
        let dir = File::from(
            openat(&parent, label.as_str(), DIRECTORY, Mode::empty()).map_err(io::Error::from)?,
        );
        same(&dir, &m)?;
        walk(&dir, Layout::Root, false)?;
        verified.push((dir, label, path));
    }
    for (dir, label, path) in &verified {
        same(&parent, &private(&root)?.ok_or(INVALID)?)?;
        same(dir, &private(path)?.ok_or(INVALID)?)?;
        walk(dir, Layout::Root, true)?;
        same(dir, &private(path)?.ok_or(INVALID)?)?;
        unlinkat(&parent, label.as_str(), AtFlags::REMOVEDIR).map_err(io::Error::from)?;
    }
    Ok(verified.len())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::omlx::managed::owned_directory;
    use std::os::unix::fs::symlink;

    #[test]
    fn cache_clean_handles_both_releases_and_leaves_the_engine_and_weights_intact() {
        let tmp = tempfile::tempdir().unwrap();
        let state = tmp.path().canonicalize().unwrap();
        assert_eq!(clean_cache(&state).unwrap(), 0);
        let root = state.join("managed-omlx");
        assert!(!root.exists());
        owned_directory(&root).unwrap();
        let lease = engine_lease(&root).unwrap();
        let weights = state.join("models");
        fs::create_dir(&weights).unwrap();
        fs::write(weights.join("model.safetensors"), b"weights").unwrap();
        let link = root.join("generation-1/models");
        fs::create_dir_all(&link).unwrap();
        symlink(&weights, link.join("fixture-instance-1")).unwrap();
        let untouched = root.join("cache-other");
        fs::create_dir(&untouched).unwrap();
        for model in MODEL_CATALOG {
            let cache = root.join(name(model, Release::Current));
            owned_directory(&cache).unwrap();
            for dir in ["_boundary_snapshots", "response-state", "vision_features"] {
                fs::create_dir(cache.join(dir)).unwrap();
            }
            let promotions = cache.join("_boundary_snapshots/_promote");
            fs::create_dir(&promotions).unwrap();
            let key = "f".repeat(32);
            fs::write(
                promotions.join(format!("123-{key}-{key}.safetensors")),
                b"cache",
            )
            .unwrap();
            for shard in [
                "a".to_string(),
                format!("_gdn_sidecars/{}", "1".repeat(64)),
                "vision_features/a".to_owned(),
            ] {
                let bucket = cache.join(shard);
                fs::create_dir_all(&bucket).unwrap();
                fs::write(
                    bucket.join(format!("{}.safetensors", "a".repeat(64))),
                    b"cache",
                )
                .unwrap();
            }
        }
        let previous = root.join(name(&MODEL_CATALOG[0], Release::Previous));
        owned_directory(&previous).unwrap();
        assert!(matches!(
            clean_cache(&state),
            Err(OmlxError::PreviousEngineAlive)
        ));
        drop(lease);
        assert_eq!(clean_cache(&state).unwrap(), MODEL_CATALOG.len() + 1);
        assert!(!previous.exists());
        assert_eq!(clean_cache(&state).unwrap(), 0);
        assert!(untouched.is_dir());
        assert!(root.join("engine.lock").is_file());
        assert_eq!(
            fs::read(link.join("fixture-instance-1/model.safetensors")).unwrap(),
            b"weights"
        );
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn upgrade_marks_only_the_recognized_idle_inference_cache() {
        use crate::capacity::host::mac::cache_is_excluded;
        let tmp = tempfile::tempdir().unwrap();
        let state = tmp.path().canonicalize().unwrap();
        let root = state.join("managed-omlx");
        owned_directory(&root).unwrap();
        let lease = engine_lease(&root).unwrap();
        let cache = root.join(name(&MODEL_CATALOG[0], Release::Current));
        owned_directory(&cache).unwrap();
        exclude_existing_caches(&state);
        assert!(!cache_is_excluded(&cache));
        drop(lease);
        exclude_existing_caches(&state);
        assert!(cache_is_excluded(&cache));
        assert!(!cache_is_excluded(&root));
        assert!(!cache_is_excluded(&state));
    }

    #[test]
    fn cache_clean_validates_every_root_before_unlinking_any_blocks() {
        let tmp = tempfile::tempdir().unwrap();
        let state = tmp.path().canonicalize().unwrap();
        let root = state.join("managed-omlx");
        owned_directory(&root).unwrap();
        drop(engine_lease(&root).unwrap());
        let first = root.join(name(&MODEL_CATALOG[0], Release::Current));
        let second = root.join(name(&MODEL_CATALOG[1], Release::Current));
        owned_directory(&first).unwrap();
        fs::create_dir(first.join("b")).unwrap();
        let block = first
            .join("b")
            .join(format!("{}.safetensors", "b".repeat(64)));
        fs::write(&block, b"cache").unwrap();
        symlink(&first, &second).unwrap();
        assert!(clean_cache(&state).is_err());
        fs::remove_file(&second).unwrap();
        owned_directory(&second).unwrap();
        symlink(&first, second.join("a")).unwrap();
        assert!(clean_cache(&state).is_err());
        fs::remove_file(second.join("a")).unwrap();
        fs::write(second.join("model.safetensors"), b"preserve").unwrap();
        assert!(clean_cache(&state).is_err());
        assert_eq!(
            fs::read(second.join("model.safetensors")).unwrap(),
            b"preserve"
        );
        fs::remove_file(second.join("model.safetensors")).unwrap();
        fs::hard_link(&block, state.join("saved")).unwrap();
        assert!(clean_cache(&state).is_err());
        assert_eq!(fs::read(&block).unwrap(), b"cache");
    }
}
