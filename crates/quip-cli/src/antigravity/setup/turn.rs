//! One user-approved ACP turn. No transcript, tools, account material or
//! conversation instructions are added to the supplied text.

use super::{DEADLINE, Options, Result, Setup, Wire, refusal, wire};
use serde_json::{Value, json};
use std::time::Duration;
use tokio::io::{AsyncBufRead, AsyncWrite};
use tokio::sync::oneshot;
use tokio::time::{Instant, sleep_until, timeout, timeout_at};

mod events;
mod permissions;

pub use events::{Event, ToolState};
pub use permissions::{Choice, Permission, Scope};

const UNCERTAIN: &str =
    "Antigravity did not confirm the turn. Inspect the session before sending anything else.";
const WRITE: Duration = Duration::from_secs(5);
const TURN: Duration = Duration::from_secs(3600);
const DRAIN: Duration = Duration::from_secs(15);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Stop {
    EndTurn,
    Length,
    TurnBudget,
    Refusal,
    Cancelled,
}

pub struct Outcome {
    pub stop: Stop,
    pub text: String,
    // Cancellation can race any terminal response, including completion.
    pub cancel_sent: bool,
}

impl<R: AsyncBufRead + Unpin, W: AsyncWrite + Unpin> Setup<'_, R, W> {
    /// Caller records the session and obtains consent to this exact text first.
    /// Deliver events synchronously without blocking the reader. Sending or
    /// dropping the cancellation handle starts a bounded drain. Dropping this
    /// future instead disables the session and leaves the outcome unknown.
    pub(in crate::antigravity) async fn prompt(
        &mut self,
        text: &str,
        mut cancel: oneshot::Receiver<()>,
        mut publish: impl FnMut(Event),
    ) -> Result<Outcome> {
        if text.trim().is_empty()
            || text.len() > 64 * 1024
            || text
                .chars()
                .any(|ch| crate::antigravity::unsafe_character(ch) && !matches!(ch, '\t' | '\n'))
            || self.workspace.secrets.redact_generated(text) != text
        {
            return Err(refusal(
                "Review the prompt. Send up to 64 KiB of text without credentials or terminal controls.",
            ));
        }
        let mut options = self.options.take().ok_or(UNCERTAIN)?;
        let changed = tokio::select! {
            biased;
            _ = &mut cancel => true,
            state = timeout(DEADLINE,self.wire.drain_ready(&mut options)) => {
                state.map_err(|_| UNCERTAIN)??
            }
        };
        self.workspace.verify()?;
        if changed || !matches!(cancel.try_recv(), Err(oneshot::error::TryRecvError::Empty)) {
            self.options = Some(options);
            return Err(refusal(
                "Prompt not sent. Review the current settings before continuing.",
            ));
        }

        let id = self.wire.begin_turn();
        let prompt = json!({"jsonrpc":"2.0","id":id,"method":"session/prompt","params":{
            "sessionId":self.session_id,"prompt":[{"type":"text","text":text}]
        }});
        let deadline = Instant::now() + TURN;
        write(&mut self.wire, &prompt, deadline).await?;
        let mut state = Turn {
            id,
            workspace: self.workspace,
            session: &self.session_id,
            events: events::Updates::new(&self.workspace.secrets),
            permissions: permissions::Pending::default(),
        };
        let (stop, cancel_sent) = state
            .run(&mut self.wire, &mut options, cancel, &mut publish, deadline)
            .await?;
        let text = state.events.finish();
        self.wire.end_turn();
        self.workspace.verify()?;
        self.options = Some(options);
        Ok(Outcome {
            stop,
            text,
            cancel_sent,
        })
    }
}

async fn write<R: AsyncBufRead + Unpin, W: AsyncWrite + Unpin>(
    wire: &mut Wire<R, W>,
    message: &Value,
    deadline: Instant,
) -> Result<()> {
    timeout_at(deadline.min(Instant::now() + WRITE), wire.send(message))
        .await
        .map_err(|_| UNCERTAIN)?
        .map_err(|_| UNCERTAIN.into())
}

struct Turn<'a> {
    id: u64,
    workspace: &'a super::Workspace,
    session: &'a str,
    events: events::Updates<'a>,
    permissions: permissions::Pending,
}

