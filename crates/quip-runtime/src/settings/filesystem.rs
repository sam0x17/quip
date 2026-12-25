use super::{SettingsError, SettingsResult};
use rustix::fs::{AtFlags, Mode, OFlags};
use std::{
    fs::{self, File, Metadata},
    io::{self, Read, Seek, SeekFrom, Write},
    os::unix::fs::MetadataExt,
    path::{Component, Path, PathBuf},
    time::SystemTime,
};

const LOCK_OWNER: &[u8] = b"strapon settings lock v1\n";
const PRIVATE_MODE: Mode = Mode::from_bits_retain(0o600);
const DIRECTORY_MODE: Mode = Mode::from_bits_retain(0o700);
const READ_FLAGS: OFlags = OFlags::RDONLY
    .union(OFlags::CLOEXEC)
    .union(OFlags::NOFOLLOW)
    .union(OFlags::NONBLOCK);

#[cfg(test)]
std::thread_local! {
    /// Let a publisher continue only once a real settings save has hit its lock.
    pub(crate) static SAVE_WAITING: std::cell::Cell<Option<std::sync::mpsc::Sender<()>>> =
        const { std::cell::Cell::new(None) };
}

/// The metadata that changes whenever a private file's bytes may have
/// changed: an atomic replacement changes the inode, and an in-place write
/// changes the size or a timestamp.
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Deserialize, serde::Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct FileKey {
    pub(crate) dev: u64,
    pub(crate) ino: u64,
    pub(crate) size: u64,
    /// Seconds and nanoseconds since the Unix epoch.
    pub(crate) mtime: (i64, i64),
    pub(crate) ctime: (i64, i64),
}

impl FileKey {
    fn of(metadata: &Metadata) -> Self {
        Self {
            dev: metadata.dev(),
            ino: metadata.ino(),
            size: metadata.len(),
            mtime: (metadata.mtime(), metadata.mtime_nsec()),
            ctime: (metadata.ctime(), metadata.ctime_nsec()),
        }
    }
}

/// An exclusive `flock` on a lock file in a [`Directory`], released when
/// dropped.
pub(crate) struct Lock(File);

impl Lock {
    #[cfg(test)]
    pub(crate) fn file(&self) -> &File {
        &self.0
    }
}

impl Drop for Lock {
    fn drop(&mut self) {
        // Unlock before closing. While another thread starts a process
        // (posix_spawn, or fork until exec), the child holds a copy of every
        // open file description, close-on-exec ones included, so a close
        // alone could leave the lock held for a moment.
        let _ = fs2::FileExt::unlock(&self.0);
    }
}

/// All children are accessed relative to this descriptor, including renames.
pub(crate) struct Directory {
    file: File,
    path: PathBuf,
}

impl Directory {
    pub(crate) fn open(path: &Path) -> SettingsResult<Option<Self>> {
        let file = match rustix::fs::open(path, READ_FLAGS | OFlags::DIRECTORY, Mode::empty()) {
            Ok(fd) => File::from(fd),
            Err(rustix::io::Errno::NOENT) => return Ok(None),
            Err(error) => return Err(io::Error::from(error).into()),
        };
        Self::from_file(path, file).map(Some)
    }

