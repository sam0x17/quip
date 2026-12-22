//! Talk to the official Antigravity CLI in an explicitly selected workspace.
//! The read-only list and import paths never create sessions or send prompts.

use crate::exit::{CliExit, ExitCode};
use quip_external_session::{
    antigravity::{Replay, ReplayError},
    bundle::MAX_TRANSCRIPT_BYTES,
    lines, one_line,
};
use quip_secrets::KnownSecrets;
use rustix::process::{Pid, Signal, WaitId, WaitIdOptions, kill_process_group, waitid};
use serde::Serialize;
use serde_json::{Value, json};
use std::{
    collections::HashSet,
    path::{Path, PathBuf},
    process::Stdio,
    time::Duration,
};
use tokio::{
    io::{AsyncBufRead, AsyncBufReadExt, AsyncReadExt, AsyncWrite, AsyncWriteExt, BufReader},
    process::Command,
    time::timeout,
};

mod chat;
mod setup;
#[cfg(test)]
mod tests;

pub(crate) use chat::chat;

type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;

const INVALID: &str = "Antigravity returned an invalid ACP response. Check your agy version.";
const LIMIT: &str = "Antigravity exceeded the session transfer limits.";
const CLOSED: &str =
    "Antigravity closed the connection. Check agy acp --help and sign in using agy login.";
const MAX_PAGES: usize = 1_000;

#[derive(Serialize)]
pub(crate) struct Row {
    pub session_id: String,
    pub title: Option<String>,
    pub updated_at: Option<String>,
}

enum Selection<'a> {
    List(u32),
    Load(&'a str),
}

enum Output {
    List(Vec<Row>),
    Load(Vec<u8>),
}

/// Keep the approved directory open while the user considers the prompt.
/// A new folder at the same path needs a fresh decision.
pub(crate) struct Workspace {
    path: PathBuf,
    directory: std::fs::File,
    secrets: KnownSecrets,
}

fn refusal(text: &str) -> Box<dyn std::error::Error> {
    CliExit::new(ExitCode::Blocked, text).into()
}

fn replay_error(error: ReplayError) -> Box<dyn std::error::Error> {
    refusal(&error.to_string())
}

fn unsafe_character(ch: char) -> bool {
    ch.is_control()
        || matches!(ch, '\u{061c}' | '\u{200b}'..='\u{200f}' | '\u{2028}'..='\u{202e}'
        | '\u{2060}'..='\u{206f}' | '\u{feff}')
}

impl Workspace {
    pub(crate) fn open(path: &Path) -> Result<Self> {
        let env = quip_runtime::interchange_client::EnvView::from_vars(std::env::vars_os());
        let secrets = KnownSecrets::from_vars(
            env.iter()
                .filter_map(|(k, v)| Some((k.to_str()?, v.to_str()?))),
        );
        Self::checked(path, secrets)
    }

    fn checked(path: &Path, secrets: KnownSecrets) -> Result<Self> {
        let path = path.canonicalize()?;
        let text = path
            .to_str()
            .ok_or_else(|| refusal("Antigravity requires a UTF-8 workspace path."))?;
        if text.chars().any(unsafe_character) || secrets.redact(text) != text {
            return Err(refusal(
                "Choose a workspace whose name contains no credential values or control characters.",
            ));
        }
        use std::os::unix::fs::OpenOptionsExt;
        let directory = std::fs::File::options()
            .read(true)
            .custom_flags(
                (rustix::fs::OFlags::DIRECTORY | rustix::fs::OFlags::NOFOLLOW).bits() as i32,
            )
            .open(&path)?;
        Ok(Self {
            path,
            directory,
            secrets,
        })
    }

    pub(crate) fn path(&self) -> &Path {
        &self.path
    }

    fn verify(&self) -> Result<()> {
        use std::os::unix::fs::MetadataExt;
        let selected = self.directory.metadata()?;
        if !self.path.canonicalize().is_ok_and(|path| path == self.path)
            || !self
                .path
                .metadata()
                .is_ok_and(|entry| (entry.dev(), entry.ino()) == (selected.dev(), selected.ino()))
        {
            return Err(refusal(
                "The selected workspace changed. Review it and try again.",
            ));
        }
        Ok(())
    }

