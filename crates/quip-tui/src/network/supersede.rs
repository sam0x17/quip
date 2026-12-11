//! A prompt sent in place of the chat's paused or interrupted turn: the
//! daemon answers Busy while that turn's executor finishes, so the worker
//! retries the same command, and a refusal leaves the prompt in the editor
//! with `/run-resume` as the way to continue.

use super::{After, Pending, Update, launch_prompt::LAUNCH_PROMPT_WHILE_UNFINISHED};
use quip_types::{ClientAction, Command, EXECUTOR_FINISHING, ErrorCode, ProtocolError};

/// The status while the replaced turn's executor finishes.
pub(super) const WAITING: &str = "Waiting for the paused turn to stop; your prompt is sent next…";

/// Whether `pending` starts a turn in place of an unfinished one.
pub(super) fn replaces(pending: &Pending) -> bool {
    matches!(
        &pending.action,
        ClientAction::StartTurn(request)
            if matches!(request.command, Command::BeginTurn { supersede: Some(_), .. })
    )
}

/// Whether `error` holds back a prompt that replaces a turn only until that
/// turn's executor finishes. Other answers that ask for the same command
/// again, such as the active-run limit, keep their own status.
pub(super) fn waits_for_executor(pending: &Pending, error: &ProtocolError) -> bool {
    replaces(pending) && error.code == ErrorCode::Busy && error.message == EXECUTOR_FINISHING
}

/// The update for the daemon's refusal of a prompt that replaces a turn:
/// any conflict, such as a turn that changed or no longer qualifies since
/// the chat was read, keeps the draft with the `/run-resume` status.
pub(super) fn refused(pending: &Pending, error: &ProtocolError) -> Option<Update> {
    let After::Submit { draft } = &pending.after else {
        return None;
    };
    (error.code == ErrorCode::Conflict && replaces(pending)).then(|| Update::Error {
        message: LAUNCH_PROMPT_WHILE_UNFINISHED.into(),
        draft: Some(draft.clone()),
    })
}
