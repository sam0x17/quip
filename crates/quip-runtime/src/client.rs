use crate::{Result, RuntimeError, RuntimePaths, framing};
use quip_types::*;
use std::{io, path::Path};
use tokio::{io::BufReader, net::UnixStream};

mod ask;

pub struct Client {
    stream: Option<BufReader<UnixStream>>,
    paths: RuntimePaths,
    /// Clearing a tool's environment marker cannot upgrade an open connection.
    tool_process: bool,
    review: Option<Box<Review>>,
}

#[derive(Default)]
struct Review {
    guard: Option<Box<dyn Send + Sync>>,
    /// Only public metadata from the exact acknowledgment on this stream.
    staged_native: Option<(u32, Box<secret_use::NativeBatch>)>,
}

impl Client {
    /// Connects to the daemon at `paths`' socket. An error names the socket
    /// and keeps the I/O error's kind, so a caller can still tell a missing
    /// daemon (`NotFound`, `ConnectionRefused`) from other failures.
    pub async fn connect(paths: &RuntimePaths) -> Result<Self> {
        let socket = paths.socket();
        let stream = UnixStream::connect(&socket)
            .await
            .map_err(|error| connect_failed(&socket, &error))?;
        let peer = stream
            .peer_cred()
            .map_err(|error| connect_failed(&socket, &error))?;
        if peer.uid() != rustix::process::geteuid().as_raw() {
            return Err(RuntimeError::ForeignPeer);
        }
        let mut client = Self {
            stream: Some(BufReader::new(stream)),
            paths: paths.clone(),
            tool_process: std::env::var_os(TOOL_PROCESS_VARIABLE).is_some(),
            review: None,
        };
        if *paths.launch != LaunchResources::default() {
            let action = ClientAction::SetLaunchResources(Box::new((*paths.launch).clone()));
            let response =
                tokio::time::timeout(std::time::Duration::from_secs(5), client.request(action))
                    .await
                    .map_err(|_| RuntimeError::State("launch resource setup timed out".into()))??;
            if !matches!(response, ServerResult::LaunchResourcesSet) {
                return Err(RuntimeError::State(
                    "daemon did not confirm launch resources".into(),
                ));
            }
        }
        Ok(client)
    }

    /// Direct local peer only. Values in a lifecycle reply cannot
    /// substitute for credentials supplied by the kernel.
    #[doc(hidden)]
    pub fn local_review_peer(&self) -> Option<u32> {
        if self.is_remote()
            || self.tool_process
            || std::env::var_os(TOOL_PROCESS_VARIABLE).is_some()
        {
            return None;
        }
        let peer = self.stream.as_ref()?.get_ref().peer_cred().ok()?;
        let pid = u32::try_from(peer.pid()?).ok()?;
        (pid > 0 && peer.uid() == rustix::process::geteuid().as_raw()).then_some(pid)
    }

    /// Keep the private body out of all ordinary frames, traces and
    /// diagnostics. On any interrupted transfer the socket is unusable.
    #[doc(hidden)]
    pub async fn protect_review_value<F: Future<Output = bool> + Send>(
        &mut self,
        attachment: CommandId,
        reference: &secret_use::Reference,
        value: &[u8],
        mut permit: impl FnMut() -> F,
    ) -> Result<()> {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let closed = || RuntimeError::State("Secret protection unavailable.".to_owned());
        let peer = self.local_review_peer().ok_or_else(closed)?;
        if !(1..=quip_secrets::active::MAX_BYTES).contains(&value.len())
            || std::str::from_utf8(value).is_err()
        {
            return Err(closed());
        }
        let length = value.len() as u32;
        let request = secret_use::Exchange::Protect {
            attachment,
            reference: reference.clone(),
            length,
        };
        let reply = self
            .request(ClientAction::SecretReview(Box::new(request)))
            .await?;
        let mut socket = self.take_native_transport();
        if socket.local_review_peer() != Some(peer)
            || !socket
                .stream
                .as_ref()
                .ok_or_else(closed)?
                .buffer()
                .is_empty()
            || !matches!(reply, ServerResult::SecretReview(actual) if *actual == (secret_use::Reply::Receive { attachment, reference: reference.clone(), length }))
        {
            return Err(closed());
        }
        tokio::time::timeout(std::time::Duration::from_secs(3), async {
            if !permit().await || socket.local_review_peer() != Some(peer) {
                return Err(closed());
            }
            let stream = socket.stream.as_mut().ok_or_else(closed)?;
            stream
                .get_mut()
                .write_all(value)
                .await
                .map_err(|_| closed())?;
            match stream.get_mut().read_u8().await {
                Ok(1) => Ok(()),
                _ => Err(closed()),
            }
        })
        .await
        .map_err(|_| closed())??;
        if socket.local_review_peer() != Some(peer) {
            return Err(closed());
        }
        *self = socket;
        Ok(())
    }