    pub(crate) fn create(path: &Path) -> SettingsResult<Self> {
        if let Some(directory) = Self::open(path)? {
            if let Some(parent) = directory.path.parent() {
                File::open(parent)?.sync_all()?;
            }
            return Ok(directory);
        }
        let mut missing = Vec::new();
        let mut ancestor = path;
        loop {
            match fs::symlink_metadata(ancestor) {
                Ok(_) => break,
                Err(error) if error.kind() == io::ErrorKind::NotFound => {
                    let name = ancestor.file_name().ok_or(SettingsError::Invalid(
                        "configuration directory has no usable parent",
                    ))?;
                    missing.push(name.to_owned());
                    ancestor = ancestor.parent().ok_or(SettingsError::Invalid(
                        "configuration directory has no usable parent",
                    ))?;
                }
                Err(error) => return Err(error.into()),
            }
        }
        // Existing ancestors may be shared, such as /tmp. Only new directories
        // and the final configuration directory must be private.
        let canonical_ancestor = fs::canonicalize(ancestor)?;
        // Retry the parent's barrier if an earlier initializer created this
        // ancestor but stopped before persisting its directory entry.
        if let Some(parent) = canonical_ancestor.parent() {
            File::open(parent)?.sync_all()?;
        }
        let mut parent = File::from(
            rustix::fs::open(
                &canonical_ancestor,
                READ_FLAGS | OFlags::DIRECTORY,
                Mode::empty(),
            )
            .map_err(io::Error::from)?,
        );
        for name in missing.into_iter().rev() {
            match rustix::fs::mkdirat(&parent, &name, DIRECTORY_MODE) {
                Ok(()) | Err(rustix::io::Errno::EXIST) => {}
                Err(error) => return Err(io::Error::from(error).into()),
            }
            let child = File::from(
                rustix::fs::openat(
                    &parent,
                    &name,
                    READ_FLAGS | OFlags::DIRECTORY,
                    Mode::empty(),
                )
                .map_err(io::Error::from)?,
            );
            check_private(&child.metadata()?, true)?;
            parent.sync_all()?;
            parent = child;
        }
        Self::from_file(path, parent)
    }

    fn from_file(path: &Path, file: File) -> SettingsResult<Self> {
        let metadata = file.metadata()?;
        check_private(&metadata, true)?;
        let canonical = fs::canonicalize(path)?;
        if !same_inode(&metadata, &fs::symlink_metadata(&canonical)?) {
            return Err(SettingsError::Conflict);
        }
        Ok(Self {
            file,
            path: canonical,
        })
    }

    /// The pinned descriptor for operations spanning two directories.
    #[cfg(feature = "server")]
    pub(crate) fn descriptor(&self) -> &File {
        &self.file
    }

    pub(crate) fn path(&self) -> &Path {
        &self.path
    }

    /// Pin one private child of a pinned directory. Reopening a joined path
    /// would allow an intermediate symlink to redirect the next operation.
    pub(crate) fn child(&self, name: &str, create: bool) -> SettingsResult<Option<Self>> {
        check_name(name)?;
        if name.contains('/') {
            return Err(SettingsError::Invalid("invalid private directory name"));
        }
        self.check()?;
        if create {
            match rustix::fs::mkdirat(&self.file, name, DIRECTORY_MODE) {
                Ok(()) | Err(rustix::io::Errno::EXIST) => {}
                Err(error) => return Err(io::Error::from(error).into()),
            }
        }
        let child = match rustix::fs::openat(
            &self.file,
            name,
            READ_FLAGS | OFlags::DIRECTORY,
            Mode::empty(),
        ) {
            Ok(fd) => Self::from_file(&self.path.join(name), File::from(fd))?,
            Err(rustix::io::Errno::NOENT) if !create => return Ok(None),
            Err(error) => return Err(io::Error::from(error).into()),
        };
        self.check()?;
        if create {
            self.file.sync_all()?;
        }
        Ok(Some(child))
    }

    /// When a file in the directory was last created, removed or renamed.
    pub(crate) fn modified(&self) -> SettingsResult<SystemTime> {
        Ok(self.file.metadata()?.modified()?)
    }

    fn check(&self) -> SettingsResult<()> {
        let metadata = self.file.metadata()?;
        check_private(&metadata, true)?;
        let current = fs::symlink_metadata(&self.path)?;
        if !current.is_dir() || !same_inode(&metadata, &current) {
            return Err(SettingsError::Conflict);
        }
        Ok(())
    }

    pub(crate) fn read(&self, name: &str, max: usize) -> SettingsResult<Option<Vec<u8>>> {
        check_name(name)?;
        // A writer can atomically replace the opened file before we read it.
        // Reopen the name through the same directory for a current snapshot.
        for remaining in (0..=3).rev() {
            self.check()?;
            let file = match rustix::fs::openat(&self.file, name, READ_FLAGS, Mode::empty()) {
                Ok(fd) => File::from(fd),
                Err(rustix::io::Errno::NOENT) => return Ok(None),
                Err(error) => return Err(io::Error::from(error).into()),
            };
            match read_private(file, max) {
                Err(SettingsError::Conflict) if remaining > 0 => continue,
                result => return result.map(Some),
            }
        }
        Err(SettingsError::Conflict)
    }

