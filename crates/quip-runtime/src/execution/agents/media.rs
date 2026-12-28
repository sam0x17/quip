//! A Yes authorizes one fixed installation on the daemon host. Only the
//! connection that polled this review can answer it. No authority is saved.
use super::*;
use crate::settings::{McpConnectionScope, McpServerSettings, SettingsSnapshot};
use std::{
    collections::HashMap, os::unix::fs::PermissionsExt, path::Path, sync::Mutex as SyncMutex,
    time::Duration,
};
use tokio::sync::{oneshot, watch};

type Outcome<T> = std::result::Result<T, ToolError>;

pub(super) struct Setup {
    paths: RuntimePaths,
    pub(super) installer: Option<MediaInstaller>,
    executable: PathBuf,
    state: SyncMutex<HashMap<SessionId, Request>>,
    install: Mutex<()>,
}

enum Request {
    Offer(MediaReview, oneshot::Sender<bool>),
    Installing(watch::Receiver<MediaProgress>),
}

impl MailViews {
    pub(crate) fn poll_media(
        &self,
        session: SessionId,
    ) -> (Option<MediaReview>, Option<MediaProgress>) {
        self.0.media.poll(session)
    }

    pub(crate) fn decide_media(&self, session: SessionId, id: CommandId, allow: bool) -> bool {
        self.0.media.answer(session, id, allow)
    }
}

struct Active<'a>(&'a Setup, SessionId);

impl Drop for Active<'_> {
    fn drop(&mut self) {
        self.0.state.lock().expect("media reviews").remove(&self.1);
    }
}

fn refused(reason: &str) -> ToolError {
    ToolError::Refused(format!(
        "{reason} Do not retry, use external services or look for API keys without a new user request."
    ))
}

impl Setup {
    pub(super) fn new(paths: &RuntimePaths, config: &ExecutionConfig) -> Self {
        Self {
            installer: config.media_installer,
            executable: config.exec_helper.clone(),
            paths: paths.clone(),
            state: SyncMutex::default(),
            install: Mutex::new(()),
        }
    }

    fn poll(&self, session: SessionId) -> (Option<MediaReview>, Option<MediaProgress>) {
        match self.state.lock().expect("media reviews").get(&session) {
            Some(Request::Offer(review, _)) => (Some(*review), None),
            Some(Request::Installing(progress)) => (None, Some(progress.borrow().clone())),
            None => (None, None),
        }
    }

    fn answer(&self, session: SessionId, id: CommandId, allow: bool) -> bool {
        let mut state = self.state.lock().expect("media reviews");
        let Some(Request::Offer(review, _)) = state.get(&session) else {
            return false;
        };
        if review.id != id {
            return false;
        }
        let Some(Request::Offer(_, answer)) = state.remove(&session) else {
            return false;
        };
        answer.send(allow).is_ok()
    }

    async fn approve(
        &self,
        session: SessionId,
        kind: MediaKind,
        cancel: &Cancellation,
    ) -> Outcome<Active<'_>> {
        let (send, answer) = oneshot::channel();
        {
            let mut state = self.state.lock().expect("media reviews");
            if state.contains_key(&session) {
                return Err(refused("This chat already has a pending media setup."));
            }
            state.insert(
                session,
                Request::Offer(
                    MediaReview {
                        id: CommandId::new(),
                        kind,
                    },
                    send,
                ),
            );
        }
        let active = Active(self, session);
        tokio::select! {
            biased;
            _ = cancel.cancelled() => Err(ToolError::Cancelled),
            decision = answer => if decision == Ok(true) { Ok(active) } else { Err(refused("The user declined local media setup.")) },
            _ = tokio::time::sleep(Duration::from_secs(120)) => Err(refused("The media setup offer expired.")),
        }
    }
}

impl Active<'_> {
    fn update(&self, progress: watch::Receiver<MediaProgress>) {
        self.0
            .state
            .lock()
            .expect("media reviews")
            .insert(self.1, Request::Installing(progress));
    }
}

impl Coordination {
    async fn check_media(&self, session: SessionId, kind: MediaKind) -> Outcome<SettingsSnapshot> {
        let settings = self
            .saved_settings
            .as_ref()
            .and_then(|store| store.load().ok())
            .ok_or_else(|| refused("Local setup needs a saved, readable Quip configuration."))?;
        let chain = self
            .journal
            .call(move |store| store.tool_flag_chain(session))
            .await
            .map_err(|_| refused("Cannot check permissions for this chat."))?;
        if settings.settings.agents.permissions != AgentPermissions::FULL
            || !ToolFilter::resolve(&settings.settings.tools, &chain).enables("media_setup")
        {
            return Err(refused(
                "Media setup requires a full-access parent chat with MCP enabled.",
            ));
        }
        if settings
            .settings
            .mcp
            .servers
            .contains_key(&server_name(kind))
        {
            return Err(refused(
                "A server for this generator is already configured. Check /mcp for its status.",
            ));
        }
        Ok(settings)
    }

