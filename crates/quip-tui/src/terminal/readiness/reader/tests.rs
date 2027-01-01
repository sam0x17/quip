use super::*;
use rustix::{
    io::{FdFlags, fcntl_getfd, fcntl_setfd, write},
    pty::{OpenptFlags, grantpt, openpt, ptsname, unlockpt},
    termios::{ControlModes, LocalModes, OptionalActions, Winsize, tcsetattr, tcsetwinsize},
};
use std::time::Duration;
use tokio::time::timeout;

pub(in crate::terminal) fn pair() -> io::Result<(OwnedFd, OwnedFd)> {
    let primary = openpt(OpenptFlags::RDWR | OpenptFlags::NOCTTY)?;
    fcntl_setfd(&primary, FdFlags::CLOEXEC)?;
    grantpt(&primary)?;
    unlockpt(&primary)?;
    let name = ptsname(&primary, Vec::new())?;
    let secondary = open(
        name.as_c_str(),
        OFlags::RDWR | OFlags::NOCTTY | OFlags::CLOEXEC,
        Mode::empty(),
    )?;
    let mut mode = tcgetattr(&secondary)?;
    mode.make_raw();
    tcsetattr(&secondary, OptionalActions::Now, &mode)?;
    Ok((primary, secondary))
}

fn resize(terminal: &OwnedFd, width: u16, height: u16) -> io::Result<()> {
    tcsetwinsize(
        terminal,
        Winsize {
            ws_col: width,
            ws_row: height,
            ws_xpixel: 0,
            ws_ypixel: 0,
        },
    )?;
    Ok(())
}

#[test]
fn embedded_input_remains_usable_without_a_trusted_display() -> io::Result<()> {
    let (_primary, terminal) = pair()?;
    resize(&terminal, 80, 24)?;
    let mut reader = leave_suffix(&terminal)?;
    assert!(reader.source.as_ref().unwrap().group.is_none());
    assert!(reader.verify_display(&terminal, 80, 24).is_err());
    assert!(reader.fill()?);
    reader.consume(1)?;
    assert!(!reader.fill()?);
    Ok(())
}

#[cfg(target_os = "linux")]
#[test]
fn foreground_display_requires_matching_live_raw_handles() -> io::Result<()> {
    use std::process::{Command, Stdio};
    let (_, module) = module_path!().split_once("::").unwrap();
    let helper = format!("{module}::foreground_display_helper");
    let child = Command::new(std::env::current_exe()?)
        .args(["--exact", &helper, "--ignored", "--nocapture"])
        .env_clear()
        .env("QUIP_TEST_FOREGROUND_DISPLAY", "1")
        .stdin(Stdio::null())
        .output()?;
    assert!(
        child.status.success()
            && String::from_utf8_lossy(&child.stdout).contains("display verified"),
        "{child:?}"
    );
    Ok(())
}

#[cfg(target_os = "linux")]
#[test]
#[ignore = "new session for foreground_display_requires_matching_live_raw_handles"]
fn foreground_display_helper() -> io::Result<()> {
    if std::env::var_os("QUIP_TEST_FOREGROUND_DISPLAY").is_none() {
        return Ok(());
    }
    rustix::process::setsid()?;
    let (primary, terminal) = pair()?;
    let path = ptsname(&primary, Vec::new())?;
    // Keep the controlling PTY until this subprocess exits. Closing its
    // primary here would send SIGHUP to the test harness.
    let _primary = std::mem::ManuallyDrop::new(primary);
    let embedded = Reader::open(&terminal)?;
    assert!(embedded.source.as_ref().unwrap().group.is_none());
    let reopen = |access| open(path.as_c_str(), access | OFlags::CLOEXEC, Mode::empty());
    // Without NOCTTY, this private PTY becomes our controlling terminal.
    let input = reopen(OFlags::RDONLY)?;
    let output = reopen(OFlags::WRONLY)?;
    assert_eq!(Some(tcgetpgrp(&input)?), client_group());
    resize(&terminal, 80, 24)?;
    assert!(embedded.verify_display(&output, 80, 24).is_err());
    drop(embedded);
    let mut reader = Reader::open(&input)?;
    reader.verify_display(&output, 80, 24)?;
    reader.verify_display(&terminal, 80, 24)?;
    assert!(reader.verify_display(&input, 80, 24).is_err());
    let (_other_primary, other) = pair()?;
    resize(&other, 80, 24)?;
    assert!(reader.verify_display(&other, 80, 24).is_err());
    let (socket, _peer) = std::os::unix::net::UnixStream::pair()?;
    assert!(reader.verify_display(&socket, 80, 24).is_err());

    for (width, height) in [(0, 24), (80, 0), (81, 24), (80, 25)] {
        resize(&terminal, width, height)?;
        assert!(reader.verify_display(&output, 80, 24).is_err());
        assert_eq!(
            reader.display_size(&output)?,
            (width > 0 && height > 0).then_some((width, height))
        );
        if width == 0 || height == 0 {
            assert!(reader.verify_display(&output, width, height).is_err());
        }
    }
    resize(&terminal, 80, 24)?;
    assert_eq!(reader.display_size(&output)?, Some((80, 24)));
    let original = tcgetattr(&input)?;
    let mut changed = original.clone();
    changed.local_modes.insert(LocalModes::ECHO);
    tcsetattr(&input, OptionalActions::Now, &changed)?;
    assert!(reader.verify_display(&output, 80, 24).is_err());
    tcsetattr(&input, OptionalActions::Now, &original)?;
    reader.verify_display(&output, 80, 24)?;

    reader.source.as_mut().unwrap().group = Some(Pid::INIT);
    assert!(reader.verify_display(&output, 80, 24).is_err());
    reader.source.as_mut().unwrap().group = client_group();
    reader.verify_display(&output, 80, 24)?;
    reader.source.as_mut().unwrap().ready.receiver.close();
    assert!(reader.verify_display(&output, 80, 24).is_err());
    drop(reader);
    let mut reader = Reader::open(&input)?;
    drop(reader.source.as_mut().unwrap().ready.control.take());
    assert!(reader.verify_display(&output, 80, 24).is_err());
    reader.invalidate();
    assert!(reader.verify_display(&output, 80, 24).is_err());
    println!("display verified");
    Ok(())
}