    // Move the stream and binding together before the first await. A dropped
    // future, timeout or bad acknowledgment must leave no socket to reuse.
    fn take_native_transport(&mut self) -> Self {
        Self {
            stream: self.stream.take(),
            paths: self.paths.clone(),
            tool_process: self.tool_process,
            review: self.review.take(),
        }
    }

    /// Stage only on the dedicated, verified terminal connection. No body
    /// may enter the framed transport or be retried on a replacement stream.
    #[doc(hidden)]
    pub async fn stage_native<F: Future<Output = bool> + Send>(
        &mut self,
        batch: &secret_use::NativeBatch,
        values: &[&[u8]],
        mut permit: impl FnMut() -> F,
    ) -> Result<()> {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let closed = || RuntimeError::State("Private entry unavailable.".into());
        let mut socket = self.take_native_transport();
        let peer = socket.local_review_peer().ok_or_else(closed)?;
        if socket
            .review
            .as_ref()
            .is_some_and(|r| r.staged_native.is_some())
            || !batch.valid()
            || values.len() != batch.entries.len()
            || values.iter().zip(&batch.entries).any(|(value, entry)| {
                value.len() != entry.length as usize
                    || value.len() > quip_secrets::active::MAX_BYTES
                    || value.contains(&0)
                    || std::str::from_utf8(value).is_err()
            })
        {
            return Err(closed());
        }
        tokio::time::timeout(std::time::Duration::from_secs(3), async {
            let stage = secret_use::Exchange::StageNative {
                batch: Box::new(batch.clone()),
            };
            let ServerResult::SecretReview(reply) = socket
                .request(ClientAction::SecretReview(Box::new(stage)))
                .await
                .map_err(|_| closed())?
            else {
                return Err(closed());
            };
            let secret_use::Reply::ReceiveNative { batch: echoed } = *reply else {
                return Err(closed());
            };
            if echoed.as_ref() != batch || socket.local_review_peer() != Some(peer) {
                return Err(closed());
            }
            let stream = socket.stream.as_mut().ok_or_else(closed)?;
            // With zero bodies the ack may already follow the frame in
            // the same read. Otherwise any read-ahead is premature.
            if !values.is_empty() && !stream.buffer().is_empty() {
                return Err(closed());
            }
            for &value in values {
                // The receive reply and a prior write can both suspend.
                // Require a new decision before sending each private body.
                if !permit().await || socket.local_review_peer() != Some(peer) {
                    return Err(closed());
                }
                socket
                    .stream
                    .as_mut()
                    .ok_or_else(closed)?
                    .get_mut()
                    .write_all(value)
                    .await
                    .map_err(|_| closed())?;
            }
            let stream = socket.stream.as_mut().ok_or_else(closed)?;
            if stream.read_u8().await.ok() != Some(1)
                || !stream.buffer().is_empty()
                || socket.local_review_peer() != Some(peer)
            {
                return Err(closed());
            }
            socket.review.get_or_insert_default().staged_native = Some((peer, echoed));
            Ok(())
        })
        .await
        .map_err(|_| closed())??;
        *self = socket;
        Ok(())
    }

