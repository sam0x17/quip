//! Real ENOSPC tests on a dedicated volume supplied by the test runner.
//! Never provision or resize a filesystem here.

use crate::dirs::{RuntimeDirs, assert_outside_live_installation};
use rustix::{
    fs::{fstatfs, fstatvfs},
    io::Errno,
    process::geteuid,
};
use std::{
    env,
    fs::{self, File},
    io::Write,
    os::unix::fs::MetadataExt,
    path::{Path, PathBuf},
};

#[cfg(target_os = "linux")]
const ROOT: &str = "/mnt/quip-small";
const BYTES: u64 = 16 * 1024 * 1024;

fn capacity_matches(blocks: u64, block_size: u64) -> bool {
    blocks.checked_mul(block_size) == Some(BYTES)
}

// Require the root of a dedicated tmpfs. Reject multiple views of the
// same device, bind mounts of subdirectories and nested mounts.
#[cfg(target_os = "linux")]
fn isolated_tmpfs(table: &str) -> bool {
    let mut device = None;
    for line in table.lines() {
        let mut fields = line.split_ascii_whitespace();
        let Some(id) = fields.nth(2) else {
            return false;
        };
        let Some(root) = fields.next() else {
            return false;
        };
        let Some(point) = fields.next() else {
            return false;
        };
        if point == ROOT {
            if device.is_some()
                || root != "/"
                || !fields.any(|f| f == "-")
                || fields.next() != Some("tmpfs")
            {
                return false;
            }
            device = Some(id);
        } else if Path::new(point).starts_with(ROOT) {
            return false;
        }
    }
    device.is_some_and(|id| {
        table
            .lines()
            .filter(|line| line.split_ascii_whitespace().nth(2) == Some(id))
            .count()
            == 1
    })
}

#[cfg(target_os = "linux")]
fn check_mount(_root: &Path, directory: &File) -> u64 {
    assert!(isolated_tmpfs(
        &fs::read_to_string("/proc/self/mountinfo").unwrap()
    ));
    let parent = File::open("/mnt").unwrap();
    assert_ne!(
        directory.metadata().unwrap().dev(),
        parent.metadata().unwrap().dev()
    );
    // TMPFS_MAGIC from linux/magic.h.
    assert_eq!(fstatfs(directory).unwrap().f_type, 0x0102_1994);
    let info = fstatvfs(directory).unwrap();
    assert_ne!(info.f_fsid, fstatvfs(parent).unwrap().f_fsid);
    info.f_blocks
}

#[cfg(any(test, target_os = "macos"))]
fn private_image_path(root: &Path) -> bool {
    let Some(name) = root
        .to_str()
        .and_then(|s| s.strip_prefix("/private/tmp/qv-"))
        .and_then(|s| s.strip_suffix("/m/test"))
    else {
        return false;
    };
    name.len() == 8
        && name
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_')
}

#[cfg(target_os = "macos")]
fn check_mount(root: &Path, directory: &File) -> u64 {
    use std::os::{raw::c_char, unix::fs::FileTypeExt};

    // Only the private directory made by check-full-filesystem-macos.py.
    // Check the kernel's mount and backing device on the open descriptor.
    fn field(value: &[c_char]) -> Vec<u8> {
        value
            .iter()
            .take_while(|&&c| c != 0)
            .map(|&c| c as u8)
            .collect()
    }
    let mount = root.parent().unwrap();
    let base = mount.parent().unwrap();
    let owner = fs::metadata(base).unwrap();
    assert_eq!(owner.uid(), geteuid().as_raw());
    assert_eq!(owner.mode() & 0o7777, 0o700);
    let device = env::var("QUIP_TEST_VOLUME_DEVICE").unwrap();
    assert!(
        device
            .strip_prefix("/dev/disk")
            .is_some_and(|id| !id.is_empty() && id.bytes().all(|b| b.is_ascii_digit()))
    );
    let node = fs::symlink_metadata(&device).unwrap();
    assert!(node.file_type().is_block_device());
    let dev = directory.metadata().unwrap().dev();
    assert_eq!(node.rdev(), dev);
    assert_ne!(dev, owner.dev());
    assert_eq!(dev, fs::metadata(mount).unwrap().dev());
    let stat = fstatfs(directory).unwrap();
    assert_eq!(field(&stat.f_fstypename), b"hfs");
    assert_eq!(
        field(&stat.f_mntonname),
        mount.as_os_str().as_encoded_bytes()
    );
    assert_eq!(field(&stat.f_mntfromname), device.as_bytes());
    // The HFS+ catalog and allocation map consume blocks even when empty.
    let info = fstatvfs(directory).unwrap();
    assert_eq!(info.f_bavail, info.f_bfree);
    assert!(info.f_bavail >= info.f_blocks - info.f_blocks / 10);
    info.f_bavail
}

