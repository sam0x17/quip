//! A new turn that replaces a paused or interrupted run: that run's
//! executor may still be cleaning up, and the turn is answered Busy until it
//! finishes, as a resumed run is.

use super::{ActiveRun, protocol};
use quip_types::{Command, ErrorCode, ProtocolError, RunId};
use std::collections::HashMap;

/// Why `command` cannot start yet while an executor in `active` still owns
/// the run it replaces, if one does.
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
    active.contains_key(&lease.run_id).then(|| {
        protocol(
            ErrorCode::Busy,
            "previous executor is still finishing; retry the same command ID",
        )
    })
}
