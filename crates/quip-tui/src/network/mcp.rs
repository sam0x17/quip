//! A chat's MCP requests run on their own daemon connection, as extension
//! commands do: neither a pending chat command nor the chat worker's
//! two-second request cycle holds them up, and a slow answer never drops the
//! connection that keeps an ephemeral chat bound. One task watches the
//! attached chat, as Pi's MCP extension serves one session:
//!
//! - Attaching a chat connects its enabled servers, asks for the view every
//!   250 ms until none connects or 30 seconds pass, and reports that view
//!   once, for Pi's startup warning about servers that need attention.
//! - While the chat stays attached, a view every 20 seconds marks its
//!   sessions used, so the daemon keeps them open as a Pi session keeps its
//!   connections.
//! - While the manager is open, the task polls the view: every 250 ms while a
//!   server connects, and every 2 seconds otherwise. The manager holds the
//!   sender of a channel while it is open, so it stops the polling by
//!   dropping it, without a message that a full action queue could lose.
//! - It sends the manager's controls.
//!
//! Leaving the chat ends the task and closes its connection.
//!
//! The manager's Enable and Disable save the global settings off the UI
//! thread, one after another in the order the user chose them, and then ask
//! the watch to apply each saved flag to the chat. A save outlives the
//! manager and the watch, so a closed manager or a left chat never undoes a
//! switch the user made.
use super::*;
use std::sync::Arc;
use tokio::{sync::oneshot, time::Instant};

/// The daemon answers from what it already knows and never waits for a
/// server, so a reply that takes this long means the daemon is gone.
const REPLY_TIMEOUT: Duration = Duration::from_secs(10);
/// The manager's error line while requests fail for want of a daemon.
pub(crate) const LOST: &str = "Lost connection to the Quip daemon; retrying…";

/// How often the watch asks for the chat's view, and how long it waits for
/// connects to settle.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Cadence {
    /// While a server connects in the open manager, or the attach-time
    /// connects settle.
    pub(super) connecting: Duration,
    /// While the manager is open otherwise.
    pub(super) idle: Duration,
    /// While the chat is attached otherwise.
    pub(super) keepalive: Duration,
    /// The longest wait for the attach-time connects, the daemon's own
    /// bound on a client's connect.
    pub(super) settle: Duration,
}

impl Default for Cadence {
    fn default() -> Self {
        Self {
            connecting: Duration::from_millis(250),
            idle: Duration::from_secs(2),
            keepalive: Duration::from_secs(20),
            settle: Duration::from_secs(30),
        }
    }
}

/// An Enable or Disable from the `/mcp` manager.
pub(crate) struct McpSwitch {
    pub(crate) session_id: SessionId,
    pub(crate) server: McpServerRef,
    /// The server's name, whose menu shows a failure.
    pub(crate) name: String,
    pub(crate) enabled: bool,
    /// The global settings file, which a failure names.
    pub(crate) settings_path: String,
    pub(crate) source: Arc<dyn crate::settings::Source>,
}

/// What the terminal learns about the attached chat's MCP servers.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum McpUpdate {
    /// The chat's view, or why the request for it failed.
    View(Result<Box<McpSessionView>, String>),
    /// A switch that was not saved, with Pi's message for the server's menu.
    SwitchFailed { name: String, message: String },
    /// The view once the connects that attaching the chat started settled,
    /// or 30 seconds passed, for the warning about servers that need
    /// attention.
    Settled(Box<McpSessionView>),
}

#[derive(Default)]
pub(super) struct Watch {
    task: Option<Task>,
    /// The newest switch's save, which the next one waits for.
    saving: Option<tokio::task::JoinHandle<()>>,
    cadence: Cadence,
}

#[cfg(test)]
impl Watch {
    /// Whether no chat's manager is being watched.
    pub(super) fn is_idle(&self) -> bool {
        self.task.is_none()
    }

    /// Shorter waits for tests; a task started earlier keeps its own.
    pub(super) fn set_cadence(&mut self, cadence: Cadence) {
        self.cadence = cadence;
    }
}

struct Task {
    session_id: SessionId,
    /// Whether the chat's attach-time connects were started.
    attached: bool,
    commands: mpsc::UnboundedSender<Command>,
    handle: tokio::task::JoinHandle<()>,
}

impl Drop for Task {
    fn drop(&mut self) {
        self.handle.abort();
    }
}

enum Command {
    /// The chat was attached: connect its servers, report on them once they
    /// settle, and keep them open while the chat stays attached.
    Attach,
    /// The manager opened; it is open until `closed` ends.
    Open(oneshot::Receiver<()>),
    Control(McpSessionAction),
}