/// A private mount locked for one test, including all of its daemon restarts.
pub struct SmallVolume {
    root: PathBuf,
    directory: File,
    empty_blocks: u64,
}

impl SmallVolume {
    /// Skip only when the runner did not request a real full-volume test.
    /// An unsafe or misconfigured mount is always an error.
    pub fn acquire() -> Option<Self> {
        let Some(path) = env::var_os("QUIP_TEST_SMALL_VOLUME") else {
            assert!(
                env::var_os("QUIP_TEST_REQUIRE_SMALL_VOLUME").is_none_or(|value| value == "0"),
                "QUIP_TEST_SMALL_VOLUME is required"
            );
            eprintln!(
                "Skipping real ENOSPC test. Use the full filesystem check for this platform."
            );
            return None;
        };
        #[cfg(target_os = "linux")]
        assert_eq!(path, ROOT, "unexpected full-volume test location");
        #[cfg(target_os = "macos")]
        assert!(
            private_image_path(Path::new(&path)),
            "unexpected full-volume test location"
        );
        let root = PathBuf::from(path);
        assert_outside_live_installation(&root);
        assert_eq!(fs::canonicalize(&root).unwrap(), root);
        let directory = File::open(&root).unwrap();
        let metadata = directory.metadata().unwrap();
        assert!(metadata.is_dir());
        assert_ne!(metadata.uid(), 0);
        assert_eq!(metadata.uid(), geteuid().as_raw());
        assert_eq!(metadata.mode() & 0o7777, 0o700);
        directory.try_lock().expect("test volume already in use");
        let empty_blocks = check_mount(&root, &directory);
        let volume = Self {
            root,
            directory,
            empty_blocks,
        };
        volume.assert_empty();
        Some(volume)
    }

    /// Start each scenario with the whole mount to itself.
    pub fn dirs(&self, prefix: &str) -> RuntimeDirs {
        self.assert_empty();
        let dirs = RuntimeDirs::on(&self.root, prefix);
        assert_eq!(
            fs::metadata(dirs.path()).unwrap().dev(),
            self.directory.metadata().unwrap().dev()
        );
        dirs
    }

    /// Check both directory entries and space held by unlinked files.
    pub fn assert_empty(&self) {
        assert_eq!(
            self.directory.metadata().unwrap().dev(),
            fs::metadata(&self.root).unwrap().dev()
        );
        assert!(
            fs::read_dir(&self.root).unwrap().next().is_none(),
            "test volume not empty"
        );
        let info = fstatvfs(&self.directory).unwrap();
        assert!(capacity_matches(info.f_blocks, info.f_frsize));
        assert_eq!(info.f_bavail, self.empty_blocks);
    }

    /// A reaped process can still have deferred file releases in the kernel.
    /// Require every block back before reusing or handing back this mount.
    pub async fn wait_for_cleanup(&self) {
        crate::bounded::eventually(
            "full-volume fixture to release all blocks",
            crate::bounded::DEFAULT,
            || {
                let info = fstatvfs(&self.directory).unwrap();
                info.f_bavail == self.empty_blocks
            },
        )
        .await;
        self.assert_empty();
    }

