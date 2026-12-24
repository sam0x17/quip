//! The chat keeps its model draft while the host edits GPU limits.
//! Only an explicit save on the GPU tab writes global settings.
use super::{
    App, KeyEvent, Keymap, Line, Mode, Modifier, Span, TuiSelectCancel, TuiSelectConfirm, role,
};
use crate::{
    app::settings::push_text,
    keymap::{Action::TuiInputTab, order},
    network::Action,
};
use quip_types::EngineBackend;
use std::ops::Range;
use tokio::sync::mpsc;
use unicode_width::UnicodeWidthStr;

/// Render both tabs and give the other tab's columns to the mouse handler.
pub(in crate::app) fn header(
    width: u16,
    allocation: bool,
    keys: &Keymap,
) -> (Line<'static>, Range<usize>) {
    let mut line = Line::raw(" ");
    let mut target = 0..0;
    let short = width < 35;
    for (gpu, name) in [
        (false, if short { "Model" } else { "Select Model" }),
        (true, if width < 26 { "GPUs" } else { "GPU Allocation" }),
    ] {
        let selected = allocation == gpu;
        let start = line.width();
        line.push_span(if selected {
            Span::styled(
                format!("[{name}]"),
                role("accent").add_modifier(Modifier::BOLD),
            )
        } else {
            Span::styled(format!(" {name} "), role("muted"))
        });
        if !selected {
            target = start..line.width().min(usize::from(width));
        }
        line.push_span(" ");
    }
    let key = super::effort::selection_hint(keys, TuiInputTab, |_| true);
    let hint = format!(" {key} to switch");
    if !key.is_empty() && line.width() + hint.width() <= usize::from(width) {
        line.push_span(Span::styled(hint, role("dim")));
    }
    (line, target)
}

impl App {
    pub(in crate::app) fn allocation_open(&self) -> bool {
        self.settings.as_ref().is_some_and(|modal| modal.allocation)
            || self
                .models
                .modal
                .as_ref()
                .is_some_and(|modal| modal.remote_allocation)
    }

    pub(super) fn has_allocation_tab(&self) -> bool {
        let Some(modal) = &self.models.modal else {
            return false;
        };
        if !matches!(modal.mode, Mode::Panel(_)) {
            return false;
        }
        if self.allocation_open() || modal.allocation.is_some() {
            return true;
        }
        let Some(paths) = &self.paths else {
            return false;
        };
        if paths.is_remote() {
            return self
                .probe
                .status
                .as_ref()
                .is_some_and(|s| s.backend == EngineBackend::LlamaCpp);
        }
        self.gpu_settings && self.settings_source.is_some()
    }

    fn switch_allocation_tab(&mut self) {
        self.view.model_tab = None;
        let Some(modal) = self.models.modal.as_mut() else {
            return;
        };
        if self.models.saving {
            return;
        }
        if let Some(settings) = &mut self.settings {
            if settings.allocation && !settings.pending() {
                settings.release_gpu();
                modal.allocation = self.settings.take().map(Box::new);
            }
            return;
        }
        if let Some(draft) = modal.allocation.take() {
            self.settings = Some(*draft);
            return;
        }
        if modal.remote_allocation {
            modal.remote_read = None;
            modal.remote_error = None;
            modal.remote_allocation = false;
            return;
        }
        if self.paths.as_ref().is_some_and(|paths| paths.is_remote()) {
            modal.remote_allocation = true;
            if let Some(open) = self.remote_gpus.as_deref() {
                let (mut tx, rx) = tokio::sync::oneshot::channel();
                modal.remote_read = Some(rx);
                let read = open();
                tokio::spawn(async move {
                    tokio::select! {
                        () = tx.closed() => {},
                        result = read => { let _ = tx.send(result); },
                    }
                });
            }
            return;
        }
        // Use the settings host's current revision, validation and save
        // path. No chat-local choices are included in that transaction.
        self.open_settings();
        if let Some(settings) = self.settings.as_mut()
            && !settings.open_allocation()
        {
            self.settings = None;
            self.gpu_settings = false;
            self.status = "GPU allocation is unavailable for this engine.".into();
        }
    }

