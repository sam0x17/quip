//! Wake the normal memory sampler. An event is only a hint to recheck the
//! pinned file, never permission to read an editor-supplied path.

#[cfg(any(target_os = "linux", target_os = "macos"))]
use std::os::fd::OwnedFd;
use std::{io, path::Path};
#[cfg(any(target_os = "linux", target_os = "macos"))]
use tokio::io::{Interest, unix::AsyncFd};

#[cfg(target_os = "linux")]
pub(super) struct Changes(AsyncFd<OwnedFd>);

#[cfg(target_os = "linux")]
impl Changes {
    pub(super) fn new(directory: &Path) -> io::Result<Self> {
        use rustix::fs::inotify::{self, CreateFlags, WatchFlags as W};
        let fd = inotify::init(CreateFlags::NONBLOCK | CreateFlags::CLOEXEC)?;
        // Watching only the file would miss the next save after a rename.
        inotify::add_watch(
            &fd,
            directory,
            W::ONLYDIR
                | W::DONT_FOLLOW
                | W::DELETE_SELF
                | W::MOVE_SELF
                | W::MODIFY
                | W::CLOSE_WRITE
                | W::MOVED_FROM
                | W::DELETE
                | W::MOVED_TO
                | W::CREATE,
        )?;
        // Tokio deprecated this constructor for arbitrary AsRawFd. Here
        // AsyncFd owns the descriptor outright and we never replace it.
        #[allow(deprecated)]
        let reader = AsyncFd::with_interest(fd, Interest::READABLE)?;
        Ok(Self(reader))
    }

    pub(super) async fn changed(&mut self) -> io::Result<()> {
        use rustix::fs::inotify::{ReadFlags as R, Reader};
        use std::mem::MaybeUninit;
        self.0
            .async_io(Interest::READABLE, |fd| {
                let mut buf = [MaybeUninit::uninit(); 4096];
                let mut events = Reader::new(fd, &mut buf);
                loop {
                    let event = events.next()?;
                    if event
                        .events()
                        .intersects(R::IGNORED | R::UNMOUNT | R::DELETE_SELF | R::MOVE_SELF)
                    {
                        return Err(io::Error::other("Lost chat memory watch"));
                    }
                    // Even a queue overflow wakes a full resample.
                    if events.is_buffer_empty() {
                        return Ok(());
                    }
                }
            })
            .await
    }
}

#[cfg(target_os = "macos")]
pub(super) use mac::Changes;

#[cfg(target_os = "macos")]
mod mac {
    use super::{AsyncFd, Interest, OwnedFd, Path, io};
    use nix::sys::event::{EvFlags, EventFilter, FilterFlag as F, KEvent, Kqueue};
    use rustix::fs::{Mode, OFlags, open, openat};
    use std::os::fd::{AsFd, AsRawFd, RawFd};

    pub(crate) struct Changes {
        queue: AsyncFd<Queue>,
        directory: OwnedFd,
        _file: Option<OwnedFd>,
    }

    struct Queue(Kqueue);

    impl AsRawFd for Queue {
        fn as_raw_fd(&self) -> RawFd {
            self.0.as_fd().as_raw_fd()
        }
    }

    fn watch(fd: &OwnedFd) -> KEvent {
        KEvent::new(
            fd.as_raw_fd() as usize,
            EventFilter::EVFILT_VNODE,
            EvFlags::EV_ADD | EvFlags::EV_CLEAR,
            F::NOTE_WRITE | F::NOTE_RENAME | F::NOTE_DELETE | F::NOTE_REVOKE,
            0,
            0,
        )
    }

    fn watch_file(queue: &Kqueue, directory: &OwnedFd) -> io::Result<OwnedFd> {
        let file = openat(
            directory,
            super::super::NOTES,
            OFlags::RDONLY | OFlags::CLOEXEC | OFlags::NOFOLLOW | OFlags::NONBLOCK,
            Mode::empty(),
        )?;
        queue.kevent(&[watch(&file)], &mut [], None)?;
        Ok(file)
    }