    fn bind(&self, cmd: &mut Command) -> Result<()> {
        self.verify()?;
        #[cfg(target_os = "linux")]
        {
            use std::os::fd::AsRawFd;
            cmd.current_dir(format!("/proc/self/fd/{}", self.directory.as_raw_fd()));
        }
        #[cfg(not(target_os = "linux"))]
        cmd.current_dir(&self.path);
        Ok(())
    }
}

pub(crate) async fn list(workspace: &Workspace, limit: u32) -> Result<Vec<Row>> {
    match query(workspace, Selection::List(limit)).await? {
        Output::List(rows) => Ok(rows),
        Output::Load(_) => unreachable!(),
    }
}

pub(crate) async fn load(workspace: &Workspace, session_id: &str) -> Result<Vec<u8>> {
    match query(workspace, Selection::Load(session_id)).await? {
        Output::Load(bytes) => Ok(bytes),
        Output::List(_) => unreachable!(),
    }
}

async fn query(workspace: &Workspace, selection: Selection<'_>) -> Result<Output> {
    let path = workspace.path.to_str().expect("validated UTF-8 folder");
    if let Selection::Load(id) = selection {
        Replay::new(id, path)?;
    }
    let mut cmd = client_command(&std::env::var_os("PATH").unwrap_or_default())?;
    cmd.args(["acp", "--process-per-session"]);
    workspace.bind(&mut cmd)?;
    let output = run(
        cmd,
        path,
        selection,
        Duration::from_secs(120),
        workspace.secrets.clone(),
    )
    .await?;
    workspace.verify()?;
    Ok(output)
}

// The workspace can differ from the invoking directory. Relative and
// empty search entries must never resolve programs inside the new cwd.
fn client_command(path: &std::ffi::OsStr) -> Result<Command> {
    use std::os::unix::fs::PermissionsExt;
    let dirs: Vec<_> = std::env::split_paths(path)
        .filter(|p| p.is_absolute())
        .collect();
    let exe = dirs
        .iter()
        .map(|p| p.join("agy"))
        .find(|p| {
            p.metadata()
                .is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
        })
        .ok_or("Install the Antigravity CLI in an absolute directory on PATH.")?;
    let mut command = Command::new(exe);
    command.env_clear().env("PATH", std::env::join_paths(dirs)?);
    // The CLI owns sign-in and local configuration. In particular, do
    // not pass Quip service settings, provider keys or loader overrides.
    for key in [
        "HOME",
        "USER",
        "LOGNAME",
        "TMPDIR",
        "LANG",
        "LC_ALL",
        "LC_CTYPE",
        "XDG_CONFIG_HOME",
        "XDG_CACHE_HOME",
        "XDG_DATA_HOME",
        "XDG_STATE_HOME",
    ] {
        if let Some(value) = std::env::var_os(key) {
            command.env(key, value);
        }
    }
    Ok(command)
}

// The session worker can outlive the stdio process. Keep that leader
// unreaped until the last group signal, including when the future drops.
struct ClientGroup(Pid);
impl ClientGroup {
    fn exited(&self) -> rustix::io::Result<bool> {
        let options = WaitIdOptions::EXITED | WaitIdOptions::NOHANG | WaitIdOptions::NOWAIT;
        loop {
            match waitid(WaitId::Pid(self.0), options) {
                Err(rustix::io::Errno::INTR) => continue,
                result => return result.map(|exit| exit.is_some()),
            }
        }
    }

