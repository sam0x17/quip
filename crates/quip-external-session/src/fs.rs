//! Writing a new session file without ever replacing one.
//!
//! [`create_new`] writes the bytes to `.<name>.quip-tmp` in the destination
//! directory (created exclusively, never through a symbolic link, mode 0600),
//! flushes them, and moves the file into place with a rename that refuses to
//! replace an existing entry. File systems without that rename get a hard
//! link followed by removing the temporary name, which also refuses to
//! replace. The directory is flushed after the move. A destination that
//! already exists is never opened for writing: the result says whether it
//! holds the same bytes, so an identical retry can count as success.

use rustix::fs::{AtFlags, FileType, Mode, OFlags};
use rustix::io::Errno;
use std::fs::File;
use std::io::{self, Read, Write};
use std::os::fd::OwnedFd;
use std::path::{Path, PathBuf};
use std::sync::Arc;

/// The suffix of the temporary file written next to the destination.
pub const TEMP_SUFFIX: &str = ".quip-tmp";

/// What [`create_new`] did.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Created {
    /// The file was written at `path`.
    Written { path: PathBuf },
    /// Something already exists at `path` and was left untouched.
    /// `same_bytes` is true only for a regular file holding exactly the bytes
    /// that would have been written; a symbolic link or any other kind of
    /// entry is never followed and counts as different.
    AlreadyExists { path: PathBuf, same_bytes: bool },
}

/// Creates `dir/name` holding `bytes`, never replacing an existing entry.
///
/// `name` must be a plain file name: not empty, no `/`, no NUL, not starting
/// with `.`. The directory itself must exist; it is opened as given, so a
/// symbolic link naming the directory is followed, but nothing below it is.
/// On any failure the temporary file is removed and the destination is left
/// as it was.
pub fn create_new(dir: &Path, name: &str, bytes: &[u8]) -> io::Result<Created> {
    create_new_with(dir, name, bytes, &Hooks::default())
}

/// An existing directory kept open while a user confirms an export.
/// A clone retains the same handle, even if its name is later reused.
#[derive(Clone, Debug)]
pub struct PinnedDirectory {
    path: PathBuf,
    fd: Arc<OwnedFd>,
}

impl PartialEq for PinnedDirectory {
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.fd, &other.fd)
    }
}

impl Eq for PinnedDirectory {}

impl PinnedDirectory {
    /// Pin a canonical path before displaying it to the user.
    pub fn open(path: &Path) -> io::Result<Self> {
        let fd = rustix::fs::open(
            path,
            OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC | OFlags::NOFOLLOW,
            Mode::empty(),
        )?;
        let dir = Self {
            path: path.to_owned(),
            fd: Arc::new(fd),
        };
        dir.check_path()?;
        Ok(dir)
    }

    fn check_path(&self) -> io::Result<()> {
        let held = rustix::fs::fstat(self.fd.as_ref())?;
        let named = rustix::fs::statat(rustix::fs::CWD, &self.path, AtFlags::SYMLINK_NOFOLLOW);
        if !named.is_ok_and(|s| (s.st_dev, s.st_ino) == (held.st_dev, held.st_ino))
            || !self.path.canonicalize().is_ok_and(|p| p == self.path)
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "The export folder changed. Check the folder and try again.",
            ));
        }
        Ok(())
    }

    /// Like [`create_new`], using only the original handle for all writes.
    /// Check the path both before writing and immediately before publication.
    pub fn create_new(&self, name: &str, bytes: &[u8]) -> io::Result<Created> {
        self.create_new_with(name, bytes, &Hooks::default())
    }

    fn create_new_with(&self, name: &str, bytes: &[u8], hooks: &Hooks) -> io::Result<Created> {
        validate_name(name)?;
        self.check_path()?;
        let verify = || {
            if let Some(hook) = hooks.before_publish {
                hook()?;
            }
            self.check_path()
        };
        let checked = Hooks {
            before_publish: Some(&verify),
            ..*hooks
        };
        create_new_at(&self.path, &self.fd, name, bytes, &checked)
    }
}

/// The temporary name used for `name`.
pub fn temp_name(name: &str) -> String {
    format!(".{name}{TEMP_SUFFIX}")
}

/// Recheck a pinned destination before publication. Tests also use these
/// hooks to force the link fallback or exchange paths at specific steps.
#[derive(Default)]
struct Hooks<'a> {
    force_link: bool,
    after_check: Option<&'a dyn Fn() -> io::Result<()>>,
    before_publish: Option<&'a dyn Fn() -> io::Result<()>>,
}

