//! A prompt sent in place of the chat's stopped turn: the
//! daemon answers Busy while that turn's executor finishes, so the worker
//! retries the same command. A refusal leaves the prompt in the editor.

use super::{After, Pending, Update, refusal};
use quip_types::{ClientAction, Command, EXECUTOR_FINISHING, ErrorCode, ProtocolError};

/// The status while the replaced turn's executor finishes.
pub(super) const WAITING: &str = "Waiting for the previous turn to stop. Your prompt is next…";

/// Whether `pending` starts a turn in place of an unfinished one.
pub(super) fn replaces(pending: &Pending) -> bool {
    matches!(
        &pending.action,
        ClientAction::StartTurn(request) | ClientAction::StartHeldTurn { request, .. }
            if matches!(request.command, Command::BeginTurn { supersede: Some(_), .. })
    )
}

/// Whether `error` holds back a prompt that replaces a turn only until that
/// turn's executor finishes. Other answers that ask for the same command
/// again, such as the active-run limit, keep their own status.
pub(super) fn waits_for_executor(pending: &Pending, error: &ProtocolError) -> bool {
    replaces(pending) && error.code == ErrorCode::Busy && error.message == EXECUTOR_FINISHING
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
