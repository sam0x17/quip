//! Running one credential command.

use super::{CommandKind, CommandSpec, MAX_CREDENTIAL_BYTES, MAX_STDERR_BYTES};
use crate::{
    Secret,
    scrub::Scrubber,
    spawn::{find_program, spawn_retrying_busy},
};
use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
use rustix::process::{Pid, Signal, kill_process_group};
use std::{
    collections::HashSet,
    fmt, io,
    io::Read,
    os::unix::process::CommandExt,
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    sync::{Mutex, PoisonError, mpsc},
    thread,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};
use zeroize::Zeroizing;

/// Standard error scrubbed before the cut to [`MAX_STDERR_BYTES`], so a
/// secret that straddles that cut is still recognised whole.
const STDERR_WINDOW: usize = 4096;

/// How a run failed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FailureKind {
    /// The program is not on the command's `PATH`, or not executable.
    NotFound,
    /// It could not be started.
    Start(io::ErrorKind),
    /// It ran past its timeout; its process group was killed.
    TimedOut(Duration),
    /// It exited with this status.
    Exit(i32),
    /// A signal stopped it.
    Signal,
    /// It printed nothing but whitespace.
    Empty,
    /// Its output is not UTF-8.
    NotUtf8,
    /// It printed more than [`MAX_CREDENTIAL_BYTES`].
    TooLarge,
    /// The process is exiting: [`stop_all`] killed the run, or it was not
    /// started.
    Stopped,
}

/// A failed run: what happened, how many runs in a row failed, and at most
/// one line of scrubbed standard error. Its texts hold no output value.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CommandFailure {
    pub kind: FailureKind,
    pub attempts: u32,
    /// The first non-empty line of standard error, scrubbed and cut.
    pub stderr: Option<String>,
}

impl CommandFailure {
    fn new(kind: FailureKind, stderr: Option<String>) -> Self {
        Self {
            kind,
            attempts: 1,
            stderr,
        }
    }

    /// What went wrong, without the stderr line: `exited with status 2`.
    pub fn summary(&self) -> String {
        match self.kind {
            FailureKind::NotFound => "was not found on PATH".into(),
            FailureKind::Start(kind) => format!("could not be started ({kind})"),
            FailureKind::TimedOut(after) => {
                format!("did not finish within {} s", after.as_secs_f64())
            }
            FailureKind::Exit(code) => format!("exited with status {code}"),
            FailureKind::Signal => "was stopped by a signal".into(),
            FailureKind::Empty => "printed no credential".into(),
            FailureKind::NotUtf8 => "printed something that is not UTF-8 text".into(),
            FailureKind::TooLarge => {
                format!("printed more than {} KiB", MAX_CREDENTIAL_BYTES / 1024)
            }
            FailureKind::Stopped => "was stopped because Quip is exiting".into(),
        }
    }
}

impl fmt::Display for CommandFailure {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.summary())?;
        if let Some(line) = &self.stderr {
            write!(f, ": {line}")?;
        }
        Ok(())
    }
}

impl std::error::Error for CommandFailure {}

/// The process groups of the credential commands running in this process,
/// and whether [`stop_all`] has run.
#[derive(Default)]
struct Running {
    groups: HashSet<i32>,
    stopped: bool,
}

static RUNNING: Mutex<Option<Running>> = Mutex::new(None);

fn running<T>(work: impl FnOnce(&mut Running) -> T) -> T {
    let mut running = RUNNING.lock().unwrap_or_else(PoisonError::into_inner);
    work(running.get_or_insert_with(Running::default))
}

/// Kills the process group of every credential command running in this
/// process and refuses new runs, which fail [`FailureKind::Stopped`].
///
/// A process calls it as it exits: a run blocks a thread of the async
/// runtime's blocking pool, and dropping the runtime waits for that thread,
/// so a hung `apiKeyHelper` or `ant` would otherwise hold the exit for its
/// whole timeout, up to three times over.
pub fn stop_all() {
    running(|running| {
        running.stopped = true;
        for group in running.groups.drain() {
            if let Some(group) = Pid::from_raw(group) {
                kill_group(group);
            }
        }
    });
}

/// A running command's group in [`RUNNING`], removed on drop.
struct Registered(i32);

impl Registered {
    /// Registers `group`, or `None` once [`stop_all`] has run.
    fn new(group: Pid) -> Option<Self> {
        let raw = group.as_raw_nonzero().get();
        running(|running| {
            (!running.stopped).then(|| {
                running.groups.insert(raw);
                Self(raw)
            })
        })
    }
}

impl Drop for Registered {
    fn drop(&mut self) {
        running(|running| running.groups.remove(&self.0));
    }
}