#[tokio::test]
async fn reopens_only_the_private_terminal_and_wipes_each_consumed_range() -> io::Result<()> {
    let (primary, source) = pair()?;
    let inherited = source.try_clone()?;
    let initial_fd = fcntl_getfd(&source)?;
    let initial = fcntl_getfl(&source)?;
    let mut reader = Reader::open(&source)?;
    let private = &reader.source.as_ref().unwrap().terminal;
    assert_eq!(fcntl_getfl(&inherited)?, initial);
    assert_eq!(fcntl_getfd(&source)?, initial_fd);
    assert_eq!(fcntl_getfl(&source)?, initial);
    assert!(fcntl_getfl(private)?.contains(OFlags::NONBLOCK));
    assert!(fcntl_getfd(private)?.contains(FdFlags::CLOEXEC));
    assert!(!reader.fill()?);
    assert!(
        timeout(Duration::from_millis(10), reader.bytes())
            .await
            .is_err()
    );
    let ptr = reader.data.as_ptr();
    for text in [
        b"alpha".as_slice(),
        "🦀".as_bytes(),
        b"\x1b[200~\r\n\x1b[201~",
    ] {
        assert_eq!(write(&primary, text)?, text.len());
        for &expected in text {
            let result = timeout(Duration::from_secs(3), reader.bytes())
                .await
                .unwrap()?;
            assert!(result.first() == Some(&expected));
            assert!(reader.fill()?);
            reader.consume(1)?;
            assert!(reader.data[..reader.start].iter().all(|&b| b == 0));
            assert!(reader.data.as_ptr() == ptr);
        }
    }
    assert!(!reader.fill()?);
    assert!(reader.data.iter().all(|&b| b == 0));
    drop(reader);
    assert_eq!(fcntl_getfl(&inherited)?, initial);
    assert_eq!(fcntl_getfd(&source)?, initial_fd);
    assert_eq!(fcntl_getfl(&source)?, initial);
    Ok(())
}

const DEADLINE: Duration = Duration::from_secs(3);

async fn permanently_closed(reader: &mut Reader) {
    assert!(reader.source.is_none());
    assert_eq!((reader.start, reader.end), (0, 0));
    assert!(reader.data.iter().all(|&byte| byte == 0));
    assert!(reader.consume(0).is_err());
    assert!(reader.fill().is_err());
    assert!(timeout(DEADLINE, reader.bytes()).await.unwrap().is_err());
}

// Force the byte split without assuming a PTY returns an entire write.
fn leave_suffix(source: &OwnedFd) -> io::Result<Reader> {
    let mut reader = Reader::open(source)?;
    assert!(reader.fill_from(|_, data| {
        data[..2].copy_from_slice(b"ab");
        Ok(2)
    })?);
    reader.consume(1)?;
    Ok(reader)
}