fn create_new_with(dir: &Path, name: &str, bytes: &[u8], hooks: &Hooks) -> io::Result<Created> {
    validate_name(name)?;
    let dirfd = rustix::fs::open(
        dir,
        OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC,
        Mode::empty(),
    )?;
    create_new_at(dir, &dirfd, name, bytes, hooks)
}

fn create_new_at(
    dir: &Path,
    dirfd: &OwnedFd,
    name: &str,
    bytes: &[u8],
    hooks: &Hooks,
) -> io::Result<Created> {
    let destination = dir.join(name);
    if let Some(same_bytes) = existing(dirfd, name, bytes)? {
        return Ok(Created::AlreadyExists {
            path: destination,
            same_bytes,
        });
    }
    if let Some(hook) = hooks.after_check {
        hook()?;
    }
    let temp = temp_name(name);
    let fd = match rustix::fs::openat(
        dirfd,
        temp.as_str(),
        OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::from_raw_mode(0o600),
    ) {
        Ok(fd) => fd,
        Err(Errno::EXIST) => {
            return Err(io::Error::new(
                io::ErrorKind::AlreadyExists,
                format!(
                    "the temporary file {} already exists; another export may be writing {}, \
                     or an earlier one stopped before finishing (remove the temporary file)",
                    dir.join(&temp).display(),
                    destination.display()
                ),
            ));
        }
        Err(error) => return Err(error.into()),
    };
    let outcome = write_and_publish(dirfd, fd, &temp, name, bytes, hooks);
    match outcome {
        Ok(Publish::Done) => {
            rustix::fs::fsync(dirfd)?;
            Ok(Created::Written { path: destination })
        }
        Ok(Publish::Exists) => {
            let _ = rustix::fs::unlinkat(dirfd, temp.as_str(), AtFlags::empty());
            let same_bytes = existing(dirfd, name, bytes)?.unwrap_or(false);
            Ok(Created::AlreadyExists {
                path: destination,
                same_bytes,
            })
        }
        Err(error) => {
            let _ = rustix::fs::unlinkat(dirfd, temp.as_str(), AtFlags::empty());
            Err(error)
        }
    }
}

enum Publish {
    Done,
    Exists,
}

fn write_and_publish(
    dirfd: &OwnedFd,
    fd: OwnedFd,
    temp: &str,
    name: &str,
    bytes: &[u8],
    hooks: &Hooks,
) -> io::Result<Publish> {
    let mut file = File::from(fd);
    file.write_all(bytes)?;
    file.sync_all()?;
    drop(file);
    if let Some(hook) = hooks.before_publish {
        hook()?;
    }
    if !hooks.force_link {
        match rename_noreplace(dirfd, temp, name) {
            Ok(()) => return Ok(Publish::Done),
            Err(Errno::EXIST) => return Ok(Publish::Exists),
            Err(Errno::INVAL | Errno::NOTSUP | Errno::NOSYS) => {}
            Err(error) => return Err(error.into()),
        }
    }
    match rustix::fs::linkat(dirfd, temp, dirfd, name, AtFlags::empty()) {
        Ok(()) => {
            rustix::fs::unlinkat(dirfd, temp, AtFlags::empty())?;
            Ok(Publish::Done)
        }
        Err(Errno::EXIST) => Ok(Publish::Exists),
        Err(error) => Err(error.into()),
    }
}

#[cfg(any(target_os = "linux", target_os = "android", target_vendor = "apple"))]
fn rename_noreplace(dirfd: &OwnedFd, from: &str, to: &str) -> Result<(), Errno> {
    rustix::fs::renameat_with(dirfd, from, dirfd, to, rustix::fs::RenameFlags::NOREPLACE)
}

#[cfg(not(any(target_os = "linux", target_os = "android", target_vendor = "apple")))]
fn rename_noreplace(_dirfd: &OwnedFd, _from: &str, _to: &str) -> Result<(), Errno> {
    Err(Errno::NOSYS)
}