/// Runs `spec` once and reads its trimmed standard output into a secret.
/// Blocks for at most the spec's timeout and a little more, or until
/// [`stop_all`] kills it.
pub fn run(spec: &CommandSpec) -> Result<Secret, CommandFailure> {
    let stopped = || CommandFailure::new(FailureKind::Stopped, None);
    if running(|running| running.stopped) {
        return Err(stopped());
    }
    let program = program_path(spec).ok_or(CommandFailure::new(FailureKind::NotFound, None))?;
    let mut command = Command::new(program);
    command
        .args(spec.args.iter().map(Secret::value))
        .env_clear()
        .envs(spec.env.iter())
        .current_dir(&spec.cwd)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .process_group(0);
    // As for the CLIs, a start that finds the executable busy is tried again.
    let mut child = spawn_retrying_busy(&mut command).map_err(|error| {
        let kind = match error.kind() {
            io::ErrorKind::NotFound | io::ErrorKind::PermissionDenied => FailureKind::NotFound,
            kind => FailureKind::Start(kind),
        };
        CommandFailure::new(kind, None)
    })?;
    let group = Pid::from_child(&child);
    // Registered under the same lock `stop_all` takes, so a run either is
    // killed by it or sees it and stops here.
    let Some(_registered) = Registered::new(group) else {
        stop(&mut child, group);
        return Err(stopped());
    };
    let (Some(stdout), Some(stderr)) = (child.stdout.take(), child.stderr.take()) else {
        stop(&mut child, group);
        return Err(CommandFailure::new(
            FailureKind::Start(io::ErrorKind::BrokenPipe),
            None,
        ));
    };
    let stdout = read_secret(stdout);
    let stderr = read_window(stderr);
    let deadline = Instant::now() + spec.timeout;
    let timed_out = || CommandFailure::new(FailureKind::TimedOut(spec.timeout), None);
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) if Instant::now() >= deadline => {
                stop(&mut child, group);
                return Err(timed_out());
            }
            Ok(None) => thread::sleep(Duration::from_millis(5)),
            Err(error) => {
                stop(&mut child, group);
                return Err(CommandFailure::new(FailureKind::Start(error.kind()), None));
            }
        }
    };
    if running(|running| running.stopped) {
        // `stop_all` killed it. A child it forked as the group was killed
        // can miss the signal and hold the pipes: kill the group again
        // rather than wait for them.
        kill_group(group);
        return Err(stopped());
    }
    // A child the command left running can hold the pipes open; the wait
    // for them ends at the same deadline, which then stops the group.
    let left = |now: Instant| deadline.saturating_duration_since(now);
    let Ok(output) = stdout.recv_timeout(left(Instant::now())) else {
        kill_group(group);
        return Err(timed_out());
    };
    let (window, cut) = stderr
        .recv_timeout(left(Instant::now()).max(Duration::from_millis(50)))
        .unwrap_or_default();
    let text = std::str::from_utf8(&output).ok().map(str::trim);
    let line = || stderr_line(&window, cut, spec, text);
    if !status.success() {
        let kind = status.code().map_or(FailureKind::Signal, FailureKind::Exit);
        return Err(CommandFailure::new(kind, line()));
    }
    let Some(trimmed) = text else {
        let kind = if output.len() > MAX_CREDENTIAL_BYTES {
            FailureKind::TooLarge
        } else {
            FailureKind::NotUtf8
        };
        return Err(CommandFailure::new(kind, line()));
    };
    if output.len() > MAX_CREDENTIAL_BYTES {
        return Err(CommandFailure::new(FailureKind::TooLarge, line()));
    }
    if trimmed.is_empty() {
        return Err(CommandFailure::new(FailureKind::Empty, line()));
    }
    Ok(Secret::new(trimmed))
}

/// The program to start: an absolute path as it is, a bare name looked up
/// on the command's own `PATH`. A Codex command with a `/` was joined to its
/// `cwd` when the spec was made.
fn program_path(spec: &CommandSpec) -> Option<PathBuf> {
    let program = Path::new(spec.program.value());
    if program.is_absolute() {
        return Some(program.to_owned());
    }
    if spec.kind == CommandKind::ClaudeHelper {
        return None;
    }
    find_program(spec.program.value(), &spec.env)
}

/// Kills the group, then the leader if the group is already gone, and reaps
/// it.
fn stop(child: &mut Child, group: Pid) {
    kill_group(group);
    let _ = child.kill();
    let _ = child.wait();
}

fn kill_group(group: Pid) {
    let _ = kill_process_group(group, Signal::KILL);
}

/// Reads standard output on a thread into a buffer that is zeroed on drop
/// and never grows by reallocation, so no copy of the value is left behind.
/// Reads at most one byte past the cap, so the caller can refuse it.
fn read_secret<R: Read + Send + 'static>(mut stream: R) -> mpsc::Receiver<Zeroizing<Vec<u8>>> {
    let (sender, receiver) = mpsc::channel();
    thread::spawn(move || {
        let mut buffer = Zeroizing::new(vec![0_u8; MAX_CREDENTIAL_BYTES + 1]);
        let mut filled = 0;
        while filled < buffer.len() {
            match stream.read(&mut buffer[filled..]) {
                Ok(0) => break,
                Ok(read) => filled += read,
                Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
                Err(_) => break,
            }
        }
        // Drain the rest unread, so the child never blocks on a full pipe.
        if filled == buffer.len() {
            let mut sink = Zeroizing::new([0_u8; 4096]);
            while matches!(stream.read(&mut sink[..]), Ok(read) if read > 0) {}
        }
        buffer.truncate(filled);
        let _ = sender.send(buffer);
    });
    receiver
}

