use crate::{Result, RuntimeError, RuntimePaths, framing};
use quip_types::*;
use tokio::{io::BufReader, net::UnixStream};

pub struct Client {
    stream: Option<BufReader<UnixStream>>,
}

impl Client {
    pub async fn connect(paths: &RuntimePaths) -> Result<Self> {
        let stream = UnixStream::connect(paths.socket()).await?;
        if stream.peer_cred()?.uid() != rustix::process::geteuid().as_raw() {
            return Err(RuntimeError::ForeignPeer);
        }
        Ok(Self {
            stream: Some(BufReader::new(stream)),
        })
    }

    pub async fn request(&mut self, action: ClientAction) -> Result<ServerResult> {
        let request = ClientRequest {
            version: if matches!(action, ClientAction::Lifecycle(_)) {
                LIFECYCLE_PROTOCOL_VERSION
            } else {
                PROTOCOL_VERSION
            },
            request_id: CommandId::new(),
            action,
        };
        let sent = request.version;
        let response = self.exchange(request).await?;
        let daemon = response.version;
        response
            .result
            .map_err(|error| RuntimeError::Remote(with_restart_hint(error, sent, daemon)))
    }

    /// The tool calls in the chat's runs whose outcome is unknown, oldest
    /// run first: the calls the user must reconcile.
    pub async fn unknown_tools(&mut self, session_id: SessionId) -> Result<Vec<ToolInvocation>> {
        const PAGE: u32 = 100;
        let unexpected =
            |what: &str| RuntimeError::State(format!("expected {what} from the daemon"));
        let mut unknown = Vec::new();
        let mut after = None;
        loop {
            let ServerResult::Runs(runs) = self
                .request(ClientAction::ListRuns {
                    session_id: Some(session_id),
                    after,
                    limit: PAGE,
                })
                .await?
            else {
                return Err(unexpected("runs"));
            };
            for run in &runs {
                let mut tool_after = None;
                loop {
                    let ServerResult::Tools(tools) = self
                        .request(ClientAction::ListRunTools {
                            run_id: run.id,
                            after: tool_after,
                            limit: PAGE,
                        })
                        .await?
                    else {
                        return Err(unexpected("tool calls"));
                    };
                    unknown.extend(
                        tools
                            .iter()
                            .filter(|tool| tool.state == ToolState::OutcomeUnknown)
                            .cloned(),
                    );
                    if tools.len() < PAGE as usize {
                        break;
                    }
                    tool_after = tools.last().map(|tool| tool.id);
                }
            }
            if runs.len() < PAGE as usize {
                break;
            }
            after = runs.last().map(|run| run.id);
        }
        Ok(unknown)
    }

    /// Record the user's verified outcome for a chat's tool call whose
    /// outcome is unknown. The chat reads a quiet notice; nothing resumes.
    pub async fn reconcile_tool(
        &mut self,
        tool_id: ToolInvocationId,
        succeeded: bool,
    ) -> Result<CommandOutcome> {
        let outcome = reconciliation(succeeded);
        match self
            .request(ClientAction::Execute(Box::new(CommandRequest::new(
                Command::ReconcileTool {
                    id: tool_id,
                    outcome,
                },
            ))))
            .await?
        {
            ServerResult::Command(outcome) => Ok(*outcome),
            _ => Err(RuntimeError::State(
                "expected a command receipt from the daemon".into(),
            )),
        }
    }

    pub async fn exchange(&mut self, request: ClientRequest) -> Result<ServerResponse> {
        self.exchange_traced(request, crate::perf_trace::get())
            .await
    }

    /// [`exchange`](Self::exchange), recording the round trip in `trace`.
    pub(crate) async fn exchange_traced(
        &mut self,
        request: ClientRequest,
        trace: Option<&crate::perf_trace::Trace>,
    ) -> Result<ServerResponse> {
        // Taking ownership makes cancellation close the stream. A partial reply
        // must never be interpreted as the next request's response.
        let mut stream = self.stream.take().ok_or_else(|| {
            RuntimeError::State(
                "connection was interrupted; reconnect and retry the same command ID".into(),
            )
        })?;
        let encoded = framing::encode_frame(&request)?;
        let started = trace.map(|_| (crate::perf_trace::now_us(), std::time::Instant::now()));
        framing::write_encoded(stream.get_mut(), &encoded).await?;
        // A daemon older than this client cannot decode requests it does not
        // know and closes the connection without a reply.
        let frame = framing::read_frame(&mut stream).await?.ok_or_else(|| {
            std::io::Error::new(
                std::io::ErrorKind::UnexpectedEof,
                "daemon closed the connection without a reply; if Quip was updated, run `quip restart` so the daemon matches this client",
            )
        })?;
        if let (Some(trace), Some((t_us, started))) = (trace, started) {
            trace.client_ipc(t_us, &encoded, started.elapsed(), frame.len());
        }
        let response: ServerResponse = serde_json::from_slice(&frame)?;
        let version_mismatch = response
            .result
            .as_ref()
            .is_err_and(|error| error.code == ErrorCode::VersionMismatch);
        if response.request_id != request.request_id
            || (response.version != request.version && !version_mismatch)
        {
            return Err(RuntimeError::State(
                "daemon returned an incompatible or uncorrelated response".into(),
            ));
        }
        self.stream = Some(stream);
        Ok(response)
    }
}