    /// Consume the stage once. A lost start receipt cannot establish
    /// that the daemon rejected the turn, so never retry the submission.
    #[doc(hidden)]
    pub async fn submit_native(
        &mut self,
        batch: &secret_use::NativeBatch,
        text: String,
    ) -> Result<ServerResult> {
        let closed = || RuntimeError::State("Private turn unavailable.".into());
        let uncertain = || {
            RuntimeError::State(
                "The private turn may have started. Check the chat before resubmitting.".into(),
            )
        };
        let mut socket = self.take_native_transport();
        let (peer, staged) = socket
            .review
            .as_mut()
            .and_then(|r| r.staged_native.take())
            .ok_or_else(closed)?;
        if staged.as_ref() != batch || socket.local_review_peer() != Some(peer) {
            return Err(closed());
        }
        // Validate the exact public projection, then move only its text
        // into the non-recursive exchange.
        let Command::BeginTurn { mut message, .. } =
            batch.request(text).ok_or_else(closed)?.command
        else {
            return Err(closed());
        };
        let Some(ContentBlock::Text { text, .. }) = message.content.pop() else {
            return Err(closed());
        };
        let submit = secret_use::Exchange::SubmitNative {
            attachment: batch.attachment,
            batch: batch.batch,
            text,
        };
        let result = tokio::time::timeout(
            std::time::Duration::from_secs(3),
            socket.request(ClientAction::SecretReview(Box::new(submit))),
        )
        .await
        .map_err(|_| uncertain())?;
        let receipt = match result {
            Ok(ServerResult::Command(receipt)) => receipt,
            Err(error @ RuntimeError::Remote(_)) => return Err(error),
            _ => return Err(uncertain()),
        };
        if socket.local_review_peer() != Some(peer)
            || receipt.command_id != batch.command
            || !matches!(&receipt.result, CommandResult::Run(run)
                if run.id == batch.run && run.session_id == batch.root && run.branch_id == batch.branch
                    && run.epoch == 1 && run.state == RunState::Running && !run.pause_requested)
        {
            return Err(uncertain());
        }
        *self = socket;
        Ok(ServerResult::Command(receipt))
    }

    /// Keep the terminal's cancellation guard on this exact stream
    /// until the connection is lost, rebound, or retired. The client
    /// library does not need a dependency on the terminal's token type.
    #[doc(hidden)]
    pub fn hold_review_binding(&mut self, guard: impl Send + Sync + 'static) {
        self.review.get_or_insert_default().guard = Some(Box::new(guard));
    }

    /// True when a cancelled or failed exchange already closed this stream.
    /// A false result does not guarantee that the peer is still reachable.
    pub fn needs_reconnect(&self) -> bool {
        self.stream.is_none()
    }

