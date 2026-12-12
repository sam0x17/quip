//! Process-owning client for native extensions.
//!
//! The caller owns settings, trust, permissions, and the tool journal. One
//! [`ExtensionSession`] owns at most one extension process, started lazily and
//! replaced after it exits. Every request after the frame is written either
//! returns a response or reports [`ExtensionHostError::effect_uncertain`]; the
//! process is then stopped, because a late reply would desynchronize the stream.

use super::{
    Cancellation,
    launch_check::{self, LaunchCheckError, LaunchFile},
    shell::OwnedProcess,
};
use crate::{
    ToolResult,
    extension::{
        Capability, ErrorCode, Identity, MAX_FRAME_BYTES, Manifest, PROTOCOL_VERSION, PanelOutput,
        ProtocolError, Request, RequestId, Response, decode_response, encode_request, finish_frame,
        qualified_tool_name, validate_extension_name,
    },
};
use quip_types::{ContentBlock, ToolDefinition};
use serde_json::{Value, json};
use std::{
    collections::BTreeSet,
    ffi::OsString,
    os::unix::process::CommandExt,
    path::PathBuf,
    process::{Command, Stdio},
    time::Duration,
};
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
    process::{ChildStdin, ChildStdout},
    time::{Instant, sleep_until, timeout_at},
};

/// Handshake and manifest discovery share this deadline.
pub const STARTUP_TIMEOUT: Duration = Duration::from_secs(10);
/// After a `cancel` message, the extension has this long to answer.
pub const CANCEL_GRACE: Duration = Duration::from_secs(2);
const SHUTDOWN_GRACE: Duration = Duration::from_secs(1);
const MAX_ENVIRONMENT_BYTES: usize = 1024 * 1024;

/// How to start one extension process.
#[derive(Clone, PartialEq, Eq)]
pub struct ExtensionLaunch {
    pub executable: PathBuf,
    pub args: Vec<OsString>,
    /// The chat's working directory. `PWD` in `environment` should match it.
    pub cwd: PathBuf,
    /// The complete child environment; the daemon's own environment is cleared.
    pub environment: Vec<(OsString, OsString)>,
    /// Deadline for each tool call or command.
    pub call_timeout: Duration,
    /// Files checked with [`launch_check::verify`] before each start: empty,
    /// or `executable` followed by files the arguments name, each as the
    /// argument joined to `cwd`. A mismatch refuses the start.
    pub verify: Vec<LaunchFile>,
}

impl std::fmt::Debug for ExtensionLaunch {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ExtensionLaunch")
            .field("executable", &self.executable)
            .field("cwd", &self.cwd)
            .field("environment", &"[redacted]")
            .field("call_timeout", &self.call_timeout)
            .field("verify", &self.verify)
            .finish_non_exhaustive()
    }
}

#[derive(Debug, thiserror::Error)]
pub enum ExtensionHostError {
    #[error("invalid extension configuration: {0}")]
    Configuration(String),
    #[error("extension could not start: {0}")]
    Spawn(std::io::ErrorKind),
    #[error("extension was not started: {0}")]
    LaunchCheck(#[from] LaunchCheckError),
    #[error("extension handshake failed: {0}")]
    Handshake(String),
    #[error("extension access was disabled")]
    Disabled,
    #[error("extension request was cancelled before dispatch")]
    NotDispatched,
    #[error("extension does not offer {0}")]
    NotAdvertised(String),
    #[error("extension process exited before the request was sent")]
    Exited,
    /// The request was sent and its outcome is unknown.
    #[error("extension result was lost: {0}")]
    Lost(String),
    /// The extension answered with an error response.
    #[error("{message}")]
    Remote { code: ErrorCode, message: String },
}

impl ExtensionHostError {
    /// The request reached the extension, but no valid response arrived.
    pub fn effect_uncertain(&self) -> bool {
        matches!(self, Self::Lost(_))
            || matches!(
                self,
                Self::Remote {
                    code: ErrorCode::Cancelled,
                    ..
                }
            )
    }
}

/// A command's result after the host checked its panel against the manifest.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CommandReply {
    pub output: String,
    pub is_error: bool,
    pub panel: Option<PanelOutput>,
}

/// Negotiated state of a running extension.
#[derive(Clone, Debug, PartialEq)]
pub struct Description {
    pub identity: Identity,
    pub protocol: u32,
    pub capabilities: BTreeSet<Capability>,
    pub manifest: Manifest,
    /// Model-visible definitions with the `ext__<extension>__` prefix.
    pub definitions: Vec<ToolDefinition>,
}

