//! The daemon waits of a chat launch's steps that run before print mode or
//! the terminal connects on its own: the model catalog that `--model` and
//! `--models` read, and the chat that `--session` or `--fork` names.
//!
//! An update or restart of the user service leaves no daemon for a while.
//! These steps wait for the next one as print mode and the terminal wait
//! for theirs, and say the same: the terminal's `quip: Updating Quip to
//! 1e0240e8…` on stderr, or print mode's lines and `status` records. Once
//! the state's patience has passed, the launch exits 8 with what to do.

use crate::{
    exit::{self, CliExit, ExitCode},
    print::LaunchStatus,
};
use quip_runtime::daemon_state::{self, DaemonUnavailableOr, DaemonWait};
use quip_runtime::{Client, RuntimeError, RuntimePaths};
use std::error::Error;
use tokio::signal::unix::{Signal, SignalKind, signal};

pub(crate) use crate::print::is_outage;

/// What a terminal launch says when Ctrl-C ends its wait for the daemon.
const INTERRUPTED: &str = "interrupted while waiting for the Quip daemon";

/// One launch's waits for its daemon, and where it says what it waits for.
pub struct LaunchWait {
    /// Print mode's reports, or `None` for a terminal launch, which says
    /// each state on stderr as the terminal says its own.
    print: Option<LaunchStatus>,
    /// The wait under way, from a step's first failure until a step
    /// succeeds, so a daemon that takes connections while it drains cannot
    /// restart the patience.
    wait: Option<DaemonWait>,
    /// Ctrl-C, which a terminal launch listens for from its first wait. The
    /// update prompt before the chat listens for it too, and once anything
    /// in the process has listened, a press no longer ends the process, so
    /// the wait ends itself. Print mode leaves Ctrl-C alone until its own
    /// connection listens, so a press ends it as before.
    interrupts: Option<Signal>,
}

impl LaunchWait {
    pub fn terminal() -> Self {
        Self {
            print: None,
            wait: None,
            interrupts: None,
        }
    }

    pub fn print(json: bool, verbose: bool) -> Self {
        Self {
            print: Some(LaunchStatus::new(json, verbose)),
            wait: None,
            interrupts: None,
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
            Err(error) => Err(self.unavailable(paths, DaemonUnavailableOr::Other(error))),
        }
    }

