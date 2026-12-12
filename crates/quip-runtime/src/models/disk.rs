//! Free space where a model's files go (design section 2.6).

use std::{io, path::Path};

/// Bytes kept free beyond what a download needs: 2 GiB, or 1% of the file
/// system when that is more.
pub(crate) const MIN_MARGIN_BYTES: u64 = 2 << 30;

/// Bytes written between two checks of the free space during a download.
pub(crate) const RECHECK_BYTES: u64 = 1 << 30;

/// The space of the file system that holds a path.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Space {
    /// Bytes this user may still write.
    pub(crate) free: u64,
    /// The file system's size.
    pub(crate) total: u64,
}

impl Space {
    /// The margin a download keeps free on this file system.
    pub(crate) fn margin(self) -> u64 {
        MIN_MARGIN_BYTES.max(self.total / 100)
    }
}

/// Reads free space. Tests fake it.
pub(crate) trait DiskSpace: Send + Sync + 'static {
    fn space(&self, path: &Path) -> io::Result<Space>;
}

/// `statvfs` of the real file system.
pub(crate) struct SystemDisk;

impl DiskSpace for SystemDisk {
    fn space(&self, path: &Path) -> io::Result<Space> {
        let stats = rustix::fs::statvfs(path)?;
        Ok(Space {
            free: stats.f_frsize.saturating_mul(stats.f_bavail),
            total: stats.f_frsize.saturating_mul(stats.f_blocks),
        })
    }
}

/// The free space where a model's files go, as a client shows it before it
/// asks the service to install the model.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DownloadSpace {
    /// Bytes this user may still write there.
    pub free_bytes: u64,
    /// Bytes a job keeps free beyond what it writes there.
    pub margin_bytes: u64,
}

/// [`DownloadSpace`] for `directory`, read from the file system that holds
/// it, or its nearest existing parent when it does not exist yet, as before
/// a first install.
pub fn download_space(directory: &Path) -> io::Result<DownloadSpace> {
    let mut path = directory;
    loop {
        match SystemDisk.space(path) {
            Ok(space) => {
                return Ok(DownloadSpace {
                    free_bytes: space.free,
                    margin_bytes: space.margin(),
                });
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                path = path.parent().ok_or(error)?;
            }
            Err(error) => return Err(error),
        }
    }
}

/// What a download still needs beyond the free space, the margin included,
/// or `None` when it fits. A download with nothing left to write fits.
pub(crate) fn shortfall(needed: u64, space: Space) -> Option<Shortfall> {
    if needed == 0 {
        return None;
    }
    let needed = needed.saturating_add(space.margin());
    (space.free < needed).then_some(Shortfall {
        needed,
        free: space.free,
    })
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Shortfall {
    /// What the download still writes plus the margin.
    pub(crate) needed: u64,
    pub(crate) free: u64,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_margin_is_two_gibibytes_or_one_percent() {
        let space = |free, total| Space { free, total };
        assert_eq!(space(0, 10 << 30).margin(), 2 << 30);
        assert_eq!(space(0, 1 << 40).margin(), (1 << 40) / 100);
        assert_eq!(shortfall(1 << 30, space(4 << 30, 100 << 30)), None);
        assert_eq!(shortfall(0, space(0, 100 << 30)), None);
        assert_eq!(
            shortfall(3 << 30, space(4 << 30, 100 << 30)),
            Some(Shortfall {
                needed: 5 << 30,
                free: 4 << 30
            })
        );
        assert!(SystemDisk.space(Path::new("/")).unwrap().total > 0);
    }

    /// A directory that does not exist yet reads its nearest existing
    /// parent's file system, with the same margin a job keeps.
    #[test]
    fn a_missing_directory_reads_its_nearest_parent() {
        let root = tempfile::tempdir().unwrap();
        let missing = root.path().join("not yet").join("qwen4-standard");
        let space = download_space(&missing).unwrap();
        let parent = SystemDisk.space(root.path()).unwrap();
        assert_eq!(space.margin_bytes, parent.margin());
        assert!(space.free_bytes > 0);
        assert!(space.margin_bytes >= MIN_MARGIN_BYTES);
    }
}