    impl Changes {
        pub(crate) fn new(directory: &Path) -> io::Result<Self> {
            let directory = open(
                directory,
                OFlags::RDONLY | OFlags::CLOEXEC | OFlags::DIRECTORY | OFlags::NOFOLLOW,
                Mode::empty(),
            )?;
            let queue = Kqueue::new()?;
            rustix::io::fcntl_setfd(&queue, rustix::io::FdFlags::CLOEXEC)?;
            queue.kevent(&[watch(&directory)], &mut [], None)?;
            let file = watch_file(&queue, &directory).ok();
            // Queue owns one immutable Kqueue for the full registration.
            // Only the watched file descriptor can change.
            #[allow(deprecated)]
            let queue = AsyncFd::with_interest(Queue(queue), Interest::READABLE)?;
            Ok(Self {
                queue,
                directory,
                _file: file,
            })
        }

        pub(crate) async fn changed(&mut self) -> io::Result<()> {
            let directory = &self.directory;
            let refresh = self
                .queue
                .async_io(Interest::READABLE, |queue| {
                    let mut events = [watch(directory); 2];
                    let now = nix::libc::timespec {
                        tv_sec: 0,
                        tv_nsec: 0,
                    };
                    let count = queue.0.kevent(&[], &mut events, Some(now))?;
                    if count == 0 {
                        return Err(io::ErrorKind::WouldBlock.into());
                    }
                    let mut refresh = false;
                    for event in &events[..count] {
                        if event.flags().contains(EvFlags::EV_ERROR) {
                            return Err(io::Error::other("Lost chat memory watch"));
                        }
                        if event.ident() == directory.as_raw_fd() as usize {
                            if event
                                .fflags()
                                .intersects(F::NOTE_RENAME | F::NOTE_DELETE | F::NOTE_REVOKE)
                            {
                                return Err(io::Error::other("Lost chat memory directory"));
                            }
                            refresh = true;
                        }
                    }
                    Ok(refresh)
                })
                .await?;
            // Directory changes may have swapped the inode. Subscribe to the
            // new file before dropping the previous descriptor and its watch.
            if refresh {
                // A delete followed by a create can briefly leave no file.
                // Keep the directory watch alive to catch the replacement.
                self._file = watch_file(&self.queue.get_ref().0, directory).ok();
            }
            Ok(())
        }
    }
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
pub(super) struct Changes;

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
impl Changes {
    pub(super) fn new(_: &Path) -> io::Result<Self> {
        Err(io::ErrorKind::Unsupported.into())
    }

    pub(super) async fn changed(&mut self) -> io::Result<()> {
        Err(io::ErrorKind::Unsupported.into())
    }
}

#[cfg(all(test, any(target_os = "linux", target_os = "macos")))]
mod tests {
    use super::*;
    use std::{fs, time::Duration};
    use tokio::time::timeout;

    #[tokio::test]
    async fn watches_direct_writes_and_keeps_watching_after_replacement() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join(super::super::NOTES);
        let replacement = dir.path().join("replacement");
        fs::write(&file, "initial").unwrap();
        fs::write(&replacement, "second").unwrap();
        let mut watch = Changes::new(dir.path()).unwrap();
        let limit = Duration::from_secs(3);
        let quiet = Duration::from_millis(30);
        for step in 0..5 {
            // A single editor save can trigger multiple notifications. Drain
            // them before checking another save, but never spin indefinitely.
            let mut pending = 0;
            while let Ok(event) = timeout(quiet, watch.changed()).await {
                event.unwrap();
                pending += 1;
                assert!(pending < 8, "the watch did not go quiet");
            }
            match step {
                0 => fs::write(&file, "first").unwrap(),
                1 => fs::rename(&replacement, &file).unwrap(),
                2 => fs::remove_file(&file).unwrap(),
                3 => fs::write(&file, "third").unwrap(),
                _ => fs::write(&file, "fourth").unwrap(),
            }
            timeout(limit, watch.changed()).await.unwrap().unwrap();
        }
    }
}
