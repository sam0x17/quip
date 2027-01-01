//! Foreground display and client identity shared by both terminal readers.
//! The caller supplies its own display and any extra layout requirements.
use rustix::{process::Pid, termios};
use std::{io, os::fd::AsFd};

#[path = "gent/tmux.rs"]
mod tmux;
pub(super) use tmux::attachment;
#[cfg(any(test, feature = "native-secrets"))]
mod focus;
#[cfg(any(test, feature = "native-secrets"))]
pub(crate) use focus::Focus;
#[cfg(any(test, feature = "native-secrets"))]
mod native;
#[cfg(any(test, feature = "native-secrets"))]
pub(crate) use native::Native;

/// A Linux PID namespace can hide our process group. Keep zero out of
/// positive IDs and never treat an unknown group as the terminal owner.
pub(super) fn client_group() -> Option<Pid> {
    Pid::from_raw(nix::unistd::getpgrp().as_raw().max(0))
}

fn unavailable() -> io::Error {
    io::Error::other("Private entry is unavailable on this terminal")
}

pub(super) fn display(input: &impl AsFd, output: &impl AsFd) -> io::Result<String> {
    let name = termios::ttyname(input, Vec::new())?;
    if Some(termios::tcgetpgrp(input)?) != client_group()
        || termios::ttyname(output, Vec::new())? != name
    {
        return Err(unavailable());
    }
    name.into_string().map_err(|_| unavailable())
}

/// Refuse a detached, redirected or ambiguous display before changing
/// terminal state. The raw reader checks the display again at entry and
/// requires positive focus evidence before offering review.
#[cfg(feature = "native-secrets")]
pub(crate) async fn require_local_display() -> io::Result<()> {
    probe(|| {
        let tty = display(&io::stdin(), &io::stdout())?;
        if display(&io::stdin(), &io::stderr())? != tty {
            return Err(unavailable());
        }
        Ok(tty)
    })
    .await?;
    Ok(())
}

/// A tty alone outlives a tmux client. Bind the offer to both before
/// drawing its shortcut, then compare again on confirmation and spawn.
#[derive(PartialEq, Eq)]
pub(crate) struct Target {
    pub(super) tty: String,
    pub(super) client: Option<tmux::Attachment>,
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

pub(super) async fn probe(terminal: impl Fn() -> io::Result<String>) -> io::Result<Target> {
    let tty = terminal()?;
    let client = attachment(&tty).await?;
    if tty != terminal()? {
        return Err(unavailable());
    }
    Ok(Target { tty, client })
}
