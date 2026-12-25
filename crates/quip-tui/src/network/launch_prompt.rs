//! The prompt a command line gives with `--continue`, `--session` or
//! `--resume`, sent to the chat the launch opens once it is shown.

use super::{OTHER_BRANCH_RUN, PromptOrigin, Update, Worker, prompt_pending};
use crate::TuiError;
use quip_runtime::prompt::UserPrompt;
use quip_types::{GoalStatusKind, Run, RunState, Session, SessionId};

/// A prompt from the command line alone never replaces a stopped turn.
pub(super) const LAUNCH_PROMPT_WHILE_STOPPED: &str =
    "Send the draft to start a new turn in this chat.";
pub(super) const LAUNCH_PROMPT_WHILE_UNFINISHED: &str =
    "Use /run-resume to continue the unfinished turn. Your draft is preserved.";
pub(super) const LAUNCH_PROMPT_WHILE_HELD: &str =
    "Send the draft to chat while the goal is on hold, or use /goal resume to continue the goal.";
/// The status when the command line's prompt finds its chat working on a
/// turn that another client or a goal started.
pub(super) const LAUNCH_PROMPT_WHILE_WORKING: &str = "This chat is still working on a turn. Your prompt is in the editor: send it to steer the turn, or queue it as a follow-up.";

impl Worker {
    /// Sends the command line's prompt to the chat just shown, as if it was
    /// typed there: to a sub-agent's chat as guidance, and to any other
    /// chat as a new turn. A chat with a turn it has not finished,
    /// `unfinished`, cannot start one, as the daemon allows one per chat on
    /// whichever branch, so the prompt waits in the editor, with the reason
    /// in the status.
    pub(super) async fn send_launch_prompt(
        &mut self,
        session: Session,
        prompt: UserPrompt,
        unfinished: Option<Run>,
    ) -> Result<(), TuiError> {
        // As for typed text, a sub-agent's chat whose assignment could not
        // be read when it was shown reads it again.
        let agent = match self.agent_card {
            Some(_) => true,
            None => match self.own_agent(&session).await {
                Ok(agent) => agent.is_some(),
                Err(error) => {
                    self.error(error, Some(prompt.text)).await;
                    return Ok(());
                }
            },
        };
        if !agent && let Some(run) = unfinished.filter(|run| !run.state.is_terminal()) {
            let working = matches!(run.state, RunState::Running | RunState::Waiting);
            let message = if run.branch_id != session.active_branch {
                OTHER_BRANCH_RUN
            } else if working && !run.pause_requested {
                LAUNCH_PROMPT_WHILE_WORKING
            } else if !working
                && session.parent_id.is_none()
                && matches!(&self.goal_card, Some(Some(card)) if card.id.is_some()
                    && matches!(card.status, GoalStatusKind::Paused | GoalStatusKind::Blocked))
            {
                LAUNCH_PROMPT_WHILE_HELD
            } else if matches!(&self.goal_card, Some(Some(card)) if !card.status.is_terminal()) {
                super::GOAL_RESUME
            } else if !working && session.parent_id.is_none() && self.private_scope.is_none() {
                LAUNCH_PROMPT_WHILE_STOPPED
            } else {
                LAUNCH_PROMPT_WHILE_UNFINISHED
            };
            self.emit(Update::Error {
                message: message.into(),
                draft: Some(prompt.text),
            })
            .await;
            return Ok(());
        }
        let expanded = match self
            .expand_template(
                session.id,
                session.active_branch,
                &prompt,
                PromptOrigin::Launch,
            )
            .await
        {
            Ok(expanded) => expanded,
            Err(error) => {
                self.error(error, Some(prompt.text)).await;
                return Ok(());
            }
        };
        if agent {
            // Sending guidance finishes its command, which can attach again.
            return Box::pin(self.attach_agent_guidance(&session, prompt, expanded)).await;
        }
        let branch = self.branch.clone().expect("attached branch");
        match prompt_pending(session, branch, &prompt, expanded.as_deref(), None, None) {
            Ok(pending) => self.stage_interactive_prompt(pending).await,
            Err(error) => self.error(error, Some(prompt.text)).await,
        }
        Ok(())
    }

    /// Returns the command line's prompt for the chat `id` to the editor,
    /// with its CLI prefix and attachments, and `error` as the reason it was
    /// not sent. Once its chat is shown, the prompt never waits for a later
    /// time that chat is shown.
    pub(super) async fn return_launch_prompt(
        &mut self,
        id: SessionId,
        prompt: UserPrompt,
        error: TuiError,
    ) {
        self.stage_launch_prompt(id, &prompt).await;
        self.error(error, Some(prompt.text)).await;
    }
}

pub(super) use quip_runtime::prompt::markers::BLOCKED;

pub(super) fn blocked(text: &str, files: &[quip_runtime::prompt::Attachment]) -> bool {
    crate::terminal::markers::marked(text) || blocked_files(files)
}

// A CLI launch can carry files captured by UserPrompt::with_files. Only
// the original prompt can prove their contents, never a matching draft.
pub(super) fn blocked_launch(prompt: &UserPrompt) -> bool {
    prompt.blocked_launch_input() || blocked_files(&prompt.attachments)
}

fn blocked_files(files: &[quip_runtime::prompt::Attachment]) -> bool {
    files
        .iter()
        .any(|file| crate::app::upgrade::blocked_attachment(&file.item, file.pending_bytes()))
}

/// Reject the entire prompt before reserving a new chat, staging uploads or
/// retaining a draft. Never interpret a command-line argument as a secret.
pub(super) fn without_protected_input(mut launch: crate::Launch) -> crate::Launch {
    use crate::LaunchMode;
    use zeroize::Zeroize;
    let prompt = match &mut launch.mode {
        LaunchMode::New { initial_prompt, .. }
        | LaunchMode::Resume { initial_prompt, .. }
        | LaunchMode::Continue { initial_prompt, .. } => initial_prompt,
    };
    if let Some(mut rejected) = prompt.take_if(|p| blocked_launch(p)) {
        rejected.text.zeroize();
        launch.warnings.push(BLOCKED.into());
    }
    launch
}

/// A template can form a marker with the last few characters of stdin.
pub(super) fn check_expansion(prompt: &UserPrompt, mut text: String) -> Result<String, TuiError> {
    use crate::terminal::markers::{marked, marked_edit};
    use zeroize::Zeroize;
    if marked(&text) || marked_edit(prompt.input_prefix(), &text, "") {
        text.zeroize();
        return Err(TuiError::Message(BLOCKED.into()));
    }
    Ok(text)
}