impl Worker {
    /// The task for `session_id`, started when the chat is attached.
    fn mcp_task(&mut self, session_id: SessionId) -> Option<&mut Task> {
        let private = self
            .attached
            .as_ref()
            .filter(|session| session.id == session_id)
            .map(|_| self.private_scope == Some(session_id))?;
        if self
            .mcp
            .task
            .as_ref()
            .is_none_or(|task| task.session_id != session_id || task.handle.is_finished())
        {
            let (commands, receiver) = mpsc::unbounded_channel();
            let handle = tokio::spawn(watch(
                self.paths.clone(),
                session_id,
                private,
                self.mcp.cadence,
                receiver,
                self.updates.clone(),
            ));
            self.mcp.task = Some(Task {
                session_id,
                attached: false,
                commands,
                handle,
            });
        }
        self.mcp.task.as_mut()
    }

    /// Connects the attached chat's enabled servers, reports on them once
    /// they settle and keeps them open while the chat stays attached. Only
    /// the first attachment of a chat does this: attaching it again, as a
    /// tree change does, keeps what the first started.
    pub(super) fn mcp_attached(&mut self, session_id: SessionId) {
        if let Some(task) = self.mcp_task(session_id)
            && !std::mem::replace(&mut task.attached, true)
        {
            let _ = task.commands.send(Command::Attach);
        }
    }

    /// Opening the manager connects the chat's enabled servers and polls
    /// until `closed` ends. A chat that is no longer attached is ignored.
    pub(super) fn mcp_panel(&mut self, session_id: SessionId, closed: oneshot::Receiver<()>) {
        if let Some(task) = self.mcp_task(session_id) {
            let _ = task.commands.send(Command::Open(closed));
        }
    }

    /// Sends one control; the view after it arrives as an update.
    pub(super) fn mcp_control(&mut self, request: McpSessionRequest) {
        if let Some(task) = self.mcp_task(request.session_id) {
            let _ = task.commands.send(Command::Control(request.action));
        }
    }

    /// Saves a switch after the switches before it, on a task that neither
    /// the manager nor the watch ends. A saved flag is applied to the chat
    /// with `Sync` while its watch runs; a failed save is reported to the
    /// manager, also when it has closed.
    pub(super) fn mcp_switch(&mut self, switch: McpSwitch) {
        let watch = self
            .mcp_task(switch.session_id)
            .map(|task| task.commands.clone());
        let previous = self.mcp.saving.take();
        let updates = self.updates.clone();
        let paths = self.paths.clone();
        self.mcp.saving = Some(tokio::spawn(async move {
            if let Some(previous) = previous {
                let _ = previous.await;
            }
            let McpSwitch {
                session_id,
                server,
                name,
                enabled,
                settings_path,
                source,
            } = switch;
            let target = server.clone();
            let saved = tokio::task::spawn_blocking(move || {
                source.set_mcp_enabled(&paths, &target, enabled)
            })
            .await
            .unwrap_or_else(|_| Err("the settings write stopped".into()));
            match saved {
                Ok(_) => {
                    if let Some(watch) = watch {
                        let _ = watch.send(Command::Control(McpSessionAction::Sync { server }));
                    }
                }
                Err(error) => {
                    let update = McpUpdate::SwitchFailed {
                        name,
                        message: format!("Could not update {settings_path}: {error}"),
                    };
                    let _ = updates
                        .send(Update::McpSession { session_id, update })
                        .await;
                }
            }
        }));
    }

    /// Ends the task unless it serves `next`, the chat the worker is about
    /// to show.
    pub(super) fn leave_mcp(&mut self, next: Option<SessionId>) {
        if self
            .mcp
            .task
            .as_ref()
            .is_some_and(|task| Some(task.session_id) != next)
        {
            self.mcp.task = None;
        }
    }
}

type Viewed = Result<Box<McpSessionView>, String>;

/// The attach-time connects, until none is running or `until` passes.
struct Settling {
    until: Instant,
    /// Whether a view that connects succeeded; until then, polls connect.
    connected: bool,
}

/// What the watch is doing for the chat.
struct State {
    cadence: Cadence,
    /// Ends when the open manager closes.
    open: Option<oneshot::Receiver<()>>,
    /// Whether the chat was attached, which keeps its sessions open.
    attached: bool,
    settling: Option<Settling>,
    /// Whether the last view showed a server connecting.
    connecting: bool,
    /// When the last request finished.
    last: Instant,
}

impl State {
    /// When to ask for the view next, if at all.
    fn next(&self) -> Option<Instant> {
        let wait = if self.settling.is_some() || (self.open.is_some() && self.connecting) {
            self.cadence.connecting
        } else if self.open.is_some() {
            self.cadence.idle
        } else if self.attached {
            self.cadence.keepalive
        } else {
            return None;
        };
        Some(self.last + wait)
    }

