//! The terminal and its input devices stay local. SSH forwards one
//! private Unix socket. Replacing SSH leaves the worker, its selected
//! session, pending command IDs and editor untouched.
mod allocation;
mod automatic;
mod compatibility;
mod manual;
mod refresh;
mod remote;
mod settings;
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
    sync::Arc,
    time::Duration,
};
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
    process::{Child, Command},
    sync::{mpsc, oneshot},
    time::{Instant, sleep, timeout},
};

pub(super) use refresh::PROTOCOL_FLAG;
pub(super) use remote::endpoint;
#[cfg(feature = "native-secrets")]
pub(super) use remote::find as find_saved;

type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;
const RECORD: &str = "QUIP_CONNECT_1 ";
const HANDSHAKE_BYTES: usize = 64 * 1024;
const STARTUP_TIMEOUT: Duration = Duration::from_secs(30);

// Only this constant goes through a remote shell. Directory and chat
// strings, including quotes and shell metacharacters, travel over stdin.
// A CLI without __connect interprets unknown words and piped stdin as
// a prompt. Check its own command list without exposing the selection.
const OPEN: &str = r#"sh -c '
    bin=$(command -v quip) || bin="$HOME/.cargo/bin/quip"
    if ! test -x "$bin"; then
        echo "Install Quip on the remote host." >&2
        exit 127
    fi
    if ! "$bin" --help </dev/null | grep -E "^ +connect +" >/dev/null; then
        echo "Remote Quip does not support connect. Update Quip on the remote host." >&2
        exit 1
    fi
    exec "$bin" __connect
'"#;

#[derive(Args, Debug, Clone, Serialize, Deserialize)]
#[command(
    after_long_help = "With just HOST, choose a chat from the remote picker. A directory opens its latest chat or starts a new one there. A name selects an existing root chat. A full session ID selects it directly. Prefix a relative directory with ./ or use --dir. Quote ~/ paths to expand them on the remote host.\n\nExamples\n  quip connect workstation\n  quip connect sam@workstation '~/work/hello world' 'first pass'\n  quip connect -p 2222 -i ~/.ssh/work workstation --chat 'first pass'\n\nRequires compatible Quip installations and Unix socket forwarding. OpenSSH handles login prompts. Press F6 during an outage to sign in again. The terminal, clipboard and attachments stay under local control. Quip keeps trying to reconnect until you close the chat."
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
    #[serde(default, with = "refresh::identity")]
    identity: Option<PathBuf>,
    // Set only after an SSH selection. A terminal upgrade must reconnect to
    // the same remote installation, even if the login shell changed.
    #[arg(skip)]
    #[serde(default, skip_serializing_if = "Option::is_none")]
    bound_socket: Option<PathBuf>,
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
    // Optional line before the final connection record. Keeping it
    // outside the strict endpoint JSON lets older clients ignore it.
    #[serde(skip)]
    check_after: Option<Duration>,
}

/// Settings and GPU controls stay bound to the original SSH master
/// and daemon socket even if the terminal switches chats.
struct Link {
    options: Options,
    control: PathBuf,
    socket: PathBuf,
}

impl Options {
    /// Use only the validated destination and local login options. The
    /// terminal appends the current chat ID, even after a picker switch.
    fn connect_command(&self) -> String {
        let mut command = String::from("quip connect");
        if let Some(port) = self.port {
            command.push_str(&format!(" -p {port}"));
        }
        if let Some(identity) = &self.identity {
            // A path may contain shell syntax. Keep it one literal word
            // and never print terminal controls or a lossy spelling.
            let path = identity
                .to_str()
                .filter(|s| !s.contains(char::is_control))
                .unwrap_or("<identity file>");
            let flag = if path.starts_with('-') {
                "--identity="
            } else {
                "-i "
            };
            command.push_str(&format!(" {flag}'{}'", path.replace('\'', r"'\''")));
        }
        command.push(' ');
        command.push_str(&shell_words::quote(&self.host));
        command
    }

    pub(super) fn resume(&mut self, session: Option<SessionId>) {
        self.target.clear();
        self.dir = None;
        self.chat = session.map(|id| id.to_string());
        self.new = false;
    }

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