/// The result the user's reconciliation records for a tool call whose
/// outcome was unknown.
pub fn reconciliation(succeeded: bool) -> ToolOutcome {
    ToolOutcome {
        content: vec![ContentBlock::Text {
            text: if succeeded {
                "The user checked this call and recorded that it succeeded.".into()
            } else {
                "The user checked this call and recorded that it failed.".into()
            },
        }],
        is_error: !succeeded,
        structured_content: serde_json::Value::Null,
    }
}

/// Proxies bounded newline-framed requests without mixing diagnostics into stdout.
pub async fn proxy_rpc(
    client: &mut Client,
    reader: &mut (impl tokio::io::AsyncBufRead + Unpin),
    writer: &mut (impl tokio::io::AsyncWrite + Unpin),
) -> Result<()> {
    while let Some(frame) = framing::read_frame(reader).await? {
        let request: ClientRequest = serde_json::from_slice(&frame)?;
        let response = client.exchange(request).await?;
        framing::write_frame(writer, &response).await?;
    }
    Ok(())
}

/// How a daemon on protocol 3 or later begins its answer to a request whose
/// action it cannot decode.
const UNREADABLE_REQUEST: &str = "the daemon cannot read this request";

/// Whether the daemon refused a request without reading it: it speaks
/// another protocol version, or it cannot decode the action, as a daemon
/// built before or after this client. Such a refusal comes before the daemon
/// looks the command up, so it says nothing about an earlier send of the same
/// command, which a daemon on another build may have committed.
pub fn refused_unread(error: &ProtocolError) -> bool {
    match error.code {
        ErrorCode::VersionMismatch => true,
        ErrorCode::InvalidRequest => error.message.starts_with(UNREADABLE_REQUEST),
        _ => false,
    }
}

/// A daemon older than this client answers its requests with a version
/// mismatch that does not say what to do; the usual cause is a daemon still
/// running from before an update, which `quip restart` replaces.
fn with_restart_hint(mut error: ProtocolError, sent: u32, daemon: u32) -> ProtocolError {
    if error.code == ErrorCode::VersionMismatch && daemon < sent {
        error.message.push_str(
            "; the daemon is older than this client: if Quip was updated, run `quip restart`",
        );
    }
    error
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::net::UnixListener;

    /// A daemon on `daemon_version` that answers one request with the
    /// mismatch its build would send.
    async fn mismatch(daemon_version: u32) -> RuntimeError {
        let root = tempfile::tempdir().unwrap();
        let paths =
            RuntimePaths::new(root.path().join("state"), root.path().join("config")).unwrap();
        std::fs::create_dir_all(&paths.state).unwrap();
        let listener = UnixListener::bind(paths.socket()).unwrap();
        let daemon = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut stream = BufReader::new(stream);
            let frame = framing::read_frame(&mut stream).await.unwrap().unwrap();
            let request: ClientRequest = serde_json::from_slice(&frame).unwrap();
            let response = ServerResponse {
                version: daemon_version,
                request_id: request.request_id,
                result: Err(ProtocolError::new(
                    ErrorCode::VersionMismatch,
                    format!(
                        "protocol {} is unsupported; daemon uses {daemon_version}; upgrade client/daemon together",
                        request.version
                    ),
                )),
            };
            framing::write_frame(stream.get_mut(), &response)
                .await
                .unwrap();
        });
        let mut client = Client::connect(&paths).await.unwrap();
        let error = client.request(ClientAction::Status).await.unwrap_err();
        daemon.await.unwrap();
        error
    }

    #[tokio::test]
    async fn an_older_daemon_mismatch_says_to_restart_it() {
        let older = mismatch(PROTOCOL_VERSION - 1).await;
        assert_eq!(
            older.to_string(),
            format!(
                "VersionMismatch: protocol {PROTOCOL_VERSION} is unsupported; daemon uses {}; upgrade client/daemon together; the daemon is older than this client: if Quip was updated, run `quip restart`",
                PROTOCOL_VERSION - 1
            )
        );
        // A newer daemon cannot be fixed by restarting it.
        let newer = mismatch(PROTOCOL_VERSION + 1).await;
        assert!(!newer.to_string().contains("quip restart"), "{newer}");
    }

    #[test]
    fn only_a_request_the_daemon_could_not_read_is_refused_unread() {
        let unread = |code, message: &str| refused_unread(&ProtocolError::new(code, message));
        assert!(unread(
            ErrorCode::VersionMismatch,
            "protocol 9 is unsupported"
        ));
        assert!(unread(
            ErrorCode::InvalidRequest,
            "the daemon cannot read this request (unknown variant); if Quip was updated, run `quip restart` so the daemon matches this client"
        ));
        // A check the daemon made after reading the request.
        assert!(!unread(
            ErrorCode::InvalidRequest,
            "the working directory must be an existing directory named by its canonical path"
        ));
        for code in [
            ErrorCode::NotFound,
            ErrorCode::Conflict,
            ErrorCode::Busy,
            ErrorCode::Internal,
        ] {
            assert!(
                !unread(code, "the daemon cannot read this request"),
                "{code:?}"
            );
        }
    }
}