    /// Waits after `error`, which says the daemon is gone or going
    /// ([`is_outage`]), for a daemon to answer, and returns a connection to
    /// it, so the step can run again. The wait runs out after the patience
    /// of the service's state since a step first failed, with the
    /// connection error and what to do, which exits 8. In a terminal
    /// launch, Ctrl-C ends the wait with exit 130.
    pub async fn recover(
        &mut self,
        paths: &RuntimePaths,
        mut error: RuntimeError,
    ) -> Result<Client, Box<dyn Error>> {
        loop {
            let step = match self
                .wait
                .get_or_insert_with(DaemonWait::default)
                .failed(paths, error)
            {
                Ok(step) => step,
                Err(unavailable) => return Err(self.unavailable(paths, *unavailable)),
            };
            if let Some(state) = step.show {
                match &mut self.print {
                    Some(status) => status.waiting(state)?,
                    None => eprintln!("quip: {}…", state.label()),
                }
            }
            let attempt = async {
                tokio::time::sleep(step.delay).await;
                daemon_state::connect_once(paths).await
            };
            let result = if self.print.is_some() {
                attempt.await
            } else {
                let interrupts = match &mut self.interrupts {
                    Some(interrupts) => interrupts,
                    empty => empty.insert(signal(SignalKind::interrupt())?),
                };
                tokio::select! {
                    result = attempt => result,
                    _ = interrupts.recv() => {
                        return Err(Box::new(CliExit::new(ExitCode::CtrlC, INTERRUPTED)));
                    }
                }
            };
            match result {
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

    /// Ends the wait for a step that failed with `error` on a daemon that
    /// answered, such as for a chat that no daemon has, and returns the
    /// error. Print mode says first that the daemon is back, as it says
    /// once its own connection is made.
    pub fn stop(&mut self, error: Box<dyn Error>) -> Box<dyn Error> {
        // A report that cannot be written, as to a closed stdout, leaves the
        // step's error to say why the launch stopped.
        let _ = self.done();
        error
    }

    /// The error a launch exits with when it cannot reach the daemon. A
    /// wait that runs out on a daemon that still drains to stop exits 8
    /// with what to do, as one that runs out on a missing daemon does. A
    /// terminal launch says the rest as the terminal does, so a connection
    /// attempt that takes too long exits 8 there too; print mode says it as
    /// print mode's own connection does.
    fn unavailable(&self, paths: &RuntimePaths, error: DaemonUnavailableOr) -> Box<dyn Error> {
        match error {
            DaemonUnavailableOr::Unavailable(unavailable)
                if daemon_state::is_draining(&unavailable.error) =>
            {
                Box::new(CliExit::new(ExitCode::Unreachable, unavailable.to_string()))
            }
            error if self.print.is_none() => Box::new(quip_tui::launch_unavailable(paths, error)),
            error => exit::connect_error(paths, error.into_runtime()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use quip_runtime::daemon_state::{DaemonTransition, DaemonUnavailable};
    use std::{io, time::Duration};

    fn paths(root: &std::path::Path) -> RuntimePaths {
        let state = root.join("state");
        std::fs::create_dir(&state).unwrap();
        std::fs::set_permissions(
            &state,
            std::os::unix::fs::PermissionsExt::from_mode(0o700),
        )
        .unwrap();
        RuntimePaths::new(&state, root.join("config")).unwrap()
    }

    fn short_root() -> tempfile::TempDir {
        tempfile::Builder::new()
            .prefix("quip-lw-")
            .tempdir_in("/tmp")
            .unwrap()
    }

    /// A connection attempt that takes more than two seconds, from a daemon
    /// that hangs: a terminal launch exits 8 with the terminal's advice, as
    /// the chat's own launch does, and print mode keeps print mode's error,
    /// exit 1.
    #[test]
    fn a_daemon_that_never_accepts_exits_as_each_mode_says() {
        let root = short_root();
        let paths = paths(root.path());
        let timed_out = || {
            DaemonUnavailableOr::Other(RuntimeError::Io(io::Error::new(
                io::ErrorKind::TimedOut,
                "timed out connecting to the Quip daemon at daemon.sock",
            )))
        };
        let error = LaunchWait::terminal().unavailable(&paths, timed_out());
        assert_eq!(exit::code_for(error.as_ref()), ExitCode::Unreachable);
        assert_eq!(
            error.to_string(),
            "timed out connecting to the Quip daemon at daemon.sock; \
             start quip daemon run --endpoint URL in another terminal"
        );
        let error = LaunchWait::print(false, false).unavailable(&paths, timed_out());
        assert_eq!(exit::code_for(error.as_ref()), ExitCode::Error);
    }

    /// A wait that runs out while the daemon still drains to stop exits 8
    /// with what to do in both modes, not 1 with the bare refusal.
    #[test]
    fn a_wait_that_runs_out_on_a_draining_daemon_exits_8_with_the_advice() {
        let root = short_root();
        let paths = paths(root.path());
        let refusal = quip_types::ProtocolError::new(
            quip_types::ErrorCode::Busy,
            quip_types::SHUTDOWN_ADMISSION_CLOSED,
        );
        for wait in [LaunchWait::terminal(), LaunchWait::print(false, false)] {
            let error = wait.unavailable(
                &paths,
                DaemonUnavailableOr::Unavailable(DaemonUnavailable {
                    error: RuntimeError::Remote(refusal.clone()),
                    transition: DaemonTransition::Restarting,
                    waited: Duration::from_secs(150),
                }),
            );
            assert_eq!(exit::code_for(error.as_ref()), ExitCode::Unreachable);
            assert!(
                error
                    .to_string()
                    .ends_with("; the Quip daemon did not come back; run `quip doctor` to see why"),
                "{error}"
            );
        }
        // Another error that ends a wait, such as a socket this user cannot
        // open, keeps its exit code.
        let denied = || {
            DaemonUnavailableOr::Other(RuntimeError::Io(io::Error::from(
                io::ErrorKind::PermissionDenied,
            )))
        };
        for wait in [LaunchWait::terminal(), LaunchWait::print(false, false)] {
            let error = wait.unavailable(&paths, denied());
            assert_eq!(exit::code_for(error.as_ref()), ExitCode::Error);
        }
    }
}
