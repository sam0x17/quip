//! The extension side of the protocol: implement [`Extension`] and call [`serve`].

use super::{
    Capability, ErrorCode, Identity, MAX_OUTPUT_BYTES, MAX_TEXT_BYTES, Manifest, PROTOCOL_VERSION,
    PanelOutput, ProtocolError, Request, RequestId, Response, Result, encode_response,
    read_request, write_response,
};
use serde_json::{Map, Value};
use std::{
    collections::{BTreeSet, VecDeque},
    io::{BufReader, Read, Write},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
        mpsc,
    },
};

/// Set when the host cancels the current request or closes the connection.
/// Handlers check it between steps; the SDK never interrupts a handler.
#[derive(Clone, Debug, Default)]
pub struct CancellationFlag(Arc<AtomicBool>);

impl CancellationFlag {
    pub fn is_cancelled(&self) -> bool {
        self.0.load(Ordering::Acquire)
    }

    fn cancel(&self) {
        self.0.store(true, Ordering::Release);
    }
}

/// One model tool call. Arguments were validated only as a bounded JSON object;
/// check them against your own schema.
pub struct ToolCall<'a> {
    pub name: &'a str,
    pub arguments: &'a Map<String, Value>,
    pub cancellation: &'a CancellationFlag,
}

/// One user-invoked command. `arguments` is the raw text after the command name.
pub struct CommandCall<'a> {
    pub name: &'a str,
    pub arguments: &'a str,
    pub cancellation: &'a CancellationFlag,
}

/// Text returned to the model. `is_error` marks a failed tool result that the
/// model can read and react to.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ToolOutput {
    pub text: String,
    pub is_error: bool,
}

impl ToolOutput {
    pub fn text(text: impl Into<String>) -> Self {
        Self {
            text: text.into(),
            is_error: false,
        }
    }

    pub fn error(text: impl Into<String>) -> Self {
        Self {
            text: text.into(),
            is_error: true,
        }
    }
}

/// Text shown to the user, with an optional panel declared in the manifest.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct CommandOutput {
    pub text: String,
    pub is_error: bool,
    pub panel: Option<PanelOutput>,
}

impl CommandOutput {
    pub fn text(text: impl Into<String>) -> Self {
        Self {
            text: text.into(),
            ..Self::default()
        }
    }

    pub fn error(text: impl Into<String>) -> Self {
        Self {
            text: text.into(),
            is_error: true,
            panel: None,
        }
    }

    pub fn with_panel(mut self, panel: PanelOutput) -> Self {
        self.panel = Some(panel);
        self
    }
}

/// A request the extension could not handle. Unlike an error result, the host
/// reports this as an extension failure.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ExtensionError {
    pub code: ErrorCode,
    pub message: String,
}

impl ExtensionError {
    pub fn new(code: ErrorCode, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
        }
    }

    pub fn failed(message: impl Into<String>) -> Self {
        Self::new(ErrorCode::Failed, message)
    }

    pub fn invalid_arguments(message: impl Into<String>) -> Self {
        Self::new(ErrorCode::InvalidArguments, message)
    }

    pub fn cancelled() -> Self {
        Self::new(ErrorCode::Cancelled, "request was cancelled")
    }
}

/// Implemented by an extension binary. The SDK calls these methods on one
/// thread, one request at a time.
pub trait Extension {
    /// Reported to the host during the handshake, for diagnostics.
    fn identity(&self) -> Identity;

    /// Tools, commands, and panels this extension offers. The SDK drops entries
    /// whose capability the host does not offer.
    fn manifest(&self) -> Manifest;

    fn invoke_tool(
        &mut self,
        call: ToolCall<'_>,
    ) -> std::result::Result<ToolOutput, ExtensionError> {
        Err(ExtensionError::new(
            ErrorCode::UnknownTool,
            format!("unknown tool {}", call.name),
        ))
    }

    fn run_command(
        &mut self,
        call: CommandCall<'_>,
    ) -> std::result::Result<CommandOutput, ExtensionError> {
        Err(ExtensionError::new(
            ErrorCode::UnknownCommand,
            format!("unknown command {}", call.name),
        ))
    }
}

/// Serves the protocol on standard input and output until the host sends
/// `shutdown` or closes input. Do not print to standard output while serving.
pub fn serve<E: Extension>(extension: E) -> Result<()> {
    let stdout = std::io::stdout();
    serve_io(extension, std::io::stdin(), stdout.lock())
}

#[derive(Default)]
struct CancelState {
    current: Option<(RequestId, CancellationFlag)>,
    /// Cancels that arrived before their request reached the handler.
    early: VecDeque<RequestId>,
    closed: bool,
}

impl CancelState {
    fn begin(&mut self, id: RequestId) -> CancellationFlag {
        let flag = CancellationFlag::default();
        if self.closed || self.early.contains(&id) {
            flag.cancel();
        }
        self.early.retain(|early| *early != id);
        self.current = Some((id, flag.clone()));
        flag
    }

    fn cancel(&mut self, id: RequestId) {
        match &self.current {
            Some((current, flag)) if *current == id => flag.cancel(),
            _ => {
                if self.early.len() == 16 {
                    self.early.pop_front();
                }
                self.early.push_back(id);
            }
        }
    }

    fn close(&mut self) {
        self.closed = true;
        if let Some((_, flag)) = &self.current {
            flag.cancel();
        }
    }
}

