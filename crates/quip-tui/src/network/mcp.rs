//! The `/mcp` manager's requests run on their own daemon connection, as
//! extension commands do: neither a pending chat command nor the chat
//! worker's two-second request cycle holds them up, and a slow answer never
//! drops the connection that keeps an ephemeral chat bound. One task serves
//! the attached chat. It sends the manager's controls and, while the manager
//! is open, polls the chat's view: every 250 ms while a server connects, and
//! every 2 seconds otherwise. The manager holds the sender of a channel while
//! it is open, so it stops the polling by dropping it, without a message that
//! a full action queue could lose. Leaving the chat ends the task and closes
//! its connection.
//!
//! The manager's Enable and Disable save the global settings off the UI
//! thread, one after another in the order the user chose them, and then ask
//! the watch to apply each saved flag to the chat. A save outlives the
//! manager and the watch, so a closed manager or a left chat never undoes a
//! switch the user made.
use super::*;
use std::sync::Arc;
use tokio::sync::oneshot;

/// Poll cadence while a server of the chat is connecting.
const CONNECTING_POLL: Duration = Duration::from_millis(250);
/// Poll cadence otherwise.
const IDLE_POLL: Duration = Duration::from_secs(2);
/// The daemon answers from what it already knows and never waits for a
/// server, so a reply that takes this long means the daemon is gone.
const REPLY_TIMEOUT: Duration = Duration::from_secs(10);
/// The manager's error line while requests fail for want of a daemon.
pub(crate) const LOST: &str = "Lost connection to the Quip daemon; retrying…";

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

/// What the `/mcp` manager learns about its chat.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum McpUpdate {
    /// The chat's view, or why the request for it failed.
    View(Result<Box<McpSessionView>, String>),
    /// A switch that was not saved, with Pi's message for the server's menu.
    SwitchFailed { name: String, message: String },
}

#[derive(Default)]
pub(super) struct Watch {
    task: Option<Task>,
    /// The newest switch's save, which the next one waits for.
    saving: Option<tokio::task::JoinHandle<()>>,
}

#[cfg(test)]
impl Watch {
    /// Whether no chat's manager is being watched.
    pub(super) fn is_idle(&self) -> bool {
        self.task.is_none()
    }
}

struct Task {
    session_id: SessionId,
    commands: mpsc::UnboundedSender<Command>,
    handle: tokio::task::JoinHandle<()>,
}

impl Drop for Task {
    fn drop(&mut self) {
        self.handle.abort();
    }
}

enum Command {
    /// The manager opened; it is open until `closed` ends.
    Open(oneshot::Receiver<()>),
    Control(McpSessionAction),
}

impl Worker {
    /// The task for `session_id`, started when the chat is attached.
    fn mcp_task(&mut self, session_id: SessionId) -> Option<&Task> {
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
                receiver,
                self.updates.clone(),
            ));
            self.mcp.task = Some(Task {
                session_id,
                commands,
                handle,
            });
        }
        self.mcp.task.as_ref()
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

async fn watch(
    paths: RuntimePaths,
    session_id: SessionId,
    private: bool,
    mut commands: mpsc::UnboundedReceiver<Command>,
    updates: mpsc::Sender<Update>,
) {
    let mut client = None;
    // Ends when the open manager closes.
    let mut open: Option<oneshot::Receiver<()>> = None;
    let mut next_poll = None;
    loop {
        let action = tokio::select! {
            command = commands.recv() => match command {
                None => return,
                Some(Command::Open(closed)) => {
                    open = Some(closed);
                    McpSessionAction::View { connect: true, keepalive: true }
                }
                Some(Command::Control(action)) => action,
            },
            () = closing(&mut open) => {
                open = None;
                next_poll = None;
                continue;
            }
            () = until(next_poll) => McpSessionAction::View { connect: false, keepalive: true },
        };
        let view = view(&paths, &mut client, session_id, private, action).await;
        let connecting = view.as_ref().is_ok_and(|view| {
            view.servers
                .iter()
                .any(|row| row.state == McpConnectionState::Connecting)
        });
        next_poll = open.is_some().then(|| {
            tokio::time::Instant::now()
                + if connecting {
                    CONNECTING_POLL
                } else {
                    IDLE_POLL
                }
        });
        if updates
            .send(Update::McpSession {
                session_id,
                update: McpUpdate::View(view),
            })
            .await
            .is_err()
        {
            return;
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

async fn until(deadline: Option<tokio::time::Instant>) {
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
) -> Result<Box<McpSessionView>, String> {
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