    /// Opens `name` once and reads it unless `reuse` accepts its metadata.
    /// Returns `None` when the file is absent, and the key with no bytes when
    /// `reuse` accepted it. The key always describes the returned bytes.
    pub(crate) fn read_unless(
        &self,
        name: &str,
        max: usize,
        reuse: impl Fn(&FileKey) -> bool,
    ) -> SettingsResult<Option<(FileKey, Option<Vec<u8>>)>> {
        check_name(name)?;
        for remaining in (0..=3).rev() {
            self.check()?;
            let file = match rustix::fs::openat(&self.file, name, READ_FLAGS, Mode::empty()) {
                Ok(fd) => File::from(fd),
                Err(rustix::io::Errno::NOENT) => return Ok(None),
                Err(error) => return Err(io::Error::from(error).into()),
            };
            let metadata = file.metadata()?;
            check_private(&metadata, false)?;
            let key = FileKey::of(&metadata);
            if reuse(&key) {
                return Ok(Some((key, None)));
            }
            match read_private_keyed(file, max) {
                Err(SettingsError::Conflict) if remaining > 0 => continue,
                result => return result.map(|(bytes, key)| Some((key, Some(bytes)))),
            }
        }
        Err(SettingsError::Conflict)
    }

    /// Take the lock file `name` exclusively, waiting while another holds
    /// it. The lock lasts until the returned [`Lock`] is dropped. It blocks
    /// until the lock is free, so the daemon takes it on a blocking thread.
    pub(crate) fn lock(&self, name: &str) -> SettingsResult<Lock> {
        #[cfg(test)]
        if name == super::store::SETTINGS_LOCK
            && let Some(waiting) = SAVE_WAITING.take()
        {
            return self.lock_with(name, |file| {
                assert_eq!(
                    fs2::FileExt::try_lock_exclusive(file).unwrap_err().kind(),
                    io::ErrorKind::WouldBlock
                );
                waiting.send(()).unwrap();
                fs2::FileExt::lock_exclusive(file)
            });
        }
        self.lock_with(name, fs2::FileExt::lock_exclusive)
    }

    /// Take the lock file `name` exclusively, or fail with
    /// [`io::ErrorKind::WouldBlock`] while another holds it.
    pub(crate) fn try_lock(&self, name: &str) -> SettingsResult<Lock> {
        self.lock_with(name, fs2::FileExt::try_lock_exclusive)
    }

    fn lock_with(
        &self,
        name: &str,
        acquire: impl FnOnce(&File) -> io::Result<()>,
    ) -> SettingsResult<Lock> {
        self.check()?;
        check_name(name)?;
        let file = File::from(
            rustix::fs::openat(
                &self.file,
                name,
                OFlags::RDWR
                    | OFlags::CREATE
                    | OFlags::NOFOLLOW
                    | OFlags::NONBLOCK
                    | OFlags::CLOEXEC,
                PRIVATE_MODE,
            )
            .map_err(io::Error::from)?,
        );
        check_private(&file.metadata()?, false)?;
        acquire(&file)?;
        // Every return from here on, an error too, unlocks the file.
        let mut lock = Lock(file);
        let file = &mut lock.0;
        self.check()?;
        let current = File::from(
            rustix::fs::openat(&self.file, name, READ_FLAGS, Mode::empty())
                .map_err(io::Error::from)?,
        );
        if !same_inode(&file.metadata()?, &current.metadata()?) {
            return Err(SettingsError::Conflict);
        }
        let marker = read_private(file.try_clone()?, LOCK_OWNER.len())?;
        if !LOCK_OWNER.starts_with(&marker) {
            return Err(SettingsError::Invalid(
                "settings lock has an unknown ownership marker",
            ));
        }
        if marker != LOCK_OWNER {
            file.seek(SeekFrom::Start(0))?;
            file.write_all(LOCK_OWNER)?;
            file.set_len(LOCK_OWNER.len() as u64)?;
        }
        // Retry both barriers after an interrupted partial or complete write.
        file.sync_all()?;
        self.file.sync_all()?;
        Ok(lock)
    }

