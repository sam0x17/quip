//! The daemon waits of a chat launch's steps that run before print mode or
//! the terminal connects on its own: the model catalog that `--model` and
//! `--models` read, and the chat that `--session` or `--fork` names.
//!
//! An update or restart of the user service leaves no daemon for a while.
//! These steps wait for the next one as print mode and the terminal wait
//! for theirs, and say the same: the terminal's `quip: Updating Quip to
//! 1e0240e8…` on stderr, or print mode's lines and `status` records. Once
//! the state's patience has passed, the launch exits 8 with what to do.

use crate::{exit, print::LaunchStatus};
use quip_runtime::daemon_state::{self, DaemonWait};
use quip_runtime::{Client, RuntimeError, RuntimePaths};
use std::error::Error;

pub(crate) use crate::print::is_outage;

/// One launch's waits for its daemon, and where it says what it waits for.
pub struct LaunchWait {
    /// Print mode's reports, or `None` for a terminal launch, which says
    /// each state on stderr as the terminal says its own.
    print: Option<LaunchStatus>,
    /// The wait under way, from a step's first failure until a step
    /// succeeds, so a daemon that takes connections while it drains cannot
    /// restart the patience.
    wait: Option<DaemonWait>,
}

impl LaunchWait {
    pub fn terminal() -> Self {
        Self {
            print: None,
            wait: None,
        }
    }

    pub fn print(json: bool, verbose: bool) -> Self {
        Self {
            print: Some(LaunchStatus::new(json, verbose)),
            wait: None,
        }
    }

    /// Connects to the daemon, waiting while its user service updates,
    /// restarts or starts it. A failure other than a missing daemon, such
    /// as an attempt that takes more than two seconds, returns at once.
    pub async fn connect(&mut self, paths: &RuntimePaths) -> Result<Client, Box<dyn Error>> {
        match daemon_state::connect_once(paths).await {
            Ok(client) => Ok(client),
            Err(error) if daemon_state::is_daemon_absent(&error) => {
                self.recover(paths, error).await
            }
            Err(error) => Err(exit::connect_error(paths, error)),
        }
    }

    /// Waits after `error`, which says the daemon is gone or going
    /// ([`is_outage`]), for a daemon to answer, and returns a connection to
    /// it, so the step can run again. The wait runs out after the patience
    /// of the service's state since a step first failed, with the
    /// connection error and what to do, which exits 8.
    pub async fn recover(
        &mut self,
        paths: &RuntimePaths,
        mut error: RuntimeError,
    ) -> Result<Client, Box<dyn Error>> {
        let wait = self.wait.get_or_insert_with(DaemonWait::default);
        loop {
            let step = wait
                .failed(paths, error)
                .map_err(|unavailable| exit::connect_error(paths, unavailable.into_runtime()))?;
            if let Some(state) = step.show {
                match &mut self.print {
                    Some(status) => status.waiting(state)?,
                    None => eprintln!("quip: {}…", state.label()),
                }
            }
            tokio::time::sleep(step.delay).await;
            match daemon_state::connect_once(paths).await {
                Ok(client) => return Ok(client),
                Err(next) => error = next,
            }
        }
    }

    /// Ends the wait once a step has succeeded. Print mode then says that
    /// the daemon is back, if it said that the daemon was away; the
    /// terminal says nothing, as it says nothing for its own connection.
    pub fn done(&mut self) -> Result<(), Box<dyn Error>> {
        if self.wait.take().is_some_and(|wait| wait.showed())
            && let Some(status) = &mut self.print
        {
            status.reconnected()?;
        }
        Ok(())
    }
}
