//! `/login`'s Recheck runs on its own daemon connection: the daemon runs
//! Claude Code or Codex and probes the endpoint, which can take far longer
//! than the chat worker's two-second request cycle.
use super::*;
use tokio::task::JoinSet;

/// The daemon bounds each spawned query and the probe; a credential
/// command runs within its own timeout first.
const REPLY_TIMEOUT: Duration = Duration::from_secs(5 * 60);

#[derive(Default)]
pub(super) struct Checks(JoinSet<()>);

impl Worker {
    /// Starts a check; its report arrives as an update. The app runs one
    /// per provider at a time.
    pub(super) async fn check_provider(
        &mut self,
        session_id: SessionId,
        provider: ExternalProviderId,
    ) {
        while self.provider_checks.0.try_join_next().is_some() {}
        let Some(private) = self
            .attached
            .as_ref()
            .filter(|session| session.id == session_id && self.anonymous.is_none())
            .map(|_| self.private_scope == Some(session_id))
        else {
            self.emit(Update::ProviderCheck {
                session_id,
                provider,
                result: Err("The active chat changed before the check started.".into()),
            })
            .await;
            return;
        };
        let paths = self.paths.clone();
        let updates = self.updates.clone();
        self.provider_checks.0.spawn(async move {
            let result = match extensions::own_connection(
                &paths,
                session_id,
                private,
                ClientAction::CheckProvider {
                    session_id,
                    provider,
                },
                REPLY_TIMEOUT,
                "the daemon did not finish the provider check",
            )
            .await
            {
                Ok(ServerResult::ProviderCheck(report)) => Ok(report),
                Ok(_) => Err("unexpected provider check response".to_owned()),
                Err(error) => {
                    Err(away_from_tui(&paths, &error).unwrap_or_else(|| error.to_string()))
                }
            };
            let _ = updates
                .send(Update::ProviderCheck {
                    session_id,
                    provider,
                    result,
                })
                .await;
        });
    }
}