    fn ssh(&self, control: &Path, interactive: bool) -> Command {
        let mut ssh = Command::new("ssh");
        ssh.kill_on_drop(true).arg("-S").arg(control);
        if interactive {
            ssh.arg("-oBatchMode=no");
        } else {
            // A jump host runs its own ssh, which does not inherit
            // BatchMode. Keep those prompts away from the raw editor too.
            ssh.args(["-oBatchMode=yes", "-oStrictHostKeyChecking=yes"])
                .env("SSH_ASKPASS_REQUIRE", "force")
                .env("SSH_ASKPASS", "/usr/bin/false");
        }
        ssh.args([
            "-T",
            "-oStdinNull=no",
            "-oConnectTimeout=10",
            "-oServerAliveInterval=10",
            "-oServerAliveCountMax=2",
            "-oExitOnForwardFailure=yes",
            "-oControlPersist=no",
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

    fn bootstrap(&self, control: &Path) -> Command {
        let mut ssh = self.ssh(control, false);
        // If the control socket dies in this gap, fail the selection
        // instead of authenticating a second time on a new connection.
        ssh.args(["-oControlMaster=no", "-oProxyCommand=false"]);
        ssh.arg("-oClearAllForwardings=yes")
            .arg("--")
            .arg(&self.host)
            .arg(OPEN)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        ssh
    }

    async fn exchange(&self, control: &Path, packet: &impl Serialize) -> Result<Vec<u8>> {
        let packet = serde_json::to_vec(packet)?;
        if packet.len() > HANDSHAKE_BYTES {
            return Err("remote chat selection is too long".into());
        }
        Self::exchange_packet(self.bootstrap(control), packet, HANDSHAKE_BYTES).await
    }

    async fn exchange_packet(
        mut command: Command,
        packet: Vec<u8>,
        reply_limit: usize,
    ) -> Result<Vec<u8>> {
        let mut child = command.spawn()?;
        let mut input = child.stdin.take().expect("piped SSH stdin");
        let stdout = child.stdout.take().expect("piped SSH stdout");
        let stderr = child.stderr.take().expect("piped SSH stderr");
        let write = async move {
            let result = input.write_all(&packet).await;
            drop(input);
            result
        };
        let (sent, output, errors, status) = tokio::join!(
            write,
            bounded_reply(stdout, reply_limit),
            read_reply(stderr),
            child.wait()
        );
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
        Ok(output?)
    }

    // The private master owns authentication and the listener. The
    // bootstrap is a separate channel on that connection, never a second
    // login. No agent or X11 forwarding, even when the host enables them.
    fn login(&self, control: &Path, interactive: bool) -> Command {
        let mut ssh = self.ssh(control, interactive);
        ssh.args(["-oControlMaster=yes", "-oClearAllForwardings=yes", "--"])
            .arg(&self.host)
            .arg("printf 'QUIP_SSH_READY\\n'; exec cat >/dev/null")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(if interactive {
                Stdio::piped()
            } else {
                Stdio::null()
            });
        ssh
    }

    fn forward(&self, control: &Path, local: &Path, remote: &Path) -> Result<Command> {
        let local = socket_name(local)?;
        let remote = socket_name(remote)?;
        // A control operation cannot fall back to a fresh login. Ignore
        // configured forwards, which would otherwise be requested too.
        let mut ssh = Command::new("ssh");
        ssh.kill_on_drop(true)
            .args(["-F", "/dev/null", "-S"])
            .arg(control)
            .args(["-O", "forward", "-oStreamLocalBindUnlink=yes", "-L"])
            .arg(format!("{local}:{remote}"))
            .arg("--")
            .arg(&self.host)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped());
        Ok(ssh)
    }
}

impl Selection {
    fn check_target(&self, actual: Option<SessionId>) -> Result<()> {
        if !self.new {
            if let Some(id) = self
                .chat
                .as_deref()
                .and_then(|chat| chat.parse::<SessionId>().ok())
                && actual != Some(id)
            {
                return Err("The remote connection returned a different chat.".into());
            }
            if self.chat.is_none() && self.dir.is_none() && actual.is_some() {
                return Err("The remote connection did not open the chat picker.".into());
            }
        }
        Ok(())
    }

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
    bounded_reply(stream, HANDSHAKE_BYTES).await
}

async fn bounded_reply(
    stream: impl tokio::io::AsyncRead + Unpin,
    limit: usize,
) -> io::Result<Vec<u8>> {
    let mut bytes = Vec::new();
    stream
        .take((limit + 1) as u64)
        .read_to_end(&mut bytes)
        .await?;
    if bytes.len() > limit {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "SSH startup output was too long",
        ));
    }
    Ok(bytes)
}

