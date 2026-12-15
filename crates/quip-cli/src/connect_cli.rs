//! The terminal and its input devices stay local. SSH forwards one
//! private Unix socket. Replacing SSH leaves the worker, its selected
//! session, pending command IDs and editor untouched.
mod remote;
#[cfg(test)]
mod tests;

use clap::Args;
use quip_runtime::{Client, RuntimePaths};
use quip_types::{ClientAction, PROTOCOL_VERSION, ServerResult, SessionId};
use serde::{Deserialize, Serialize};
use std::{
    io::{self, IsTerminal},
    num::NonZeroU16,
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
    process::Stdio,
    time::Duration,
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    process::{Child, Command},
    sync::oneshot,
    time::{Instant, sleep, timeout},
};

pub(super) use remote::endpoint;

type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;
const RECORD: &str = "QUIP_CONNECT_1 ";
const HANDSHAKE_BYTES: usize = 64 * 1024;
const STARTUP_TIMEOUT: Duration = Duration::from_secs(30);

// Only this constant goes through a remote shell. Directory and chat
// strings, including quotes and shell metacharacters, travel over stdin.
const OPEN: &str = r#"sh -c 'if command -v quip >/dev/null 2>&1; then exec quip __connect; else exec "$HOME/.cargo/bin/quip" __connect; fi'"#;

