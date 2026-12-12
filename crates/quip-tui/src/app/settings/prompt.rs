//! The System prompt additions row for a prompt longer than the inline
//! editor takes. Enter opens it in the configured external editor, or,
//! with none configured, shows it read-only with how to edit it.

use super::{Modal, Mode, error_height, hint, push_text};
use crate::external_editor;
use crossterm::event::{KeyCode, KeyEvent};
use quip_types::{MAX_SYSTEM_PROMPT_BYTES, PromptTooLarge};
use ratatui::{style::Style, text::Line};

/// The longest prompt the panel edits inline. A longer one, up to
/// [`MAX_SYSTEM_PROMPT_BYTES`], is edited in an external editor.
const INLINE_PROMPT_BYTES: usize = 64 * 1024;

/// How much of the edited file is read before a prompt is refused as
/// longer still: as much as a settings document holds, so a prompt short
/// of that is refused by its exact size.
pub(in crate::app) const PROMPT_READ_LIMIT: usize = 8 * MAX_SYSTEM_PROMPT_BYTES;

const TITLE: &str = "System prompt additions";

/// What the read-only view says above the prompt.
const LONG_PROMPT_HINT: &str = "Edit prompts over 64 KiB with an external editor \
     (Ctrl+G settings) or quip settings update --system-prompt-stdin.";

/// The read-only view scrolls by this many lines a page.
const PAGE_LINES: usize = 10;

/// The custom prompt's trip through an external editor.
#[derive(Default)]
pub(super) enum External {
    #[default]
    Idle,
    /// The file is written; the terminal hands over to the editor next.
    Ready(Box<external_editor::Edit>),
    /// The editor runs, and its result replaces the draft's prompt.
    Running,
}

/// The editor the user configured: `external_editor` in settings, then
/// `VISUAL`, then `EDITOR`. Without one there is no fallback, since
/// opening a long prompt in an editor nobody chose would surprise.
fn configured_editor(
    saved: Option<String>,
    environment: impl Fn(&str) -> Option<String>,
) -> Option<String> {
    saved
        .into_iter()
        .chain(["VISUAL", "EDITOR"].into_iter().filter_map(environment))
        .find(|command| !command.trim().is_empty())
}

impl Modal {
    /// The draft's prompt is too long for the inline editor.
    pub(super) fn long_prompt(&self) -> bool {
        self.draft.system_prompt.len() > INLINE_PROMPT_BYTES
    }

    /// Opens the draft's prompt in `editor`, or shows it read-only without
    /// one. Says whether the terminal should hand over to the editor.
    fn open_long_prompt(&mut self, editor: Option<String>) -> bool {
        let Some(command) = editor else {
            self.show(Mode::Prompt(0));
            return false;
        };
        match external_editor::Edit::prepare(
            &self.draft.system_prompt,
            "system-prompt.md",
            Some(&command),
            "",
        ) {
            Ok(edit) => {
                self.external = External::Ready(Box::new(edit));
                true
            }
            Err(error) => {
                self.error = Some(format!("External editor failed: {error}"));
                false
            }
        }
    }

    /// The editor's result for the draft's prompt. An editor ends a saved
    /// file with a newline, which is dropped unless the prompt had one; a
    /// byte order mark is dropped too. A prompt over the limit is refused
    /// by its size and leaves the draft as it was.
    fn take_edited_prompt(&mut self, result: Result<String, external_editor::Error>) {
        self.external = External::Idle;
        let text = match result {
            Ok(text) => text,
            Err(external_editor::Error::TextTooLong(_)) => {
                let refused = PromptTooLarge {
                    bytes: PROMPT_READ_LIMIT,
                    more: true,
                };
                self.error = Some(refused.to_string());
                return;
            }
            Err(error) => {
                self.error = Some(format!("External editor failed: {error}"));
                return;
            }
        };
        let text = text.strip_prefix('\u{feff}').unwrap_or(&text);
        let text = match self.draft.system_prompt.ends_with('\n') {
            true => text,
            false => text
                .strip_suffix("\r\n")
                .or_else(|| text.strip_suffix('\n'))
                .unwrap_or(text),
        };
        if text == self.draft.system_prompt {
            return;
        }
        if let Err(refused) = PromptTooLarge::check(text) {
            self.error = Some(refused.to_string());
            return;
        }
        let mut candidate = self.draft.clone();
        candidate.system_prompt = text.to_owned();
        match self.session.validate(&candidate) {
            Ok(()) => self.draft = candidate,
            Err(error) => self.error = Some(error),
        }
    }