    pub(crate) fn write(
        &self,
        name: &str,
        bytes: &[u8],
        before_rename: impl FnOnce() -> SettingsResult<()>,
    ) -> SettingsResult<()> {
        self.write_with_sync(name, bytes, before_rename, File::sync_all)
    }

    pub(crate) fn remove(
        &self,
        name: &str,
        before_unlink: impl FnOnce() -> SettingsResult<()>,
    ) -> SettingsResult<()> {
        self.check()?;
        check_name(name)?;
        before_unlink()?;
        rustix::fs::unlinkat(&self.file, name, AtFlags::empty()).map_err(io::Error::from)?;
        self.file.sync_all()?;
        Ok(())
    }

    fn write_with_sync(
        &self,
        name: &str,
        bytes: &[u8],
        before_rename: impl FnOnce() -> SettingsResult<()>,
        sync_directory: impl FnOnce(&File) -> io::Result<()>,
    ) -> SettingsResult<()> {
        self.check()?;
        check_name(name)?;
        let temporary = format!(".{name}.{}.tmp", quip_types::CommandId::new());
        let mut file = File::from(
            rustix::fs::openat(
                &self.file,
                temporary.as_str(),
                OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::CLOEXEC | OFlags::NOFOLLOW,
                PRIVATE_MODE,
            )
            .map_err(io::Error::from)?,
        );
        let result = (|| {
            file.write_all(bytes)?;
            file.sync_all()?;
            self.check()?;
            before_rename()?;
            if let Some(error) = quip_types::fault::io(
                "settings.write.before_rename",
                Some(name),
                Some(self.path()),
            ) {
                return Err(error.into());
            }
            rustix::fs::renameat(&self.file, temporary.as_str(), &self.file, name)
                .map_err(io::Error::from)?;
            if let Some(error) =
                quip_types::fault::io("settings.write.after_rename", Some(name), Some(self.path()))
            {
                return Err(error.into());
            }
            // Failure here is an ambiguous durability outcome: the new bytes
            // are already visible. Callers must reload before retrying.
            sync_directory(&self.file)?;
            Ok(())
        })();
        if result.is_err() {
            let _ = rustix::fs::unlinkat(&self.file, temporary.as_str(), AtFlags::empty());
        }
        result
    }
}

fn check_name(name: &str) -> SettingsResult<()> {
    let mut components = Path::new(name).components();
    if !matches!(components.next(), Some(Component::Normal(_))) || components.next().is_some() {
        return Err(SettingsError::Invalid("invalid private file name"));
    }
    Ok(())
}

fn check_private(metadata: &Metadata, directory: bool) -> SettingsResult<()> {
    if (directory && !metadata.is_dir())
        || (!directory && !metadata.is_file())
        || metadata.uid() != rustix::process::geteuid().as_raw()
        || metadata.mode() & 0o077 != 0
        || (!directory && metadata.nlink() > 1)
    {
        return Err(SettingsError::Invalid(
            "storage must be private and owned by the current user",
        ));
    }
    if !directory && metadata.nlink() == 0 {
        return Err(SettingsError::Conflict);
    }
    Ok(())
}

fn same_inode(first: &Metadata, second: &Metadata) -> bool {
    first.dev() == second.dev() && first.ino() == second.ino()
}

fn same_contents(first: &Metadata, second: &Metadata) -> bool {
    same_inode(first, second)
        && first.len() == second.len()
        && first.mode() == second.mode()
        && first.uid() == second.uid()
        && first.nlink() == second.nlink()
        && first.mtime() == second.mtime()
        && first.mtime_nsec() == second.mtime_nsec()
        && first.ctime() == second.ctime()
        && first.ctime_nsec() == second.ctime_nsec()
}

fn read_private(file: File, max: usize) -> SettingsResult<Vec<u8>> {
    read_private_keyed(file, max).map(|(bytes, _)| bytes)
}

