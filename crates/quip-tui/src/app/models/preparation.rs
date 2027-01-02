//! A verification receipt can precede a usable chat model. Keep the user's
//! choice across an engine restart, but never across chats or newer edits.
use super::{
    Action, App, CatalogRow, ChatModelChange, Controls, Duration, Instant, Keymap, Line, SessionId,
    TuiSelectCancel, mpsc, oneshot, role, safe_text, wrap,
};
use quip_types::Revision;

pub(super) struct Preparation {
    session: SessionId,
    revision: Revision,
    model: String,
    host: Option<oneshot::Receiver<Result<(), String>>>,
    same_connection: Option<Box<dyn Fn() -> bool + Send + Sync>>,
    next_read: Instant,
    pub(super) deadline: Instant,
}

impl Preparation {
    pub(super) fn rows(&self, width: u16, keymap: &Keymap) -> Vec<Line<'static>> {
        let mut rows = vec![Line::styled(
            format!(" Preparing {} for this chat", safe_text(&self.model)),
            role("accent"),
        )];
        let note = if self.host.is_some() {
            "Checking the host engine. Quip will update and restart it if needed. Your default stays unchanged."
        } else {
            "Waiting for the host to list the verified model. A running turn may need to finish first."
        };
        for line in wrap(note, usize::from(width.saturating_sub(2)).max(16)) {
            rows.push(Line::styled(format!(" {line}"), role("muted")));
        }
        rows.push(Line::styled(
            format!(" {} cancel chat switch", keymap.text(TuiSelectCancel)),
            role("muted"),
        ));
        rows
    }
}

impl CatalogRow {
    pub(super) fn prepare_detail(&self, remote: bool) -> String {
        let host = if remote { "remote host" } else { "host" };
        format!(
            "{} is downloaded. Selecting it prepares the {host} engine for this chat and may restart the service. Your default stays unchanged.",
            self.id
        )
    }
}

impl Controls {
    pub(super) fn serves(&self, id: &str) -> bool {
        self.state().is_some_and(|state| {
            state
                .models
                .iter()
                .any(|m| m.id == id && m.local.is_some() && m.external.is_none())
        })
    }

    pub(in crate::app) fn reattached(&mut self, session: SessionId) {
        let preparing = self.preparing.take().filter(|p| p.session == session);
        *self = Self {
            preparing,
            ..Default::default()
        };
    }
}

impl App {
    pub(super) fn prepare_chat_model(&mut self, model: String, actions: &mpsc::Sender<Action>) {
        let Some(state) = self.models.state() else {
            return;
        };
        if self.chat_change_pending()
            || self.models.preparing.is_some()
            || self
                .session
                .as_ref()
                .is_none_or(|s| s.id != state.session_id)
        {
            self.status = "Waiting for the current command receipt.".into();
            return;
        }
        let mut same_connection = None;
        let task = if self.remote_model_host() {
            self.remote_settings.as_ref().map(|remote| {
                let preparation = (remote.prepare_model)(model.clone());
                same_connection = Some(preparation.same_connection);
                preparation.task
            })
        } else {
            self.paths.as_ref().and_then(|paths| {
                self.settings_source
                    .as_ref()?
                    .prepare_model(paths, model.clone())
            })
        };
        let host = task.map(|task| {
            let (sender, receiver) = oneshot::channel();
            // Dismissing a choice cancels the chat edit. Allow an engine
            // transaction already under way to finish or roll back.
            tokio::spawn(async move {
                let _ = sender.send(task.await);
            });
            receiver
        });
        let now = Instant::now();
        self.models.preparing = Some(Preparation {
            session: state.session_id,
            revision: state.preferences.revision,
            model,
            host,
            same_connection,
            next_read: now,
            deadline: now + Duration::from_secs(120),
        });
        self.models.installs.screen = None;
        self.status.clear();
        self.poll_model_preparation(actions);
    }

    pub(super) fn poll_model_preparation(&mut self, actions: &mpsc::Sender<Action>) -> bool {
        let Some(mut request) = self.models.preparing.take() else {
            return false;
        };
        if self
            .session
            .as_ref()
            .is_none_or(|s| s.id != request.session)
            || self.switching
            || self.input.closing
            || actions.is_closed()
        {
            return true;
        }
        let mut dirty = false;
        if let Some(receiver) = &mut request.host {
            match receiver.try_recv() {
                Err(oneshot::error::TryRecvError::Empty) => {
                    self.models.preparing = Some(request);
                    return false;
                }
                Ok(Ok(())) => {
                    request.host = None;
                    request.deadline = Instant::now() + Duration::from_secs(120);
                    dirty = true;
                }
                outcome => {
                    let message = match outcome {
                        Ok(Err(message)) => safe_text(&message),
                        _ => "Could not confirm engine preparation. Reopen /model to check.".into(),
                    };
                    self.models.modal = None;
                    self.notice(message);
                    return true;
                }
            }
        }
        if let Some(state) = self.models.state() {
            if state.session_id != request.session || state.preferences.revision != request.revision
            {
                self.models.modal = None;
                self.notice("Chat preferences changed. Reopen /model to choose again.".into());
                return true;
            }
            // Keep the SSH identity check with the pending switch until
            // the update can be sent without falling into the retry queue.
            if self.connection.is_none()
                && self.models.serves(&request.model)
                && let Ok(slot) = actions.try_reserve()
            {
                self.models.modal = None;
                if request.same_connection.is_some_and(|same| !same()) {
                    self.notice(
                        "The SSH connection changed. Reopen /model to choose again.".into(),
                    );
                    return true;
                }
                if let Some(update) =
                    self.begin_chat_model_save(ChatModelChange::Model(request.model))
                {
                    slot.send(Action::SetChatModels(update));
                }
                return true;
            }
        }
        let now = Instant::now();
        if now >= request.deadline {
            self.models.modal = None;
            self.notice(format!(
                "{} is downloaded but the host has not listed it yet. When idle, run `quip restart` on the host and reopen /model. If this persists, run `quip doctor` there.",
                safe_text(&request.model)
            ));
            return true;
        }
        if now >= request.next_read
            && self.connection.is_none()
            && actions
                .try_send(Action::ReadChatModels(request.session))
                .is_ok()
        {
            request.next_read = now + Duration::from_secs(2);
        }
        self.models.preparing = Some(request);
        dirty
    }
}