    async fn allow_shutdown(&self) {
        while matches!(self.exited(), Ok(false)) {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }
}
impl Drop for ClientGroup {
    fn drop(&mut self) {
        if self.exited().is_ok() {
            let _ = kill_process_group(self.0, Signal::KILL);
        }
    }
}

// Signal handlers remain installed for the life of the CLI. Cover the
// whole operation, including the final confirmation after the client exits.
pub(crate) async fn interruptible(operation: impl Future<Output = Result<()>>) -> Result<()> {
    use tokio::signal::unix::{SignalKind, signal};
    let mut interrupt = signal(SignalKind::interrupt())?;
    let mut terminate = signal(SignalKind::terminate())?;
    let mut hangup = signal(SignalKind::hangup())?;
    let code = tokio::select! {
        biased;
        _ = interrupt.recv() => ExitCode::CtrlC,
        _ = terminate.recv() => ExitCode::Terminated,
        _ = hangup.recv() => ExitCode::HungUp,
        result = operation => return result,
    };
    Err(CliExit::new(
        code,
        "Antigravity transfer interrupted. Check the session list before retrying.",
    )
    .into())
}

// A blocking stdin read on the runtime or its blocking pool would keep
// the process waiting for Enter after the user pressed Ctrl+C.
pub(crate) async fn confirm() -> Result<bool> {
    let (send, receive) = tokio::sync::oneshot::channel();
    std::thread::Builder::new().spawn(move || {
        let mut input = String::new();
        let answer = std::io::stdin()
            .read_line(&mut input)
            .map(|_| matches!(input.trim(), "y" | "Y" | "yes" | "Yes"));
        let _ = send.send(answer);
    })?;
    Ok(receive.await??)
}

// Field order matters on an early return. Signal the group before the
// process handle can reap its leader and allow the group ID to be reused.
struct ClientProcess {
    group: ClientGroup,
    child: tokio::process::Child,
}

impl ClientProcess {
    fn start(mut cmd: Command) -> Result<Self> {
        // Never print the client's stderr or propagate a server error body.
        let child = cmd
            .process_group(0)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .kill_on_drop(true)
            .spawn()
            .map_err(|_| "Could not start Antigravity. Check that agy acp --help works.")?;
        let group = ClientGroup(
            child
                .id()
                .and_then(|id| Pid::from_raw(id as i32))
                .ok_or(CLOSED)?,
        );
        Ok(Self { group, child })
    }

    async fn close(mut self, graceful: bool) -> Result<()> {
        if graceful {
            let _ = timeout(Duration::from_secs(2), self.group.allow_shutdown()).await;
        }
        drop(self.group);
        self.child.wait().await?;
        Ok(())
    }
}

async fn run(
    cmd: Command,
    cwd: &str,
    selection: Selection<'_>,
    deadline: Duration,
    secrets: KnownSecrets,
) -> Result<Output> {
    let mut process = ClientProcess::start(cmd)?;
    let child = &mut process.child;
    let result = {
        let mut client = Client {
            input: BufReader::new(child.stdout.take().ok_or(CLOSED)?),
            output: child.stdin.take().ok_or(CLOSED)?,
            sequence: 0,
            secrets,
            remaining: MAX_TRANSCRIPT_BYTES,
        };
        timeout(deadline, client.read(cwd, selection)).await
    };
    // Closing stdin first lets the ACP host shut down its own worker.
    process.close(result.is_ok()).await?;
    result.map_err(|_| "Timed out reading Antigravity. Check agy login and try again.")?
}

struct Client<R, W> {
    input: R,
    output: W,
    sequence: u64,
    secrets: KnownSecrets,
    remaining: u64,
}

impl<R: AsyncBufRead + Unpin, W: AsyncWrite + Unpin> Client<R, W> {
    async fn request(
        &mut self,
        method: &str,
        params: Value,
        mut replay: Option<&mut Replay>,
    ) -> Result<Value> {
        self.sequence += 1;
        let id = self.sequence;
        let request = json!({"jsonrpc":"2.0","id":id,"method":method,"params":params});
        let mut line = serde_json::to_vec(&request)?;
        line.push(b'\n');
        self.output.write_all(&line).await.map_err(|_| CLOSED)?;
        self.output.flush().await.map_err(|_| CLOSED)?;
        loop {
            line.clear();
            let max = self.remaining.min(lines::MAX_LINE_BYTES as u64);
            let n = (&mut self.input)
                .take(max + 1)
                .read_until(b'\n', &mut line)
                .await
                .map_err(|_| CLOSED)? as u64;
            if n > max {
                return Err(refusal(LIMIT));
            }
            if !line.ends_with(b"\n") {
                return Err(CLOSED.into());
            }
            self.remaining -= n;
            let mut reply: Value = serde_json::from_slice(&line).map_err(|_| INVALID)?;
            if reply["jsonrpc"] != "2.0" {
                return Err(INVALID.into());
            }
            if reply.get("method").is_some() {
                // Do not accept client requests or notifications outside the
                // load response. Even a permission request would be unexpected.
                if reply["method"] != "session/update"
                    || reply.get("id").is_some()
                    || reply.get("result").is_some()
                    || reply.get("error").is_some()
                {
                    return Err(INVALID.into());
                }
                replay
                    .as_deref_mut()
                    .ok_or(INVALID)?
                    .push(&reply["params"])
                    .map_err(replay_error)?;
                continue;
            }
            if reply["id"].as_u64() != Some(id) {
                return Err(INVALID.into());
            }
            if let Some(error) = reply.get("error") {
                let code = error["code"].as_i64();
                let message = match code {
                    Some(-32000) => "Antigravity requires authentication. Sign in with agy login.",
                    Some(-32002) => {
                        "Session not found. List CLI sessions in that workspace. App sessions first need a copy in the Antigravity CLI."
                    }
                    Some(-32601) => {
                        "This Antigravity CLI does not support the requested session operation."
                    }
                    _ => "Antigravity could not read the selected workspace or session.",
                };
                let exit = if code == Some(-32002) {
                    ExitCode::NotFound
                } else {
                    ExitCode::Blocked
                };
                return Err(CliExit::new(exit, message).into());
            }
            if !reply["result"].is_object() {
                return Err(INVALID.into());
            }
            return Ok(reply["result"].take());
        }
    }

