//! Pi 1.8.0's `/import` confirmations: "Replace current session" before the
//! upload, and the missing working directory choice before the chat is made.

use super::{Action, App, render::truncate};
use crate::palette::role;
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::{style::Modifier, text::Line};
use std::path::PathBuf;
use tokio::sync::mpsc;

const CANCELLED: &str = "Import cancelled";

pub(super) enum Prompt {
    /// Pi asks before every import because it replaces the open chat.
    Confirm {
        /// The path as typed, which Pi shows in its messages.
        display: String,
        path: PathBuf,
        selected: usize,
    },
    /// The file records a directory that does not exist here. The daemon
    /// holds the verified file until the user chooses.
    MissingDirectory {
        recorded: String,
        fallback: String,
        selected: usize,
    },
}

impl Prompt {
    fn title(&self) -> Vec<String> {
        match self {
            Self::Confirm { display, .. } => vec![
                "Import session".into(),
                format!("Replace current session with {display}?"),
            ],
            Self::MissingDirectory { recorded, .. } => {
                vec![format!("Session cwd does not exist: {recorded}")]
            }
        }
    }

    /// A Quip import always creates a new chat with new IDs bound to a local
    /// directory, which is Pi's "Fork" choice. Pi's "Continue" keeps the
    /// original session ID, so it has no equivalent here.
    fn options(&self) -> Vec<String> {
        match self {
            Self::Confirm { .. } => vec!["Yes".into(), "No".into()],
            Self::MissingDirectory { fallback, .. } => vec![
                format!("Fork into {fallback} (new session ID, original kept)"),
                "Cancel".into(),
            ],
        }
    }

    fn selected(&mut self) -> &mut usize {
        match self {
            Self::Confirm { selected, .. } | Self::MissingDirectory { selected, .. } => selected,
        }
    }

    pub(super) fn rows(&self, width: u16) -> Vec<Line<'static>> {
        let width = usize::from(width);
        let rule = || Line::styled("─".repeat(width), role("border"));
        let line = |text: &str, style| {
            Line::styled(
                truncate(&crate::transcript::safe_text(text), width, ""),
                style,
            )
        };
        let accent = role("accent");
        let mut lines = vec![rule(), Line::raw("")];
        for title in self.title() {
            lines.push(line(
                &format!(" {title}"),
                accent.add_modifier(Modifier::BOLD),
            ));
        }
        lines.push(Line::raw(""));
        let selected = match self {
            Self::Confirm { selected, .. } | Self::MissingDirectory { selected, .. } => *selected,
        };
        for (index, option) in self.options().iter().enumerate() {
            if index == selected {
                lines.push(line(&format!(" → {option}"), accent));
            } else {
                lines.push(line(&format!("   {option}"), role("text")));
            }
        }
        lines.extend([
            Line::raw(""),
            line(
                " ↑↓ navigate  enter select  escape/ctrl+c cancel",
                role("muted"),
            ),
            Line::raw(""),
            rule(),
        ]);
        lines
    }
}

impl App {
    /// Open Pi's confirmation for `/import PATH`.
    pub(super) fn confirm_import(&mut self, display: String) {
        self.import_prompt = Some(Prompt::Confirm {
            path: quip_runtime::normalize_path(&display),
            display,
            selected: 0,
        });
        self.status.clear();
    }

    /// The daemon verified the file, which names a directory missing here.
    pub(super) fn ask_import_directory(&mut self, recorded: String, fallback: String) {
        self.pending = false;
        self.switching = false;
        self.status.clear();
        self.import_prompt = Some(Prompt::MissingDirectory {
            recorded,
            fallback,
            selected: 0,
        });
    }

    pub(super) fn import_prompt_key(&mut self, key: KeyEvent, actions: &mpsc::Sender<Action>) {
        let Some(prompt) = self.import_prompt.as_mut() else {
            return;
        };
        let control = key.modifiers.contains(KeyModifiers::CONTROL);
        let alt = key.modifiers.contains(KeyModifiers::ALT);
        let count = prompt.options().len();
        match key.code {
            KeyCode::Up | KeyCode::Char('k') if !control && !alt => {
                let selected = prompt.selected();
                *selected = selected.saturating_sub(1);
            }
            KeyCode::Down | KeyCode::Char('j') if !control && !alt => {
                let selected = prompt.selected();
                *selected = (*selected + 1).min(count - 1);
            }
            KeyCode::Enter | KeyCode::Char('\n') => {
                let choice = *prompt.selected();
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
            KeyCode::Esc => {
                if let Some(prompt) = self.import_prompt.take() {
                    self.cancel_import(prompt, actions);
                }
            }
            KeyCode::Char('c') if control && !alt => {
                if let Some(prompt) = self.import_prompt.take() {
                    self.cancel_import(prompt, actions);
                }
            }
            _ => {}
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