fn parse_endpoint(bytes: &[u8]) -> Result<Endpoint> {
    // Some login shells print a banner. It never goes to the terminal.
    let mut lines = std::str::from_utf8(bytes)?.lines().rev();
    let line = lines
        .next()
        .and_then(|line| line.strip_prefix(RECORD))
        .ok_or("the remote host did not return a Quip connection. Update Quip on that host.")?;
    let mut endpoint: Endpoint = serde_json::from_str(line)?;
    endpoint.check_after = lines.next().and_then(automatic::delay);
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

    async fn login(command: &mut Command) -> io::Result<Self> {
        let mut child = Self::start(command)?;
        let output = child.process.stdout.take().expect("piped login stdout");
        let mut lines = BufReader::new(output.take(HANDSHAKE_BYTES as u64)).lines();
        // Forward login diagnostics only while OpenSSH owns the
        // terminal. Password and passphrase input goes directly to ssh
        // via the controlling TTY. Drain late errors off-screen.
        let mut errors = child.process.stderr.take();
        let mut buffer = [0; 4096];
        loop {
            tokio::select! {
                bytes = async { errors.as_mut().expect("login stderr").read(&mut buffer).await }, if errors.is_some() => {
                    match bytes? {
                        0 => errors = None,
                        n => eprint!("{}", crate::terminal_safe(&String::from_utf8_lossy(&buffer[..n]))),
                    }
                }
                result = lines.next_line() => {
                    let Some(line) = result? else {
                        if let Some(stderr) = errors
                            && let Ok(Ok(tail)) = timeout(Duration::from_millis(250), read_reply(stderr)).await {
                            eprint!("{}", crate::terminal_safe(&String::from_utf8_lossy(&tail)));
                        }
                        break;
                    };
                    if line == "QUIP_SSH_READY" {
                        if let Some(mut stderr) = errors {
                            tokio::spawn(async move {
                                let _ = tokio::io::copy(&mut stderr, &mut tokio::io::sink()).await;
                            });
                        }
                        return Ok(child);
                    }
                }
            }
        }
        Err(io::Error::other(
            "SSH login failed. Check the SSH output above.",
        ))
    }

    async fn install(&mut self, command: &mut Command, local: &Path) -> io::Result<()> {
        // An unclean disconnect can leave the old socket name behind.
        // Only remove it inside this invocation's private directory.
        use std::os::unix::fs::FileTypeExt;
        match std::fs::symlink_metadata(local) {
            Ok(meta) if meta.file_type().is_socket() => std::fs::remove_file(local)?,
            Ok(_) => return Err(io::Error::other("Unexpected SSH listener file.")),
            Err(error) if error.kind() == io::ErrorKind::NotFound => (),
            Err(error) => return Err(error),
        }
        let result = command.output().await?;
        if !result.status.success() {
            return Err(io::Error::other(format!(
                "Could not forward the Quip socket over SSH. {}",
                String::from_utf8_lossy(&result.stderr).trim()
            )));
        }
        Ok(())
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

// Every replacement uses the original socket. Selection and creation
// happen exactly once even when a login needs several attempts.
struct Tunnel {
    quiet: Command,
    interactive: Command,
    install: Command,
    control: PathBuf,
    local: PathBuf,
}

impl Tunnel {
    async fn reconnect(&mut self, interactive: bool) -> io::Result<Forward> {
        match std::fs::remove_file(&self.control) {
            Err(error) if error.kind() != io::ErrorKind::NotFound => return Err(error),
            _ => {}
        }
        let mut forward = if interactive {
            eprintln!("Signing in again with SSH. Follow any password or security key prompts.");
            Forward::login(&mut self.interactive).await?
        } else {
            timeout(STARTUP_TIMEOUT, Forward::login(&mut self.quiet)).await??
        };
        timeout(
            STARTUP_TIMEOUT,
            forward.install(&mut self.install, &self.local),
        )
        .await??;
        Ok(forward)
    }
}

async fn supervise(
    mut tunnel: Tunnel,
    initial: Forward,
    mut stop: oneshot::Receiver<()>,
    mut login: mpsc::Receiver<oneshot::Sender<()>>,
) {
    let mut current = Some(initial);
    let mut delay = Duration::from_secs(1);
    loop {
        let mut requested = None;
        if let Some(mut forward) = current.take() {
            let start = Instant::now();
            loop {
                tokio::select! {
                    biased;
                    _ = &mut stop => { let _ = forward.process.kill().await; return; }
                    ask = login.recv() => {
                        let _ = forward.process.kill().await;
                        let Some(ask) = ask else { return; };
                        requested = Some(ask);
                        break;
                    }
                    _ = forward.process.wait() => break,
                    _ = sleep(Duration::from_secs(2)) => {
                        if !tunnel.local.exists() || !tunnel.control.exists() {
                            let _ = forward.process.kill().await;
                            break;
                        }
                    }
                }
            }
            if start.elapsed() > Duration::from_secs(30) {
                delay = Duration::from_secs(1);
            }
        }
        if requested.is_none() {
            tokio::select! {
                biased;
                _ = &mut stop => return,
                ask = login.recv() => {
                    let Some(ask) = ask else { return; };
                    requested = Some(ask);
                }
                _ = sleep(delay) => {}
            }
        }
        if requested.is_none() {
            tokio::select! {
                biased;
                _ = &mut stop => return,
                ask = login.recv() => {
                    let Some(ask) = ask else { return; };
                    requested = Some(ask);
                }
                result = tunnel.reconnect(false) => current = result.ok()
            }
        }
        if let Some(done) = requested {
            match tunnel.reconnect(true).await {
                Ok(forward) => current = Some(forward),
                Err(error) => eprintln!(
                    "SSH sign-in failed. {}",
                    crate::terminal_safe(&error.to_string())
                ),
            }
            let _ = done.send(());
        }
        delay = (delay * 2).min(Duration::from_secs(15));
    }
}

struct Connection {
    root: tempfile::TempDir,
    paths: RuntimePaths,
    endpoint: Endpoint,
    bridge: Tunnel,
    forward: Forward,
    probed: bool,
}

enum Attempt {
    Connected(Box<Connection>),
    Replace,
    Cancelled,
}

async fn establish(
    local_paths: &RuntimePaths,
    options: &Options,
    selection: &Selection,
    has_draft: bool,
) -> Result<Attempt> {
    let root = tempfile::Builder::new()
        .prefix("quip-connect-")
        .permissions(std::fs::Permissions::from_mode(0o700))
        .tempdir_in("/tmp")?;
    let mut paths = RuntimePaths::new(root.path(), root.path().join("config"))?;
    paths.remote = true;
    let control = root.path().join("ssh");
    let local = paths.socket();
    eprintln!(
        "Connecting to {} over SSH… Follow any password or security key prompts.",
        options.host
    );
    let mut interactive = options.login(&control, true);
    // User interaction, including touching a security key, has no deadline.
    let mut forward = Forward::login(&mut interactive).await?;
    eprintln!("Signed in. Checking remote Quip…");
    let expected = tokio::select! {
        biased;
        _ = tokio::signal::ctrl_c() => return Ok(Attempt::Cancelled),
        decision = compatibility::negotiate(local_paths, options, &control, has_draft) => match decision? {
            compatibility::Decision::Open(socket) => socket,
            compatibility::Decision::Replace => return Ok(Attempt::Replace),
        }
    };
    let probed = expected.is_some();
    let startup = async {
        eprintln!("Opening the remote chat over SSH…");
        let endpoint = compatibility::select(options, &control, selection, expected).await?;
        let mut install = options.forward(&control, &local, &endpoint.socket)?;
        forward.install(&mut install, &local).await?;
        forward.ready(&paths, endpoint.session).await?;
        Ok::<_, Box<dyn std::error::Error>>((endpoint, install))
    };
    let (endpoint, install) = tokio::select! {
        _ = tokio::signal::ctrl_c() => return Ok(Attempt::Cancelled),
        result = timeout(STARTUP_TIMEOUT, startup) => result.map_err(|_| "SSH is connected but remote Quip did not respond in time.")??,
    };
    let bridge = Tunnel {
        quiet: options.login(&control, false),
        interactive,
        install,
        control,
        local,
    };
    Ok(Attempt::Connected(Box::new(Connection {
        root,
        paths,
        endpoint,
        bridge,
        forward,
        probed,
    })))
}

pub(super) async fn run(
    local_paths: &RuntimePaths,
    mut options: Options,
    mode: Option<quip_tui::TerminalMode>,
    drafts: Option<quip_tui::Drafts>,
) -> Result<()> {
    if !io::stdin().is_terminal() || !io::stdout().is_terminal() {
        return Err("quip connect requires an interactive terminal".into());
    }
    // Bind the local launcher before login or either host's checks.
    let _ = crate::reopen::running(local_paths);
    let _local_updates = crate::update_cli::automatic::watch(local_paths);
    let mut drafts = drafts;
    let mut mode = mode;
    let mut failed = None;
    loop {
        if let Some(drafts) = &drafts {
            options.resume(drafts.session());
        }
        let selection = options.selection()?;
        // Only a handoff's exact ID or picker may retry startup. An ordinary
        // connect can create a chat even when the response was lost.
        let mut delay = Duration::from_secs(2);
        let connection = loop {
            match establish(local_paths, &options, &selection, drafts.is_some()).await {
                Ok(Attempt::Connected(connection)) => break *connection,
                Ok(Attempt::Cancelled) => return Ok(()),
                Ok(Attempt::Replace) => {
                    return crate::reopen::connect(local_paths, options, mode, drafts.as_ref());
                }
                Err(error) => {
                    let Some(draft) = drafts.as_ref() else {
                        return Err(error);
                    };
                    eprintln!(
                        "{}\nDraft retained. Retrying SSH in {}s. Ctrl+C to discard and close.",
                        crate::terminal_safe(&error.to_string()),
                        delay.as_secs()
                    );
                    if !crate::reopen::retry_after(delay).await? {
                        return Ok(());
                    }
                    delay = (delay * 2).min(Duration::from_secs(15));
                    // A bound connection negotiates on its own socket before
                    // another generation can take over.
                    if options.bound_socket.is_none()
                        && crate::reopen::replacement(local_paths).is_some()
                    {
                        return crate::reopen::replace(
                            local_paths,
                            Some(options),
                            mode.unwrap_or_default(),
                            false,
                            draft,
                        );
                    }
                }
            }
        };
        let outcome = connection
            .open(local_paths, &mut options, mode, drafts, failed.clone())
            .await?;
        match outcome {
            Err(quip_tui::TuiError::Reopen(change)) if !change.required => {
                options.resume(change.drafts.session());
                if crate::reopen::refresh(local_paths, options.clone(), &change).is_ok() {
                    return Ok(());
                }
                eprintln!(
                    "Could not switch clients. Reconnecting with this version and your draft…"
                );
                failed = Some(change.executable);
                mode = Some(change.terminal);
                drafts = Some(change.drafts);
            }
            outcome => return crate::reopen::finish(local_paths, Some(options), false, outcome),
        }
    }
}

impl Connection {
    async fn open(
        self,
        local_paths: &RuntimePaths,
        options: &mut Options,
        mode: Option<quip_tui::TerminalMode>,
        drafts: Option<quip_tui::Drafts>,
        failed: Option<PathBuf>,
    ) -> Result<std::result::Result<(), quip_tui::TuiError>> {
        let Connection {
            root,
            paths,
            endpoint,
            bridge,
            forward,
            probed,
        } = self;
        let remote_updates = automatic::watch(options, &bridge.control, &endpoint);
        if probed {
            options.bound_socket = Some(endpoint.socket.clone());
        }
        let mut client = crate::reopen::options(local_paths, drafts);
        client.manual_update = Some(crate::update_cli::manual::check(
            local_paths,
            Some(manual::remote(options, &bridge.control, &endpoint.socket)),
        ));
        let (notices, status) = compatibility::watch(local_paths, options, &bridge.control);
        let control = bridge.control.clone();
        let (stop, stopped) = oneshot::channel();
        let (request, requested) = mpsc::channel(1);
        let tunnel = tokio::spawn(supervise(bridge, forward, stopped, requested));
        let login = quip_tui::SshLogin {
            request,
            keybindings_dir: local_paths.config.clone(),
        };
        if probed && client.updated_client.is_some() {
            client.remote_refresh = Some(compatibility::verifier(
                local_paths,
                options,
                &control,
                failed,
            ));
        }
        client.update_status = Some(status);
        client.login = Some(login);
        client.connect_command = Some(options.connect_command());
        let link = Arc::new(Link {
            options: options.clone(),
            control,
            socket: endpoint.socket,
        });
        client.remote_settings = Some(settings::host(link.clone()));
        client.gpus = Some(allocation::host(link));
        let launch = quip_tui::LaunchMode::Resume {
            session: endpoint.session,
            initial_prompt: None,
        };
        let outcome = client.open(paths, launch.into(), mode).await;
        drop(notices);
        drop(remote_updates);
        let _ = stop.send(());
        let stopped = tunnel.await;
        let closed = root.close();
        if matches!(&outcome, Err(quip_tui::TuiError::Reopen(_))) {
            if stopped.is_err() || closed.is_err() {
                eprintln!(
                    "Could not finish cleaning up the old SSH connection. Keeping the draft."
                );
            }
        } else {
            stopped?;
            closed?;
        }
        Ok(outcome)
    }
}
