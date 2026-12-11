//! A chat's resource inventory, read when the chat is attached, and `/reload`'s daemon half.
//!
//! Both are read on the worker's own connection, within its two-second request cycle. mcp
//! MR10's version of this module, on the resources lane, reads them on connections of their
//! own with a 30-second wait, and asks the daemon's resource reload that its MR9 adds; it
//! replaces this one when the two lanes meet.
use super::*;

impl Worker {
    async fn read_inventory(
        &mut self,
        session_id: SessionId,
    ) -> Result<ResourceInventory, TuiError> {
        match self
            .ask(ClientAction::GetSessionResources { session_id })
            .await?
        {
            ServerResult::SessionResources(resources) => Ok(resources),
            _ => Err(TuiError::Message(
                "unexpected resource inventory response".into(),
            )),
        }
    }

    /// Reads the attached chat's inventory for the listing and slash completion. A read that
    /// failed lists why among the diagnostics.
    pub(super) async fn resources(&mut self, session_id: SessionId) {
        let inventory = self
            .read_inventory(session_id)
            .await
            .unwrap_or_else(|error| ResourceInventory {
                diagnostics: vec![error.to_string()],
                ..Default::default()
            });
        self.emit(Update::Resources {
            session_id,
            inventory,
        })
        .await;
    }

    /// `/reload`'s daemon half: the chat's resources read again, then its extensions
    /// restarted. The answer arrives as [`Update::Reloaded`], also when the chat is no longer
    /// attached or a command waits for its receipt, so the terminal never waits for one that
    /// was not sent.
    ///
    /// "Apply saved settings / reload resources" may have restarted the daemon, which closed
    /// the connection the worker held, so a read whose connection closed is made once more on
    /// a new one. A read that timed out, as under load, or that the daemon refused is not
    /// repeated, and a failed read restarts nothing.
    pub(super) async fn reload_resources(&mut self, session_id: SessionId) {
        let refusal = if !self
            .attached
            .as_ref()
            .is_some_and(|session| session.id == session_id)
        {
            Some("the chat is no longer open")
        } else if self.pending.is_some() || self.pending_attach.is_some() || self.summary.is_some()
        {
            Some("a previous command is waiting for its receipt")
        } else {
            None
        };
        if let Some(refusal) = refusal {
            self.emit(Update::Reloaded {
                session_id,
                result: Err(refusal.into()),
            })
            .await;
            return;
        }
        let mut result = self.read_inventory(session_id).await;
        if result.as_ref().is_err_and(lost_connection) {
            result = self.read_inventory(session_id).await;
        }
        let reloaded = result.is_ok();
        self.emit(Update::Reloaded {
            session_id,
            result: result.map_err(|error| error.to_string()),
        })
        .await;
        if reloaded {
            self.list_extension_commands(session_id, true);
        }
    }
}

/// Whether a request failed because the connection it went out on was closed, which a
/// timeout, a refusal or a reply the client cannot read is not.
fn lost_connection(error: &TuiError) -> bool {
    matches!(
        error,
        TuiError::Io(_) | TuiError::Runtime(RuntimeError::Io(_))
    )
}
