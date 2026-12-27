//! Notify the terminal owner without reading ahead. Only readiness and
//! rearm signals cross the worker boundary, never key or paste data.

#[cfg(any(test, feature = "native-secrets"))]
pub(super) mod reader;

use nix::{
    errno::Errno,
    sys::select::{FD_SETSIZE, FdSet, select},
};
use std::{
    io::{self, Read, Write},
    net::Shutdown,
    os::{
        fd::{AsFd, AsRawFd, BorrowedFd, OwnedFd, RawFd},
        unix::net::UnixStream,
    },
    sync::Arc,
    thread,
};
use tokio::sync::mpsc;

// Verify again after a signal. Bound retries so a signal storm cannot
// trap the owner inside a synchronous read loop.
pub(super) fn retry_interrupted<T>(mut attempt: impl FnMut() -> io::Result<T>) -> io::Result<T> {
    for _ in 0..8 {
        match attempt() {
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            result => return result,
        }
    }
    Err(io::ErrorKind::Interrupted.into())
}

pub(super) fn connected(input: BorrowedFd<'_>) -> io::Result<()> {
    use nix::poll::{PollFd, PollFlags, PollTimeout, poll};
    let mut fds = [PollFd::new(input, PollFlags::POLLIN)];
    poll(&mut fds, PollTimeout::ZERO)?;
    let lost = PollFlags::POLLHUP | PollFlags::POLLERR | PollFlags::POLLNVAL;
    if fds[0].revents().is_none_or(|flags| flags.intersects(lost)) {
        return Err(io::ErrorKind::UnexpectedEof.into());
    }
    Ok(())
}

pub(super) struct Readiness {
    receiver: mpsc::Receiver<io::Result<()>>,
    control: Option<UnixStream>,
    worker: Option<thread::JoinHandle<()>>,
    signalled: bool,
}

impl Readiness {
    /// The foreground decoder retains the original terminal handle.
    pub(super) fn new(terminal: Arc<OwnedFd>) -> io::Result<Self> {
        let (control, mut waiter) = UnixStream::pair()?;
        check_descriptors(terminal.as_raw_fd(), waiter.as_raw_fd())?;
        control.set_nonblocking(true)?;
        let (sender, receiver) = mpsc::channel(1);
        let worker = thread::Builder::new()
            .name("quip-terminal-ready".into())
            .spawn(move || {
                loop {
                    match wait_for_input(terminal.as_fd(), waiter.as_fd()) {
                        Ok(false) => return,
                        Err(e) => {
                            let _ = sender.try_send(Err(e));
                            return;
                        }
                        Ok(true) => {}
                    }
                    if sender.try_send(Ok(())).is_err() {
                        return;
                    }
                    // No more notifications until the owner drains to WouldBlock.
                    if waiter.read_exact(&mut [0]).is_err() {
                        return;
                    }
                }
            })?;
        Ok(Self {
            receiver,
            control: Some(control),
            worker: Some(worker),
            signalled: false,
        })
    }

    /// Receiving is cancel-safe. A delivered notification stays active
    /// until the owner explicitly rearms, even if its select branch loses.
    pub(super) async fn ready(&mut self) -> io::Result<()> {
        if !self.signalled {
            self.receiver.recv().await.ok_or_else(stopped)??;
            self.signalled = true;
        }
        if self.receiver.is_closed() {
            return Err(stopped());
        }
        Ok(())
    }

    pub(super) fn rearm(&mut self) -> io::Result<()> {
        if !std::mem::take(&mut self.signalled) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "terminal input was not ready",
            ));
        }
        self.control.as_mut().ok_or_else(stopped)?.write_all(&[1])
    }
}

impl Drop for Readiness {
    fn drop(&mut self) {
        // Always close the endpoint before joining. Even if shutdown fails,
        // the peer must see EOF in either select or the rearm read.
        if let Some(control) = self.control.take() {
            let _ = control.shutdown(Shutdown::Both);
        }
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

fn stopped() -> io::Error {
    io::Error::new(io::ErrorKind::BrokenPipe, "terminal input waiter stopped")
}

// FdSet::insert panics outside this range. Check both descriptors before
// starting the worker, including the socket created inside the constructor.
fn check_descriptors(input: RawFd, control: RawFd) -> io::Result<()> {
    if [input, control]
        .into_iter()
        .all(|fd| usize::try_from(fd).is_ok_and(|n| n < FD_SETSIZE))
    {
        Ok(())
    } else {
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "terminal descriptor exceeds select limit",
        ))
    }
}