struct Running {
    stdin: ChildStdin,
    stdout: BufReader<ChildStdout>,
    description: Description,
    /// Cancellation interrupted a write, so part of a frame may be in the pipe.
    interrupted: bool,
    // Last, so pipes close before Drop stops and reaps the process group.
    process: OwnedProcess,
}

/// Dropping a session with a running process blocks while it stops and reaps
/// the process group. Async owners call [`ExtensionSession::shutdown`] or move
/// [`ExtensionSession::detach_process`] to a blocking thread first.
pub struct ExtensionSession {
    name: String,
    launch: ExtensionLaunch,
    running: Option<Running>,
    next_id: u64,
}

impl ExtensionSession {
    pub fn new(
        name: impl Into<String>,
        launch: ExtensionLaunch,
    ) -> Result<Self, ExtensionHostError> {
        let name = name.into();
        validate_extension_name(&name)
            .map_err(|error| ExtensionHostError::Configuration(error.to_string()))?;
        if !launch.executable.is_absolute() || !launch.cwd.is_absolute() {
            return Err(ExtensionHostError::Configuration(
                "extension executable and working directory must be absolute".into(),
            ));
        }
        launch_check::check_launch(
            &launch.verify,
            &launch.executable,
            &launch.args,
            &launch.cwd,
        )
        .map_err(|error| ExtensionHostError::Configuration(error.into()))?;
        if launch.call_timeout.is_zero()
            || launch
                .environment
                .iter()
                .map(|(key, value)| key.len() + value.len() + 2)
                .sum::<usize>()
                > MAX_ENVIRONMENT_BYTES
        {
            return Err(ExtensionHostError::Configuration(
                "extension timeout or environment exceeds its limits".into(),
            ));
        }
        Ok(Self {
            name,
            launch,
            running: None,
            next_id: 0,
        })
    }

    pub fn name(&self) -> &str {
        &self.name
    }

    pub fn launch(&self) -> &ExtensionLaunch {
        &self.launch
    }

    pub fn is_running(&mut self) -> bool {
        self.running
            .as_mut()
            .is_some_and(|running| !running.interrupted && !running.process.has_exited())
    }

    /// The description from the current process, if one is running.
    pub fn description(&self) -> Option<&Description> {
        self.running.as_ref().map(|running| &running.description)
    }

    /// Starts the process if needed and returns its negotiated description.
    /// A process that exited while idle is replaced.
    pub async fn start(
        &mut self,
        cancellation: &Cancellation,
    ) -> Result<&Description, ExtensionHostError> {
        if self.running.is_some() && !self.is_running() {
            self.retire().await;
        }
        if self.running.is_none() {
            let running = self.spawn(cancellation).await?;
            self.running = Some(running);
        }
        Ok(&self.running.as_ref().expect("started").description)
    }

    /// Calls an advertised tool. `dispatch` is checked before startup and again
    /// immediately before the request is written.
    pub async fn call_tool(
        &mut self,
        name: &str,
        arguments: &Value,
        cancellation: &Cancellation,
        dispatch: impl Fn() -> bool,
    ) -> Result<ToolResult, ExtensionHostError> {
        let prefix = format!("{}{}__", crate::extension::TOOL_PREFIX, self.name);
        let Some(tool) = name.strip_prefix(&prefix) else {
            return Err(ExtensionHostError::NotAdvertised(format!("tool {name}")));
        };
        let Some(arguments) = arguments.as_object() else {
            return Err(ExtensionHostError::Remote {
                code: ErrorCode::InvalidArguments,
                message: "extension tool arguments must be a JSON object".into(),
            });
        };
        if !dispatch() {
            return Err(ExtensionHostError::Disabled);
        }
        if self
            .start(cancellation)
            .await?
            .manifest
            .tool(tool)
            .is_none()
        {
            return Err(ExtensionHostError::NotAdvertised(format!("tool {name}")));
        }
        let id = self.next_id();
        let request = Request::InvokeTool {
            id,
            tool: tool.to_owned(),
            arguments: arguments.clone(),
        };
        if !dispatch() {
            return Err(ExtensionHostError::Disabled);
        }
        match self.exchange(id, &request, cancellation).await? {
            Response::ToolResult {
                output, is_error, ..
            } => Ok(ToolResult {
                content: vec![ContentBlock::text(output)],
                is_error,
                full_output: None,
                structured_content: json!({"extension": self.name, "tool": tool}),
            }),
            Response::Error { code, message, .. } => Err(ExtensionHostError::Remote {
                code,
                message: remote_message(&self.name, &message),
            }),
            _ => Err(self
                .violation("extension answered a tool call with another message")
                .await),
        }
    }