    /// Hold all remaining blocks in an unnamed file. Even a bad mount
    /// report cannot turn this into an unbounded write.
    pub fn fill(&self) -> Ballast<'_> {
        let mut file = tempfile::tempfile_in(&self.root).unwrap();
        assert_eq!(
            file.metadata().unwrap().dev(),
            self.directory.metadata().unwrap().dev()
        );
        let info = fstatvfs(&file).unwrap();
        assert_eq!(info.f_fsid, fstatvfs(&self.directory).unwrap().f_fsid);
        assert!(capacity_matches(info.f_blocks, info.f_frsize));
        // HFS+ may refuse a whole write that would straddle the end
        // of the volume. Request one allocation block at a time there.
        #[cfg(target_os = "macos")]
        let chunk = vec![0xa5; usize::try_from(info.f_frsize).unwrap()];
        #[cfg(target_os = "linux")]
        let chunk = [0xa5; 64 * 1024];
        for _ in 0..BYTES / chunk.len() as u64 {
            if let Err(error) = file.write_all(&chunk) {
                assert_eq!(
                    error.raw_os_error(),
                    Some(Errno::NOSPC.raw_os_error()),
                    "{error}"
                );
                assert!(file.metadata().unwrap().len() > 0);
                let ballast = Ballast { file, volume: self };
                ballast.assert_full();
                return ballast;
            }
        }
        panic!("test volume exceeded its capacity");
    }
}

/// The kernel releases the file on close, including during unwinding.
#[must_use]
pub struct Ballast<'a> {
    file: File,
    volume: &'a SmallVolume,
}

impl Ballast<'_> {
    /// Require zero spare blocks at each fault boundary.
    pub fn assert_full(&self) {
        assert_eq!(fstatvfs(&self.volume.directory).unwrap().f_bfree, 0);
    }

    /// Release the file before retrying failed operations.
    pub fn release(self) {
        drop(self.file);
        assert!(fstatvfs(&self.volume.directory).unwrap().f_bavail > 0);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_fixed_capacity_is_accepted_even_if_block_counts_overflow() {
        assert!(capacity_matches(4096, 4096));
        assert!(capacity_matches(256, 65536));
        assert!(!capacity_matches(0, 4096));
        assert!(!capacity_matches(16, 4096));
        assert!(!capacity_matches(4097, 4096));
        assert!(!capacity_matches((1 << 52) + 4096, 4096));
    }

    #[test]
    fn only_a_private_image_test_directory_is_eligible_on_mac() {
        assert!(private_image_path(Path::new(
            "/private/tmp/qv-abcd9_qx/m/test"
        )));
        for path in [
            "/tmp/qv-abcd9_qx/m/test",
            "/private/tmp/qv-abcd9_qx/m",
            "/private/tmp/qv-abcd9_qx/m/./test",
            "/private/tmp/qv-abcd9_qx/m/test/other",
            "/private/tmp/qv-ab/../qx/m/test",
            "/private/tmp/qv-ab/m/test",
        ] {
            assert!(!private_image_path(Path::new(path)));
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn rejects_shared_or_unrelated_mounts() {
        let row = "11 10 0:42 / /mnt/quip-small rw - tmpfs tmpfs rw";
        assert!(isolated_tmpfs(row));
        for other in [
            row.replace("tmpfs", "ext4"),
            row.replace(" / ", " /folder "),
            row.replace(ROOT, "/mnt/quip-tiny"),
            format!("{row}\n{row}"),
            format!("{row}\n12 10 0:42 / /alias rw - tmpfs tmpfs rw"),
            format!("{row}\n13 11 0:43 / /mnt/quip-small/nested rw - tmpfs tmpfs rw"),
        ] {
            assert!(!isolated_tmpfs(&other));
        }
    }
}