impl Turn<'_> {
    async fn run<R: AsyncBufRead + Unpin, W: AsyncWrite + Unpin>(
        &mut self,
        wire: &mut Wire<R, W>,
        options: &mut Options<'_>,
        mut cancel: oneshot::Receiver<()>,
        publish: &mut impl FnMut(Event),
        mut deadline: Instant,
    ) -> Result<(Stop, bool)> {
        let mut cancelling = false;
        loop {
            let frame = tokio::select! {
                biased;
                _ = sleep_until(deadline) => {
                    if cancelling { return Err(UNCERTAIN.into()); }
                    None
                }
                _ = &mut cancel, if !cancelling => None,
                message = wire.receive() => Some(message.map_err(|_| UNCERTAIN)?),
                (answer, stale) = self.permissions.decision(), if !cancelling => {
                    if self.workspace.verify().is_err() {
                        write(wire, &permissions::reply(&answer["id"], None), deadline).await?;
                        return Err(refusal("The workspace changed. Permission cancelled. Check the session before continuing."));
                    }
                    // A split update on the wire could already be changing
                    // the tool or its settings. Don't authorize past it.
                    if stale || wire.partial_frame() {
                        write(wire, &permissions::reply(&answer["id"], None), deadline).await?;
                        publish(Event::PermissionWithheld);
                        continue;
                    }
                    write(wire, &answer, deadline).await?;
                    continue;
                }
            };
            let Some(frame) = frame else {
                cancelling = true;
                deadline = Instant::now() + DRAIN;
                let cancel = json!({"jsonrpc":"2.0","method":"session/cancel","params":{"sessionId":self.session}});
                write(wire, &cancel, deadline).await?;
                while let Some(reply) = self.permissions.cancel_one() {
                    write(wire, &reply, deadline).await?;
                }
                continue;
            };
            if frame.get("method").is_none() {
                if self.permissions.has_pending() {
                    return Err(UNCERTAIN.into());
                }
                return Ok((self.terminal(&frame)?, cancelling));
            }
            if frame["params"]["sessionId"].as_str() != Some(self.session) {
                return Err(UNCERTAIN.into());
            }
            match frame["method"].as_str() {
                Some("session/update") => {
                    let changed = wire::notify(options, &frame).map_err(|_| UNCERTAIN)?;
                    let update = &frame["params"]["update"];
                    // Invalidate even a decision queued by the terminal before
                    // the changed tool or setting was read from the wire.
                    self.permissions.invalidate(update, changed);
                    if changed {
                        self.events.settings_changed();
                        publish(Event::SettingsChanged);
                    } else {
                        self.events.update(update, publish)?;
                    }
                }
                Some("session/request_permission") => {
                    if let Some(reply) =
                        self.permissions
                            .request(&frame, &mut self.events, cancelling, publish)?
                    {
                        write(wire, &reply, deadline).await?;
                    }
                }
                _ => return Err(UNCERTAIN.into()),
            }
        }
    }

    fn terminal(&self, frame: &Value) -> Result<Stop> {
        if frame["id"].as_u64() != Some(self.id)
            || frame.get("params").is_some()
            || frame.get("result").is_some() == frame.get("error").is_some()
        {
            return Err(UNCERTAIN.into());
        }
        if let Some(error) = frame.get("error") {
            if !error["message"].is_string() {
                return Err(UNCERTAIN.into());
            }
            return Err(refusal(match error["code"].as_i64().ok_or(UNCERTAIN)? {
                -32000 => "Antigravity requires agy login. Check the session before retrying.",
                -32002 => "Check the Antigravity workspace and session before retrying.",
                -32601 => "This Antigravity CLI does not support the requested operation.",
                _ => {
                    "Antigravity reported an error. Check the session, agy login --status and agy usage."
                }
            }));
        }
        let result = &frame["result"];
        if result
            .get("sessionId")
            .is_some_and(|id| id.as_str() != Some(self.session))
        {
            return Err(UNCERTAIN.into());
        }
        match result["stopReason"].as_str() {
            Some("end_turn") => Ok(Stop::EndTurn),
            Some("max_tokens") => Ok(Stop::Length),
            Some("max_turn_requests") => Ok(Stop::TurnBudget),
            Some("refusal") => Ok(Stop::Refusal),
            Some("cancelled") => Ok(Stop::Cancelled),
            _ => Err(UNCERTAIN.into()),
        }
    }
}