    /// A key in the read-only view, which scrolls by line or page.
    pub(super) fn prompt_key(&mut self, key: KeyEvent) {
        let Mode::Prompt(first) = &mut self.mode else {
            return;
        };
        let last = self.draft.system_prompt.lines().count().saturating_sub(1);
        *first = match key.code {
            KeyCode::Up | KeyCode::Char('k') => first.saturating_sub(1),
            KeyCode::Down | KeyCode::Char('j') => *first + 1,
            KeyCode::PageUp => first.saturating_sub(PAGE_LINES),
            KeyCode::PageDown => *first + PAGE_LINES,
            KeyCode::Home => 0,
            KeyCode::End => last,
            _ => *first,
        }
        .min(last);
    }

    /// The read-only view from line `first` of the prompt.
    pub(super) fn prompt_rows(
        &self,
        rows: &mut Vec<Line<'static>>,
        first: usize,
        (width, height): (u16, u16),
        accent: Style,
        muted: Style,
    ) {
        push_text(rows, TITLE, " ", width, accent);
        rows.push(Line::raw(""));
        push_text(rows, LONG_PROMPT_HINT, " ", width, muted);
        rows.push(Line::raw(""));
        // Room for the position, a blank row, the controls, the bottom
        // padding and any error.
        let room = usize::from(height)
            .saturating_sub(rows.len() + 4 + error_height(self.error.as_deref(), width, muted))
            .max(1);
        let mut body = Vec::new();
        for line in self.draft.system_prompt.lines().skip(first) {
            if body.len() >= room {
                break;
            }
            match line {
                "" => body.push(Line::raw("")),
                line => push_text(&mut body, line, " ", width, Style::default()),
            }
        }
        body.truncate(room);
        rows.extend(body);
        let total = self.draft.system_prompt.lines().count();
        rows.push(Line::styled(
            format!("   line {} of {total}", (first + 1).min(total)),
            muted,
        ));
        rows.push(Line::raw(""));
        rows.push(hint(&[("↑↓", "scroll"), ("escape/ctrl+c", "back")], muted));
    }
}

impl crate::app::App {
    /// Enter on a prompt too long for the inline editor: the external
    /// editor `external_editor` in settings, `VISUAL` or `EDITOR` names,
    /// or the read-only view without one.
    pub(in crate::app) fn edit_long_prompt(&mut self) {
        let saved = match (&self.paths, &self.settings_source) {
            (Some(paths), Some(source)) => source.external_editor(paths),
            _ => Ok(None),
        };
        let Some(modal) = &mut self.settings else {
            return;
        };
        match saved {
            Ok(saved) => {
                let editor = configured_editor(saved, |name| std::env::var(name).ok());
                if modal.open_long_prompt(editor) {
                    self.input.edit_external = true;
                }
            }
            Err(error) => modal.error = Some(error),
        }
    }

    /// The custom prompt's prepared edit, which the terminal now runs.
    pub(in crate::app) fn take_prompt_edit(&mut self) -> Option<external_editor::Edit> {
        let modal = self.settings.as_mut()?;
        let External::Ready(edit) = std::mem::replace(&mut modal.external, External::Running)
        else {
            modal.external = External::Idle;
            return None;
        };
        Some(*edit)
    }

    /// The external editor is editing the custom prompt.
    pub(in crate::app) fn edits_prompt(&self) -> bool {
        self.settings
            .as_ref()
            .is_some_and(|modal| matches!(modal.external, External::Running))
    }

