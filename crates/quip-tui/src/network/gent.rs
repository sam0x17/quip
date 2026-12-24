//! A reviewed Gent request belongs to one connection. No reconnect,
//! rediscovery, command receipt or retry may carry a decision across.
use super::*;
use tokio::sync::oneshot;

pub(crate) struct GentEntry {
    pub session_id: SessionId,
    pub review: Box<GentSecretReview>,
    pub launch: Box<GentSecretLaunch>,
    /// The worker holds the original socket until the UI gives it back.
    /// Receiver loss revokes the handoff, including during terminal input.
    pub finished: oneshot::Sender<()>,
}

impl GentEntry {
    pub(crate) fn matches_review(&self) -> bool {
        let review = &self.review;
        let launch = &self.launch;
        !review.authorize
            && review.request_id == launch.request_id
            && review.node_id == launch.node_id
            && review.chat_id == launch.chat_id
            && review.registration_generation == launch.registration_generation
            && review.expires_at == launch.expires_at
    }
}

impl Worker {
    fn live_gent(&self, session_id: SessionId) -> bool {
        self.client
            .as_ref()
            .is_some_and(|client| !client.needs_reconnect())
            && !self.command_pending()
            && self.anonymous.is_none()
            && self.private_scope.is_none()
            && self.attached.as_ref().is_some_and(|chat| {
                chat.id == session_id && chat.parent_id.is_none() && !chat.archived
            })
    }

    /// An immediate typed or launch prompt can beat the first refresh
    /// tick. Opt in on the already attached socket before a fresh turn.
    /// Retries and queue delivery bypass this step.
    pub(super) async fn stage_interactive_prompt(&mut self, pending: Pending) {
        let action = match &pending.after {
            After::Upload { submit, .. } => &submit.action,
            _ => &pending.action,
        };
        if self.mailbox.is_none()
            && let ClientAction::StartTurn(request) = action
            && let Command::BeginTurn {
                session_id,
                from_queue: None,
                ..
            } = request.command
            && self.live_gent(session_id)
        {
            // Keep the mailbox request off the stack shared by dispatch,
            // directory recovery and reattachment during a launch.
            Box::pin(self.refresh_mailbox(session_id)).await;
        }
        self.pending = Some(pending);
    }

    async fn gent_answer(
        &mut self,
        session_id: SessionId,
        review: CommandId,
        decision: GentSecretDecision,
    ) -> Option<ServerResult> {
        if !self.live_gent(session_id) {
            return None;
        }
        let request = ClientAction::GentSecretDecision {
            session_id,
            review,
            decision,
        };
        self.ask_within(request, Duration::from_secs(6)).await.ok()
    }

    pub(super) async fn gent_decision(
        &mut self,
        session_id: SessionId,
        id: CommandId,
        decision: GentSecretDecision,
    ) -> bool {
        use GentSecretDecision::*;
        let Some(review) = self
            .mailbox
            .as_ref()
            .and_then(|summary| summary.gent_secret.clone())
        else {
            return false;
        };
        if review.id != id
            || self.gent_review != Some(id)
            || !self.live_gent(session_id)
            || review.expires_at <= quip_runtime::now_ms() / 1000
            || !matches!(
                (review.authorize, decision),
                (_, Skip) | (true, Allow) | (false, Open | Done)
            )
            || (decision == Open
                && (self.paths.is_remote() || self.client.as_ref().is_none_or(Client::is_remote)))
        {
            return false;
        }
        // Consume before the write, including on a timeout or lost response.
        self.gent_review = None;
        let Some(ServerResult::GentSecretReviewed { launch }) =
            self.gent_answer(session_id, id, decision).await
        else {
            return false;
        };
        if decision != Open {
            return launch.is_none();
        }
        let Some(launch) = launch else {
            return false;
        };
        let (finished, mut done) = oneshot::channel();
        let entry = GentEntry {
            session_id,
            review,
            launch,
            finished,
        };
        if !entry.matches_review() {
            // Reject substituted launch details without opening any terminal.
            let _ = self.gent_answer(session_id, id, Done).await;
            return false;
        }
        let expected = entry.review.clone();
        self.emit(Update::GentEntry(Box::new(entry))).await;
        // Do not process other commands or rebind while the helper owns the
        // terminal. The normal refresh tick resumes when this call returns.
        loop {
            tokio::select! {
                biased;
                _ = &mut done => break,
                _ = tokio::time::sleep(Duration::from_secs(1)) => {}
            }
            let poll = ClientAction::GetMailboxSummary {
                session_id,
                gent_secrets: true,
            };
            if !self.live_gent(session_id)
                || !matches!(self.ask(poll).await,
                    Ok(ServerResult::MailboxSummary(summary)) if summary.gent_secret.as_ref() == Some(&expected))
            {
                return false;
            }
        }
        // Open only authorizes a private UI. The helper's process status
        // says nothing about delivery. Ask Gent even after a cancellation.
        matches!(
            self.gent_answer(session_id, id, Done).await,
            Some(ServerResult::GentSecretReviewed { launch: None })
        )
    }
}
