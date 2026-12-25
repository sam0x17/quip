//! A private, independently nonblocking handle for a terminal already in
//! raw mode. Never change the flags on the user's original descriptor.

use super::Readiness;
use rustix::{
    fs::{Mode, OFlags, fcntl_getfl, fstat, open},
    io::{Errno, read},
    process::{Pid, getpgrp},
    termios::{
        InputModes, SpecialCodeIndex, Termios, isatty, tcgetattr, tcgetpgrp, tcgetwinsize, ttyname,
    },
};
use std::{
    io,
    ops::{Deref, DerefMut},
    os::fd::{AsFd, OwnedFd},
    sync::Arc,
};
use zeroize::{Zeroize, Zeroizing};

const READ_CAPACITY: usize = 4096;

/// Keep the allocation private and fixed in size. The outer guard clears
/// it before the inner owner releases its box, even during unwinding.
pub(in crate::terminal) struct PrivateBytes(Box<[u8]>);

impl PrivateBytes {
    pub(in crate::terminal) fn allocate(size: usize) -> Zeroizing<Self> {
        Zeroizing::new(Self(vec![0; size].into_boxed_slice()))
    }
}

impl Zeroize for PrivateBytes {
    fn zeroize(&mut self) {
        self.0.zeroize();
    }
}

impl Deref for PrivateBytes {
    type Target = [u8];

    fn deref(&self) -> &[u8] {
        &self.0
    }
}

impl DerefMut for PrivateBytes {
    fn deref_mut(&mut self) -> &mut [u8] {
        &mut self.0
    }
}

pub(in crate::terminal) struct Reader {
    // Drop the bytes before joining the waiter, including on unwind.
    data: Zeroizing<PrivateBytes>,
    start: usize,
    end: usize,
    source: Option<Source>,
}

struct Source {
    terminal: Arc<OwnedFd>,
    group: Option<Pid>,
    ready: Readiness,
}

impl Reader {
    pub(in crate::terminal) fn open(source: &impl AsFd) -> io::Result<Self> {
        let path = ttyname(source, Vec::new())?;
        let fd = open(
            path.as_c_str(),
            OFlags::RDONLY | OFlags::NONBLOCK | OFlags::NOCTTY | OFlags::CLOEXEC | OFlags::NOFOLLOW,
            Mode::empty(),
        )?;
        verify_terminal(source, &fd)?;
        let group = verify_mode(&fd)?;
        let terminal = Arc::new(fd);
        let ready = Readiness::new(Arc::clone(&terminal))?;
        Ok(Self {
            data: PrivateBytes::allocate(READ_CAPACITY),
            start: 0,
            end: 0,
            source: Some(Source {
                terminal,
                group,
                ready,
            }),
        })
    }

    /// A protected confirmation needs a visible display on our foreground
    /// terminal. Embedded readers can still handle ordinary input.
    pub(in crate::terminal) fn verify_display(
        &self,
        output: &impl AsFd,
        width: u16,
        height: u16,
    ) -> io::Result<()> {
        if self.display_size(output)? != Some((width, height)) {
            return Err(io::Error::other("terminal display size changed"));
        }
        Ok(())
    }

    /// Minimized windows and a resize between the two samples have
    /// no trusted dimensions. Ownership failures remain fatal.
    pub(in crate::terminal) fn display_size(
        &self,
        output: &impl AsFd,
    ) -> io::Result<Option<(u16, u16)>> {
        let source = self.source.as_ref().ok_or_else(inactive)?;
        if source.ready.receiver.is_closed() || source.ready.control.is_none() {
            return Err(super::stopped());
        }
        let group = source
            .group
            .ok_or_else(|| io::Error::other("terminal has no foreground group"))?;
        let input = &source.terminal;
        verify_terminal(input, output)?;
        let access = fcntl_getfl(output)? & OFlags::ACCMODE;
        if access != OFlags::WRONLY && access != OFlags::RDWR {
            return Err(io::Error::other("terminal output is not writable"));
        }
        for fd in [input.as_fd(), output.as_fd()] {
            if verify_mode(&fd)? != Some(group) {
                return Err(io::Error::other("terminal ownership changed"));
            }
        }
        let a = tcgetwinsize(input)?;
        let b = tcgetwinsize(output)?;
        let size = (a.ws_col, a.ws_row);
        Ok((size.0 > 0 && size.1 > 0 && size == (b.ws_col, b.ws_row)).then_some(size))
    }

    /// Permanently end this reader's ownership. The caller must also
    /// cancel the decoder and any pending edit before changing targets.
    pub(in crate::terminal) fn invalidate(&mut self) {
        self.data.zeroize();
        self.start = 0;
        self.end = 0;
        self.source = None;
    }

