//! External mail (gent-host): `quip deliver` hands one message from outside
//! Quip to one chat. The journal accepts it as waking mail under the
//! coordination policy; mail that wakes an idle chat starts its turn here,
//! so the receipt can name the run.

use super::*;

impl Supervisor {
    pub(in crate::execution) async fn deliver_external(
        &mut self,
        request: ExternalMailRequest,
    ) -> std::result::Result<ServerResult, ProtocolError> {
        let policy = self.coordination.policy(self.coordination.settings());
        let session = request.session_id;
        let outcome = self
            .journal
            .call(move |store| store.deliver_external(&request, &policy, crate::now_ms()))
            .await
            .map_err(store_error)?;
        let ExternalMailOutcome::Accepted(mut receipt) = outcome else {
            return Ok(ServerResult::ExternalMail(Box::new(outcome)));
        };
        if !receipt.duplicate {
            self.coordination.signal();
            if receipt.disposition == ExternalDisposition::StartedTurn && receipt.run_id.is_none() {
                // The pass the signal asks for, run now. A failure here
                // fails the scheduler's own next pass the same way, which
                // reports it; the mail is already accepted.
                if let Err(error) = self.schedule_agents().await {
                    eprintln!(
                        "quip: external mail was accepted, but its turn did not start: {error}"
                    );
                }
                let mail = receipt.mail_id;
                receipt.run_id = self
                    .journal
                    .call(move |store| store.external_mail_run(session, mail))
                    .await
                    .ok()
                    .flatten();
            }
        }
        Ok(ServerResult::ExternalMail(Box::new(
            ExternalMailOutcome::Accepted(receipt),
        )))
    }
}

/// The policy a daemon with no engine accepts external mail under: it starts
/// no turns, so mail to an idle chat is held until a daemon with an engine
/// opens the journal.
pub(crate) fn stopped_policy() -> AgentPolicy {
    let mut policy = AgentPolicy::new(String::new());
    policy.engine_available = false;
    policy
}
