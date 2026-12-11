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

/// The temporary name used for `name`.
pub fn temp_name(name: &str) -> String {
    format!(".{name}{TEMP_SUFFIX}")
}

/// Test seams: forcing the link fallback, running code after the
/// destination was found free and before the temporary file is created, and
/// running code between writing the temporary file and moving it into place.
#[derive(Default)]
struct Hooks<'a> {
    force_link: bool,
    after_check: Option<&'a dyn Fn() -> io::Result<()>>,
    before_publish: Option<&'a dyn Fn() -> io::Result<()>>,
}

fn create_new_with(dir: &Path, name: &str, bytes: &[u8], hooks: &Hooks) -> io::Result<Created> {
    validate_name(name)?;
    let destination = dir.join(name);
    let dirfd = rustix::fs::open(
        dir,
        OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC,
        Mode::empty(),
    )?;
    if let Some(same_bytes) = existing(&dirfd, name, bytes)? {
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
        &dirfd,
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
    let outcome = write_and_publish(&dirfd, fd, &temp, name, bytes, hooks);
    match outcome {
        Ok(Publish::Done) => {
            rustix::fs::fsync(&dirfd)?;
            Ok(Created::Written { path: destination })
        }
        Ok(Publish::Exists) => {
            let _ = rustix::fs::unlinkat(&dirfd, temp.as_str(), AtFlags::empty());
            let same_bytes = existing(&dirfd, name, bytes)?.unwrap_or(false);
            Ok(Created::AlreadyExists {
                path: destination,
                same_bytes,
            })
        }
        Err(error) => {
            let _ = rustix::fs::unlinkat(&dirfd, temp.as_str(), AtFlags::empty());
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

    #[test]
    fn concurrent_writers_leave_one_file_and_never_replace_it() {
        let dir = tempfile::tempdir().unwrap();
        let writers = 4;
        for round in 0..64 {
            let name = format!("r{round}.jsonl");
            let barrier = std::sync::Barrier::new(writers);
            let results: Vec<(Vec<u8>, io::Result<Created>)> = std::thread::scope(|scope| {
                let handles: Vec<_> = (0..writers)
                    .map(|writer| {
                        // Even rounds race identical retries, odd ones
                        // different bytes.
                        let bytes = match round % 2 {
                            0 => b"same\n".to_vec(),
                            _ => format!("writer {writer}\n").into_bytes(),
                        };
                        let (barrier, name, dir) = (&barrier, &name, dir.path());
                        scope.spawn(move || {
                            barrier.wait();
                            let result = create_new(dir, name, &bytes);
                            (bytes, result)
                        })
                    })
                    .collect();
                handles
                    .into_iter()
                    .map(|handle| handle.join().unwrap())
                    .collect()
            });
            let winners: Vec<&Vec<u8>> = results
                .iter()
                .filter(|(_, result)| matches!(result, Ok(Created::Written { .. })))
                .map(|(bytes, _)| bytes)
                .collect();
            assert_eq!(winners.len(), 1, "round {round}: {results:?}");
            let held = std::fs::read(dir.path().join(&name)).unwrap();
            assert_eq!(&held, winners[0], "round {round}");
            for (bytes, result) in &results {
                match result {
                    Ok(Created::Written { .. }) => {}
                    Ok(Created::AlreadyExists { same_bytes, .. }) => {
                        assert_eq!(*same_bytes, *bytes == held, "round {round}");
                    }
                    // The winner still held its temporary file: the loser
                    // fails closed and leaves it alone.
                    Err(error) => {
                        assert_eq!(error.kind(), io::ErrorKind::AlreadyExists, "{error}");
                        assert!(error.to_string().contains(TEMP_SUFFIX), "{error}");
                    }
                }
            }
        }
        assert!(
            entries(dir.path())
                .iter()
                .all(|name| !name.ends_with(TEMP_SUFFIX))
        );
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
