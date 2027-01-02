//! Connect opens a fresh host editor for each visit to /settings. The
//! client's startup, keybindings and presentation stay independent of it.
use super::{Modal, Snapshot, joined_lines};
use crate::app::{App, Screen};
use quip_types::SessionId;
use tokio::sync::oneshot::{self, error::TryRecvError};

pub(in crate::app) struct RemoteRead {
    result: oneshot::Receiver<Result<Snapshot, String>>,
    session: Option<SessionId>,
    host: String,
    pub(in crate::app) appearance: bool,
}

impl App {
    pub(in crate::app) fn open_remote_settings(&mut self) {
        let Some(remote) = &self.remote_settings else {
            self.status = "Remote settings are unavailable. Update Quip on both machines.".into();
            return;
        };
        if self.preference_writes.saving() {
            self.status =
                "Saving remote preferences. Reopen /settings when the save finishes.".into();
            return;
        }
        if self.loading_settings.is_some() || self.settings.is_some() {
            return;
        }
        let (mut sender, result) = oneshot::channel();
        let host = joined_lines(&remote.host);
        let cancel = self.keymap.compact_cancel("esc");
        self.status = format!("Reading settings from {host}… {cancel} to cancel");
        self.loading_settings = Some(RemoteRead {
            result,
            session: self.session.as_ref().map(|s| s.id),
            host,
            appearance: false,
        });
        let read = (remote.open)();
        tokio::spawn(async move {
            tokio::select! {
                () = sender.closed() => {},
                snapshot = read => { let _ = sender.send(snapshot); },
            }
        });
    }

    pub(in crate::app) fn poll_remote_settings(&mut self) -> bool {
        let Some(mut read) = self.loading_settings.take() else {
            return false;
        };
        let Some(paths) = self.paths.as_ref().filter(|paths| paths.is_remote()) else {
            self.status = "Remote host disconnected.".into();
            return true;
        };
        if self.session.as_ref().map(|s| s.id) != read.session
            || self.screen != Screen::Chat
            || self.switching
            || self.settings.is_some()
            || self.models.modal.is_some()
            || self.permissions.selector.is_some()
            || self.input.observer.is_some()
        {
            if self.status.starts_with("Reading settings from ") {
                self.status.clear();
            }
            return true;
        }
        let result = match read.result.try_recv() {
            Err(TryRecvError::Empty) => {
                self.loading_settings = Some(read);
                return false;
            }
            Err(TryRecvError::Closed) => Err("Remote settings read interrupted.".into()),
            Ok(result) => result,
        };
        match result.and_then(|snapshot| Modal::from_snapshot(snapshot, paths, None)) {
            Ok(mut modal) => {
                modal.remote_host = Some(read.host);
                modal.hardware_probe = None;
                modal.themes.keybindings = "managed on the remote host".into();
                modal.follow_chat(self.models.state());
                modal.follow_pool(self.probe.pool);
                modal.wait_for_writes(self.preference_writes.watch());
                if read.appearance {
                    modal.open_appearance();
                }
                self.settings = Some(modal);
                self.prepare_preferences();
                self.status.clear();
            }
            Err(error) => self.status = joined_lines(&error),
        }
        true
    }
}