fn wait_for_input(input: BorrowedFd<'_>, control: BorrowedFd<'_>) -> io::Result<bool> {
    loop {
        let mut reads = FdSet::new();
        reads.insert(control);
        reads.insert(input);
        match select(None, &mut reads, None, None, None) {
            Ok(_) if reads.contains(control) => return Ok(false),
            Ok(_) if reads.contains(input) => return Ok(true),
            Ok(_) | Err(Errno::EINTR) => continue,
            Err(e) => return Err(e.into()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;
    use tokio::time::timeout;

    const DEADLINE: Duration = Duration::from_secs(4);

    fn pair() -> (Readiness, UnixStream, UnixStream) {
        let (source, peer) = UnixStream::pair().unwrap();
        source.set_nonblocking(true).unwrap();
        let owned = Arc::new(source.try_clone().unwrap().into());
        (Readiness::new(owned).unwrap(), source, peer)
    }

    fn closes_in_time(waiter: Readiness) {
        let (tx, rx) = std::sync::mpsc::channel();
        let closer = thread::spawn(move || {
            drop(waiter);
            tx.send(()).unwrap();
        });
        rx.recv_timeout(DEADLINE).unwrap();
        closer.join().unwrap();
    }

    #[test]
    fn both_descriptors_must_fit_the_platform_set() {
        let limit = RawFd::try_from(FD_SETSIZE).unwrap();
        check_descriptors(0, limit - 1).unwrap();
        check_descriptors(limit - 1, 0).unwrap();
        for invalid in [-1, limit, RawFd::MAX] {
            for (input, control) in [(0, invalid), (invalid, 0)] {
                assert_eq!(
                    check_descriptors(input, control).unwrap_err().kind(),
                    io::ErrorKind::Unsupported
                );
            }
        }
    }

    #[tokio::test]
    async fn cancelled_wait_loses_no_input_and_only_the_owner_reads() {
        let (mut ready, mut source, mut peer) = pair();
        assert!(ready.rearm().is_err());
        assert!(
            timeout(Duration::from_millis(10), ready.ready())
                .await
                .is_err()
        );
        for byte in 1..=8 {
            peer.write_all(&[byte]).unwrap();
            timeout(DEADLINE, ready.ready()).await.unwrap().unwrap();
            timeout(DEADLINE, ready.ready()).await.unwrap().unwrap();
            let mut buf = [0];
            source.read_exact(&mut buf).unwrap();
            assert_eq!(buf, [byte]);
            assert_eq!(
                source.read(&mut buf).unwrap_err().kind(),
                io::ErrorKind::WouldBlock
            );
            assert!(ready.receiver.is_empty());
            ready.rearm().unwrap();
            assert!(ready.rearm().is_err());
        }
        drop(peer);
        timeout(DEADLINE, ready.ready()).await.unwrap().unwrap();
        assert_eq!(source.read(&mut [0]).unwrap(), 0);
        closes_in_time(ready);
    }

    #[tokio::test]
    async fn drop_wakes_the_waiter_before_or_after_a_notification() {
        let (ready, _source, _peer) = pair();
        closes_in_time(ready);
        let (mut ready, _source, mut peer) = pair();
        peer.write_all(b"a").unwrap();
        timeout(DEADLINE, ready.ready()).await.unwrap().unwrap();
        closes_in_time(ready);
    }

    #[tokio::test]
    async fn closing_control_alone_wakes_both_waits_and_rearm_cannot_reuse_a_token() {
        let (mut ready, _source, _peer) = pair();
        drop(ready.control.take());
        assert!(timeout(DEADLINE, ready.ready()).await.unwrap().is_err());
        closes_in_time(ready);

        let (mut ready, _source, mut peer) = pair();
        peer.write_all(b"a").unwrap();
        timeout(DEADLINE, ready.ready()).await.unwrap().unwrap();
        drop(ready.control.take());
        assert!(ready.rearm().is_err());
        assert!(!ready.signalled);
        assert!(timeout(DEADLINE, ready.ready()).await.unwrap().is_err());
        closes_in_time(ready);
    }

    #[tokio::test]
    async fn input_arriving_before_rearm_is_signalled_once() {
        let (mut ready, mut source, mut peer) = pair();
        peer.write_all(b"a").unwrap();
        timeout(DEADLINE, ready.ready()).await.unwrap().unwrap();
        source.read_exact(&mut [0]).unwrap();
        assert_eq!(
            source.read(&mut [0]).unwrap_err().kind(),
            io::ErrorKind::WouldBlock
        );
        peer.write_all(b"b").unwrap();
        ready.rearm().unwrap();
        timeout(DEADLINE, ready.ready()).await.unwrap().unwrap();
        let mut buf = [0];
        source.read_exact(&mut buf).unwrap();
        assert_eq!(buf, *b"b");
        assert!(ready.receiver.is_empty());
        ready.rearm().unwrap();
        closes_in_time(ready);
    }
}
