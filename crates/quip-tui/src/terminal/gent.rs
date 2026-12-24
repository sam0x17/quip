//! Give an approved local request one turn at the foreground terminal.
//! Only Gent reads input. The caller owns the chat binding, focus evidence,
//! reader suspension and redraw. Always reconcile delivery through MCP.
#[cfg(test)]
mod pty;
mod tmux;

use quip_types::{GentSecretLaunch, SessionId};
use rustix::{
    process::getpgrp,
    termios::{self, LocalModes, OptionalActions, Termios},
};
use std::{
    io,
    os::fd::AsFd,
    process::{Child, Command, Stdio},
    time::{Duration, SystemTime, UNIX_EPOCH},
};

fn unavailable() -> io::Error {
    io::Error::other("Gent private entry is unavailable on this terminal")
}

fn owned_terminal(input: &impl AsFd, output: &impl AsFd, error: &impl AsFd) -> io::Result<String> {
    let name = termios::ttyname(input, Vec::new())?;
    let size = termios::tcgetwinsize(input)?;
    if termios::tcgetpgrp(input)? != getpgrp()
        || termios::ttyname(output, Vec::new())? != name
        || termios::ttyname(error, Vec::new())? != name
        || size.ws_col < 72
        || size.ws_row < 15
    {
        return Err(unavailable());
    }
    name.into_string().map_err(|_| unavailable())
}

fn terminal() -> io::Result<String> {
    owned_terminal(&io::stdin(), &io::stdout(), &io::stderr())
}

/// A tty alone outlives a tmux client. Bind the offer to both before
/// drawing its shortcut, then compare again on confirmation and spawn.
#[derive(PartialEq, Eq)]
pub(crate) struct Target {
    tty: String,
    client: Option<tmux::Attachment>,
}

impl Target {
    /// The tmux probe checks a single focused client and its foreground
    /// pane. Plain ttys need an independent focus event from the TUI.
    pub(crate) fn focused_client(&self) -> bool {
        self.client.is_some()
    }

    #[cfg(test)]
    pub(crate) fn fixture(tty: &str) -> Self {
        Self {
            tty: tty.into(),
            client: None,
        }
    }
}

pub(crate) async fn target() -> io::Result<Target> {
    let tty = terminal()?;
    let client = tmux::attachment(&tty).await?;
    if tty != terminal()? {
        return Err(unavailable());
    }
    Ok(Target { tty, client })
}

// A late report can remain in Crossterm after a timeout. Move the
// cursor to a different cell for each query and check both coordinates.
// Restore the cursor before drawing or handing over the terminal.
fn cursor_report() -> io::Result<bool> {
    use crossterm::{cursor, execute};
    use std::sync::atomic::{AtomicUsize, Ordering};

    static NEXT: AtomicUsize = AtomicUsize::new(0);
    let n = NEXT.fetch_add(1, Ordering::Relaxed) % (60 * 12);
    let cell = ((n % 60) as u16, (n / 60) as u16);
    let mut output = io::stdout();
    execute!(output, cursor::SavePosition, cursor::MoveTo(cell.0, cell.1))?;
    let position = cursor::position();
    execute!(output, cursor::RestorePosition)?;
    Ok(position? == cell)
}

// Crossterm can consume the start of a paste in the same read as a
// cursor report. It then has no complete event to report to poll().
// Bound that read at the final R using the tty's line discipline. Leave
// echo, signal handling and line editing off. Bytes after the reply stay
// in the kernel where we can detect them once raw mode is restored.
fn isolated_report() -> io::Result<bool> {
    use rustix::termios::SpecialCodeIndex as Code;

    let input = io::stdin();
    let saved = termios::tcgetattr(&input)?;
    if saved.local_modes.intersects(
        LocalModes::ICANON
            | LocalModes::ECHO
            | LocalModes::ECHONL
            | LocalModes::ISIG
            | LocalModes::IEXTEN
            | LocalModes::EXTPROC,
    ) {
        return Ok(false);
    }
    let mut line = saved.clone();
    line.local_modes.insert(LocalModes::ICANON);
    for code in [Code::VEOF, Code::VERASE, Code::VKILL, Code::VEOL2] {
        line.special_codes[code] = nix::libc::_POSIX_VDISABLE;
    }
    line.special_codes[Code::VEOL] = b'R';
    termios::tcsetattr(&input, OptionalActions::Now, &line)?;
    // Restore on timeout and all other errors before returning control.
    let check = || -> io::Result<bool> {
        let current = termios::tcgetattr(&input)?;
        Ok(current.local_modes.contains(LocalModes::ICANON)
            && current.special_codes[Code::VEOL] == b'R'
            && cursor_report()?
            && rustix::io::ioctl_fionread(&input)? == 0
            && !crossterm::event::poll(Duration::ZERO)?)
    };
    let clean = check();
    termios::tcsetattr(&input, OptionalActions::Now, &saved)?;
    Ok(clean? && rustix::io::ioctl_fionread(&input)? == 0)
}

