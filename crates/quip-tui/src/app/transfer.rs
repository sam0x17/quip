//! The upstream 1.8.0 `/import` confirmations: "Replace current session" before the
//! upload, and the missing working directory choice before the chat is made.

use super::{
    Action, App,
    dialog::{Selector, SelectorKey},
};
use crossterm::event::KeyEvent;
use ratatui::text::Line;
use std::path::PathBuf;
use tokio::sync::mpsc;

const CANCELLED: &str = "Import cancelled";

pub(super) enum Prompt {
    /// Upstream asks before every import because it replaces the open chat.
    Confirm {
        /// The path as typed, which upstream shows in its messages.
        display: String,
        path: PathBuf,
        selector: Selector,
    },
    /// The file records a directory that does not exist here. The daemon
    /// holds the verified file until the user chooses.
    MissingDirectory { selector: Selector },
}

impl Prompt {
    /// The upstream `showExtensionConfirm`: the title and the question on two lines.
    fn confirm(display: String, path: PathBuf) -> Self {
        Self::Confirm {
            selector: Selector::new(
                format!("Import session\nReplace current session with {display}?"),
                vec!["Yes".into(), "No".into()],
            ),
            display,
            path,
        }
    }

    /// A Quip import always creates a new chat with new IDs bound to a local
    /// directory, which is the upstream "Fork" choice. The upstream "Continue" keeps the
    /// original session ID, so it has no equivalent here.
    fn missing_directory(recorded: &str, fallback: &str) -> Self {
        Self::MissingDirectory {
            selector: Selector::new(
                format!("Session cwd does not exist: {recorded}"),
                vec![
                    format!("Fork into {fallback} (new session ID, original kept)"),
                    "Cancel".into(),
                ],
            ),
        }
    }

    fn selector(&self) -> &Selector {
        match self {
            Self::Confirm { selector, .. } | Self::MissingDirectory { selector } => selector,
        }
    }

    fn selector_mut(&mut self) -> &mut Selector {
        match self {
            Self::Confirm { selector, .. } | Self::MissingDirectory { selector } => selector,
        }
    }

    pub(super) fn rows(&self, width: u16, keymap: &crate::keymap::Keymap) -> Vec<Line<'static>> {
        self.selector().render_with(width, keymap)
    }
}

impl App {
    /// Open the upstream confirmation for `/import PATH`.
    pub(super) fn confirm_import(&mut self, display: String) {
        let path = quip_runtime::normalize_path(&display);
        self.import_prompt = Some(Prompt::confirm(display, path));
        self.status.clear();
    }

    /// The daemon verified the file, which names a directory missing here.
    pub(super) fn ask_import_directory(&mut self, recorded: String, fallback: String) {
        self.pending = false;
        self.switching = false;
        self.status.clear();
        self.import_prompt = Some(Prompt::missing_directory(&recorded, &fallback));
    }

    pub(super) fn import_prompt_key(&mut self, key: KeyEvent, actions: &mpsc::Sender<Action>) {
        let Some(prompt) = self.import_prompt.as_mut() else {
            return;
        };
        match prompt.selector_mut().key_with(key, &self.keymap) {
            SelectorKey::Confirm => {
                let choice = prompt.selector().selected_index();
                match self.import_prompt.take() {
                    Some(Prompt::Confirm { display, path, .. }) if choice == 0 => {
                        if self.send(actions, Action::Import { path, display }) {
                            self.pending = true;
                            self.status = "Importing session...".into();
                        }
                    }
                    Some(Prompt::MissingDirectory { .. }) if choice == 0 => {
                        if self.send(actions, Action::CommitImport) {
                            self.pending = true;
                            self.status = "Importing session...".into();
                        }
                    }
                    Some(prompt) => self.cancel_import(prompt, actions),
                    None => {}
                }
            }
            SelectorKey::Cancel => {
                if let Some(prompt) = self.import_prompt.take() {
                    self.cancel_import(prompt, actions);
                }
            }
            SelectorKey::ToggleTools => self.toggle_tool_output(),
            SelectorKey::Moved | SelectorKey::Ignored => {}
        }
    }

    fn cancel_import(&mut self, prompt: Prompt, actions: &mpsc::Sender<Action>) {
        if matches!(prompt, Prompt::MissingDirectory { .. }) {
            // Closing the transfer connection discards the staged file.
            self.send(actions, Action::CancelImport);
        }
        self.status.clear();
        self.transcript.add_notice(CANCELLED.into(), true);
    }
}

#[cfg(test)]
mod tests {
    use super::super::tests::{attached, key};
    use crossterm::event::{KeyCode, KeyModifiers};
    use tokio::sync::mpsc;

    #[test]
    fn ctrl_o_in_an_import_question_expands_tool_output_as_upstream_does() {
        let mut app = attached();
        let (tx, mut rx) = mpsc::channel(4);
        app.command("/import saved.jsonl", &tx);
        let tools = app.tools;
        app.key(key(KeyCode::Char('o'), KeyModifiers::CONTROL), &tx);
        assert_eq!(app.tools, !tools);
        assert!(app.import_prompt.is_some());
        assert!(rx.try_recv().is_err());
    }
}