    /// Whether this connection reaches a remote daemon over SSH.
    pub fn is_remote(&self) -> bool {
        self.paths.is_remote()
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

    /// Check the running service before saving an install destination. The
    /// model request itself checks again, including after any reconnect.
    pub async fn check_model_binding(&mut self) -> Result<()> {
        let inspect = ClientRequest {
            version: LIFECYCLE_PROTOCOL_VERSION,
            request_id: CommandId::new(),
            action: ClientAction::Lifecycle(LifecycleCommand::Inspect),
        };
        let status = self
            .exchange_traced(inspect, crate::perf_trace::get())
            .await?;
        let matches = |path: &Path, expected: &Path| {
            path.canonicalize().is_ok_and(|actual| actual == expected)
        };
        if let ServerResult::Lifecycle(status) = status.result?
            && matches(&self.paths.state, &status.identity.state_dir)
            && matches(&self.paths.config, &status.identity.config_dir)
        {
            return Ok(());
        }
        Err(ProtocolError::new(
            ErrorCode::Conflict,
            "Cannot verify the model location. Reconnect with the Quip service's state and config directories.",
        ).into())
    }

    pub async fn exchange(&mut self, request: ClientRequest) -> Result<ServerResponse> {
        if matches!(&request.action, ClientAction::AgentCommand(command)
                if matches!(command.command, AgentUserCommand::Spawn(_) | AgentUserCommand::DecideModel { .. } | AgentUserCommand::DecideMedia { .. }))
            && std::env::var_os(TOOL_PROCESS_VARIABLE).is_some()
        {
            return Ok(ServerResponse {
                version: PROTOCOL_VERSION,
                request_id: request.request_id,
                result: Err(ProtocolError::new(
                    ErrorCode::InvalidRequest,
                    "Start or approve an agent from your own terminal",
                )),
            });
        }
        if self.paths.is_remote()
            && matches!(
                &request.action,
                ClientAction::OpenAnonymous { .. }
                    | ClientAction::OpenEphemeral { .. }
                    | ClientAction::StartFirstTurn(_)
                    | ClientAction::StartFirstGoal(_)
                    | ClientAction::StartFirstShell(_)
                    | ClientAction::CancelFirstShell(_)
                    | ClientAction::SessionEnvironment(_)
            )
        {
            return Err(RuntimeError::State(
                "A connected chat must use the remote environment.".into(),
            ));
        }
        // A socket identifies only the state directory. Verify both roots
        // on this very stream before a change or its preview. Two different
        // configurations can even have the same model as their probe target.
        let check_binding = match &request.action {
            // An SSH tunnel's local directories cannot identify the remote
            // store. These operations use the daemon's saved locations. A
            // retry must match the host's previous job and destination, and
            // a confirmed removal must match the exact preview revision.
            // Never grant an unconditional removal through this shortcut.
            ClientAction::Models(command)
                if self.paths.is_remote()
                    && matches!(
                        **command,
                        ModelCommand::Inventory
                            | ModelCommand::Install(_)
                            | ModelCommand::InstallOrigin(_)
                            | ModelCommand::Pause { .. }
                            | ModelCommand::Resume { .. }
                            | ModelCommand::Cancel { .. }
                            | ModelCommand::RetryInstall { .. }
                            | ModelCommand::PreviewRemoval { .. }
                            | ModelCommand::ConfirmRemoval { .. }
                    ) =>
            {
                false
            }
            ClientAction::Models(command) => !matches!(
                **command,
                ModelCommand::Jobs { .. } | ModelCommand::Job { .. }
            ),
            ClientAction::Capacity(command) => {
                matches!(
                    **command,
                    CapacityCommand::ProbeModel { .. }
                        | CapacityCommand::Overlap { .. }
                        | CapacityCommand::ProbePlan { .. }
                        | CapacityCommand::ApplyPlan { .. }
                        | CapacityCommand::ProbeAutomaticMac { .. }
                        | CapacityCommand::CancelRun { .. }
                )
            }
            _ => false,
        };
        if check_binding && let Err(error) = self.check_model_binding().await {
            let RuntimeError::Remote(error) = error else {
                return Err(error);
            };
            return Ok(ServerResponse {
                version: request.version,
                request_id: request.request_id,
                result: Err(error),
            });
        }
        self.exchange_traced(request, crate::perf_trace::get())
            .await
    }

    /// [`exchange`](Self::exchange), recording the round trip in `trace`.
    pub(crate) async fn exchange_traced(
        &mut self,
        request: ClientRequest,
        trace: Option<&crate::perf_trace::Trace>,
    ) -> Result<ServerResponse> {
        self.exchange_upload(request, trace, &mut |_| {}).await
    }

    /// Report only bytes acknowledged by the daemon. The final receipt
    /// also checks the hash, media type and length against the local copy.
    pub async fn upload(
        &mut self,
        upload: &crate::prompt::PromptUpload,
        mut progress: impl FnMut(usize) + Send + Sync,
    ) -> Result<()> {
        let request = ClientRequest {
            version: PROTOCOL_VERSION,
            request_id: CommandId::new(),
            action: upload.action(),
        };
        let response = self
            .exchange_upload(request, crate::perf_trace::get(), &mut progress)
            .await?;
        upload.check(&response.result?)?;
        progress(upload.reference.byte_length as usize);
        Ok(())
    }

    async fn exchange_upload(
        &mut self,
        request: ClientRequest,
        trace: Option<&crate::perf_trace::Trace>,
        progress: &mut (dyn FnMut(usize) + Send + Sync),
    ) -> Result<ServerResponse> {
        const PART: usize = UPLOAD_PART_BYTES / 3 * 4;
        let (encoded, image) = match &request.action {
            ClientAction::StoreImageBlob { base64 } if base64.len() > PART => (base64, true),
            ClientAction::StoreTextBlob { base64 } if base64.len() > PART => (base64, false),
            _ => return self.exchange_one(request, trace).await,
        };
        let limit = if image {
            MAX_UPLOAD_IMAGE_BYTES
        } else {
            MAX_STORED_TEXT_BYTES
        };
        // Keep the rejection correlated just like a single-part upload.
        // A bad attachment is not a transport error that needs a reconnect.
        let invalid = || ServerResponse {
            version: request.version,
            request_id: request.request_id,
            result: Err(ProtocolError::new(
                ErrorCode::InvalidRequest,
                "Invalid or oversized attachment.",
            )),
        };
        if encoded.len() > limit.div_ceil(3) * 4
            || !encoded.len().is_multiple_of(4)
            || !encoded.is_ascii()
            || encoded.trim_end_matches('=').contains('=')
        {
            return Ok(invalid());
        }
        let padding = encoded.len() - encoded.trim_end_matches('=').len();
        let total = encoded.len() / 4 * 3 - padding;
        if total > limit || padding > 2 {
            return Ok(invalid());
        }
        let upload_id = request.request_id;
        for (index, chunk) in encoded.as_bytes().chunks(PART).enumerate() {
            let offset = index * UPLOAD_PART_BYTES;
            let last = offset + UPLOAD_PART_BYTES >= total;
            let action = ClientAction::StoreBlobPart {
                upload_id,
                image,
                offset,
                total,
                base64: std::str::from_utf8(chunk).expect("ASCII").to_owned(),
            };
            let mut response = self
                .exchange_one(
                    ClientRequest {
                        version: request.version,
                        request_id: if last { upload_id } else { CommandId::new() },
                        action,
                    },
                    trace,
                )
                .await?;
            if last || response.result.is_err() {
                response.request_id = upload_id;
                return Ok(response);
            }
            match response.result {
                Ok(ServerResult::BlobProgress { received })
                    if received == offset + UPLOAD_PART_BYTES =>
                {
                    progress(received)
                }
                _ => {
                    return Err(RuntimeError::State(
                        "Unexpected attachment progress receipt.".into(),
                    ));
                }
            }
        }
        unreachable!("at least two parts")
    }

    async fn exchange_one(
        &mut self,
        request: ClientRequest,
        trace: Option<&crate::perf_trace::Trace>,
    ) -> Result<ServerResponse> {
        // All exchanges, including the traced path, pass here before
        // taking the socket or encoding a frame. Only a local terminal
        // may submit review metadata. The daemon checks its peer too.
        if matches!(request.action, ClientAction::SecretReview(_))
            && (self.is_remote()
                || self.tool_process
                || std::env::var_os(TOOL_PROCESS_VARIABLE).is_some())
        {
            return Ok(review_denied(&request));
        }
        // Taking ownership makes cancellation close the stream. A partial reply
        // must never be interpreted as the next request's response.
        let mut stream = self.stream.take().ok_or_else(|| {
            RuntimeError::State(
                "connection was interrupted; reconnect and retry the same command ID".into(),
            )
        })?;
        // A lost or cancelled request drops the binding with the socket.
        // Rebinding invalidates it before dispatch, even on a refusal.
        let guard = self.review.take().filter(|_| {
            !matches!(
                &request.action,
                ClientAction::BindSession { .. }
                    | ClientAction::BindEphemeral { .. }
                    | ClientAction::OpenAnonymous { .. }
                    | ClientAction::OpenEphemeral { .. }
            ) && !matches!(
                &request.action,
                ClientAction::Execute(command)
                    if matches!(command.command,
                        Command::SelectBranch { .. }
                        | Command::NavigateTree { .. }
                        | Command::ArchiveSession { .. })
            )
        });
        let encoded = framing::encode_frame(&request)?;
        let started = trace.map(|_| (crate::perf_trace::now_us(), std::time::Instant::now()));
        framing::write_encoded(stream.get_mut(), &encoded)
            .await
            .map_err(|error| self.lost(error))?;
        // A daemon older than this client cannot decode requests it does not
        // know and closes the connection without a reply. So does a daemon
        // that stops, as for an update.
        let frame = framing::read_frame(&mut stream)
            .await
            .map_err(|error| self.lost(error))?
            .ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    format!(
                        "the Quip daemon at {} closed the connection without a reply; if Quip was updated, run `quip restart` so the daemon matches this client",
                        self.paths.socket().display()
                    ),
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
        self.review = guard;
        Ok(response)
    }

    /// An I/O error on an open connection, naming the socket. Other errors,
    /// such as an oversized frame, say what happened themselves.
    fn lost(&self, error: RuntimeError) -> RuntimeError {
        match error {
            RuntimeError::Io(error) => RuntimeError::Io(io::Error::new(
                error.kind(),
                format!(
                    "lost the connection to the Quip daemon at {}: {error}",
                    self.paths.socket().display()
                ),
            )),
            error => error,
        }
    }
}

/// A failed connection to the daemon socket, as the user reads it: the
/// operation, the socket and the system's reason, with the reason's kind
/// kept for callers that tell a missing daemon from other failures.
fn connect_failed(socket: &Path, error: &io::Error) -> RuntimeError {
    RuntimeError::Io(io::Error::new(
        error.kind(),
        format!(
            "could not connect to the Quip daemon at {}: {error}",
            socket.display()
        ),
    ))
}

/// The result the user's reconciliation records for a tool call whose
/// outcome was unknown.
pub fn reconciliation(succeeded: bool) -> ToolOutcome {
    ToolOutcome {
        content: vec![ContentBlock::text(if succeeded {
            "The user checked this call and recorded that it succeeded."
        } else {
            "The user checked this call and recorded that it failed."
        })],
        is_error: !succeeded,
        structured_content: serde_json::Value::Null,
    }
}

/// Set in the environment of the processes a chat's tools start. The
/// commands that save the user's own decisions refuse to run where it is set.
pub const TOOL_PROCESS_VARIABLE: &str = "QUIP_TOOL_PROCESS";

/// Why a project trust decision is refused in a process a chat's tool
/// started.
pub const TOOL_PROCESS_TRUST_REFUSAL: &str =
    "project trust is the user's decision; run quip trust from your own terminal";

const REVIEW_UNAVAILABLE: &str = "Secret review unavailable.";

fn review_denied(request: &ClientRequest) -> ServerResponse {
    ServerResponse {
        version: request.version,
        request_id: request.request_id,
        result: Err(ProtocolError::new(
            ErrorCode::InvalidRequest,
            REVIEW_UNAVAILABLE,
        )),
    }
}

fn proxy_request(frame: &[u8]) -> Result<ClientRequest> {
    serde_json::from_slice(frame).map_err(|error| {
        // Serde diagnostics can quote unexpected fields and variant names.
        // Check only the envelope when a review fails to decode.
        #[derive(serde::Deserialize)]
        struct Envelope {
            action: Action,
        }
        #[derive(serde::Deserialize)]
        struct Action {
            #[serde(rename = "type")]
            kind: String,
        }
        if serde_json::from_slice::<Envelope>(frame)
            .is_ok_and(|envelope| envelope.action.kind == "secret_review")
        {
            RuntimeError::State(REVIEW_UNAVAILABLE.into())
        } else {
            RuntimeError::Json(error)
        }
    })
}

/// Proxies bounded newline-framed requests without mixing diagnostics into
/// stdout. A proxy cannot act as the reviewing terminal, even over a local
/// socket. In a process a chat's tool started, a request that saves a
/// project trust decision is refused here and never reaches the daemon.
pub async fn proxy_ipc(
    client: &mut Client,
    reader: &mut (impl tokio::io::AsyncBufRead + Unpin),
    writer: &mut (impl tokio::io::AsyncWrite + Unpin),
) -> Result<()> {
    let tool_process = std::env::var_os(TOOL_PROCESS_VARIABLE).is_some();
    proxy_frames(client, reader, writer, tool_process).await
}

async fn proxy_frames(
    client: &mut Client,
    reader: &mut (impl tokio::io::AsyncBufRead + Unpin),
    writer: &mut (impl tokio::io::AsyncWrite + Unpin),
    tool_process: bool,
) -> Result<()> {
    while let Some(frame) = framing::read_frame(reader).await? {
        let request = proxy_request(&frame)?;
        let response = if matches!(request.action, ClientAction::SecretReview(_)) {
            review_denied(&request)
        } else if tool_process && matches!(request.action, ClientAction::SetProjectTrust(_)) {
            ServerResponse {
                version: PROTOCOL_VERSION,
                request_id: request.request_id,
                result: Err(ProtocolError::new(
                    ErrorCode::InvalidRequest,
                    TOOL_PROCESS_TRUST_REFUSAL,
                )),
            }
        } else {
            client.exchange(request).await?
        };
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

/// A version mismatch does not say what to do. A daemon older than this
/// client is usually still running from before an update, which `quip
/// restart` replaces. A daemon newer than this client was usually updated
/// while this client ran, as an open chat does across an automatic update:
/// this process cannot talk to it, and starting `quip` again runs the
/// updated build.
fn with_restart_hint(mut error: ProtocolError, sent: u32, daemon: u32) -> ProtocolError {
    if error.code != ErrorCode::VersionMismatch {
        return error;
    }
    if daemon < sent {
        error.message.push_str(
            "; the daemon is older than this client: if Quip was updated, run `quip restart`",
        );
    } else if daemon > sent {
        error.message.push_str(NEWER_DAEMON_HINT);
    }
    error
}

/// What a version mismatch from a daemon newer than this client adds.
pub const NEWER_DAEMON_HINT: &str = "; the daemon is newer than this client: Quip was updated while this process ran, so start `quip` again to use the updated build";

/// Whether `error` is a daemon newer than this client refusing it, which
/// no retry fixes: only a newer client can talk to it.
pub fn refused_as_older(error: &ProtocolError) -> bool {
    error.code == ErrorCode::VersionMismatch && error.message.ends_with(NEWER_DAEMON_HINT)
}

#[cfg(all(test, target_os = "linux"))]
mod native_tests;

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::{io::AsyncWriteExt, net::UnixListener};

    fn review_request() -> ClientRequest {
        ClientRequest {
            version: PROTOCOL_VERSION,
            request_id: CommandId::new(),
            action: ClientAction::SecretReview(Box::new(secret_use::Exchange::Claim {
                attachment: CommandId::new(),
                snapshot: CommandId::new(),
                correlation: CommandId::new(),
            })),
        }
    }

    fn assert_review_denied(request: &ClientRequest, response: ServerResponse) {
        assert_eq!(response.version, request.version);
        assert_eq!(response.request_id, request.request_id);
        let error = response.result.unwrap_err();
        assert_eq!(error.code, ErrorCode::InvalidRequest);
        assert_eq!(error.message, "Secret review unavailable.");
        assert!(!refused_unread(&error));
    }

    #[test]
    fn malformed_secret_review_proxy_input_does_not_echo_unknown_values() {
        let mut input = serde_json::to_value(review_request()).unwrap();
        input["action"]["data"]["kind"] = "synthetic-unrecognized".into();
        let bytes = serde_json::to_vec(&input).unwrap();
        assert_eq!(
            proxy_request(&bytes).unwrap_err().to_string(),
            "Secret review unavailable."
        );
        assert!(matches!(proxy_request(b"{}"), Err(RuntimeError::Json(_))));
    }

    #[tokio::test]
    async fn secret_review_never_writes_to_a_remote_tool_or_proxied_socket() {
        for (remote, tool_process) in [(true, false), (false, true), (false, false)] {
            let paths = RuntimePaths {
                state: "/synthetic/state".into(),
                config: "/synthetic/config".into(),
                remote,
                launch: Default::default(),
            };
            let (stream, mut peer) = UnixStream::pair().unwrap();
            // An accidental send will see EOF instead of hanging on a reply.
            peer.shutdown().await.unwrap();
            let mut client = Client {
                stream: Some(BufReader::new(stream)),
                paths,
                tool_process,
                review: None,
            };
            let request = review_request();
            if remote || tool_process {
                assert_eq!(client.local_review_peer(), None);
                let response = client.exchange(request.clone()).await.unwrap();
                assert_review_denied(&request, response);
                let response = client.exchange_traced(request.clone(), None).await.unwrap();
                assert_review_denied(&request, response);
            }
            let input = framing::encode_frame(&request).unwrap();
            let mut output = Vec::new();
            proxy_frames(
                &mut client,
                &mut input.as_slice(),
                &mut output,
                tool_process,
            )
            .await
            .unwrap();
            assert_review_denied(&request, serde_json::from_slice(&output).unwrap());
            assert!(!client.needs_reconnect());
            drop(client);
            assert!(
                framing::read_frame(&mut BufReader::new(peer))
                    .await
                    .unwrap()
                    .is_none()
            );
        }
    }

    #[tokio::test]
    async fn a_launch_requires_a_matching_acknowledgment_before_the_first_chat_request() {
        let root = tempfile::tempdir_in("/tmp").unwrap();
        let mut paths = RuntimePaths::new(root.path(), root.path().join("config")).unwrap();
        let listener = UnixListener::bind(paths.socket()).unwrap();
        for exact_session in [false, true] {
            paths.launch = LaunchResources {
                exact_session,
                no_skills: !exact_session,
                ..Default::default()
            }
            .into();
            for response in [
                None,
                Some(Err(ProtocolError::new(
                    ErrorCode::InvalidRequest,
                    "unknown variant",
                ))),
                Some(Ok(ServerResult::ExpandedPrompt(None))),
                Some(Ok(ServerResult::LaunchResourcesSet)),
            ] {
                let accepted = matches!(response, Some(Ok(ServerResult::LaunchResourcesSet)));
                let daemon = async {
                    let (stream, _) = listener.accept().await.unwrap();
                    let mut stream = BufReader::new(stream);
                    let frame = framing::read_frame(&mut stream).await.unwrap().unwrap();
                    let request: ClientRequest = serde_json::from_slice(&frame).unwrap();
                    assert!(
                        matches!(request.action, ClientAction::SetLaunchResources(launch) if launch.no_skills != exact_session && launch.exact_session == exact_session)
                    );
                    if let Some(result) = response {
                        let reply = ServerResponse {
                            version: PROTOCOL_VERSION,
                            request_id: request.request_id,
                            result,
                        };
                        framing::write_frame(stream.get_mut(), &reply)
                            .await
                            .unwrap();
                    }
                };
                let (connected, ()) = tokio::join!(Client::connect(&paths), daemon);
                assert_eq!(connected.is_ok(), accepted);
            }
        }
    }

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
        // A newer daemon cannot be fixed by restarting it: this client is
        // the old one, so it says to start `quip` again.
        let newer = mismatch(PROTOCOL_VERSION + 1).await;
        assert!(!newer.to_string().contains("quip restart"), "{newer}");
        assert_eq!(
            newer.to_string(),
            format!(
                "VersionMismatch: protocol {PROTOCOL_VERSION} is unsupported; daemon uses {}; upgrade client/daemon together; the daemon is newer than this client: Quip was updated while this process ran, so start `quip` again to use the updated build",
                PROTOCOL_VERSION + 1
            )
        );
        let RuntimeError::Remote(newer) = newer else {
            panic!("a mismatch is a remote error");
        };
        assert!(refused_as_older(&newer));
        let RuntimeError::Remote(older) = older else {
            panic!("a mismatch is a remote error");
        };
        assert!(!refused_as_older(&older));
    }

    /// Proxies one SetProjectTrust frame and one GetProjectTrust frame to a
    /// daemon that answers every request it reads with NotFound naming its
    /// action. Returns the proxied responses.
    async fn proxy_trust_frames(tool_process: bool) -> Vec<ServerResponse> {
        let root = tempfile::tempdir().unwrap();
        let paths =
            RuntimePaths::new(root.path().join("state"), root.path().join("config")).unwrap();
        std::fs::create_dir_all(&paths.state).unwrap();
        let listener = UnixListener::bind(paths.socket()).unwrap();
        let daemon = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut stream = BufReader::new(stream);
            while let Some(frame) = framing::read_frame(&mut stream).await.unwrap() {
                let request: ClientRequest = serde_json::from_slice(&frame).unwrap();
                let action = match request.action {
                    ClientAction::SetProjectTrust(_) => "set",
                    ClientAction::GetProjectTrust { .. } => "get",
                    _ => "other",
                };
                let response = ServerResponse {
                    version: PROTOCOL_VERSION,
                    request_id: request.request_id,
                    result: Err(ProtocolError::new(ErrorCode::NotFound, action)),
                };
                framing::write_frame(stream.get_mut(), &response)
                    .await
                    .unwrap();
            }
        });
        let session_id = SessionId::new();
        let mut input = Vec::new();
        for action in [
            ClientAction::SetProjectTrust(Box::new(ProjectTrustUpdate {
                session_id,
                choice: ProjectTrustChoice::Trust,
                root: "/work".into(),
                expected_manifest_digest: "sha256:0".into(),
            })),
            ClientAction::GetProjectTrust { session_id },
        ] {
            let request = ClientRequest {
                version: PROTOCOL_VERSION,
                request_id: CommandId::new(),
                action,
            };
            input.extend(serde_json::to_vec(&request).unwrap());
            input.push(b'\n');
        }
        let mut client = Client::connect(&paths).await.unwrap();
        let mut output = Vec::new();
        proxy_frames(
            &mut client,
            &mut input.as_slice(),
            &mut output,
            tool_process,
        )
        .await
        .unwrap();
        drop(client);
        daemon.await.unwrap();
        output
            .split(|byte| *byte == b'\n')
            .filter(|line| !line.is_empty())
            .map(|line| serde_json::from_slice(line).unwrap())
            .collect()
    }

    #[tokio::test]
    async fn rpc_from_a_tool_process_refuses_trust_decisions_without_asking_the_daemon() {
        let messages = |responses: Vec<ServerResponse>| -> Vec<(ErrorCode, String)> {
            responses
                .into_iter()
                .map(|response| {
                    let error = response.result.unwrap_err();
                    (error.code, error.message)
                })
                .collect()
        };
        assert_eq!(
            messages(proxy_trust_frames(true).await),
            [
                (
                    ErrorCode::InvalidRequest,
                    TOOL_PROCESS_TRUST_REFUSAL.to_owned()
                ),
                (ErrorCode::NotFound, "get".to_owned()),
            ]
        );
        assert_eq!(
            messages(proxy_trust_frames(false).await),
            [
                (ErrorCode::NotFound, "set".to_owned()),
                (ErrorCode::NotFound, "get".to_owned()),
            ]
        );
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
