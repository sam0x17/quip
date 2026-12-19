//! A download explicitly requested in this terminal. Leave the failed
//! service job alone and wait for the host to checkpoint on cancellation.

use super::{App, ResultFocus, View, hint, push_text, role};
use crate::{
    app::settings::progress_rows,
    keymap::{Action::TuiSelectCancel, Keymap},
    network::Action,
    settings::{DownloadFailure, NoticeVisibility, SaveControl, SaveStatus, TerminalDownload},
};
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use quip_runtime::RuntimePaths;
use ratatui::text::Line;
use std::path::{Path, PathBuf};
use tokio::sync::{oneshot, watch};

pub(super) struct Transfer {
    control: SaveControl,
    progress: watch::Receiver<SaveStatus>,
    result: oneshot::Receiver<Result<PathBuf, DownloadFailure>>,
}

impl Drop for Transfer {
    fn drop(&mut self) {
        self.control.cancel();
    }
}

impl Transfer {
    pub(super) fn start(
        host: &dyn TerminalDownload,
        paths: &RuntimePaths,
        model: &str,
        destination: &Path,
    ) -> Self {
        let (control, progress) = SaveControl::new();
        control.transfer("Preparing", 0, String::new());
        let download = host.download(paths, model, destination, control.clone());
        let (tx, result) = oneshot::channel();
        tokio::spawn(async move {
            let _ = tx.send(download.await);
        });
        Self {
            control,
            progress,
            result,
        }
    }

    pub(super) fn key(&self, key: KeyEvent, keys: &Keymap) {
        // The privacy notice promises these two even with custom bindings.
        if keys.matches(TuiSelectCancel, &key)
            || key.code == KeyCode::Esc
            || key.code == KeyCode::Char('c') && key.modifiers.contains(KeyModifiers::CONTROL)
        {
            self.control.cancel();
        }
    }

    pub(super) fn rows(&self, id: &str, width: u16, height: u16) -> (Vec<Line<'static>>, bool) {
        let state = self.progress.borrow();
        let (rows, complete) = progress_rows(
            &state,
            id,
            (width, height),
            (role("accent"), role("muted")),
            "escape/ctrl+c",
            None,
        );
        if self.control.notice_visibility().is_none() {
            return (rows, false);
        }
        if complete {
            return (rows, true);
        }
        let mut waiting = Vec::new();
        push_text(
            &mut waiting,
            "Enlarge the terminal to read the privacy notice.",
            " ",
            width,
            role("accent"),
        );
        waiting.push(hint(&[("escape/ctrl+c", "cancel")], role("muted")));
        (waiting, false)
    }
}

impl App {
    pub(in crate::app) fn terminal_notice(&self) -> Option<NoticeVisibility> {
        self.models
            .installs
            .screen
            .as_ref()?
            .transfer
            .as_ref()?
            .control
            .notice_visibility()
    }

    pub(in crate::app) fn hide_terminal_notice(&self) {
        if let Some(notice) = self.terminal_notice() {
            notice.set(false);
        }
    }

    pub(in crate::app) fn downloading_in_terminal(&self) -> bool {
        self.models
            .installs
            .screen
            .as_ref()
            .is_some_and(|screen| screen.transfer.is_some())
    }

    /// A verified terminal download can use the same result page as a
    /// service install. Only a fresh model listing can offer a chat switch.
    pub(in crate::app) fn poll_terminal_download(&mut self) -> bool {
        let Some(screen) = &mut self.models.installs.screen else {
            return false;
        };
        let Some(transfer) = &mut screen.transfer else {
            return false;
        };
        let outcome = match transfer.result.try_recv() {
            Ok(result) => result,
            Err(oneshot::error::TryRecvError::Empty) => {
                return transfer.progress.borrow_and_update().has_changed();
            }
            Err(oneshot::error::TryRecvError::Closed) => Err(DownloadFailure::Failed(
                "The terminal download stopped unexpectedly.".into(),
            )),
        };
        let cancelled = transfer.control.cancellation().is_cancelled();
        screen.transfer = None;
        match outcome {
            Ok(path) => {
                screen.installed_here = Some(format!(
                    "{} is installed in {}.",
                    screen.name(),
                    path.display()
                ));
                screen.view = View::Result(Default::default());
                screen.selected = 0;
                if let Some(session) = &self.session {
                    self.models
                        .installs
                        .queue(Action::ReadChatModels(session.id));
                }
            }
            Err(DownloadFailure::DestinationChanged) => {
                screen.job = None;
                screen.note = Some(screen.review_destination());
                screen.view = View::Result(ResultFocus::Done.into());
            }
            Err(DownloadFailure::Failed(reason)) => {
                screen.note = Some(if cancelled {
                    "Terminal download cancelled. Partial files are kept.".into()
                } else {
                    reason
                });
                screen.view = View::Result(ResultFocus::Done.into());
            }
        }
        self.read_model_catalog();
        true
    }
}