    /// Runs a declared command and checks any panel against the manifest.
    /// As for [`Self::call_tool`], `dispatch` is checked before startup and
    /// again immediately before the request is written, so a process started
    /// again for the command, after the last one exited, never receives it
    /// once the caller's access check fails.
    pub async fn run_command(
        &mut self,
        command: &str,
        arguments: &str,
        cancellation: &Cancellation,
        dispatch: impl Fn() -> bool,
    ) -> Result<CommandReply, ExtensionHostError> {
        if !dispatch() {
            return Err(ExtensionHostError::Disabled);
        }
        if self
            .start(cancellation)
            .await?
            .manifest
            .command(command)
            .is_none()
        {
            return Err(ExtensionHostError::NotAdvertised(format!(
                "command /{command}"
            )));
        }
        let id = self.next_id();
        let request = Request::RunCommand {
            id,
            command: command.to_owned(),
            arguments: arguments.to_owned(),
        };
        if !dispatch() {
            return Err(ExtensionHostError::Disabled);
        }
        match self.exchange(id, &request, cancellation).await? {
            Response::CommandResult {
                output,
                is_error,
                panel,
                ..
            } => {
                if let Some(panel) = &panel {
                    let description = &self.running.as_ref().expect("running").description;
                    let problem = if !description.capabilities.contains(&Capability::Panels) {
                        Some("extension returned a panel without negotiating panels".to_owned())
                    } else if description.manifest.panel(&panel.panel).is_none() {
                        Some(format!(
                            "extension returned undeclared panel {}",
                            panel.panel
                        ))
                    } else {
                        None
                    };
                    if let Some(problem) = problem {
                        return Err(self.violation(&problem).await);
                    }
                }
                Ok(CommandReply {
                    output,
                    is_error,
                    panel,
                })
            }
            Response::Error { code, message, .. } => Err(ExtensionHostError::Remote {
                code,
                message: remote_message(&self.name, &message),
            }),
            _ => Err(self
                .violation("extension answered a command with another message")
                .await),
        }
    }

    /// Asks the extension to exit, then stops and reaps its process group.
    pub async fn shutdown(&mut self) {
        let Some(mut running) = self.running.take() else {
            return;
        };
        let deadline = Instant::now() + SHUTDOWN_GRACE;
        if let Ok(bytes) = encode_request(&Request::Shutdown) {
            let _ = timeout_at(deadline, async {
                running.stdin.write_all(&bytes).await?;
                running.stdin.flush().await?;
                // Drain until the extension closes its output.
                while read_frame(&mut running.stdout).await?.is_some() {}
                Ok::<_, ProtocolError>(())
            })
            .await;
        }
        retire(running).await;
    }

    /// Takes the process so the caller can stop it on a blocking thread.
    pub fn detach_process(&mut self) -> Option<impl Send + use<>> {
        self.running.take()
    }

    fn next_id(&mut self) -> RequestId {
        self.next_id += 1;
        RequestId(self.next_id)
    }

    async fn retire(&mut self) {
        if let Some(running) = self.running.take() {
            retire(running).await;
        }
    }

    async fn violation(&mut self, message: &str) -> ExtensionHostError {
        self.retire().await;
        ExtensionHostError::Lost(message.to_owned())
    }

    async fn exchange(
        &mut self,
        id: RequestId,
        request: &Request,
        cancellation: &Cancellation,
    ) -> Result<Response, ExtensionHostError> {
        let deadline = Instant::now() + self.launch.call_timeout;
        let running = self.running.as_mut().expect("running");
        let cancel = running
            .description
            .capabilities
            .contains(&Capability::Cancellation);
        let result = match send(running, request, deadline, cancellation).await {
            Ok(()) => receive(running, Some(id), deadline, cancellation, cancel)
                .await
                .map_err(|error| ExtensionHostError::Lost(error.to_string())),
            Err(error) => Err(error),
        };
        match result {
            Ok(response) if response.id() == Some(id) => Ok(response),
            Ok(_) => Err(self
                .violation("extension answered with a mismatched request ID")
                .await),
            Err(error) => {
                if matches!(
                    error,
                    ExtensionHostError::Exited | ExtensionHostError::Lost(_)
                ) || self
                    .running
                    .as_ref()
                    .is_some_and(|running| running.interrupted)
                {
                    self.retire().await;
                }
                Err(error)
            }
        }
    }

