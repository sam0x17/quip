//! A fresh prompt can arrive before the previous executor exits, even
//! after the journal reports completion. Keep the same command pending.

use super::{After, Pending, Update, refusal};
use quip_types::{ClientAction, Command, EXECUTOR_FINISHING, ErrorCode, ProtocolError};

/// The status while the previous turn’s executor finishes.
pub(super) const WAITING: &str = "Waiting for the previous turn to stop. Your prompt is next…";

/// Whether `pending` starts a turn in place of an unfinished one.
pub(super) fn replaces(pending: &Pending) -> bool {
    matches!(
        &pending.action,
        ClientAction::StartTurn(request) | ClientAction::StartHeldTurn { request, .. }
            if matches!(request.command, Command::BeginTurn { supersede: Some(_), .. })
    )
}

/// Only the previous executor's final cleanup gets this status.
/// Other retryable answers, such as the active-run limit, keep their own text.
pub(super) fn waits_for_executor(pending: &Pending, error: &ProtocolError) -> bool {
    matches!(
        &pending.action,
        ClientAction::StartTurn(request) | ClientAction::StartHeldTurn { request, .. }
            if matches!(request.command, Command::BeginTurn { .. })
    ) && error.code == ErrorCode::Busy
        && error.message == EXECUTOR_FINISHING
}

/// Preserve the reason for a refusal, especially when the displayed
/// turn changed. Neither resuming a goal nor resuming the old run is a
/// prerequisite for chatting.
pub(super) fn refused(pending: &Pending, error: &ProtocolError) -> Option<Update> {
    let After::Submit { draft, .. } = &pending.after else {
        return None;
    };
    (error.code == ErrorCode::Conflict && replaces(pending)).then(|| Update::Error {
        message: format!(
            "{}. Your draft is preserved.",
            refusal(error).trim_end_matches('.')
        ),
        draft: Some(draft.clone()),
    })
}