#[test]
fn raw_mode_requires_literal_input_and_a_single_byte_minimum() -> io::Result<()> {
    let (_primary, source) = pair()?;
    let mode = tcgetattr(&source)?;
    assert!(raw_input(&mode));
    for flag in [
        InputModes::ICRNL,
        InputModes::INLCR,
        InputModes::IGNCR,
        InputModes::ISTRIP,
        InputModes::IXON,
        InputModes::IXOFF,
        InputModes::INPCK,
    ] {
        let mut changed = mode.clone();
        changed.input_modes.insert(flag);
        assert!(!raw_input(&changed));
    }
    for flag in [
        LocalModes::ECHO,
        LocalModes::ECHONL,
        LocalModes::ICANON,
        LocalModes::ISIG,
        LocalModes::IEXTEN,
    ] {
        let mut changed = mode.clone();
        changed.local_modes.insert(flag);
        assert!(!raw_input(&changed));
    }
    let mut changed = mode.clone();
    changed.control_modes.insert(ControlModes::PARENB);
    assert!(!raw_input(&changed));
    for (index, invalid) in [
        (SpecialCodeIndex::VMIN, 0),
        (SpecialCodeIndex::VMIN, 2),
        (SpecialCodeIndex::VTIME, 1),
    ] {
        let mut changed = mode.clone();
        changed.special_codes[index] = invalid;
        assert!(!raw_input(&changed));
    }
    Ok(())
}

#[tokio::test]
async fn changing_mode_with_an_unread_suffix_invalidates_both_delivery_paths() -> io::Result<()> {
    for direct in [false, true] {
        let (_primary, source) = pair()?;
        let mut reader = leave_suffix(&source)?;
        let original = tcgetattr(&source)?;
        let mut changed = original.clone();
        if direct {
            changed.local_modes.insert(LocalModes::ECHO);
        } else {
            changed.input_modes.insert(InputModes::ICRNL);
        }
        tcsetattr(&source, OptionalActions::Now, &changed)?;
        assert!(Reader::open(&source).is_err());
        if direct {
            assert!(reader.fill().is_err());
        } else {
            assert!(timeout(DEADLINE, reader.bytes()).await.unwrap().is_err());
        }
        tcsetattr(&source, OptionalActions::Now, &original)?;
        permanently_closed(&mut reader).await;
    }
    Ok(())
}

#[tokio::test]
async fn invalidation_bad_consume_and_loss_of_the_initial_group_wipe_the_tail() -> io::Result<()> {
    let (_primary, source) = pair()?;
    let mut reader = leave_suffix(&source)?;
    reader.invalidate();
    reader.invalidate();
    permanently_closed(&mut reader).await;

    let mut reader = leave_suffix(&source)?;
    assert!(reader.consume(usize::MAX).is_err());
    permanently_closed(&mut reader).await;

    let mut reader = leave_suffix(&source)?;
    // Simulate a previously controlling tty without changing real job control.
    let active = reader.source.as_mut().unwrap();
    assert!(active.group.is_none());
    active.group = Some(Pid::INIT);
    assert!(reader.fill().is_err());
    permanently_closed(&mut reader).await;
    Ok(())
}

#[tokio::test]
async fn an_interrupted_read_rechecks_mode_and_retries_are_bounded() -> io::Result<()> {
    let (_primary, source) = pair()?;
    let mut reader = Reader::open(&source)?;
    let mut attempts = 0;
    assert!(!reader.fill_from(|_, _| {
        attempts += 1;
        if attempts == 1 {
            Err(Errno::INTR)
        } else {
            Err(Errno::AGAIN)
        }
    })?);
    assert_eq!(attempts, 2);
    let mut changed = tcgetattr(&source)?;
    changed.local_modes.insert(LocalModes::ECHO);
    attempts = 0;
    assert!(
        reader
            .fill_from(|_, _| {
                attempts += 1;
                tcsetattr(&source, OptionalActions::Now, &changed)?;
                Err(Errno::INTR)
            })
            .is_err()
    );
    assert_eq!(attempts, 1);
    permanently_closed(&mut reader).await;

    changed.make_raw();
    tcsetattr(&source, OptionalActions::Now, &changed)?;
    let mut reader = Reader::open(&source)?;
    attempts = 0;
    let error = reader
        .fill_from(|_, _| {
            attempts += 1;
            assert!(attempts <= 8);
            Err(Errno::INTR)
        })
        .unwrap_err();
    assert_eq!(error.kind(), io::ErrorKind::Interrupted);
    permanently_closed(&mut reader).await;
    Ok(())
}

