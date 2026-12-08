use crate::ToolError;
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

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct ExecGateRequest {
    version: u32,
    shell: Vec<u8>,
    command: String,
}

pub(crate) fn encode_exec_gate(shell: &Path, command: &str) -> Result<Vec<u8>, ToolError> {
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
        version: 1,
        shell: shell.as_os_str().as_bytes().to_owned(),
        command: command.into(),
    };
    // Inputs are bounded before serialization; even every command byte escaped
    // as six JSON bytes fits within the framed allocation ceiling.
    let payload = serde_json::to_vec(&request)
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
/// executing. Success replaces this process with the configured shell, keeping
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
    let mut extra = [0u8; 1];
    if stdin.read(&mut extra)? != 0 {
        return Err(invalid("exec gate received trailing input"));
    }
    let request: ExecGateRequest =
        serde_json::from_slice(&payload).map_err(|_| invalid("exec gate request is malformed"))?;
    if request.version != 1
        || request.shell.is_empty()
        || request.shell.len() > MAX_SHELL_PATH_BYTES
        || request.shell.contains(&0)
        || request.command.len() > MAX_COMMAND_BYTES
        || request.command.contains('\0')
    {
        return Err(invalid("exec gate request is invalid"));
    }
    let shell = PathBuf::from(OsString::from_vec(request.shell));
    if !shell.is_absolute() || !shell.is_file() {
        return Err(invalid("exec gate shell must be an existing absolute file"));
    }
    drop(stdin);
    let error = Command::new(shell)
        .arg("-c")
        .arg(request.command)
        .stdin(Stdio::null())
        .exec();
    Err(error)
}

fn invalid(message: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message)
}