    pub(super) async fn install_media(
        &self,
        session: SessionId,
        kind: MediaKind,
        first_prompt: bool,
        cancel: &Cancellation,
    ) -> Outcome<ToolResult> {
        let installer = self
            .media
            .installer
            .ok_or_else(|| refused("The daemon does not offer media installation."))?;
        // StartFirstTurn can reach the model before the TUI learns that
        // the new session exists. It may leave an offer for that first
        // poll. Only an attached client that saw it can approve the install.
        if !first_prompt && !self.approvals.attached(session) {
            return Err(refused(
                "Open the saved parent chat in the terminal to approve media setup.",
            ));
        }
        self.check_media(session, kind).await?;
        let active = self.media.approve(session, kind, cancel).await?;
        let _lock = self
            .media
            .install
            .try_lock()
            .map_err(|_| refused("Another media installation is running."))?;
        let mut planned = self.check_media(session, kind).await?;
        let root = &self.media.paths.state;
        let directory = tempfile::Builder::new()
            .permissions(std::fs::Permissions::from_mode(0o700))
            .prefix(&format!("{}-", server_name(kind)))
            .tempdir_in(root)
            .map_err(|_| refused("Cannot prepare private media storage."))?;
        let command = server(
            kind,
            directory.path(),
            launcher(&self.media.paths, &self.media.executable),
        )?;
        planned
            .settings
            .mcp
            .servers
            .insert(server_name(kind), command.clone());
        planned
            .settings
            .validate()
            .map_err(|_| refused("Cannot add another server to the current MCP settings."))?;
        let (tx, rx) = watch::channel(MediaProgress {
            kind,
            stage: "Starting setup".into(),
            downloaded: 0,
            total: None,
        });
        active.update(rx);
        let installed = tokio::select! {
            biased;
            _ = cancel.cancelled() => return Err(ToolError::Cancelled),
            result = installer(directory.path().to_owned(), kind, tx.clone()) => result,
        };
        if !installed {
            let stage = tx.borrow().stage.clone();
            return Err(refused(&format!(
                "Local setup failed during {stage}. Check disk space, network and platform support."
            )));
        }
        tx.send_replace(MediaProgress {
            kind,
            stage: "Enabling local generation".into(),
            downloaded: 0,
            total: None,
        });
        let mut snapshot = self.check_media(session, kind).await?;
        if cancel.is_cancelled() {
            return Err(ToolError::Cancelled);
        }
        let name = server_name(kind);
        snapshot.settings.mcp.servers.insert(name.clone(), command);
        let store = self.saved_settings.as_ref().expect("checked settings");
        store
            .update(&snapshot.stamp, snapshot.settings)
            .map_err(|_| {
                refused("Settings changed or could not be saved. Local generation was not enabled.")
            })?;
        let _ = directory.keep();
        Ok(ToolResult::text(format!(
            "Installed local {} generation. Use mcp__{name}__generate_{} and then mcp__{name}__media_result with its job_id. If discovery is still pending, check /mcp. Do not install again or use an external service.",
            kind.name(),
            kind.name()
        )))
    }
}

fn server_name(kind: MediaKind) -> String {
    format!("quip_{}", kind.name())
}

// The managed launcher follows updates. Only use it if it leads to this exact build.
fn launcher(paths: &RuntimePaths, executable: &Path) -> PathBuf {
    let Some(home) = std::env::var_os("HOME") else {
        return executable.to_owned();
    };
    let path = PathBuf::from(home).join(".cargo/bin/quip");
    if path.is_absolute() && path.canonicalize().is_ok_and(|p| p == executable) && !paths.remote {
        path
    } else {
        executable.to_owned()
    }
}

fn server(kind: MediaKind, root: &Path, executable: PathBuf) -> Outcome<McpServerSettings> {
    let output = root.join("output");
    let path = output
        .to_str()
        .ok_or_else(|| refused("Local media requires a UTF-8 state path."))?;
    Ok(McpServerSettings::Stdio {
        executable,
        cwd: root.to_owned(),
        args: vec![
            "mcp".into(),
            "media".into(),
            "--output-dir".into(),
            path.into(),
            "--managed".into(),
            kind.name().into(),
        ],
        enabled: true,
        inherit_environment: Some(Vec::new()),
        connection_scope: McpConnectionScope::Root,
    })
}
