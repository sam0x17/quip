use crate::ToolError;
mod ssh_agent;
use serde::{Deserialize, Serialize};
use std::{
    ffi::OsString,
    io::{self, Read},
    os::unix::{
        ffi::{OsStrExt, OsStringExt},
        process::CommandExt,
    },
    path::{Path, PathBuf},
    process::{Command, Stdio},
};

pub const MAX_EXEC_GATE_BYTES: usize = 8 * 1024 * 1024;
const MAX_COMMAND_BYTES: usize = 1024 * 1024;
const MAX_SHELL_PATH_BYTES: usize = 16 * 1024;
const MAX_ARGUMENTS: usize = 128;
pub(super) const SHELL_GRANT: u8 = b'G';

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct ExecGateRequest {
    version: u32,
    shell: Vec<u8>,
    command: String,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct ArgvRequest {
    version: u32,
    program: Vec<u8>,
    arguments: Vec<Vec<u8>>,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum GateRequest {
    Shell(ExecGateRequest),
    Argv(ArgvRequest),
}

pub(crate) fn encode_exec_gate(
    shell: &Path,
    command: &str,
    guarded: bool,
) -> Result<Vec<u8>, ToolError> {
    if !shell.is_absolute()
        || shell.as_os_str().as_bytes().len() > MAX_SHELL_PATH_BYTES
        || shell.as_os_str().as_bytes().contains(&0)
        || command.len() > MAX_COMMAND_BYTES
        || command.contains('\0')
    {
        return Err(ToolError::Invalid(
            "invalid shell path or command for exec gate".into(),
        ));
    }
    let request = ExecGateRequest {
        version: if guarded { 3 } else { 1 },
        shell: shell.as_os_str().as_bytes().to_owned(),
        command: command.into(),
    };
    // Inputs are bounded before serialization; even every command byte escaped
    // as six JSON bytes fits within the framed allocation ceiling.
    encode_frame(&request)
}

pub(super) fn encode_argv_gate(
    program: &Path,
    arguments: &[OsString],
) -> Result<Vec<u8>, ToolError> {
    let request = ArgvRequest {
        version: 4,
        program: program.as_os_str().as_bytes().to_owned(),
        arguments: arguments
            .iter()
            .map(|arg| arg.as_bytes().to_owned())
            .collect(),
    };
    if !program.is_absolute() || !valid_argv(&request) {
        return Err(ToolError::Invalid(
            "invalid program or arguments for exec gate".into(),
        ));
    }
    encode_frame(&request)
}

fn valid_argv(request: &ArgvRequest) -> bool {
    request.version == 4
        && !request.program.is_empty()
        && request.program.len() <= MAX_SHELL_PATH_BYTES
        && !request.program.contains(&0)
        && request.arguments.len() <= MAX_ARGUMENTS
        && request.arguments.iter().map(Vec::len).sum::<usize>() <= MAX_COMMAND_BYTES
        && request.arguments.iter().all(|arg| !arg.contains(&0))
}

fn encode_frame(request: &impl Serialize) -> Result<Vec<u8>, ToolError> {
    let payload = serde_json::to_vec(request)
        .map_err(|_| ToolError::Invalid("could not encode exec gate request".into()))?;
    if payload.len() > MAX_EXEC_GATE_BYTES {
        return Err(ToolError::Invalid(
            "exec gate payload exceeds its limit".into(),
        ));
    }
    let mut frame = Vec::with_capacity(payload.len() + 4);
    frame.extend_from_slice(&(payload.len() as u32).to_be_bytes());
    frame.extend_from_slice(&payload);
    Ok(frame)
}

/// Internal process entry point. Call before creating a Tokio runtime.
///
/// Reads one length-prefixed JSON request from stdin and requires EOF before
/// executing. Success replaces this process with the configured program, keeping
/// its PID/start identity and process group. It returns only on failure, before
/// user code has started. The caller must exit nonzero on error.
pub fn exec_shell_gate() -> io::Result<()> {
    let mut stdin = io::stdin().lock();
    let mut size = [0u8; 4];
    stdin.read_exact(&mut size)?;
    let length = u32::from_be_bytes(size) as usize;
    if length == 0 || length > MAX_EXEC_GATE_BYTES {
        return Err(invalid("exec gate frame length is invalid"));
    }
    let mut payload = vec![0u8; length];
    stdin.read_exact(&mut payload)?;
    let request: GateRequest =
        serde_json::from_slice(&payload).map_err(|_| invalid("exec gate request is malformed"))?;
    let mut extra = [0u8; 1];
    if matches!(&request, GateRequest::Shell(req) if req.version == 3)
        || matches!(&request, GateRequest::Argv(req) if req.version == 4)
    {
        stdin.read_exact(&mut extra)?;
        if extra != [SHELL_GRANT] {
            return Err(invalid("guarded command requires an explicit grant"));
        }
    }
    if stdin.read(&mut extra)? != 0 {
        return Err(invalid("exec gate received trailing input"));
    }
    let (program, arguments) = match request {
        GateRequest::Shell(request) => shell_arguments(request)?,
        GateRequest::Argv(request) if valid_argv(&request) => (
            PathBuf::from(OsString::from_vec(request.program)),
            request
                .arguments
                .into_iter()
                .map(OsString::from_vec)
                .collect(),
        ),
        GateRequest::Argv(_) => return Err(invalid("exec gate request is invalid")),
    };
    if !program.is_absolute() || !program.is_file() {
        return Err(invalid(
            "exec gate program must be an existing absolute file",
        ));
    }
    drop(stdin);
    let mut command = Command::new(program);
    // Only the approved child sees the change. Its environment was
    // cleared and populated from the chat before starting this helper.
    ssh_agent::refresh(&mut command);
    Err(command.args(arguments).stdin(Stdio::null()).exec())
}

fn shell_arguments(request: ExecGateRequest) -> io::Result<(PathBuf, Vec<OsString>)> {
    if !matches!(request.version, 1 | 3)
        || request.shell.is_empty()
        || request.shell.len() > MAX_SHELL_PATH_BYTES
        || request.shell.contains(&0)
        || request.command.len() > MAX_COMMAND_BYTES
        || request.command.contains('\0')
    {
        return Err(invalid("exec gate request is invalid"));
    }
    Ok((
        PathBuf::from(OsString::from_vec(request.shell)),
        vec!["-c".into(), request.command.into()],
    ))
}

fn invalid(message: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message)
}
