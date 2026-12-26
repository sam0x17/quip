//! Remote reads and recovery of an already attached saved chat.

use super::*;

pub(super) fn timeout(action: &ClientAction) -> Duration {
    match action {
        ClientAction::StoreImageBlob { .. }
        | ClientAction::StoreTextBlob { .. }
        | ClientAction::GetQueuedDraft { .. } => Duration::from_secs(120),
        ClientAction::Execute(request)
            if matches!(
                request.command,
                Command::QueueInput { .. }
                    | Command::QueueWorkspaceInput { .. }
                    | Command::QueueGoalInput { .. }
                    | Command::TakeQueuedInput { .. }
                    | Command::TakeQueuedInputs { .. }
                    | Command::TakePausedInputs { .. }
            ) =>
        {
            Duration::from_secs(120)
        }
        // A 2 MiB history page alone takes over three seconds at 5 Mbit/s.
        // Rebinding and rereading it with the control deadline never catches up.
        ClientAction::StartTurn(_)
        | ClientAction::StartHeldTurn { .. }
        | ClientAction::SteerTurn(_)
        | ClientAction::ReadBranch { .. }
        | ClientAction::ReadBranchAfter { .. }
        | ClientAction::ReadSessionTree { .. }
        | ClientAction::GetSessionNode { .. }
        | ClientAction::GetToolSummaries { .. }
        | ClientAction::GetToolPatch { .. }
        | ClientAction::ListSessionPage { .. }
        | ClientAction::ListSessionCards { .. } => Duration::from_secs(30),
        _ => REQUEST_TIMEOUT,
    }
}

/// Only a durable command can recover a receipt. An interrupted upload
/// grants no permission to send a new prompt to an archive.
pub(super) fn command_id(action: &ClientAction) -> Option<CommandId> {
    match action {
        ClientAction::Execute(request)
        | ClientAction::StartTurn(request)
        | ClientAction::StartHeldTurn { request, .. }
        | ClientAction::ResumeTurn(request)
        | ClientAction::CancelTurn(request) => Some(request.id),
        ClientAction::GoalCommand(request) => Some(request.id),
        ClientAction::AgentCommand(request) => Some(request.id),
        _ => None,
    }
}

impl Worker {
    /// An archived chat refuses new bindings. Its metadata and receipts are
    /// still in the durable journal. Never keep this unbound socket for use
    /// by another request, or substitute a chat with the same name.
    pub(super) async fn archived_reply(
        &mut self,
        client: &mut Client,
        session_id: SessionId,
        action: ClientAction,
        limit: Duration,
        refusal: ProtocolError,
    ) -> Result<ServerResult, TuiError> {
        let poll = matches!(action,
            ClientAction::GetSession { session_id: id }
            | ClientAction::GetSessionActivity { session_id: id, .. }
            if id == session_id);
        let expected = self
            .link
            .lost_receipt
            .filter(|(id, command)| session_id == *id && command_id(&action) == Some(*command))
            .map(|(_, command)| command);
        if !poll && expected.is_none() {
            return Err(refusal.into());
        }
        let read = if poll {
            action.clone()
        } else {
            ClientAction::GetSession { session_id }
        };
        let metadata = exchange(client, read).await?;
        if !matches!(&metadata,
            ServerResult::Session(session) | ServerResult::SessionActivity { session, .. }
            if session.id == session_id && session.archived)
        {
            return Err(TuiError::Message(
                "Cannot verify the archived remote chat.".into(),
            ));
        }
        if poll {
            self.answered().await;
            return Ok(metadata);
        }
        // The command ID and request body are unchanged. The daemon checks
        // the saved receipt before it rejects new work for an archived chat.
        let reply = exchange_within(client, action, limit).await;
        if reply.as_ref().is_err_and(|error| self.is_outage(error)) {
            return reply;
        }
        self.answered().await;
        let receipt = reply?;
        let received = match &receipt {
            ServerResult::Command(outcome) => Some(outcome.command_id),
            ServerResult::GoalCommand(outcome) => Some(outcome.command_id),
            ServerResult::AgentCommand(outcome) => Some(outcome.command_id),
            _ => None,
        };
        if received != expected {
            return Err(TuiError::Message(
                "Unexpected archived command receipt.".into(),
            ));
        }
        self.link.lost_receipt = None;
        Ok(receipt)
    }
}
