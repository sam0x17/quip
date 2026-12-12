//! A new turn that replaces a paused or interrupted run: that run's
//! executor may still be cleaning up, and the turn is answered Busy until it
//! finishes, as a resumed run is.

use super::{ActiveRun, protocol};
use quip_types::{Command, EXECUTOR_FINISHING, ErrorCode, ProtocolError, RunId};
use std::collections::HashMap;

/// Why `command` cannot start yet, or cannot start at all, while an executor
/// in `active` still owns the run it replaces, if one does.
///
/// Pausing or interrupting a run always moves it past its executor's epoch,
/// so the turn waits only when its lease names a later epoch. A lease at or
/// below the executor's names a turn that has run again since the client
/// read it, as after `/run-resume` or an agent's answer run, and can never
/// match, so it is refused at once rather than for as long as that turn runs.
pub(super) fn refusal(
    command: &Command,
    active: &HashMap<RunId, ActiveRun>,
) -> Option<ProtocolError> {
    let Command::BeginTurn {
        supersede: Some(lease),
        ..
    } = command
    else {
        return None;
    };
    let executor = active.get(&lease.run_id)?.lease;
    Some(if lease.epoch > executor.epoch {
        protocol(ErrorCode::Busy, EXECUTOR_FINISHING)
    } else {
        protocol(
            ErrorCode::Conflict,
            "the turn to replace has changed since it was read",
        )
    })
}