/// Reads standard error on a thread, keeping its first [`STDERR_WINDOW`]
/// bytes and whether more followed.
fn read_window<R: Read + Send + 'static>(mut stream: R) -> mpsc::Receiver<(Vec<u8>, bool)> {
    let (sender, receiver) = mpsc::channel();
    thread::spawn(move || {
        let mut kept = Vec::new();
        let mut cut = false;
        let mut chunk = [0_u8; 4096];
        loop {
            match stream.read(&mut chunk) {
                Ok(0) => break,
                Ok(read) => {
                    let room = STDERR_WINDOW.saturating_sub(kept.len());
                    kept.extend_from_slice(&chunk[..read.min(room)]);
                    cut |= read > room;
                }
                Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
                Err(_) => break,
            }
        }
        let _ = sender.send((kept, cut));
    });
    receiver
}

/// The first non-empty line of standard error, scrubbed with the command's
/// environment, the resolution's secrets and the command's own output, cut
/// to [`MAX_STDERR_BYTES`], with control characters made spaces.
fn stderr_line(
    window: &[u8],
    cut: bool,
    spec: &CommandSpec,
    output: Option<&str>,
) -> Option<String> {
    let mut scrubber = Scrubber::from_env(&spec.env);
    for secret in &spec.known {
        scrubber.add(secret.value());
    }
    if let Some(output) = output {
        scrubber.add(output);
        for line in output.lines() {
            scrubber.add(line.trim());
        }
    }
    let text = String::from_utf8_lossy(window);
    let text = if cut {
        scrubber.scrub_cut(&text)
    } else {
        scrubber.scrub(&text)
    };
    let mut end = text.len().min(MAX_STDERR_BYTES);
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    let line: String = text[..end]
        .lines()
        .map(str::trim)
        .find(|line| !line.is_empty())?
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect();
    Some(line)
}

/// When a JWT expires: the `exp` claim of a value made of three base64url
/// segments whose middle one is a JSON object with a numeric `exp`. Any
/// other value has no expiry. The payload is decoded into a buffer zeroed
/// after the claim is read.
pub fn jwt_expiry(value: &str) -> Option<SystemTime> {
    #[derive(serde::Deserialize)]
    struct Claims {
        exp: Option<f64>,
    }
    let mut segments = value.trim().split('.');
    let (Some(header), Some(payload), Some(_), None) = (
        segments.next(),
        segments.next(),
        segments.next(),
        segments.next(),
    ) else {
        return None;
    };
    if header.is_empty() || payload.is_empty() {
        return None;
    }
    let bytes = Zeroizing::new(URL_SAFE_NO_PAD.decode(payload.trim_end_matches('=')).ok()?);
    let exp = serde_json::from_slice::<Claims>(&bytes).ok()?.exp?;
    if !exp.is_finite() || exp < 0.0 {
        return None;
    }
    UNIX_EPOCH.checked_add(Duration::from_secs_f64(exp.min(u32::MAX as f64 * 4.0)))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn jwt(payload: &str) -> String {
        format!(
            "eyJhbGciOiJub25lIn0.{}.c2ln",
            URL_SAFE_NO_PAD.encode(payload)
        )
    }

    #[test]
    fn a_jwt_expires_at_its_exp_claim() {
        assert_eq!(
            jwt_expiry(&jwt(r#"{"exp": 1700000000, "sub": "x"}"#)),
            Some(UNIX_EPOCH + Duration::from_secs(1_700_000_000))
        );
        assert_eq!(jwt_expiry(&jwt(r#"{"sub": "x"}"#)), None);
        assert_eq!(jwt_expiry(&jwt(r#"{"exp": "soon"}"#)), None);
        assert_eq!(jwt_expiry(&jwt("not json")), None);
        assert_eq!(jwt_expiry("sk-ant-api03-plain-key"), None);
        assert_eq!(jwt_expiry("a.b"), None);
        assert_eq!(jwt_expiry("a.b.c.d"), None);
    }

    #[test]
    fn failures_print_no_value() {
        let failure = CommandFailure {
            kind: FailureKind::Exit(2),
            attempts: 3,
            stderr: Some("denied".into()),
        };
        assert_eq!(failure.to_string(), "exited with status 2: denied");
        assert_eq!(
            CommandFailure::new(FailureKind::TimedOut(Duration::from_secs(60)), None).to_string(),
            "did not finish within 60 s"
        );
    }
}