    /// A successful read stays here until consumed, even if the outer
    /// event loop chooses a different branch or the future is dropped.
    pub(in crate::terminal) async fn bytes(&mut self) -> io::Result<&mut [u8]> {
        loop {
            if self.start == self.end {
                let source = self.source.as_mut().ok_or_else(inactive)?;
                source
                    .ready
                    .ready()
                    .await
                    .inspect_err(|_| self.invalidate())?;
            }
            // Recheck ownership even when a previous read has a suffix.
            if self.fill()? {
                return Ok(&mut self.data[self.start..self.end]);
            }
            let source = self.source.as_mut().ok_or_else(inactive)?;
            source.ready.rearm().inspect_err(|_| self.invalidate())?;
        }
    }

    pub(in crate::terminal) fn consume(&mut self, count: usize) -> io::Result<()> {
        if self.source.is_none() {
            return Err(inactive());
        }
        if count > self.end - self.start {
            self.invalidate();
            return Err(io::Error::other("invalid terminal input length"));
        }
        self.data[self.start..self.start + count].zeroize();
        self.start += count;
        Ok(())
    }

    /// A nonblocking check before handing off. A false result still
    /// requires checking the decoder and any protected edit separately.
    pub(in crate::terminal) fn fill(&mut self) -> io::Result<bool> {
        self.fill_from(|fd, data| read(fd.as_fd(), data))
    }

    fn fill_from(
        &mut self,
        mut read_once: impl FnMut(&OwnedFd, &mut [u8]) -> rustix::io::Result<usize>,
    ) -> io::Result<bool> {
        let source = self.source.as_ref().ok_or_else(inactive)?;
        retry_interrupted(|| {
            if source.ready.receiver.is_closed() {
                return Err(super::stopped());
            }
            if verify_mode(&source.terminal)? != source.group {
                return Err(io::Error::other("terminal ownership changed"));
            }
            // On macOS a disconnected PTY can still report the old mode
            // and process group. Do not deliver a buffered suffix after
            // hangup, even if the next read would be the first to see EOF.
            if self.start != self.end {
                use nix::poll::{PollFd, PollFlags, PollTimeout, poll};
                let mut fds = [PollFd::new(source.terminal.as_fd(), PollFlags::POLLIN)];
                poll(&mut fds, PollTimeout::ZERO)?;
                let lost = PollFlags::POLLHUP | PollFlags::POLLERR | PollFlags::POLLNVAL;
                if fds[0].revents().is_none_or(|flags| flags.intersects(lost)) {
                    return Err(io::ErrorKind::UnexpectedEof.into());
                }
                return Ok(true);
            }
            match read_once(&source.terminal, &mut self.data) {
                Err(Errno::AGAIN) => Ok(false),
                Err(e) => Err(e.into()),
                Ok(0) => Err(io::ErrorKind::UnexpectedEof.into()),
                Ok(n) => {
                    self.start = 0;
                    self.end = n;
                    Ok(true)
                }
            }
        })
        .inspect_err(|_| self.invalidate())
    }
}

// Verify again after a signal. Bound retries so a signal storm cannot
// trap the owner inside a synchronous read loop.
fn retry_interrupted(mut attempt: impl FnMut() -> io::Result<bool>) -> io::Result<bool> {
    for _ in 0..8 {
        match attempt() {
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            result => return result,
        }
    }
    Err(io::ErrorKind::Interrupted.into())
}

fn inactive() -> io::Error {
    io::Error::new(
        io::ErrorKind::BrokenPipe,
        "terminal reader is no longer active",
    )
}

fn verify_terminal(input: &impl AsFd, other: &impl AsFd) -> io::Result<()> {
    let a = fstat(input)?;
    let b = fstat(other)?;
    if !isatty(other) || (a.st_dev, a.st_ino, a.st_rdev) != (b.st_dev, b.st_ino, b.st_rdev) {
        return Err(io::Error::other("input terminal changed"));
    }
    Ok(())
}

fn raw_input(mode: &Termios) -> bool {
    // Match the platform's raw input, including 8-bit characters, literal
    // newlines, no signal processing and no echo. Ignore output settings.
    let mut raw = mode.clone();
    raw.make_raw();
    mode.input_modes == raw.input_modes
        && mode.local_modes == raw.local_modes
        && mode.control_modes == raw.control_modes
        && !mode
            .input_modes
            .intersects(InputModes::INPCK | InputModes::IXOFF)
        && mode.special_codes[SpecialCodeIndex::VMIN] == 1
        && mode.special_codes[SpecialCodeIndex::VTIME] == 0
}

fn verify_mode(fd: &impl AsFd) -> io::Result<Option<Pid>> {
    if !raw_input(&tcgetattr(fd)?) {
        return Err(io::Error::other("terminal input needs raw mode"));
    }
    // Embedded PTYs can lack a controlling group. Rustix translates a
    // group of zero to OPNOTSUPP. A change after opening is always fatal.
    match tcgetpgrp(fd) {
        Ok(group) if group == getpgrp() => Ok(Some(group)),
        Err(Errno::NOTTY | Errno::OPNOTSUPP) => Ok(None),
        Err(e) => Err(e.into()),
        Ok(_) => Err(io::Error::other(
            "terminal belongs to another foreground job",
        )),
    }
}

#[cfg(test)]
pub(in crate::terminal) mod tests;