    /// The external editor's result for the custom prompt.
    pub(in crate::app) fn finish_prompt_edit(
        &mut self,
        result: Result<String, external_editor::Error>,
    ) {
        if let Some(modal) = &mut self.settings {
            modal.take_edited_prompt(result);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app::settings::{Effect, MainRow, tests::fixture};
    use crossterm::event::KeyModifiers;

    fn key(code: KeyCode) -> KeyEvent {
        KeyEvent::new(code, KeyModifiers::NONE)
    }

    fn long_prompt(lines: usize) -> String {
        (1..=lines)
            .map(|line| format!("Rule {line}: {}\n", "keep each change small. ".repeat(4)))
            .collect()
    }

    fn text(rows: &[Line<'_>]) -> Vec<String> {
        rows.iter().map(ToString::to_string).collect()
    }

    #[test]
    fn the_editor_is_the_saved_one_then_visual_then_editor_and_never_a_default() {
        let environment = |values: &'static [(&'static str, &'static str)]| {
            move |name: &str| {
                values
                    .iter()
                    .find(|(key, _)| *key == name)
                    .map(|(_, value)| (*value).to_owned())
            }
        };
        assert_eq!(configured_editor(None, environment(&[])), None);
        assert_eq!(
            configured_editor(None, environment(&[("VISUAL", " "), ("EDITOR", "")])),
            None
        );
        assert_eq!(
            configured_editor(None, environment(&[("EDITOR", "vim")])).as_deref(),
            Some("vim")
        );
        assert_eq!(
            configured_editor(
                None,
                environment(&[("VISUAL", "code -w"), ("EDITOR", "vim")])
            )
            .as_deref(),
            Some("code -w")
        );
        assert_eq!(
            configured_editor(Some("hx".into()), environment(&[("VISUAL", "code -w")])).as_deref(),
            Some("hx")
        );
    }

    /// Up to 64 KiB, Enter edits the prompt inline. Past that, Enter asks
    /// the terminal for the external editor, and the row keeps its count.
    #[test]
    fn enter_edits_a_prompt_inline_up_to_64_kib_and_externally_past_it() {
        let (_, mut modal) = fixture(false);
        modal.draft.system_prompt = "x".repeat(INLINE_PROMPT_BYTES);
        modal.selected = modal.main_index(MainRow::Prompt);
        assert_eq!(modal.key(key(KeyCode::Enter)), Effect::Stay);
        assert!(matches!(modal.mode, Mode::Edit(_)));
        modal.key(key(KeyCode::Esc));

        modal.draft.system_prompt.push('y');
        modal.selected = modal.main_index(MainRow::Prompt);
        assert_eq!(modal.key(key(KeyCode::Enter)), Effect::EditPrompt);
        assert!(matches!(modal.mode, Mode::Main));
        let rows = text(&modal.rows(100, 40, Style::default(), Style::default()).0);
        assert!(
            rows.iter()
                .any(|row| row.contains("System prompt additions")
                    && row.ends_with(" 65537 characters")),
            "{rows:?}"
        );
    }

    /// Without an editor the prompt shows read-only with how to edit it,
    /// scrolls by line and page within its lines, and Escape goes back to
    /// its row.
    #[test]
    fn without_an_editor_a_long_prompt_shows_read_only_and_scrolls() {
        let (_, mut modal) = fixture(false);
        modal.draft.system_prompt = long_prompt(800);
        assert!(modal.long_prompt());
        modal.selected = modal.main_index(MainRow::Prompt);
        assert!(!modal.open_long_prompt(None));
        let rows = text(&modal.rows(120, 24, Style::default(), Style::default()).0);
        assert_eq!(rows[1], " System prompt additions");
        assert_eq!(
            rows[3],
            " Edit prompts over 64 KiB with an external editor (Ctrl+G settings) or quip \
             settings update --system-prompt-stdin."
        );
        assert!(
            rows[5].starts_with(" Rule 1: keep each change small."),
            "{rows:?}"
        );
        assert!(rows.len() <= 24, "{}", rows.len());
        assert!(rows.contains(&"   line 1 of 800".to_owned()), "{rows:?}");
        assert_eq!(rows[rows.len() - 2], " ↑↓ scroll  escape/ctrl+c back");

        modal.key(key(KeyCode::Down));
        modal.key(key(KeyCode::PageDown));
        let rows = text(&modal.rows(120, 24, Style::default(), Style::default()).0);
        assert!(rows[5].starts_with(" Rule 12: "), "{rows:?}");
        assert!(rows.contains(&"   line 12 of 800".to_owned()));
        modal.key(key(KeyCode::End));
        modal.key(key(KeyCode::Down));
        assert!(matches!(modal.mode, Mode::Prompt(799)));
        modal.key(key(KeyCode::Home));
        modal.key(key(KeyCode::Up));
        assert!(matches!(modal.mode, Mode::Prompt(0)));

        assert_eq!(modal.key(key(KeyCode::Esc)), Effect::Stay);
        assert!(matches!(modal.mode, Mode::Main));
        assert_eq!(modal.selected, modal.main_index(MainRow::Prompt));
    }

    /// The edited file replaces the draft's prompt without the newline the
    /// editor added; a prompt over 1 MiB is refused by its size, and one
    /// longer than the file is read by the size counted, the draft kept.
    #[test]
    fn an_edited_prompt_replaces_the_draft_and_an_oversized_one_is_refused_by_size() {
        let (_, mut modal) = fixture(false);
        let original = "x".repeat(INLINE_PROMPT_BYTES + 1);
        modal.draft.system_prompt = original.clone();
        let edit = |modal: &mut Modal, result| {
            modal.external = External::Running;
            modal.take_edited_prompt(result);
            assert!(matches!(modal.external, External::Idle));
        };

        edit(&mut modal, Ok(format!("\u{feff}{original}y\n")));
        assert_eq!(modal.draft.system_prompt, format!("{original}y"));
        assert_eq!(modal.error, None);

        let largest = "z".repeat(MAX_SYSTEM_PROMPT_BYTES);
        edit(&mut modal, Ok(format!("{largest}\r\n")));
        assert!(modal.draft.system_prompt == largest);

        edit(&mut modal, Ok(format!("{largest}!\n")));
        assert_eq!(
            modal.error.as_deref(),
            Some("The custom prompt is 1,048,577 bytes; the limit is 1,048,576 bytes (1 MiB).")
        );
        assert!(modal.draft.system_prompt == largest);

        edit(
            &mut modal,
            Err(external_editor::Error::TextTooLong(PROMPT_READ_LIMIT)),
        );
        assert_eq!(
            modal.error.as_deref(),
            Some(
                "The custom prompt is more than 8,388,608 bytes; the limit is 1,048,576 bytes \
                 (1 MiB)."
            )
        );
        assert!(modal.draft.system_prompt == largest);

        // A prompt that ended with a newline keeps the editor's.
        modal.draft.system_prompt = format!("{original}\n");
        edit(&mut modal, Ok(format!("{original}\nmore\n")));
        assert_eq!(modal.draft.system_prompt, format!("{original}\nmore\n"));
    }

    /// With an editor configured, Enter writes the prompt to a private file
    /// and hands the terminal over; the editor's result lands in the draft.
    #[test]
    fn a_configured_editor_receives_the_prompt_and_returns_the_draft() {
        let (_, mut modal) = fixture(false);
        let prompt = long_prompt(800);
        modal.draft.system_prompt = prompt.clone();
        assert!(modal.open_long_prompt(Some("an-editor --wait".into())));
        let mut app = crate::app::App {
            settings: Some(modal),
            ..crate::app::App::default()
        };
        let edit = app.take_prompt_edit().expect("the prepared edit");
        assert!(app.edits_prompt());
        assert_eq!(edit.program(), "an-editor");
        app.finish_prompt_edit(Ok(format!("{prompt}Rule 801.\n")));
        assert!(!app.edits_prompt());
        let modal = app.settings.as_ref().unwrap();
        assert_eq!(modal.draft.system_prompt, format!("{prompt}Rule 801.\n"));
        assert!(app.take_prompt_edit().is_none());
    }
}
