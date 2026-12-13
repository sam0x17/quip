//! The chat `quip continue` opens: the most recent root chat in a directory,
//! asked for in one request (performance design R-P14).

use super::Worker;
use crate::TuiError;
use quip_runtime::RuntimeError;
use quip_types::*;
use std::path::Path;

impl Worker {
    /// The most recently updated chat stored in the canonical directory
    /// `cwd` that is neither deleted nor a sub-agent's. The daemon finds it
    /// in one read (`LatestSessionAt`). A daemon that cannot read that
    /// request, and a directory that is not UTF-8, which no stored directory
    /// equals, are answered as before, by reading the chat list page by
    /// page, newest first, until a chat matches.
    pub(super) async fn latest_session_at(
        &mut self,
        cwd: &Path,
    ) -> Result<Option<SessionId>, TuiError> {
        if let Some(text) = cwd.to_str() {
            match self
                .ask(ClientAction::LatestSessionAt { cwd: text.into() })
                .await
            {
                Ok(ServerResult::SessionMatch(session)) => {
                    return Ok(session.map(|session| session.id));
                }
                Ok(_) => return Err(TuiError::Message("unexpected latest chat response".into())),
                Err(TuiError::Runtime(RuntimeError::Remote(error)))
                    if error.code == ErrorCode::InvalidRequest => {}
                Err(error) => return Err(error),
            }
        }
        let mut before = None;
        loop {
            let page = self.sessions(before).await?;
            if page.is_empty() {
                return Ok(None);
            }
            if let Some(session) = page.iter().find(|session| {
                !session.archived && session.parent_id.is_none() && Path::new(&session.cwd) == cwd
            }) {
                return Ok(Some(session.id));
            }
            before = page.last().map(|session| SessionCursor {
                updated_at: session.updated_at,
                id: session.id,
            });
        }
    }
}