    pub(super) fn allocation_key(&mut self, key: KeyEvent, actions: &mpsc::Sender<Action>) -> bool {
        if !self.has_allocation_tab() {
            return false;
        }
        let action = self.keymap.first_match(order::SELECT, &key);
        if action.is_none() && self.keymap.matches(TuiInputTab, &key) {
            self.switch_allocation_tab();
            return true;
        }
        if let Some(settings) = self.settings.as_mut().filter(|modal| modal.allocation) {
            let effect = settings.key_with(key, &self.keymap);
            self.settings_effect(effect, actions);
            return true;
        }
        if self
            .models
            .modal
            .as_ref()
            .is_some_and(|m| m.remote_allocation)
        {
            if matches!(action, Some(TuiSelectCancel | TuiSelectConfirm)) {
                self.switch_allocation_tab();
            }
            return true;
        }
        false
    }

    pub(in crate::app) fn locate_allocation_tab(&mut self, width: u16, height: u16, dock: usize) {
        if self.has_allocation_tab()
            && let Some(y) = (usize::from(height) + 1).checked_sub(dock)
        {
            let (_, columns) = header(width, self.allocation_open(), &self.keymap);
            self.view.model_tab = Some((y as u16, columns));
        }
    }

    pub(in crate::app) fn allocation_tab_at(&self, column: u16, row: u16) -> bool {
        self.has_allocation_tab()
            && self
                .view
                .model_tab
                .as_ref()
                .is_some_and(|(y, columns)| *y == row && columns.contains(&usize::from(column)))
    }

    pub(in crate::app) fn click_allocation_tab(&mut self, x: u16, y: u16) -> bool {
        if self.allocation_tab_at(x, y) {
            self.switch_allocation_tab();
            return true;
        }
        false
    }

    pub(in crate::app) fn loading_remote_gpus(&self) -> bool {
        self.models
            .modal
            .as_ref()
            .is_some_and(|modal| modal.remote_read.is_some())
    }

    pub(in crate::app) fn poll_remote_gpus(&mut self) -> bool {
        use tokio::sync::oneshot::error::TryRecvError;
        let Some(modal) = self.models.modal.as_mut() else {
            return false;
        };
        let Some(read) = &mut modal.remote_read else {
            return false;
        };
        let result = match read.try_recv() {
            Err(TryRecvError::Empty) => return false,
            Err(TryRecvError::Closed) => Err("Remote GPU check interrupted.".into()),
            Ok(result) => result,
        };
        modal.remote_read = None;
        let editor = result.and_then(|snapshot| {
            let paths = self
                .paths
                .as_ref()
                .filter(|p| p.is_remote())
                .ok_or("Remote host disconnected.")?;
            let mut editor =
                crate::app::settings::Modal::from_snapshot(snapshot, paths, self.profile.as_ref())?;
            if !editor.open_allocation() {
                return Err("GPU allocation is unavailable on this host.".into());
            }
            Ok(editor)
        });
        match editor {
            Ok(editor) => {
                modal.remote_allocation = false;
                self.settings = Some(editor);
            }
            Err(message) => modal.remote_error = Some(message),
        }
        true
    }

    pub(super) fn remote_allocation_rows(&self, width: u16) -> Vec<Line<'static>> {
        let mut rows = vec![
            Line::raw(""),
            header(width, true, &self.keymap).0,
            Line::raw(""),
        ];
        let mut add = |text: &str| push_text(&mut rows, text, " ", width, role("muted"));
        if let Some(current) = self
            .probe
            .status
            .as_ref()
            .and_then(|status| status.current.as_ref())
        {
            if !current.gpus.is_empty() {
                add(&format!(
                    "In use on the remote host: {}",
                    current.gpus.join(", ")
                ));
            }
            add(&format!(
                "Remote context ceiling: {} tokens",
                super::grouped(current.context_tokens)
            ));
        }
        if self.loading_remote_gpus() {
            add("Reading GPU limits from the remote host…");
        } else {
            if let Some(error) = self
                .models
                .modal
                .as_ref()
                .and_then(|modal| modal.remote_error.as_deref())
            {
                add(&crate::app::safe_text(error));
            }
            add(
                "This connection is read-only for GPU settings. Run /model on the remote host to adjust its VRAM limits.",
            );
        }
        add(&format!(
            "{} back to model",
            self.keymap.compact_cancel("esc")
        ));
        rows.push(Line::raw(""));
        rows
    }
}