#[derive(Args, Debug)]
#[command(
    after_long_help = "With just HOST, choose a chat from the remote picker. A directory opens its latest chat or starts a new one there. A name selects an existing root chat. A full session ID selects it directly. Prefix a relative directory with ./ or use --dir. Quote ~/ paths to expand them on the remote host.\n\nExamples\n  quip connect workstation\n  quip connect sam@workstation '~/work/hello world' 'first pass'\n  quip connect -p 2222 -i ~/.ssh/work workstation --chat 'first pass'\n\nRequires compatible Quip installations, noninteractive SSH authentication and Unix socket forwarding. Verify the host with ssh first. The terminal, clipboard and attachments stay under local control. Quip keeps trying to reconnect until you close the chat."
)]
pub(super) struct Options {
    /// An SSH destination such as user@host, an address or an SSH config alias.
    host: String,
    /// Remote directory followed by a chat, or a single directory or chat.
    #[arg(num_args = 0..=2, value_name = "DIR_OR_CHAT")]
    target: Vec<String>,
    /// Select the remote directory explicitly.
    #[arg(short, long, value_name = "DIR")]
    dir: Option<String>,
    /// Select a remote chat by name or full session ID.
    #[arg(long, value_name = "NAME_OR_ID")]
    chat: Option<String>,
    /// Open a new chat instead of resuming one. An optional chat name names it.
    #[arg(long)]
    new: bool,
    /// SSH port.
    #[arg(short, long)]
    port: Option<NonZeroU16>,
    /// Local SSH identity file.
    #[arg(short, long, value_name = "KEY")]
    identity: Option<PathBuf>,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Selection {
    version: u32,
    dir: Option<String>,
    chat: Option<String>,
    new: bool,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Endpoint {
    version: u32,
    socket: PathBuf,
    session: Option<SessionId>,
}

impl Options {
    fn selection(&self) -> Result<Selection> {
        // SSH config may expand the destination in a ProxyCommand. Use
        // plain aliases, user@host, IP addresses and IPv6 scope names.
        if self.host.is_empty()
            || self.host.starts_with('-')
            || self.host.starts_with('@')
            || self.host.ends_with('@')
            || self.host.matches('@').count() > 1
            || !self
                .host
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"_.-+@:%[]".contains(&b))
        {
            return Err("expected an SSH host, alias or user@host".into());
        }
        let mut dir = self.dir.clone();
        let mut chat = self.chat.clone();
        match self.target.as_slice() {
            [] => {}
            [one]
                if dir.is_none()
                    && (chat.is_some()
                        || one.contains('/')
                        || matches!(one.as_str(), "." | ".." | "~")) =>
            {
                dir = Some(one.clone())
            }
            [one] if chat.is_none() => chat = Some(one.clone()),
            [path, name] if dir.is_none() && chat.is_none() => {
                dir = Some(path.clone());
                chat = Some(name.clone());
            }
            _ => return Err("specify a remote directory and a chat at most once each".into()),
        }
        let selection = Selection {
            version: PROTOCOL_VERSION,
            dir,
            chat,
            new: self.new,
        };
        selection.validate()?;
        Ok(selection)
    }

    fn ssh(&self) -> Command {
        let mut ssh = Command::new("ssh");
        ssh.kill_on_drop(true).args([
            "-T",
            "-oBatchMode=yes",
            "-oStrictHostKeyChecking=yes",
            "-oStdinNull=no",
            "-oConnectTimeout=10",
            "-oServerAliveInterval=10",
            "-oServerAliveCountMax=2",
            "-oExitOnForwardFailure=yes",
            "-oControlMaster=no",
            "-oControlPath=none",
            "-oForkAfterAuthentication=no",
            "-oRemoteCommand=none",
            "-oForwardAgent=no",
            "-oForwardX11=no",
            "-oEscapeChar=none",
            "-oPermitLocalCommand=no",
        ]);
        if let Some(port) = self.port {
            ssh.arg("-p").arg(port.to_string());
        }
        if let Some(identity) = &self.identity {
            ssh.arg("-i").arg(identity);
        }
        ssh
    }

    fn bootstrap(&self) -> Command {
        let mut ssh = self.ssh();
        ssh.arg("-oClearAllForwardings=yes")
            .arg("--")
            .arg(&self.host)
            .arg(OPEN)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        ssh
    }

    async fn open(&self, selection: &Selection) -> Result<Endpoint> {
        let packet = serde_json::to_vec(selection)?;
        if packet.len() > HANDSHAKE_BYTES {
            return Err("remote chat selection is too long".into());
        }
        let mut child = self.bootstrap().spawn()?;
        let mut input = child.stdin.take().expect("piped SSH stdin");
        let stdout = child.stdout.take().expect("piped SSH stdout");
        let stderr = child.stderr.take().expect("piped SSH stderr");
        let write = async move {
            let result = input.write_all(&packet).await;
            drop(input);
            result
        };
        let (sent, output, errors, status) =
            tokio::join!(write, read_reply(stdout), read_reply(stderr), child.wait());
        if !status?.success() {
            let errors = errors?;
            let detail = String::from_utf8_lossy(&errors);
            let detail = detail.trim();
            return Err(if detail.is_empty() {
                "SSH could not open Quip. Verify the host, authentication and remote installation."
                    .into()
            } else {
                format!("SSH could not open Quip. {detail}").into()
            });
        }
        sent?;
        parse_endpoint(&output?)
    }

    fn forward(&self, local: &Path, remote: &Path) -> Result<Command> {
        let local = socket_name(local)?;
        let remote = socket_name(remote)?;
        let mut ssh = self.ssh();
        // This stdin is a private pipe held by the parent, never the
        // user's terminal. EOF also ends the forward after a client crash.
        ssh.arg("-oStreamLocalBindUnlink=yes")
            .arg("-L")
            .arg(format!("{local}:{remote}"))
            .arg("--")
            .arg(&self.host)
            .arg("exec cat >/dev/null")
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        Ok(ssh)
    }
}

impl Selection {
    fn validate(&self) -> Result<()> {
        if self.version != PROTOCOL_VERSION {
            return Err(
                "the local and remote Quip versions are incompatible. Update both hosts.".into(),
            );
        }
        for value in self.dir.iter().chain(&self.chat) {
            if value.trim().is_empty() || value.chars().any(char::is_control) {
                return Err("remote chat names and directories must be nonempty and contain no control characters".into());
            }
        }
        Ok(())
    }
}

fn socket_name(path: &Path) -> Result<&str> {
    let name = path.to_str().ok_or("the SSH socket path must be UTF-8")?;
    if !path.is_absolute()
        || name.contains([':', '%', '\\', '[', ']'])
        || name.chars().any(char::is_control)
    {
        return Err("the Quip socket path cannot be represented safely in an SSH forward".into());
    }
    Ok(name)
}

async fn read_reply(stream: impl tokio::io::AsyncRead + Unpin) -> io::Result<Vec<u8>> {
    let mut bytes = Vec::new();
    stream
        .take((HANDSHAKE_BYTES + 1) as u64)
        .read_to_end(&mut bytes)
        .await?;
    if bytes.len() > HANDSHAKE_BYTES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "SSH startup output was too long",
        ));
    }
    Ok(bytes)
}

fn parse_endpoint(bytes: &[u8]) -> Result<Endpoint> {
    // Some login shells print a banner. It never goes to the terminal.
    let line = std::str::from_utf8(bytes)?
        .lines()
        .last()
        .and_then(|line| line.strip_prefix(RECORD))
        .ok_or("the remote host did not return a Quip connection. Update Quip on that host.")?;
    let endpoint: Endpoint = serde_json::from_str(line)?;
    if endpoint.version != PROTOCOL_VERSION {
        return Err("remote Quip uses an incompatible protocol. Update both hosts.".into());
    }
    socket_name(&endpoint.socket)?;
    Ok(endpoint)
}

