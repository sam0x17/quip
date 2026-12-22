//! Configure a new, approved Antigravity session. The caller owns the process,
//! workspace consent and terminal. Only an explicit prompt starts a turn.

use super::{INVALID, Result, Workspace, refusal};
use quip_external_session::acp_options::{ConfigError, Select, Selection, SessionOptions};
use serde_json::json;
use std::time::Duration;
use tokio::io::{AsyncBufRead, AsyncWrite};
use tokio::time::timeout;

mod frame;
#[cfg(test)]
mod tests;
pub(super) mod turn;
mod wire;

use wire::Wire;

type Options<'a> = SessionOptions<Box<dyn Fn(&str) -> bool + 'a>>;
const UNCONFIRMED: &str =
    "Antigravity setup was interrupted. Check the session before trying again.";
const DEADLINE: Duration = Duration::from_secs(30);

/// There is at most one outstanding request, including while the agent
/// replaces the offered settings. A lost acknowledgement disables writes.
pub(super) struct Setup<'a, R, W> {
    workspace: &'a Workspace,
    wire: Wire<R, W>,
    session_id: String,
    options: Option<Options<'a>>,
}

impl<'a, R: AsyncBufRead + Unpin, W: AsyncWrite + Unpin> Setup<'a, R, W> {
    /// Only after a separate decision to start a native session. No session
    /// listing, history replay, terminal, filesystem or added MCP servers.
    pub(super) async fn start(workspace: &'a Workspace, input: R, output: W) -> Result<Self> {
        workspace.verify()?;
        let mut wire = Wire::new(input, output);
        let init = wire
            .request(
                "initialize",
                &json!({
                    "protocolVersion":1, "clientCapabilities":{},
                    "clientInfo":{"name":"quip","version":env!("CARGO_PKG_VERSION")}
                }),
                None,
            )
            .await?;
        if init["protocolVersion"] != 1
            || init
                .get("agentCapabilities")
                .is_some_and(|caps| !caps.is_object())
        {
            return Err(refusal("Antigravity setup requires ACP version 1."));
        }
        workspace.verify()?;
        let new = wire
            .request(
                "session/new",
                &json!({
                    "cwd": workspace.path(), "mcpServers":[]
                }),
                None,
            )
            .await?;
        workspace.verify()?;
        let sensitive: Box<dyn Fn(&str) -> bool + 'a> = Box::new(move |text| {
            workspace.secrets.redact_cut(text) != text
                || workspace.secrets.redact_generated(text) != text
        });
        let id = new["sessionId"].as_str().ok_or(INVALID)?;
        if sensitive(id) {
            return Err(refusal(
                "Antigravity returned a sensitive session identifier.",
            ));
        }
        let options = SessionOptions::from_new(&new, sensitive)?;
        Ok(Self {
            workspace,
            wire,
            session_id: id.into(),
            options: Some(options),
        })
    }

    /// Opaque data for a private recovery receipt only. Never interpolate
    /// into terminal text, a command, a filename or a log.
    pub(super) fn session_id(&self) -> &str {
        &self.session_id
    }

    /// Return the choices and the number of malformed controls omitted.
    /// Clone the chosen handle from this screen. Never submit a display name.
    pub(super) fn screen(&self) -> Result<(&[Select], usize)> {
        let options = self.options.as_ref().ok_or(UNCONFIRMED)?;
        Ok((options.controls(), options.invalid_controls()))
    }

    /// Safe to race with terminal input. The partial line stays in Wire if
    /// the read is cancelled. A true result means redraw the whole menu.
    pub(super) async fn update(&mut self) -> Result<bool> {
        self.options.as_ref().ok_or(UNCONFIRMED)?;
        let received = self.wire.receive().await;
        let mut options = self.options.take().ok_or(UNCONFIRMED)?;
        let changed = wire::notify(&mut options, &received?)?;
        self.options = Some(options);
        Ok(changed)
    }

    /// Drain ready notifications before resolving the user's choice. If the
    /// future is dropped, leave the connection unusable. Never retry a set.
    pub(super) async fn choose(&mut self, choice: &Selection) -> Result<()> {
        let mut options = self.options.take().ok_or(UNCONFIRMED)?;
        timeout(DEADLINE, self.wire.drain_ready(&mut options))
            .await
            .map_err(|_| UNCONFIRMED)??;
        self.workspace.verify()?;
        let change = match options.begin(choice) {
            Ok(change) => change,
            Err(stale) => {
                self.options = Some(options);
                return Err(stale.into());
            }
        };
        let result = self
            .wire
            .request(
                "session/set_config_option",
                change.params(),
                Some(&mut options),
            )
            .await?;
        self.workspace.verify()?;
        if result
            .get("sessionId")
            .is_some_and(|id| id.as_str() != Some(self.session_id.as_str()))
        {
            return Err(INVALID.into());
        }
        let confirmation = options.finish(&change, Some(&result));
        // A different, well-formed selection can be reviewed. A missing
        // or broken replacement leaves us unable to say what will run.
        if matches!(confirmation, Ok(()) | Err(ConfigError::Unconfirmed)) {
            self.options = Some(options);
        }
        Ok(confirmation?)
    }
}
