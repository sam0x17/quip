//! The queue of a turn that Escape paused: the client takes it back into the
//! editor. The take is all or none, so when the daemon refuses it, as when
//! the queue is longer than the editor's room, every message stays queued
//! for the next turn.

use super::{After, Pending, Update, refusal};
use quip_types::ProtocolError;

/// The status when the daemon refuses the take after a pause, with its
/// reason. This is client-extras' overflow text, which the wave-2 plan adopts,
/// without its `Requesting pause; waiting for tool cleanup.` tail: the pause
/// went first and the daemon accepted it before the take was sent.
pub(super) fn stays_queued(reason: &str) -> String {
    format!(
        "Queued messages stay queued: {}.",
        reason.trim().trim_end_matches('.')
    )
}

/// The update for the daemon's refusal of the take after a pause. Alt+Up's
/// take keeps the daemon's own text.
pub(super) fn refused(pending: &Pending, error: &ProtocolError) -> Option<Update> {
    matches!(pending.after, After::TakeAfterPause { .. }).then(|| Update::Error {
        message: stays_queued(&refusal(error)),
        draft: None,
    })
}