/// [`serve`] over explicit streams. A background thread reads `reader` so that
/// `cancel` messages reach a running handler.
pub fn serve_io<E, R, W>(mut extension: E, reader: R, mut writer: W) -> Result<()>
where
    E: Extension,
    R: Read + Send + 'static,
    W: Write,
{
    let cancels = Arc::new(Mutex::new(CancelState::default()));
    let (sender, requests) = mpsc::sync_channel::<Result<Request>>(4);
    let reader_cancels = cancels.clone();
    std::thread::spawn(move || {
        let mut reader = BufReader::new(reader);
        loop {
            match read_request(&mut reader) {
                Ok(Some(Request::Cancel { id })) => {
                    reader_cancels.lock().expect("cancel state").cancel(id);
                }
                Ok(Some(request)) => {
                    if sender.send(Ok(request)).is_err() {
                        break;
                    }
                }
                Ok(None) => break,
                Err(error) => {
                    let _ = sender.send(Err(error));
                    break;
                }
            }
        }
        reader_cancels.lock().expect("cancel state").close();
    });

    let Ok(first) = requests.recv() else {
        return Ok(());
    };
    let Request::Hello {
        min_protocol,
        max_protocol,
        capabilities: offered,
        ..
    } = first?
    else {
        return Err(ProtocolError::Unexpected("the host must send hello first"));
    };
    let manifest = extension.manifest();
    let mut wanted = manifest.required_capabilities();
    wanted.insert(Capability::Cancellation);
    let offered: BTreeSet<_> = offered.into_iter().collect();
    let granted: BTreeSet<_> = wanted.intersection(&offered).copied().collect();
    let manifest = manifest.restricted_to(&granted);
    manifest.validate(&granted)?;
    write_response(
        &mut writer,
        &Response::Hello {
            protocol: PROTOCOL_VERSION,
            extension: extension.identity(),
            capabilities: granted.iter().copied().collect(),
        },
    )?;
    if !(min_protocol..=max_protocol).contains(&PROTOCOL_VERSION) {
        return Err(ProtocolError::UnsupportedVersion {
            offered: PROTOCOL_VERSION,
            min: min_protocol,
            max: max_protocol,
        });
    }
    let panels = granted.contains(&Capability::Panels);

    loop {
        let request = match requests.recv() {
            Ok(request) => request?,
            Err(_) => return Ok(()),
        };
        let response = match request {
            Request::Hello { .. } => return Err(ProtocolError::Unexpected("duplicate hello")),
            Request::Cancel { .. } => continue,
            Request::Shutdown => return Ok(()),
            Request::Describe { id } => Response::Manifest {
                id,
                manifest: manifest.clone(),
            },
            Request::InvokeTool {
                id,
                tool,
                arguments,
            } => {
                let cancellation = cancels.lock().expect("cancel state").begin(id);
                let result = if manifest.tool(&tool).is_none() {
                    Err(ExtensionError::new(
                        ErrorCode::UnknownTool,
                        format!("unknown tool {tool}"),
                    ))
                } else {
                    extension.invoke_tool(ToolCall {
                        name: &tool,
                        arguments: &arguments,
                        cancellation: &cancellation,
                    })
                };
                cancels.lock().expect("cancel state").current = None;
                match result {
                    Ok(output) if output.text.len() > MAX_OUTPUT_BYTES => error_response(
                        id,
                        ExtensionError::failed("tool output exceeds the protocol limit"),
                    ),
                    Ok(output) => Response::ToolResult {
                        id,
                        output: output.text,
                        is_error: output.is_error,
                    },
                    Err(error) => error_response(id, error),
                }
            }
            Request::RunCommand {
                id,
                command,
                arguments,
            } => {
                let cancellation = cancels.lock().expect("cancel state").begin(id);
                let result = if manifest.command(&command).is_none() {
                    Err(ExtensionError::new(
                        ErrorCode::UnknownCommand,
                        format!("unknown command {command}"),
                    ))
                } else {
                    extension.run_command(CommandCall {
                        name: &command,
                        arguments: &arguments,
                        cancellation: &cancellation,
                    })
                };
                cancels.lock().expect("cancel state").current = None;
                match result {
                    Ok(output) => {
                        let response = Response::CommandResult {
                            id,
                            output: output.text,
                            is_error: output.is_error,
                            // Panels degrade to text when the host renders none.
                            panel: output.panel.filter(|_| panels),
                        };
                        match response.validate() {
                            Ok(()) => response,
                            Err(error) => error_response(
                                id,
                                ExtensionError::failed(format!("invalid command result: {error}")),
                            ),
                        }
                    }
                    Err(error) => error_response(id, error),
                }
            }
        };
        send(&mut writer, &response)?;
    }
}

/// Text within [`MAX_OUTPUT_BYTES`] can still exceed [`super::MAX_FRAME_BYTES`]
/// once JSON escapes control characters. Such a result becomes an error
/// response, so the request fails instead of ending the extension.
fn send(writer: &mut impl Write, response: &Response) -> Result<()> {
    let bytes = match (encode_response(response), response.id()) {
        (Ok(bytes), _) => bytes,
        (Err(error @ (ProtocolError::FrameTooLarge | ProtocolError::Invalid(_))), Some(id)) => {
            encode_response(&error_response(
                id,
                ExtensionError::failed(format!("the result could not be sent: {error}")),
            ))?
        }
        (Err(error), _) => return Err(error),
    };
    writer.write_all(&bytes)?;
    writer.flush()?;
    Ok(())
}

fn error_response(id: RequestId, error: ExtensionError) -> Response {
    let mut message = error.message;
    if message.len() > MAX_TEXT_BYTES {
        let mut end = MAX_TEXT_BYTES;
        while !message.is_char_boundary(end) {
            end -= 1;
        }
        message.truncate(end);
    }
    Response::Error {
        id,
        code: error.code,
        message: message.replace('\0', " "),
    }
}
