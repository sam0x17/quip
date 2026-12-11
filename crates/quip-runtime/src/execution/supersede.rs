//! The run whose executor a command waits for: a resumed run, or the
//! paused or interrupted one a new turn replaces, may still have its
//! executor cleaning up, and the command is answered Busy until it finishes.

use quip_types::{Command, RunId};

/// The run `command` continues or replaces, if any.
pub(super) fn finishing_run(command: &Command) -> Option<RunId> {
    match command {
        Command::ResumeRun { run_id, .. } => Some(*run_id),
        Command::BeginTurn { supersede, .. } => supersede.map(|lease| lease.run_id),
        _ => None,
    }
}
