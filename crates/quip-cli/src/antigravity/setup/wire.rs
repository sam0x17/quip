//! Bounded ACP v1 framing and one outstanding client request at a time.

use super::{DEADLINE, INVALID, Options, Result, UNCONFIRMED, frame, refusal};
use serde_json::{Value, json};
use tokio::io::{AsyncBufRead, AsyncBufReadExt, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::time::timeout;

// Both phases enforce a per-frame limit. Reset the input budget at each boundary.
const MAX_FRAME: usize = 1024 * 1024;
const LIMIT: &str = "Antigravity exceeded the session setup limits.";

pub(super) struct Wire<R, W> {
    input: R,
    output: W,
    sequence: u64,
    buffer: Vec<u8>,
    bytes: usize,
    frames: usize,
}

impl<R: AsyncBufRead + Unpin, W: AsyncWrite + Unpin> Wire<R, W> {
    pub(super) fn new(input: R, output: W) -> Self {
        Self {
            input,
            output,
            sequence: 0,
            buffer: Vec::new(),
            bytes: 8 * MAX_FRAME,
            frames: 4096,
        }
    }

    pub(super) async fn receive(&mut self) -> Result<Value> {
        let max = self.bytes.min(MAX_FRAME);
        if self.frames == 0 || max == 0 {
            return Err(refusal(LIMIT));
        }
        let capacity = max + 1 - self.buffer.len();
        (&mut self.input)
            .take(capacity as u64)
            .read_until(b'\n', &mut self.buffer)
            .await
            .map_err(|_| UNCONFIRMED)?;
        if self.buffer.len() > max {
            return Err(refusal(LIMIT));
        }
        if !self.buffer.ends_with(b"\n") {
            return Err(UNCONFIRMED.into());
        }
        self.bytes -= self.buffer.len();
        self.frames -= 1;
        let value = frame::decode(&self.buffer).ok_or(INVALID)?;
        self.buffer.clear();
        if value["jsonrpc"] != "2.0" {
            return Err(INVALID.into());
        }
        Ok(value)
    }

    pub(super) async fn drain_ready(&mut self, options: &mut Options<'_>) -> Result<bool> {
        let mut changed = false;
        loop {
            let incoming = tokio::select! {
                biased;
                item = self.receive() => item?,
                _ = std::future::ready(()) => {
                    if self.buffer.is_empty() {
                        return Ok(changed);
                    }
                    // Finish an update already in progress before a write.
                    self.receive().await?
                }
            };
            changed |= notify(options, &incoming)?;
        }
    }

    pub(super) fn begin_turn(&mut self) -> u64 {
        self.bytes = 16 * MAX_FRAME;
        self.frames = 65_536;
        self.sequence += 1;
        self.sequence
    }

    pub(super) fn partial_frame(&self) -> bool {
        !self.buffer.is_empty()
    }

    pub(super) fn end_turn(&mut self) {
        self.bytes = 8 * MAX_FRAME;
        self.frames = 4096;
    }

    pub(super) async fn send(&mut self, message: &Value) -> Result<()> {
        let mut data = serde_json::to_vec(message).map_err(|_| INVALID)?;
        data.push(b'\n');
        if data.len() > MAX_FRAME {
            return Err(refusal(LIMIT));
        }
        self.output
            .write_all(&data)
            .await
            .map_err(|_| UNCONFIRMED)?;
        self.output.flush().await.map_err(|_| UNCONFIRMED)?;
        Ok(())
    }

    pub(super) async fn request(
        &mut self,
        method: &'static str,
        params: &Value,
        mut options: Option<&mut Options<'_>>,
    ) -> Result<Value> {
        self.sequence += 1;
        let id = self.sequence;
        let request = json!({"jsonrpc":"2.0","id":id,"method":method,"params":params});
        timeout(DEADLINE, async {
            self.send(&request).await?;
            loop {
                let mut reply = self.receive().await?;
                if reply.get("method").is_some() {
                    // No session is bound during initialize or session/new.
                    notify(options.as_deref_mut().ok_or(INVALID)?, &reply)?;
                    continue;
                }
                if reply["id"].as_u64() != Some(id)
                    || reply.get("params").is_some()
                    || reply.get("result").is_some() == reply.get("error").is_some()
                {
                    return Err(INVALID.into());
                }
                if let Some(error) = reply.get("error") {
                    if !error["message"].is_string() {
                        return Err(INVALID.into());
                    }
                    let advice = match error["code"].as_i64().ok_or(INVALID)? {
                        -32000 => "Sign in to Antigravity with agy login.",
                        -32002 => "Check the Antigravity workspace and session.",
                        -32601 => "This Antigravity CLI does not support the requested setup step.",
                        -32602 => "Antigravity rejected the selection. Review its current choices.",
                        _ => "Antigravity setup failed. Check agy login --status and agy usage.",
                    };
                    return Err(refusal(advice));
                }
                if !reply["result"].is_object() {
                    return Err(INVALID.into());
                }
                return Ok(reply["result"].take());
            }
        })
        .await
        .map_err(|_| UNCONFIRMED)?
    }
}

/// No client requests or permissions at setup, even if the request ID
/// happens to match an outgoing one. SessionOptions validates the session.
pub(super) fn notify(options: &mut Options<'_>, message: &Value) -> Result<bool> {
    if message["method"] != "session/update"
        || message["params"]["update"]
            .get("sessionId")
            .is_some_and(|id| id != &message["params"]["sessionId"])
        || ["id", "result", "error"]
            .iter()
            .any(|key| message.get(*key).is_some())
        || message["params"]["update"]["sessionUpdate"]
            .as_str()
            .is_none_or(|kind| kind.trim().is_empty())
    {
        return Err(INVALID.into());
    }
    Ok(options.notify(&message["params"])?)
}