/// Keep the writer outside Child so Child::wait cannot close it before
/// the forward is finished.
struct Forward {
    process: Child,
    _lifetime: tokio::process::ChildStdin,
}

impl Forward {
    fn start(command: &mut Command) -> io::Result<Self> {
        let mut process = command.spawn()?;
        let lifetime = process.stdin.take().expect("piped tunnel stdin");
        Ok(Self {
            process,
            _lifetime: lifetime,
        })
    }

    async fn ready(&mut self, paths: &RuntimePaths, session: Option<SessionId>) -> Result<()> {
        loop {
            if self.process.try_wait()?.is_some() {
                return Err("SSH closed the tunnel. Verify SSH authentication and Unix socket forwarding on the host.".into());
            }
            match Client::connect(paths).await {
                Ok(mut client) => {
                    let request = session.map_or(ClientAction::GetDisplayProfile, |session_id| {
                        ClientAction::BindSession { session_id }
                    });
                    let response = client.request(request).await.map_err(|error| format!("Could not reach the remote Quip daemon through SSH. Check Unix socket forwarding. {error}"))?;
                    return match (session, response) {
                        (
                            Some(id),
                            ServerResult::BoundSession {
                                session,
                                ephemeral: false,
                            },
                        ) if session.id == id => Ok(()),
                        (None, ServerResult::DisplayProfile(_)) => Ok(()),
                        _ => Err("the tunnel did not reach the selected Quip chat".into()),
                    };
                }
                Err(error) if quip_runtime::daemon_state::is_daemon_absent(&error) => {
                    sleep(Duration::from_millis(50)).await
                }
                Err(error) => return Err(error.into()),
            }
        }
    }
}

/// Recreate only the forward. Never issue another selection, session
/// creation or terminal launch, including after hours without a network.
async fn supervise(mut command: Command, mut forward: Forward, mut stop: oneshot::Receiver<()>) {
    let mut delay = Duration::from_secs(1);
    loop {
        let start = Instant::now();
        tokio::select! {
            biased;
            _ = &mut stop => {
                let _ = forward.process.kill().await;
                return;
            }
            _ = forward.process.wait() => {}
        }
        if start.elapsed() > Duration::from_secs(30) {
            delay = Duration::from_secs(1);
        }
        loop {
            tokio::select! {
                biased;
                _ = &mut stop => return,
                _ = sleep(delay) => {}
            }
            delay = (delay * 2).min(Duration::from_secs(15));
            if let Ok(next) = Forward::start(&mut command) {
                forward = next;
                break;
            }
        }
    }
}

pub(super) async fn run(options: Options, mode: Option<quip_tui::TerminalMode>) -> Result<()> {
    let selection = options.selection()?;
    if !io::stdin().is_terminal() || !io::stdout().is_terminal() {
        return Err("quip connect requires an interactive terminal".into());
    }
    // A short, private directory works on macOS too, where the user's
    // default temporary path can exceed the Unix socket length limit.
    let root = tempfile::Builder::new()
        .prefix("quip-connect-")
        .permissions(std::fs::Permissions::from_mode(0o700))
        .tempdir_in("/tmp")?;
    let mut paths = RuntimePaths::new(root.path(), root.path().join("config"))?;
    paths.remote = true;
    eprintln!("Connecting to {} over SSH…", options.host);
    let startup = async {
        let endpoint = options.open(&selection).await?;
        let mut command = options.forward(&paths.socket(), &endpoint.socket)?;
        let mut forward = Forward::start(&mut command)?;
        forward.ready(&paths, endpoint.session).await?;
        Ok::<_, Box<dyn std::error::Error>>((endpoint.session, command, forward))
    };
    let (session, command, forward) = tokio::select! {
        _ = tokio::signal::ctrl_c() => return Ok(()),
        result = timeout(STARTUP_TIMEOUT, startup) => result.map_err(|_| "SSH startup timed out. Check connectivity and the remote Quip daemon.")??,
    };
    let (stop, stopped) = oneshot::channel();
    let tunnel = tokio::spawn(supervise(command, forward, stopped));
    let outcome = quip_tui::run_connected(paths, session, mode).await;
    let _ = stop.send(());
    tunnel.await?;
    root.close()?;
    outcome.map_err(crate::chat_error)
}
