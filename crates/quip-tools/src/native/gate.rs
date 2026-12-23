use crate::ToolError;
mod ssh_agent;
use serde::{Deserialize, Serialize};
use std::{
    ffi::OsString,
    io::{self, Read, Write},
    os::unix::{
        ffi::{OsStrExt, OsStringExt},
        process::CommandExt,
    },
    path::{Path, PathBuf},
    process::{Command, Stdio},
    time::{Duration, Instant, SystemTime},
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

/// A bounded sequence of the same guarded command. The owning daemon
/// enforces the timeout as well, including while a check is running.
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct RepeatRequest {
    version: u32,
    check: ExecGateRequest,
    every_seconds: u32,
    timeout_seconds: u32,
    deadline: SystemTime,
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
    Repeat(RepeatRequest),
}

pub(crate) fn encode_exec_gate(
    shell: &Path,
    command: &str,
    guarded: bool,
) -> Result<Vec<u8>, ToolError> {
    encode_frame(&shell_request(shell, command, guarded)?)
}

pub(super) fn encode_repeat_gate(
    shell: &Path,
    command: &str,
    every_seconds: u32,
    timeout: Duration,
) -> Result<Vec<u8>, ToolError> {
    encode_frame(&RepeatRequest {
        version: 5,
        check: shell_request(shell, command, true)?,
        every_seconds,
        timeout_seconds: timeout.as_secs() as u32,
        deadline: SystemTime::now() + timeout,
    })
}

fn shell_request(shell: &Path, command: &str, guarded: bool) -> Result<ExecGateRequest, ToolError> {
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
    Ok(ExecGateRequest {
        version: if guarded { 3 } else { 1 },
        shell: shell.as_os_str().as_bytes().to_owned(),
        command: command.into(),
    })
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
/// executing. A single command replaces this process. For a recurring
/// monitor the gate remains the watched PID, starting one shell at a time
/// in the same process group. The caller must exit nonzero on error.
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
        || matches!(&request, GateRequest::Repeat(_))
    {
        stdin.read_exact(&mut extra)?;
        if extra != [SHELL_GRANT] {
            return Err(invalid("guarded command requires an explicit grant"));
        }
    }
    if stdin.read(&mut extra)? != 0 {
        return Err(invalid("exec gate received trailing input"));
    }
    drop(stdin);
    let (program, arguments) = match request {
        GateRequest::Repeat(request) => return repeat(request),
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
    let mut command = Command::new(program);
    // Only the approved child sees the change. Its environment was
    // cleared and populated from the chat before starting this helper.
    ssh_agent::refresh(&mut command);
    Err(command.args(arguments).stdin(Stdio::null()).exec())
}

fn repeat(request: RepeatRequest) -> io::Result<()> {
    if request.version != 5
        || request.check.version != 3
        || !(1..=1800).contains(&request.timeout_seconds)
        || !(1..=request.timeout_seconds).contains(&request.every_seconds)
    {
        return Err(invalid("invalid monitor schedule"));
    }
    let (program, arguments) = shell_arguments(request.check)?;
    if !program.is_absolute() || !program.is_file() {
        return Err(invalid("invalid monitor shell"));
    }
    let anchor = Instant::now();
    let remaining = request
        .deadline
        .duration_since(SystemTime::now())
        .unwrap_or_default();
    let until = anchor + remaining.min(Duration::from_secs(u64::from(request.timeout_seconds)));
    let seconds = u64::from(request.every_seconds);
    let mut failed = false;
    loop {
        let mut check = Command::new(&program);
        ssh_agent::refresh(&mut check);
        if Instant::now() >= until || SystemTime::now() >= request.deadline {
            return Ok(());
        }
        // Pass the original argv unchanged. Inherit the guarded group and
        // merged output pipe, including for long streaming checks.
        let status = check.args(&arguments).stdin(Stdio::null()).status()?;
        // Separate consecutive commands even if a program omits its last
        // newline. Empty lines do not generate events.
        writeln!(io::stdout().lock())?;
        if !status.success() {
            writeln!(io::stderr().lock(), "Monitor check failed ({status})")?;
        } else if failed {
            writeln!(
                io::stdout().lock(),
                "Monitor command exited successfully after a failure."
            )?;
        }
        failed = !status.success();
        super::shell::check_monitor_group()?;
        // Skip ticks missed by a slow command. Always keep the original
        // cadence, never launch checks concurrently or catch up in bursts.
        let next = anchor + next_tick(anchor.elapsed(), seconds);
        std::thread::sleep(next.min(until).saturating_duration_since(Instant::now()));
    }
}

fn next_tick(elapsed: Duration, seconds: u64) -> Duration {
    Duration::from_secs((elapsed.as_secs() / seconds + 1) * seconds)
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_half_hour_monitor_checks_once_per_minute_starting_now() {
        let deadline = Duration::from_secs(1800);
        let mut start = Duration::ZERO;
        let mut checks = Vec::new();
        while start < deadline {
            checks.push(start.as_secs());
            start = next_tick(start + Duration::from_secs(2), 60);
        }
        assert_eq!(checks, (0..1800).step_by(60).collect::<Vec<u64>>());
        assert_eq!(start, deadline);
    }

    #[test]
    fn monitor_ticks_skip_missed_slots_without_shifting_the_schedule() {
        let next = |ms| next_tick(Duration::from_millis(ms), 60).as_secs();
        assert_eq!(next(0), 60);
        assert_eq!(next(59_999), 60);
        assert_eq!(next(61_000), 120);
        assert_eq!(next(179_001), 180);
        assert_eq!(next(180_001), 240);
    }

    #[test]
    fn a_repeat_frame_binds_the_exact_command_and_requires_a_positive_interval() {
        let command = "printf '%s' '$sample'";
        let frame =
            encode_repeat_gate(Path::new("/bin/sh"), command, 60, Duration::from_secs(1800))
                .unwrap();
        let GateRequest::Repeat(mut request) = serde_json::from_slice(&frame[4..]).unwrap() else {
            panic!("expected a repeated command");
        };
        assert_eq!(request.check.command, command);
        assert_eq!(request.check.version, 3);
        assert_eq!(request.every_seconds, 60);
        assert_eq!(request.timeout_seconds, 1800);
        request.every_seconds = 0;
        assert_eq!(
            repeat(request).unwrap_err().kind(),
            io::ErrorKind::InvalidData
        );
    }
}
