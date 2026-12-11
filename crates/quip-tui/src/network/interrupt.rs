//! The queue of a turn that Escape paused: the client takes it back into the
//! editor, and when it is longer than the editor's room the daemon refuses
//! the take and leaves every message queued for the next turn.

use super::{After, Pending, Update, refusal};
use quip_types::{ErrorCode, ProtocolError, QUEUED_INPUTS_TOO_LARGE};

/// The status when the queue of a turn that Escape paused does not fit the
/// editor beside the draft.
pub(super) const TOO_LARGE: &str =
    "Queued messages stay queued; they are too large for the editor.";

/// The update for the daemon's refusal of the take after a pause because
/// the queue is too large. Alt+Up's take keeps the daemon's own text.
pub(super) fn refused(pending: &Pending, error: &ProtocolError) -> Option<Update> {
    (matches!(pending.after, After::TakeQueuedInputs { after_pause: true })
        && error.code == ErrorCode::InvalidRequest
        && refusal(error) == QUEUED_INPUTS_TOO_LARGE)
        .then(|| Update::Error {
            message: TOO_LARGE.into(),
            draft: None,
        })
}