/// Require a fresh cursor report through the same decoder. A split
/// paste or queued input must prevent the handoff.
pub(crate) fn reader_idle() -> bool {
    use rustix::fs::{OFlags, fcntl_getfl};
    if !fcntl_getfl(io::stdin()).is_ok_and(|flags| !flags.contains(OFlags::NONBLOCK)) {
        return false;
    }
    super::events::nonblocking(|| {
        Ok(!crossterm::event::poll(Duration::from_millis(20))? && isolated_report()?)
    })
    .unwrap_or(false)
}

fn now() -> io::Result<u64> {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .map_err(|_| unavailable())
}

fn command(launch: &GentSecretLaunch, current: u64) -> io::Result<Command> {
    let canonical = |s: &str| s.parse::<SessionId>().ok().filter(|id| id.to_string() == s);
    let id = canonical(&launch.request_id).ok_or_else(unavailable)?.0;
    if !launch.executable.is_absolute()
        || !launch.home.is_absolute()
        || id.get_version_num() != 7
        || id.as_bytes()[8] & 0xc0 != 0x80
        || id.get_timestamp().map(|t| t.to_unix().0 + 300) != Some(launch.expires_at)
        || !(1..=360).contains(&launch.expires_at.saturating_sub(current))
        || canonical(&launch.chat_id).is_none()
        || canonical(&launch.node_id).is_none()
        || launch.registration_generation == 0
    {
        return Err(unavailable());
    }
    let mut child = Command::new(&launch.executable);
    child
        .env_clear()
        .current_dir(&launch.home)
        .arg("--home")
        .arg(&launch.home)
        .args([
            "secret",
            "enter",
            &launch.request_id,
            "--expect-chat",
            &launch.chat_id,
        ])
        .arg("--expect-generation")
        .arg(launch.registration_generation.to_string())
        .arg("--expect-node")
        .arg(&launch.node_id)
        .stdin(Stdio::inherit())
        .stdout(Stdio::null())
        .stderr(Stdio::inherit());
    Ok(child)
}

// Keep echo off until Gent has exited, even during setup, a failed claim,
// cancellation or a crash. Never resume the editor while a child can read.
struct PrivateTerminal {
    saved: Option<Termios>,
    child: Option<Child>,
}

impl PrivateTerminal {
    fn take() -> io::Result<Self> {
        let input = io::stdin();
        let saved = termios::tcgetattr(&input)?;
        let mut raw = saved.clone();
        raw.make_raw();
        termios::tcsetattr(&input, OptionalActions::Flush, &raw)?;
        let guard = Self {
            saved: Some(saved),
            child: None,
        };
        if termios::tcgetattr(&input)?
            .local_modes
            .intersects(LocalModes::ECHO | LocalModes::ECHONL)
        {
            return Err(unavailable());
        }
        Ok(guard)
    }

    fn restore(&mut self) -> io::Result<()> {
        let reaped = if let Some(mut child) = self.child.take() {
            let _ = child.kill();
            child.wait().map(|_| ())
        } else {
            Ok(())
        };
        if let Some(saved) = &self.saved {
            termios::tcsetattr(io::stdin(), OptionalActions::Flush, saved)?;
            self.saved = None;
        }
        reaped
    }
}

impl Drop for PrivateTerminal {
    fn drop(&mut self) {
        let _ = self.restore();
    }
}

/// The caller starts `spawned` at false. Once Gent starts it can claim the
/// request even if this future is cancelled or the process exits with an
/// error. Only the status check can establish the outcome.
pub(crate) async fn enter(
    launch: &GentSecretLaunch,
    target: &Target,
    spawned: &mut bool,
) -> io::Result<()> {
    enter_with_probe(
        launch,
        &target.tty,
        target.client.as_ref(),
        spawned,
        tmux::attachment,
    )
    .await
}