    async fn spawn(&mut self, cancellation: &Cancellation) -> Result<Running, ExtensionHostError> {
        if cancellation.is_cancelled() {
            return Err(ExtensionHostError::NotDispatched);
        }
        if !self.launch.verify.is_empty() {
            // Reading a changed file again can take a while, so it runs off
            // the async workers.
            let files = self.launch.verify.clone();
            let check = tokio::task::spawn_blocking(move || launch_check::verify(&files));
            tokio::select! {
                biased;
                _ = cancellation.cancelled() => return Err(ExtensionHostError::NotDispatched),
                checked = check => checked
                    .map_err(|_| ExtensionHostError::Spawn(std::io::ErrorKind::Other))??,
            }
        }
        let child = super::spawning::exclusive(|| {
            Command::new(&self.launch.executable)
                .args(&self.launch.args)
                .current_dir(&self.launch.cwd)
                .env_clear()
                .envs(
                    self.launch
                        .environment
                        .iter()
                        .map(|(key, value)| (key, value)),
                )
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::null())
                .process_group(0)
                .spawn()
        })
        .map_err(|error| ExtensionHostError::Spawn(error.kind()))?;
        let mut process =
            OwnedProcess::new(child).map_err(|error| ExtensionHostError::Spawn(error.kind()))?;
        let (stdin, stdout) = process
            .take_pipes()
            .map_err(|error| ExtensionHostError::Spawn(error.kind()))?;
        let mut running = Running {
            stdin,
            stdout: BufReader::new(stdout),
            description: Description {
                identity: Identity {
                    name: String::new(),
                    version: String::new(),
                },
                protocol: 0,
                capabilities: BTreeSet::new(),
                manifest: Manifest::default(),
                definitions: Vec::new(),
            },
            interrupted: false,
            process,
        };
        let describe = self.next_id();
        match handshake(&self.name, &mut running, describe, cancellation).await {
            Ok(description) => {
                running.description = description;
                Ok(running)
            }
            Err(error) => {
                retire(running).await;
                Err(error)
            }
        }
    }
}

async fn handshake(
    name: &str,
    running: &mut Running,
    describe: RequestId,
    cancellation: &Cancellation,
) -> Result<Description, ExtensionHostError> {
    let deadline = Instant::now() + STARTUP_TIMEOUT;
    let offered: BTreeSet<_> = Capability::ALL.into_iter().collect();
    let hello = Request::Hello {
        min_protocol: PROTOCOL_VERSION,
        max_protocol: PROTOCOL_VERSION,
        host: Identity {
            name: "quip".into(),
            version: env!("CARGO_PKG_VERSION").into(),
        },
        capabilities: offered.iter().copied().collect(),
    };
    let failed = |error: ExtensionHostError| match error {
        ExtensionHostError::Lost(message) => ExtensionHostError::Handshake(message),
        error => error,
    };
    send(running, &hello, deadline, cancellation)
        .await
        .map_err(failed)?;
    let Response::Hello {
        protocol,
        extension,
        capabilities,
    } = receive(running, None, deadline, cancellation, false)
        .await
        .map_err(|error| ExtensionHostError::Handshake(error.to_string()))?
    else {
        return Err(ExtensionHostError::Handshake(
            "extension did not answer hello first".into(),
        ));
    };
    if protocol != PROTOCOL_VERSION {
        return Err(ExtensionHostError::Handshake(
            ProtocolError::UnsupportedVersion {
                offered: protocol,
                min: PROTOCOL_VERSION,
                max: PROTOCOL_VERSION,
            }
            .to_string(),
        ));
    }
    let capabilities: BTreeSet<_> = capabilities.into_iter().collect();
    if !capabilities.is_subset(&offered) {
        return Err(ExtensionHostError::Handshake(
            "extension selected a capability the host did not offer".into(),
        ));
    }
    send(
        running,
        &Request::Describe { id: describe },
        deadline,
        cancellation,
    )
    .await
    .map_err(failed)?;
    let Response::Manifest { id, manifest } =
        receive(running, Some(describe), deadline, cancellation, false)
            .await
            .map_err(|error| ExtensionHostError::Handshake(error.to_string()))?
    else {
        return Err(ExtensionHostError::Handshake(
            "extension did not answer describe with a manifest".into(),
        ));
    };
    if id != describe {
        return Err(ExtensionHostError::Handshake(
            "manifest has a mismatched request ID".into(),
        ));
    }
    manifest
        .validate(&capabilities)
        .map_err(|error| ExtensionHostError::Handshake(error.to_string()))?;
    let definitions = manifest
        .tools
        .iter()
        .map(|tool| {
            Ok(ToolDefinition {
                name: qualified_tool_name(name, &tool.name)
                    .map_err(|error| ExtensionHostError::Handshake(error.to_string()))?,
                description: tool.description.clone(),
                parameters: tool.parameters.clone(),
            })
        })
        .collect::<Result<_, ExtensionHostError>>()?;
    Ok(Description {
        identity: extension,
        protocol,
        capabilities,
        manifest,
        definitions,
    })
}