fn read_private_keyed(mut file: File, max: usize) -> SettingsResult<(Vec<u8>, FileKey)> {
    let before = file.metadata()?;
    check_private(&before, false)?;
    if before.len() > max as u64 {
        return Err(SettingsError::Invalid(
            "private file exceeds its byte limit",
        ));
    }
    let mut bytes = Vec::with_capacity(before.len() as usize);
    (&mut file).take(max as u64 + 1).read_to_end(&mut bytes)?;
    let after = file.metadata()?;
    check_private(&after, false)?;
    if bytes.len() > max || bytes.len() as u64 != before.len() || !same_contents(&before, &after) {
        return Err(SettingsError::Conflict);
    }
    Ok((bytes, FileKey::of(&before)))
}

pub(super) fn credential(path: &Path) -> SettingsResult<String> {
    let result = (|| {
        if !path.is_absolute() {
            return Err(SettingsError::Credential(
                "credential file requires an absolute path",
            ));
        }
        let file =
            File::from(rustix::fs::open(path, READ_FLAGS, Mode::empty()).map_err(io::Error::from)?);
        let bytes = read_private(file, 8194)?;
        let mut value = String::from_utf8(bytes)
            .map_err(|_| SettingsError::Credential("credential file is not UTF-8"))?;
        if value.ends_with('\n') {
            value.pop();
            if value.ends_with('\r') {
                value.pop();
            }
        }
        if value.is_empty() || value.len() > 8192 || value.chars().any(char::is_control) {
            return Err(SettingsError::Credential(
                "credential file contains an invalid value",
            ));
        }
        Ok(value)
    })();
    result.map_err(|_| SettingsError::Credential("cannot read a private, bounded credential file"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn replacing_open_settings_reports_a_conflict_and_keeps_a_readable_snapshot() {
        let root = tempfile::tempdir().unwrap();
        let directory = Directory::create(&root.path().join("private")).unwrap();
        let name = "applied-settings.json";
        directory.write(name, b"old", || Ok(())).unwrap();
        let opened = File::open(directory.path().join(name)).unwrap();
        directory.write(name, b"new", || Ok(())).unwrap();

        assert!(matches!(
            read_private(opened, 64),
            Err(SettingsError::Conflict)
        ));
        assert_eq!(directory.read(name, 64).unwrap().unwrap(), b"new");
    }

    #[test]
    fn temporary_write_enospc_keeps_the_previous_document() {
        use quip_types::fault::{Action, Errno, FaultPlan};
        let root = tempfile::tempdir().unwrap();
        let directory = Directory::create(&root.path().join("private")).unwrap();
        let name = "settings.toml";
        directory.write(name, b"old", || Ok(())).unwrap();
        let guard = FaultPlan::new()
            .at(
                "settings.write.before_rename/settings.toml",
                Action::Error(Errno::Enospc),
            )
            .scoped(directory.path())
            .install();
        let result = directory.write(name, b"new", || Ok(()));
        drop(guard);
        assert!(
            matches!(result, Err(SettingsError::Io(error)) if error.kind() == io::ErrorKind::StorageFull)
        );
        assert_eq!(directory.read(name, 64).unwrap().unwrap(), b"old");
        assert_eq!(fs::read_dir(directory.path()).unwrap().count(), 1);
    }

    #[test]
    fn failure_before_rename_retains_original_and_removes_temporary() {
        let root = tempfile::tempdir().unwrap();
        let directory = Directory::create(&root.path().join("private")).unwrap();
        directory
            .write("settings.toml", b"original", || Ok(()))
            .unwrap();
        assert!(matches!(
            directory.write("settings.toml", b"replacement", || Err(
                SettingsError::Conflict
            )),
            Err(SettingsError::Conflict)
        ));
        assert_eq!(
            directory.read("settings.toml", 64).unwrap().unwrap(),
            b"original"
        );
        assert_eq!(fs::read_dir(directory.path()).unwrap().count(), 1);
    }

    #[test]
    fn directory_sync_failure_reports_error_after_bytes_become_visible() {
        let root = tempfile::tempdir().unwrap();
        let directory = Directory::create(&root.path().join("private")).unwrap();
        directory
            .write("settings.toml", b"original", || Ok(()))
            .unwrap();
        let result = directory.write_with_sync(
            "settings.toml",
            b"replacement",
            || Ok(()),
            |_| Err(io::Error::other("injected directory sync failure")),
        );
        assert!(matches!(result, Err(SettingsError::Io(_))));
        assert_eq!(
            directory.read("settings.toml", 64).unwrap().unwrap(),
            b"replacement"
        );
        assert_eq!(fs::read_dir(directory.path()).unwrap().count(), 1);
    }

    #[test]
    fn replacing_a_pinned_directory_cannot_redirect_a_settings_write() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("private");
        let directory = Directory::create(&path).unwrap();
        directory
            .write("settings.toml", b"original", || Ok(()))
            .unwrap();
        let moved = root.path().join("moved");
        fs::rename(&path, &moved).unwrap();
        let replacement = Directory::create(&path).unwrap();
        replacement
            .write("settings.toml", b"unrelated", || Ok(()))
            .unwrap();
        assert!(matches!(
            directory.write("settings.toml", b"must not appear", || Ok(())),
            Err(SettingsError::Conflict)
        ));
        assert_eq!(fs::read(moved.join("settings.toml")).unwrap(), b"original");
        assert_eq!(
            replacement.read("settings.toml", 64).unwrap().unwrap(),
            b"unrelated"
        );
    }

    #[test]
    fn lock_recovers_a_partial_marker_but_preserves_unowned_bytes() {
        let root = tempfile::tempdir().unwrap();
        let directory = Directory::create(&root.path().join("private")).unwrap();
        directory
            .write("settings.lock", &LOCK_OWNER[..7], || Ok(()))
            .unwrap();
        drop(directory.lock("settings.lock").unwrap());
        assert_eq!(
            directory.read("settings.lock", 64).unwrap().unwrap(),
            LOCK_OWNER
        );
        fs::write(directory.path().join("settings.lock"), b"unrelated bytes").unwrap();
        assert!(directory.lock("settings.lock").is_err());
        assert_eq!(
            directory.read("settings.lock", 64).unwrap().unwrap(),
            b"unrelated bytes"
        );
    }

    /// A process that another thread starts while a lock is held holds a copy
    /// of its open file description until the process execs. A duplicate
    /// descriptor stands in for that child's copy: dropping the lock frees
    /// the file anyway, whether it was waited for or tried.
    #[test]
    fn a_dropped_lock_is_free_while_a_starting_process_shares_it() {
        let root = tempfile::tempdir().unwrap();
        let directory = Directory::create(&root.path().join("private")).unwrap();
        let take: [fn(&Directory, &str) -> SettingsResult<Lock>; 2] =
            [Directory::lock, Directory::try_lock];
        for take in take {
            let lock = take(&directory, "settings.lock").unwrap();
            assert!(matches!(
                directory.try_lock("settings.lock"),
                Err(SettingsError::Io(error)) if error.kind() == io::ErrorKind::WouldBlock
            ));
            let shared = lock.file().try_clone().unwrap();
            drop(lock);
            assert!(directory.try_lock("settings.lock").is_ok());
            drop(shared);
        }
    }

    /// The same when taking the lock fails after the flock, here because the
    /// file holds someone else's bytes: the error leaves it unlocked.
    #[test]
    fn a_lock_that_fails_after_its_flock_is_free_while_a_starting_process_shares_it() {
        let root = tempfile::tempdir().unwrap();
        let directory = Directory::create(&root.path().join("private")).unwrap();
        directory
            .write("other.lock", b"unrelated bytes", || Ok(()))
            .unwrap();
        let mut shared = None;
        let taken = directory.lock_with("other.lock", |file| {
            fs2::FileExt::try_lock_exclusive(file)?;
            shared = Some(file.try_clone()?);
            Ok(())
        });
        assert!(matches!(taken, Err(SettingsError::Invalid(_))));
        let file = File::open(directory.path().join("other.lock")).unwrap();
        assert!(fs2::FileExt::try_lock_exclusive(&file).is_ok());
        drop(shared);
    }
}