    /// A poll, which connects only until the attach-time connects started.
    fn poll(&self) -> McpSessionAction {
        McpSessionAction::View {
            connect: self
                .settling
                .as_ref()
                .is_some_and(|settling| !settling.connected),
            keepalive: true,
        }
    }

    /// The updates for one answer: the view for the manager, then the
    /// settled view when the attach-time connects end with it.
    fn answer(&mut self, connect: bool, result: &Viewed) -> Vec<McpUpdate> {
        let now = Instant::now();
        self.last = now;
        self.connecting = result.as_ref().is_ok_and(|view| {
            view.servers
                .iter()
                .any(|row| row.state == McpConnectionState::Connecting)
        });
        let mut updates = vec![McpUpdate::View(result.clone())];
        if let Some(settling) = &mut self.settling {
            settling.connected |= connect && result.is_ok();
            if (settling.connected && result.is_ok() && !self.connecting) || now >= settling.until {
                self.settling = None;
                if let Ok(view) = result {
                    updates.push(McpUpdate::Settled(view.clone()));
                }
            }
        }
        updates
    }
}

async fn watch(
    paths: RuntimePaths,
    session_id: SessionId,
    private: bool,
    cadence: Cadence,
    mut commands: mpsc::UnboundedReceiver<Command>,
    updates: mpsc::Sender<Update>,
) {
    const CONNECT: McpSessionAction = McpSessionAction::View {
        connect: true,
        keepalive: true,
    };
    let mut client = None;
    let mut state = State {
        cadence,
        open: None,
        attached: false,
        settling: None,
        connecting: false,
        last: Instant::now(),
    };
    loop {
        let next = state.next();
        let action = tokio::select! {
            command = commands.recv() => match command {
                None => return,
                Some(Command::Attach) => {
                    state.attached = true;
                    state.settling = Some(Settling {
                        until: Instant::now() + cadence.settle,
                        connected: false,
                    });
                    CONNECT
                }
                Some(Command::Open(closed)) => {
                    state.open = Some(closed);
                    CONNECT
                }
                Some(Command::Control(action)) => action,
            },
            () = closing(&mut state.open) => {
                state.open = None;
                continue;
            }
            () = until(next) => state.poll(),
        };
        let connect = action == CONNECT;
        let result = view(&paths, &mut client, session_id, private, action).await;
        for update in state.answer(connect, &result) {
            if updates
                .send(Update::McpSession { session_id, update })
                .await
                .is_err()
            {
                return;
            }
        }
    }
}

/// Ends when the manager drops its sender; never while it is closed.
async fn closing(open: &mut Option<oneshot::Receiver<()>>) {
    match open {
        Some(closed) => {
            let _ = closed.await;
        }
        None => std::future::pending().await,
    }
}

async fn until(deadline: Option<Instant>) {
    match deadline {
        Some(deadline) => tokio::time::sleep_until(deadline).await,
        None => std::future::pending().await,
    }
}

/// One request over the task's connection, which opens (and binds an
/// ephemeral chat) when there is none. The daemon's refusals keep the
/// connection; any other failure drops it, and the next request reconnects.
async fn view(
    paths: &RuntimePaths,
    client: &mut Option<Client>,
    session_id: SessionId,
    private: bool,
    action: McpSessionAction,
) -> Viewed {
    let request = ClientAction::Mcp(Box::new(McpSessionRequest { session_id, action }));
    let result = async {
        if client.is_none() {
            let mut fresh = connect(paths).await.map_err(|_| None)?;
            if private {
                let bound = reply(&mut fresh, ClientAction::BindSession { session_id }).await?;
                if !matches!(bound, ServerResult::BoundSession { session, ephemeral: true } if session.id == session_id)
                {
                    return Err(Some("This ephemeral chat is no longer available.".to_owned()));
                }
            }
            *client = Some(fresh);
        }
        reply(client.as_mut().expect("connected"), request).await
    }
    .await;
    match result {
        Ok(ServerResult::McpSession(view)) if view.session_id == session_id => Ok(view),
        Ok(_) => {
            *client = None;
            Err("Unexpected MCP response from the Quip daemon.".into())
        }
        Err(Some(message)) => Err(message),
        Err(None) => {
            *client = None;
            Err(LOST.into())
        }
    }
}

/// A reply, the daemon's refusal as its sentence, or `None` when the
/// connection failed or the daemon took too long.
async fn reply(client: &mut Client, action: ClientAction) -> Result<ServerResult, Option<String>> {
    match tokio::time::timeout(REPLY_TIMEOUT, client.request(action)).await {
        Ok(Ok(result)) => Ok(result),
        Ok(Err(RuntimeError::Remote(error))) => Err(Some(refusal(&error))),
        Ok(Err(_)) | Err(_) => Err(None),
    }
}