#[tokio::test]
async fn direct_read_then_cancelled_rearm_keeps_the_next_notification() -> io::Result<()> {
    let (primary, source) = pair()?;
    let mut reader = Reader::open(&source)?;
    assert_eq!(write(&primary, b"x")?, 1);
    let active = reader.source.as_mut().unwrap();
    timeout(DEADLINE, active.ready.ready()).await.unwrap()?;
    assert!(reader.fill()?);
    reader.consume(1)?;
    assert!(
        timeout(Duration::from_millis(10), reader.bytes())
            .await
            .is_err()
    );
    assert!(!reader.source.as_ref().unwrap().ready.signalled);
    assert_eq!(write(&primary, b"y")?, 1);
    assert!(timeout(DEADLINE, reader.bytes()).await.unwrap()? == b"y");
    reader.consume(1)?;
    assert!(!reader.fill()?);
    Ok(())
}

#[tokio::test]
async fn worker_loss_and_hangup_permanently_close_the_reader() -> io::Result<()> {
    let (_primary, source) = pair()?;
    let mut reader = leave_suffix(&source)?;
    reader.source.as_mut().unwrap().ready.receiver.close();
    assert!(timeout(DEADLINE, reader.bytes()).await.unwrap().is_err());
    permanently_closed(&mut reader).await;

    // A pending suffix is normally returned without reading again.
    let (primary, terminal) = pair()?;
    let mut reader = leave_suffix(&terminal)?;
    drop(primary);
    assert!(timeout(DEADLINE, reader.bytes()).await.unwrap().is_err());
    permanently_closed(&mut reader).await;

    for hangup in [false, true] {
        let (primary, source) = pair()?;
        let mut reader = Reader::open(&source)?;
        assert_eq!(write(&primary, b"z")?, 1);
        timeout(DEADLINE, reader.bytes()).await.unwrap()?;
        reader.consume(1)?;
        if hangup {
            drop(primary);
        } else {
            drop(reader.source.as_mut().unwrap().ready.control.take());
        }
        assert!(timeout(DEADLINE, reader.bytes()).await.unwrap().is_err());
        permanently_closed(&mut reader).await;
    }
    Ok(())
}

// Observe only release counts and whether any byte remained nonzero.
// Tokio tests below use a single thread so parallel tests have distinct
// observers. Nothing in the destructor can assert or print on unwind.
thread_local! {
    static RELEASES: std::cell::Cell<(usize, usize, bool)> = const { std::cell::Cell::new((0, 0, false)) };
}

impl Drop for PrivateBytes {
    fn drop(&mut self) {
        // Zeroizing::drop has already run. The box is still alive here.
        let _ = RELEASES.try_with(|counts| {
            let (size, released, dirty) = counts.get();
            if size == self.len() {
                counts.set((
                    size,
                    released.saturating_add(1),
                    dirty || self.iter().any(|&b| b != 0),
                ));
            }
        });
    }
}

pub(in crate::terminal) struct WipeCheck(usize);

impl WipeCheck {
    pub(in crate::terminal) fn observe(size: usize) -> Self {
        assert!(size > 0);
        RELEASES.with(|counts| {
            assert_eq!(counts.get().0, 0);
            counts.set((size, 0, false));
        });
        Self(size)
    }

    pub(in crate::terminal) fn expect(&self, released: usize) {
        RELEASES.with(|counts| assert_eq!(counts.get(), (self.0, released, false)));
    }
}

impl Drop for WipeCheck {
    fn drop(&mut self) {
        RELEASES.with(|counts| counts.set((0, 0, false)));
    }
}

#[test]
fn dropping_a_reader_wipes_an_unread_suffix_before_freeing_its_box() -> io::Result<()> {
    let (_primary, source) = pair()?;
    let check = WipeCheck::observe(READ_CAPACITY);
    let mut reader = Reader::open(&source)?;
    assert!(reader.fill_from(|_, bytes| {
        bytes.fill(1);
        Ok(bytes.len())
    })?);
    reader.consume(1)?;
    assert!(reader.data[1..].iter().all(|&b| b != 0));
    check.expect(0);
    drop(reader);
    check.expect(1);

    let mut reader = leave_suffix(&source)?;
    reader.invalidate();
    assert!(reader.data.iter().all(|&b| b == 0));
    drop(reader);
    check.expect(2);
    Ok(())
}

#[test]
fn unwinding_during_a_read_wipes_even_uncommitted_bytes() -> io::Result<()> {
    let (_primary, source) = pair()?;
    let check = WipeCheck::observe(READ_CAPACITY);
    let result = std::panic::catch_unwind(|| -> io::Result<()> {
        let mut reader = Reader::open(&source)?;
        reader.fill_from(|_, bytes| {
            bytes.fill(1);
            std::panic::resume_unwind(Box::new(()));
        })?;
        Ok(())
    });
    assert!(result.is_err_and(|error| error.is::<()>()));
    check.expect(1);
    Ok(())
}