    async fn read(&mut self, cwd: &str, selection: Selection<'_>) -> Result<Output> {
        let init = self
            .request(
                "initialize",
                json!({
                    "protocolVersion":1, "clientCapabilities":{},
                    "clientInfo":{"name":"quip","version":env!("CARGO_PKG_VERSION")}
                }),
                None,
            )
            .await?;
        let features = &init["agentCapabilities"];
        if init["protocolVersion"] != 1 || !features["sessionCapabilities"]["list"].is_object() {
            return Err("This Antigravity CLI must support ACP v1 session listing.".into());
        }
        if matches!(selection, Selection::Load(_)) && features["loadSession"] != true {
            return Err("This Antigravity CLI does not support history replay.".into());
        }
        let mut seen = HashSet::new();
        let mut rows = Vec::new();
        let mut cursors = HashSet::new();
        let mut params = json!({"cwd":cwd});
        for _ in 0..MAX_PAGES {
            let page = self.request("session/list", params.clone(), None).await?;
            let mut found = false;
            for item in page["sessions"].as_array().ok_or(INVALID)? {
                let id = item["sessionId"].as_str().ok_or(INVALID)?;
                if item["cwd"] != cwd {
                    return Err(
                        "Antigravity returned a session outside the selected workspace.".into(),
                    );
                }
                Replay::new(id, cwd)?;
                if self.secrets.redact(id) != id {
                    return Err("A session ID looks like a credential. Quip has hidden it.".into());
                }
                if !seen.insert(id.to_owned()) || seen.len() > lines::MAX_LINES {
                    return Err(INVALID.into());
                }
                match selection {
                    Selection::Load(target) => found |= target == id,
                    Selection::List(limit) => {
                        let display = |s: &str, limit| {
                            let line = one_line(&self.secrets.redact_cut(s), limit);
                            self.secrets.redact_cut(&line).into_owned()
                        };
                        rows.push(Row {
                            session_id: id.to_owned(),
                            title: item["title"].as_str().map(|s| display(s, 160)),
                            updated_at: item["updatedAt"].as_str().map(|s| display(s, 64)),
                        });
                        if rows.len() >= limit as usize {
                            return Ok(Output::List(rows));
                        }
                    }
                }
            }
            if let Selection::Load(id) = selection
                && found
            {
                let mut replay = Replay::new(id, cwd)?;
                self.request(
                    "session/load",
                    json!({"cwd":cwd,"sessionId":id,"mcpServers":[]}),
                    Some(&mut replay),
                )
                .await?;
                let bytes = replay
                    .finish_with(|text| match self.secrets.redact(text) {
                        std::borrow::Cow::Owned(s) => Some(s),
                        std::borrow::Cow::Borrowed(_) => None,
                    })
                    .map_err(replay_error)?;
                return Ok(Output::Load(bytes));
            }
            if page["nextCursor"].is_null() {
                return match selection {
                    Selection::List(_) => Ok(Output::List(rows)),
                    Selection::Load(_) => Err(CliExit::new(ExitCode::NotFound, "No matching Antigravity CLI session in this workspace. List sessions first.").into()),
                };
            }
            let next = page["nextCursor"].as_str().ok_or(INVALID)?;
            if next.is_empty() || next.len() > 4096 || !cursors.insert(next.to_owned()) {
                return Err(INVALID.into());
            }
            params["cursor"] = Value::String(next.to_owned());
        }
        Err(refusal(LIMIT))
    }
}