const CLIENT_RECHECK: Duration = Duration::from_millis(200);

async fn enter_with_probe<Client: PartialEq>(
    launch: &GentSecretLaunch,
    tty: &str,
    client: Option<&Client>,
    spawned: &mut bool,
    mut attachment: impl AsyncFnMut(&str) -> io::Result<Option<Client>>,
) -> io::Result<()> {
    if tty != terminal()? {
        return Err(unavailable());
    }
    let mut guard = PrivateTerminal::take()?;
    if attachment(tty).await?.as_ref() != client || tty != terminal()? {
        return Err(unavailable());
    }
    // The foreground check can await an external tmux process. Check
    // the registered file again before transferring the terminal.
    if launch.binary != std::fs::metadata(&launch.executable)?.into() {
        return Err(unavailable());
    }
    let mut helper = command(launch, now()?)?;
    termios::tcflush(io::stdin(), termios::QueueSelector::IFlush)?;
    guard.child = Some(helper.spawn()?);
    *spawned = true;
    // Sample tmux at most five times per second. Never overlap probes or
    // catch up after a slow one. Native terminals need no client checks.
    let mut last_probe = tokio::time::Instant::now();
    loop {
        if let Some(status) = guard.child.as_mut().ok_or_else(unavailable)?.try_wait()? {
            guard.child = None;
            guard.restore()?;
            // Even successful exits include user cancellation.
            return if status.success() {
                Ok(())
            } else {
                Err(unavailable())
            };
        }
        // The helper enforces expiry during input. Allow it to record a
        // submission made just before expiry before cleaning up a stall.
        if now()? >= launch.expires_at.saturating_add(30) || tty != terminal()? {
            return Err(unavailable());
        }
        if client.is_some() && last_probe.elapsed() >= CLIENT_RECHECK {
            // Any failure drops the guard, killing and reaping Gent before
            // flushing input and returning the terminal to the editor.
            if attachment(tty).await?.as_ref() != client {
                return Err(unavailable());
            }
            last_probe = tokio::time::Instant::now();
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn approved() -> GentSecretLaunch {
        let request_id = SessionId::new();
        GentSecretLaunch {
            binary: std::fs::metadata(std::env::current_exe().unwrap())
                .unwrap()
                .into(),
            executable: "/test/bin/gent".into(),
            home: "/test/node home $one".into(),
            request_id: request_id.to_string(),
            chat_id: SessionId::new().to_string(),
            registration_generation: 42,
            node_id: SessionId::new().to_string(),
            expires_at: request_id.0.get_timestamp().unwrap().to_unix().0 + 300,
        }
    }

    #[test]
    fn invokes_only_the_bound_request_without_shell_expansion() {
        let launch = approved();
        let helper = command(&launch, launch.expires_at - 1).unwrap();
        assert_eq!(helper.get_program(), launch.executable.as_os_str());
        assert_eq!(helper.get_current_dir(), Some(launch.home.as_path()));
        assert_eq!(
            helper.get_args().collect::<Vec<_>>(),
            [
                "--home",
                "/test/node home $one",
                "secret",
                "enter",
                &launch.request_id,
                "--expect-chat",
                &launch.chat_id,
                "--expect-generation",
                "42",
                "--expect-node",
                &launch.node_id,
            ]
        );
        assert!(helper.get_envs().next().is_none());
    }

    #[test]
    fn rejects_expired_or_unbound_requests_before_launch() {
        let launch = approved();
        assert!(command(&launch, launch.expires_at).is_err());
        assert!(command(&launch, launch.expires_at - 361).is_err());
        let mutations: [fn(&mut GentSecretLaunch); 7] = [
            |l| l.request_id = SessionId::from_digest([0; 16]).to_string(),
            |l| l.chat_id = "--help".into(),
            |l| l.node_id.clear(),
            |l| l.registration_generation = 0,
            |l| l.expires_at += 1,
            |l| l.home = "relative".into(),
            |l| l.executable = "gent".into(),
        ];
        for change in mutations {
            let mut launch = approved();
            change(&mut launch);
            assert!(command(&launch, launch.expires_at - 1).is_err());
        }
    }

    #[test]
    fn rejects_nonterminal_streams() {
        let file = std::fs::File::open("/dev/null").unwrap();
        assert!(owned_terminal(&file, &file, &file).is_err());
    }
}