/// `None` when nothing is at `name`; otherwise whether it is a regular file
/// holding exactly `bytes`. Never follows a symbolic link.
fn existing(dirfd: &OwnedFd, name: &str, bytes: &[u8]) -> io::Result<Option<bool>> {
    let stat = match rustix::fs::statat(dirfd, name, AtFlags::SYMLINK_NOFOLLOW) {
        Ok(stat) => stat,
        Err(Errno::NOENT) => return Ok(None),
        Err(error) => return Err(error.into()),
    };
    if FileType::from_raw_mode(stat.st_mode) != FileType::RegularFile
        || u64::try_from(stat.st_size).ok() != Some(bytes.len() as u64)
    {
        return Ok(Some(false));
    }
    let fd = match rustix::fs::openat(
        dirfd,
        name,
        OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::CLOEXEC | OFlags::NONBLOCK,
        Mode::empty(),
    ) {
        Ok(fd) => fd,
        Err(Errno::LOOP | Errno::NOENT) => return Ok(Some(false)),
        Err(error) => return Err(error.into()),
    };
    let mut held = Vec::with_capacity(bytes.len());
    File::from(fd)
        .take(bytes.len() as u64 + 1)
        .read_to_end(&mut held)?;
    Ok(Some(held == bytes))
}

fn validate_name(name: &str) -> io::Result<()> {
    let invalid = |reason: &str| {
        Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("invalid session file name: {reason}"),
        ))
    };
    if name.is_empty() {
        return invalid("empty");
    }
    if name.starts_with('.') {
        return invalid("starts with a dot");
    }
    if name.contains('/') || name.contains('\0') {
        return invalid("not a plain file name");
    }
    if temp_name(name).len() > 255 {
        return invalid("too long");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;
    use std::os::unix::fs::{PermissionsExt, symlink};

    fn entries(dir: &Path) -> Vec<String> {
        let mut names: Vec<String> = std::fs::read_dir(dir)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        names.sort();
        names
    }

    #[test]
    fn writes_a_new_file_at_mode_0600_and_leaves_no_temporary_file() {
        let dir = tempfile::tempdir().unwrap();
        let created = create_new(dir.path(), "a.jsonl", b"one\n").unwrap();
        let path = dir.path().join("a.jsonl");
        assert_eq!(created, Created::Written { path: path.clone() });
        assert_eq!(std::fs::read(&path).unwrap(), b"one\n");
        let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode & !0o600, 0, "mode {mode:o}");
        assert_eq!(entries(dir.path()), vec!["a.jsonl"]);
    }

    #[test]
    fn a_pinned_folder_that_moves_during_the_write_loses_only_its_temporary_file() {
        for force_link in [false, true] {
            let root = tempfile::tempdir().unwrap();
            let root = root.path().canonicalize().unwrap();
            let folder = root.join("out");
            let moved = root.join("moved");
            std::fs::create_dir(&folder).unwrap();
            let pin = PinnedDirectory::open(&folder).unwrap();
            let swap = || {
                assert_eq!(entries(&folder), [temp_name("note.md")]);
                std::fs::rename(&folder, &moved)?;
                std::fs::create_dir(&folder)?;
                std::fs::write(folder.join(temp_name("note.md")), b"other")
            };
            let hooks = Hooks {
                force_link,
                before_publish: Some(&swap),
                ..Hooks::default()
            };
            let error = pin
                .create_new_with("note.md", b"private", &hooks)
                .unwrap_err();
            assert_eq!(error.kind(), io::ErrorKind::InvalidInput);
            assert!(entries(&moved).is_empty());
            assert_eq!(entries(&folder), [temp_name("note.md")]);
            assert_eq!(
                std::fs::read(folder.join(temp_name("note.md"))).unwrap(),
                b"other"
            );
        }
    }

    #[test]
    fn an_existing_destination_is_untouched_and_compared() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.jsonl");
        std::fs::write(&path, b"held\n").unwrap();
        assert_eq!(
            create_new(dir.path(), "a.jsonl", b"held\n").unwrap(),
            Created::AlreadyExists {
                path: path.clone(),
                same_bytes: true
            }
        );
        assert_eq!(
            create_new(dir.path(), "a.jsonl", b"other\n").unwrap(),
            Created::AlreadyExists {
                path: path.clone(),
                same_bytes: false
            }
        );
        // A longer file that starts with the bytes is not the same.
        assert_eq!(
            create_new(dir.path(), "a.jsonl", b"hel").unwrap(),
            Created::AlreadyExists {
                path: path.clone(),
                same_bytes: false
            }
        );
        assert_eq!(std::fs::read(&path).unwrap(), b"held\n");
        assert_eq!(entries(dir.path()), vec!["a.jsonl"]);
    }

    #[test]
    fn a_destination_that_appears_before_the_move_is_kept() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.jsonl");
        for force_link in [false, true] {
            for (racer, same) in [(&b"mine\n"[..], true), (&b"theirs\n"[..], false)] {
                let _ = std::fs::remove_file(&path);
                let hook = || std::fs::write(&path, racer);
                let hooks = Hooks {
                    force_link,
                    before_publish: Some(&hook),
                    ..Hooks::default()
                };
                let created = create_new_with(dir.path(), "a.jsonl", b"mine\n", &hooks).unwrap();
                assert_eq!(
                    created,
                    Created::AlreadyExists {
                        path: path.clone(),
                        same_bytes: same
                    }
                );
                assert_eq!(std::fs::read(&path).unwrap(), racer);
                assert_eq!(entries(dir.path()), vec!["a.jsonl"]);
            }
        }
    }

    #[test]
    fn a_writer_that_found_the_name_free_loses_to_one_that_published_first() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.jsonl");
        for force_link in [false, true] {
            for (theirs, same) in [(&b"mine\n"[..], true), (&b"theirs\n"[..], false)] {
                let _ = std::fs::remove_file(&path);
                // The other writer runs whole after this one checked the
                // name and before it creates its temporary file.
                let other = std::cell::RefCell::new(None);
                let hook = || {
                    *other.borrow_mut() = Some(create_new(dir.path(), "a.jsonl", theirs)?);
                    Ok(())
                };
                let hooks = Hooks {
                    force_link,
                    after_check: Some(&hook),
                    ..Hooks::default()
                };
                let created = create_new_with(dir.path(), "a.jsonl", b"mine\n", &hooks).unwrap();
                assert_eq!(other.take(), Some(Created::Written { path: path.clone() }));
                assert_eq!(
                    created,
                    Created::AlreadyExists {
                        path: path.clone(),
                        same_bytes: same
                    }
                );
                assert_eq!(std::fs::read(&path).unwrap(), theirs);
                assert_eq!(entries(dir.path()), vec!["a.jsonl"]);
            }
        }
    }

    /// Each writer's bytes: all the same, as identical retries race, or
    /// different for each writer.
    fn writer_bytes(writers: usize, identical: bool) -> Vec<Vec<u8>> {
        (0..writers)
            .map(|writer| {
                if identical {
                    b"same\n".to_vec()
                } else {
                    format!("writer {writer}\n").into_bytes()
                }
            })
            .collect()
    }

    #[derive(Clone, Copy)]
    enum Start {
        /// Every writer starts at once and runs freely.
        Together,
        /// Every writer is held after it found the name free; once all have,
        /// they go on one at a time, in writer order.
        Gated { force_link: bool },
    }

    /// Holds gated writers: counts those that reached it and says whose
    /// turn it is.
    struct Gate {
        writers: usize,
        /// (writers that reached the gate, the writer whose turn it is)
        state: std::sync::Mutex<(usize, usize)>,
        changed: std::sync::Condvar,
    }

    impl Gate {
        fn wait_for_turn(&self, writer: usize) {
            let mut state = self.state.lock().unwrap();
            state.0 += 1;
            self.changed.notify_all();
            while state.0 < self.writers || state.1 != writer {
                state = self.changed.wait(state).unwrap();
            }
        }

        fn finish_turn(&self) {
            self.state.lock().unwrap().1 += 1;
            self.changed.notify_all();
        }
    }

    /// Runs one writer per entry of `all` on its own thread, each writing
    /// its bytes to `name`, and returns their results in writer order.
    fn race(dir: &Path, name: &str, all: &[Vec<u8>], start: Start) -> Vec<io::Result<Created>> {
        let barrier = std::sync::Barrier::new(all.len());
        let gate = Gate {
            writers: all.len(),
            state: std::sync::Mutex::new((0, 0)),
            changed: std::sync::Condvar::new(),
        };
        std::thread::scope(|scope| {
            let handles: Vec<_> = all
                .iter()
                .enumerate()
                .map(|(writer, bytes)| {
                    let (barrier, gate) = (&barrier, &gate);
                    scope.spawn(move || match start {
                        Start::Together => {
                            barrier.wait();
                            create_new(dir, name, bytes)
                        }
                        Start::Gated { force_link } => {
                            let held = Cell::new(false);
                            let hook = || {
                                held.set(true);
                                gate.wait_for_turn(writer);
                                Ok(())
                            };
                            let hooks = Hooks {
                                force_link,
                                after_check: Some(&hook),
                                ..Hooks::default()
                            };
                            let result = create_new_with(dir, name, bytes, &hooks);
                            // A writer that returned before the hook still
                            // takes its turn, so no other waits forever.
                            if !held.get() {
                                gate.wait_for_turn(writer);
                            }
                            gate.finish_turn();
                            result
                        }
                    })
                })
                .collect();
            handles
                .into_iter()
                .map(|handle| handle.join().unwrap())
                .collect()
        })
    }

    /// What every race must leave: exactly one writer wrote the file, which
    /// holds that writer's bytes; every other was told the file exists, with
    /// `same_bytes` right, or found the winner's temporary file in the way
    /// and failed closed; and no temporary file is left. Returns the
    /// winner's index.
    fn one_winner(
        dir: &Path,
        name: &str,
        all: &[Vec<u8>],
        results: &[io::Result<Created>],
    ) -> usize {
        let winners: Vec<usize> = results
            .iter()
            .enumerate()
            .filter(|(_, result)| matches!(result, Ok(Created::Written { .. })))
            .map(|(writer, _)| writer)
            .collect();
        assert_eq!(winners.len(), 1, "{name}: {results:?}");
        let held = std::fs::read(dir.join(name)).unwrap();
        assert_eq!(held, all[winners[0]], "{name}");
        for (bytes, result) in all.iter().zip(results) {
            match result {
                Ok(Created::Written { .. }) => {}
                Ok(Created::AlreadyExists { same_bytes, .. }) => {
                    assert_eq!(*same_bytes, *bytes == held, "{name}");
                }
                Err(error) => {
                    assert_eq!(error.kind(), io::ErrorKind::AlreadyExists, "{error}");
                    assert!(error.to_string().contains(TEMP_SUFFIX), "{error}");
                }
            }
        }
        assert!(
            entries(dir)
                .iter()
                .all(|entry| !entry.ends_with(TEMP_SUFFIX))
        );
        winners[0]
    }

    /// Writers that start together and run freely. They queue on the
    /// temporary name: one that comes while another holds it fails closed,
    /// and one that comes after the move finds the file. So a writer almost
    /// never reaches the move with the name taken, and this race can't
    /// show that the move never replaces; the gated race below does.
    #[test]
    fn concurrent_writers_leave_one_file_and_no_temporary_file() {
        let dir = tempfile::tempdir().unwrap();
        for round in 0..64 {
            let name = format!("r{round}.jsonl");
            // Even rounds race identical retries, odd ones different bytes.
            let all = writer_bytes(4, round % 2 == 0);
            let results = race(dir.path(), &name, &all, Start::Together);
            one_winner(dir.path(), &name, &all, &results);
        }
    }

    /// Every writer finds the name free before any creates its temporary
    /// file, and then they go on one at a time. Each later writer moves or
    /// links its file onto the one already published, so a move or link
    /// that replaced would let every writer win.
    #[test]
    fn writers_that_all_found_the_name_free_never_replace_the_first_file() {
        let dir = tempfile::tempdir().unwrap();
        for force_link in [false, true] {
            for identical in [true, false] {
                let name = format!("{force_link}-{identical}.jsonl");
                let all = writer_bytes(4, identical);
                let results = race(dir.path(), &name, &all, Start::Gated { force_link });
                assert_eq!(one_winner(dir.path(), &name, &all, &results), 0);
                // Each later writer got as far as the move.
                assert!(
                    results[1..]
                        .iter()
                        .all(|result| matches!(result, Ok(Created::AlreadyExists { .. }))),
                    "{results:?}"
                );
            }
        }
    }

    /// The move refuses to replace on the file system the tests run on
    /// (APFS on macOS; ext4, overlayfs or tmpfs on Linux), so `create_new`
    /// uses it rather than the link fallback there. Point `TMPDIR` at
    /// another mount to check that one.
    #[cfg(any(target_os = "linux", target_os = "android", target_vendor = "apple"))]
    #[test]
    fn the_move_refuses_to_replace_on_this_file_system() {
        let dir = tempfile::tempdir().unwrap();
        for (name, bytes) in [("a", "first"), ("b", "second"), ("held", "held")] {
            std::fs::write(dir.path().join(name), bytes).unwrap();
        }
        let dirfd = rustix::fs::open(
            dir.path(),
            OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC,
            Mode::empty(),
        )
        .unwrap();
        assert_eq!(rename_noreplace(&dirfd, "a", "new"), Ok(()));
        assert_eq!(rename_noreplace(&dirfd, "b", "held"), Err(Errno::EXIST));
        assert_eq!(std::fs::read(dir.path().join("new")).unwrap(), b"first");
        assert_eq!(std::fs::read(dir.path().join("held")).unwrap(), b"held");
        assert_eq!(entries(dir.path()), vec!["b", "held", "new"]);
    }

    #[test]
    fn the_link_fallback_writes_the_file_and_removes_the_temporary_name() {
        let dir = tempfile::tempdir().unwrap();
        let called = Cell::new(false);
        let hook = || {
            called.set(true);
            Ok(())
        };
        let hooks = Hooks {
            force_link: true,
            before_publish: Some(&hook),
            ..Hooks::default()
        };
        let created = create_new_with(dir.path(), "b.jsonl", b"two\n", &hooks).unwrap();
        assert!(called.get());
        assert_eq!(
            created,
            Created::Written {
                path: dir.path().join("b.jsonl")
            }
        );
        assert_eq!(std::fs::read(dir.path().join("b.jsonl")).unwrap(), b"two\n");
        assert_eq!(entries(dir.path()), vec!["b.jsonl"]);
    }

    #[test]
    fn symbolic_links_are_never_followed() {
        let dir = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        let target = outside.path().join("target");
        std::fs::write(&target, b"same\n").unwrap();

        // A destination that is a link to identical bytes is not the same file.
        symlink(&target, dir.path().join("a.jsonl")).unwrap();
        assert_eq!(
            create_new(dir.path(), "a.jsonl", b"same\n").unwrap(),
            Created::AlreadyExists {
                path: dir.path().join("a.jsonl"),
                same_bytes: false
            }
        );
        // A dangling link counts too.
        symlink(outside.path().join("missing"), dir.path().join("c.jsonl")).unwrap();
        assert!(matches!(
            create_new(dir.path(), "c.jsonl", b"x").unwrap(),
            Created::AlreadyExists {
                same_bytes: false,
                ..
            }
        ));
        assert!(!outside.path().join("missing").exists());

        // A link planted at the temporary name is refused, not written through.
        symlink(&target, dir.path().join(temp_name("b.jsonl"))).unwrap();
        let error = create_new(dir.path(), "b.jsonl", b"new\n").unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::AlreadyExists);
        assert_eq!(std::fs::read(&target).unwrap(), b"same\n");
        assert!(!dir.path().join("b.jsonl").exists());
    }

    #[test]
    fn a_directory_at_the_destination_counts_as_different() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join("a.jsonl")).unwrap();
        assert!(matches!(
            create_new(dir.path(), "a.jsonl", b"x").unwrap(),
            Created::AlreadyExists {
                same_bytes: false,
                ..
            }
        ));
    }

    #[test]
    fn invalid_names_and_missing_directories_fail_without_writing() {
        let dir = tempfile::tempdir().unwrap();
        for name in ["", ".hidden", "a/b", "nul\0", &"x".repeat(250)] {
            let error = create_new(dir.path(), name, b"x").unwrap_err();
            assert_eq!(error.kind(), io::ErrorKind::InvalidInput, "{name:?}");
        }
        let error = create_new(&dir.path().join("missing"), "a.jsonl", b"x").unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::NotFound);
        assert!(entries(dir.path()).is_empty());
    }

    #[test]
    fn the_temporary_file_is_removed_when_publishing_fails() {
        let dir = tempfile::tempdir().unwrap();
        let temp = dir.path().join(temp_name("a.jsonl"));
        let seen = Cell::new(false);
        let hook = || {
            seen.set(temp.exists());
            Err(io::Error::other("injected"))
        };
        let hooks = Hooks {
            before_publish: Some(&hook),
            ..Hooks::default()
        };
        let error = create_new_with(dir.path(), "a.jsonl", b"x", &hooks).unwrap_err();
        assert_eq!(error.to_string(), "injected");
        assert!(seen.get(), "the temporary file existed before publishing");
        assert!(entries(dir.path()).is_empty());
    }

    /// Fills a tiny file system: run with `QUIP_TEST_TINY_FS` naming a
    /// writable mount of a few kilobytes (Linux CI mounts a 64 KiB tmpfs).
    #[test]
    fn a_full_file_system_reports_the_error_and_leaves_nothing_behind() {
        let Some(root) = std::env::var_os("QUIP_TEST_TINY_FS") else {
            return;
        };
        let root = PathBuf::from(root);
        let dir = tempfile::tempdir_in(&root).unwrap();
        let bytes = vec![b'x'; 4 * 1024 * 1024];
        let error = create_new(dir.path(), "big.jsonl", &bytes).unwrap_err();
        assert_eq!(error.raw_os_error(), Some(Errno::NOSPC.raw_os_error()));
        assert!(entries(dir.path()).is_empty());
    }
}