/// A failed, timed-out, or cancelled write never delivered the frame's final
/// newline, so the extension cannot have acted on it. Part of the frame may
/// still be in the pipe, so each of these failures retires the process before
/// another request could be appended to the partial line.
async fn send(
    running: &mut Running,
    request: &Request,
    deadline: Instant,
    cancellation: &Cancellation,
) -> Result<(), ExtensionHostError> {
    if cancellation.is_cancelled() {
        return Err(ExtensionHostError::NotDispatched);
    }
    let bytes = encode_request(request).map_err(|error| ExtensionHostError::Remote {
        code: ErrorCode::InvalidArguments,
        message: error.to_string(),
    })?;
    let stdin = &mut running.stdin;
    let write = async {
        stdin.write_all(&bytes).await?;
        stdin.flush().await
    };
    let written = tokio::select! {
        biased;
        result = timeout_at(deadline, write) => Some(result),
        _ = cancellation.cancelled() => None,
    };
    match written {
        Some(Ok(Ok(()))) => Ok(()),
        Some(Ok(Err(_)) | Err(_)) => Err(ExtensionHostError::Exited),
        None => {
            running.interrupted = true;
            Err(ExtensionHostError::NotDispatched)
        }
    }
}

async fn receive(
    running: &mut Running,
    id: Option<RequestId>,
    deadline: Instant,
    cancellation: &Cancellation,
    cancel_supported: bool,
) -> Result<Response, ProtocolError> {
    let Running { stdin, stdout, .. } = running;
    let read = read_frame(stdout);
    tokio::pin!(read);
    let mut deadline = deadline;
    let mut cancelled = false;
    loop {
        tokio::select! {
            biased;
            frame = &mut read => {
                return match frame? {
                    Some(frame) => decode_response(&frame),
                    None => Err(ProtocolError::Unexpected("extension process exited")),
                };
            }
            _ = cancellation.cancelled(), if !cancelled => {
                cancelled = true;
                match id.filter(|_| cancel_supported) {
                    Some(id) => {
                        if let Ok(bytes) = encode_request(&Request::Cancel { id }) {
                            let _ = timeout_at(deadline, async {
                                stdin.write_all(&bytes).await?;
                                stdin.flush().await
                            })
                            .await;
                        }
                        deadline = deadline.min(Instant::now() + CANCEL_GRACE);
                    }
                    None => return Err(ProtocolError::Unexpected("request was cancelled")),
                }
            }
            () = sleep_until(deadline) => {
                return Err(ProtocolError::Unexpected(if cancelled {
                    "extension did not answer after cancellation"
                } else {
                    "extension request timed out"
                }));
            }
        }
    }
}

async fn read_frame(reader: &mut BufReader<ChildStdout>) -> Result<Option<Vec<u8>>, ProtocolError> {
    let mut line = Vec::new();
    reader
        .take(MAX_FRAME_BYTES as u64 + 1)
        .read_until(b'\n', &mut line)
        .await?;
    finish_frame(line)
}

async fn retire(running: Running) {
    let _ = tokio::task::spawn_blocking(move || drop(running)).await;
}

fn remote_message(name: &str, message: &str) -> String {
    if message.is_empty() {
        format!("extension {name} reported an error")
    } else {
        message.to_owned()
    }
}

#[cfg(test)]
mod tests;
