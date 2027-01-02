//! The System prompt additions row for a prompt longer than the inline
//! editor takes. Enter opens it in the configured external editor, or,
//! with none configured, shows it read-only with how to edit it.

use super::{Modal, Mode, error_height, hint, padded_text, push_text};
use crate::{editor::MAX_INPUT_BYTES, external_editor, transcript::safe_text_whole};
use crossterm::event::{KeyCode, KeyEvent};
use quip_types::{MAX_SYSTEM_PROMPT_BYTES, PromptTooLarge};
use ratatui::{style::Style, text::Line};
use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;

/// The longest prompt the panel edits inline. A longer one, up to
/// [`MAX_SYSTEM_PROMPT_BYTES`], is edited in an external editor.
const INLINE_PROMPT_BYTES: usize = 64 * 1024;

/// How much of the edited file is read before a prompt is refused as
/// longer still: as much as a settings document holds, so a prompt short
/// of that is refused by its exact size.
pub(in crate::app) const PROMPT_READ_LIMIT: usize = 8 * MAX_SYSTEM_PROMPT_BYTES;

const TITLE: &str = "System prompt additions";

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

/// The read-only view of the prompt. It scrolls by row, so a paragraph
/// longer than the screen can be read to its end, and wraps the prompt
/// again only when the width changes, since a 1 MiB prompt takes a while.
pub(super) struct View {
    heading: Option<(&'static str, String)>,
    /// The prompt, terminal-safe.
    text: String,
    /// How many lines the prompt has.
    lines: usize,
    /// The width `rows` are wrapped to; 0 before the view is first drawn.
    width: u16,
    rows: Vec<Row>,
    /// The first row shown.
    first: usize,
    /// How many rows of the prompt the view last showed. A page scrolls
    /// by this many.
    room: usize,
}

/// One row of the view: its bytes in [`View::text`] and the line, from 0,
/// that it belongs to.
struct Row {
    start: usize,
    end: usize,
    line: usize,
}

impl View {
    pub(super) fn inspection(text: &str, title: &'static str, note: String) -> Self {
        Self {
            heading: Some((title, note)),
            ..Self::new(text)
        }
    }

    fn new(prompt: &str) -> Self {
        let text = safe_text_whole(prompt);
        Self {
            heading: None,
            lines: text.lines().count(),
            text,
            width: 0,
            rows: Vec::new(),
            first: 0,
            room: 0,
        }
    }

    pub(super) fn step(&mut self, down: bool) {
        self.first = if down {
            self.first.saturating_add(1)
        } else {
            self.first.saturating_sub(1)
        };
        if self.width > 0 {
            self.first = self.first.min(self.last_first());
        }
    }

    /// The first row of the last page, which the end shows full.
    fn last_first(&self) -> usize {
        self.rows.len().saturating_sub(self.room)
    }

    /// Wraps the prompt to `width` as the panel wraps its text, each row
    /// one column in, and keeps the text that was at the top in view.
    fn wrap(&mut self, width: u16) {
        let top = self.rows.get(self.first).map_or(0, |row| row.start);
        let columns = usize::from(width).saturating_sub(2).max(1);
        self.rows.clear();
        let mut offset = 0;
        for (line, piece) in self.text.split_inclusive('\n').enumerate() {
            let content = piece.strip_suffix('\n').unwrap_or(piece);
            let mut start = offset;
            let mut used = 0;
            for (index, grapheme) in content.grapheme_indices(true) {
                let width = grapheme.width();
                if used + width > columns && used > 0 {
                    self.rows.push(Row {
                        start,
                        end: offset + index,
                        line,
                    });
                    start = offset + index;
                    used = 0;
                }
                used += width;
            }
            self.rows.push(Row {
                start,
                end: offset + content.len(),
                line,
            });
            offset += piece.len();
        }
        self.width = width;
        self.first = self
            .rows
            .partition_point(|row| row.start <= top)
            .saturating_sub(1);
    }
}

/// What a paste says when the custom prompt would outgrow the panel's
/// editor: the prompt's size as far as the editor counts, as a longer
/// prompt is refused anywhere else.
pub(super) fn past_the_editor() -> String {
    PromptTooLarge {
        bytes: MAX_INPUT_BYTES,
        more: true,
    }
    .to_string()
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
        // This path prepares its own file before App takes the edit.
        if crate::terminal::markers::marked(&self.draft.system_prompt) {
            self.error = Some("Cannot open secret input in the external editor.".into());
            return false;
        }
        let Some(command) = editor else {
            let view = View::new(&self.draft.system_prompt);
            self.show(Mode::Prompt(Box::new(view)));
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
            Ok(()) => self.refresh_labels(|panel| panel.draft = candidate),
            Err(error) => self.error = Some(error),
        }
    }

    /// A key in the read-only view, which scrolls by row or page. Before
    /// the view is first drawn its rows are unknown, so drawing it keeps
    /// the first row in range.
    pub(super) fn prompt_key(&mut self, key: KeyEvent, action: Option<crate::keymap::Action>) {
        let Mode::Prompt(view) = &mut self.mode else {
            return;
        };
        let first = view.first;
        let page = view.room.max(1);
        use crate::keymap::Action::{TuiSelectPageDown, TuiSelectPageUp};
        view.first = match (action, key.code) {
            (Some(TuiSelectPageUp), _) => first.saturating_sub(page),
            (Some(TuiSelectPageDown), _) => first.saturating_add(page),
            (None, KeyCode::Char(ch @ ('j' | 'k'))) if key.modifiers.is_empty() => {
                return view.step(ch == 'j');
            }
            (None, KeyCode::Home) if key.modifiers.is_empty() => 0,
            (None, KeyCode::End) if key.modifiers.is_empty() => usize::MAX,
            _ => first,
        };
        if view.width > 0 {
            view.first = view.first.min(view.last_first());
        }
    }

    /// The read-only view from its first row, followed by the line that
    /// row belongs to.
    pub(super) fn prompt_rows(
        &mut self,
        rows: &mut Vec<Line<'static>>,
        (width, height): (u16, u16),
        accent: Style,
        muted: Style,
        keys: &crate::keymap::Keymap,
    ) {
        let error = error_height(self.error.as_deref(), width, muted);
        let Mode::Prompt(view) = &mut self.mode else {
            return;
        };
        let (title, note) = view
            .heading
            .as_ref()
            .map_or((TITLE, None), |(title, note)| (*title, Some(note)));
        push_text(rows, title, " ", width, accent);
        rows.push(Line::raw(""));
        let description = if self.remote_host.is_some() {
            "Read-only here. Edit long prompts with /settings on the remote host.".to_string()
        } else {
            format!(
                "Edit prompts over 64 KiB with an external editor \
             ({} settings) or quip settings update --system-prompt-stdin.",
                keys.display(crate::keymap::Action::AppEditorExternal),
            )
        };
        push_text(rows, note.unwrap_or(&description), " ", width, muted);
        rows.push(Line::raw(""));
        // Room for the position, a blank row, the controls, the bottom
        // padding and any error.
        view.room = usize::from(height)
            .saturating_sub(rows.len() + 4 + error)
            .max(1);
        if view.width != width {
            view.wrap(width);
        }
        view.first = view.first.min(view.last_first());
        for row in view.rows.iter().skip(view.first).take(view.room) {
            rows.push(match &view.text[row.start..row.end] {
                "" => Line::raw(""),
                text => padded_text(format!(" {text}"), Style::default()),
            });
        }
        let line = view.rows.get(view.first).map_or(0, |row| row.line + 1);
        rows.push(Line::styled(
            format!("   line {line} of {}", view.lines),
            muted,
        ));
        rows.push(Line::raw(""));
        rows.push(hint(
            &[
                (&keys.navigation(), "scroll"),
                (keys.text(crate::keymap::Action::TuiSelectCancel), "back"),
            ],
            muted,
        ));
    }
}

impl crate::app::App {
    /// Enter on a prompt too long for the inline editor: the external
    /// editor `external_editor` in settings, `VISUAL` or `EDITOR` names,
    /// or the read-only view without one.
    pub(in crate::app) fn edit_long_prompt(&mut self) {
        if let Some(modal) = &mut self.settings
            && modal.remote_host.is_some()
        {
            modal.open_long_prompt(None);
            return;
        }
        #[cfg(any(test, feature = "native-secrets"))]
        if self.protected.reader {
            if let Some(modal) = &mut self.settings {
                modal.open_long_prompt(None);
            }
            return;
        }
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

    pub(in crate::app) fn discard_prompt_edit(&mut self) {
        if let Some(modal) = &mut self.settings
            && matches!(modal.external, External::Running)
        {
            modal.external = External::Idle;
            modal.error = Some("Secret input discarded.".into());
        }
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
    use crate::app::{
        App,
        settings::{Effect, MainRow, tests::fixture},
    };
    use crossterm::event::KeyModifiers;
    use quip_runtime::RuntimePaths;
    use std::sync::Arc;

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

    #[test]
    fn returning_a_prompt_edit_keeps_the_filtered_row_selected() {
        let (_, mut modal) = fixture(false);
        modal.paste("d");
        let previous = modal.main_index(MainRow::Prompt);
        modal.selected = previous;
        modal.external = External::Running;
        modal.take_edited_prompt(Ok("New instructions".into()));
        assert_eq!(modal.draft.system_prompt, "New instructions");
        assert_ne!(modal.selected, previous);
        assert_eq!(modal.main_rows()[modal.selected], MainRow::Prompt);
    }

    #[test]
    fn long_prompts_reject_markers_before_file_creation_and_on_return() {
        let (_, mut modal) = fixture(false);
        modal.draft.system_prompt = "x".repeat(INLINE_PROMPT_BYTES);
        modal.draft.system_prompt.push_str(" secret`FIXTURE`");
        assert!(!modal.open_long_prompt(Some("an-editor".into())));
        assert!(matches!(modal.external, External::Idle));
        assert!(!modal.error.as_deref().unwrap().contains("FIXTURE"));
        modal.draft.system_prompt = "unchanged".into();
        modal.external = External::Running;
        let mut app = App {
            settings: Some(modal),
            ..App::default()
        };
        app.finish_external_edit(Ok("/secret FIXTURE".into()));
        assert!(!app.edits_prompt());
        assert_eq!(
            app.settings.as_ref().unwrap().draft.system_prompt,
            "unchanged"
        );
        assert!(app.public_input.blocked);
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

    /// The read-only view's first row.
    fn first(modal: &Modal) -> usize {
        match &modal.mode {
            Mode::Prompt(view) => view.first,
            _ => panic!("the read-only view is not open"),
        }
    }

    /// The 64 KiB bound decides what Enter opens: a shorter prompt opens in
    /// the panel's editor, where a paste can take it past 64 KiB. A paste
    /// the editor cannot hold is refused by the prompt's size, as a longer
    /// prompt is anywhere else, and the edit keeps its text.
    #[test]
    fn a_paste_the_editor_cannot_hold_is_refused_by_the_prompt_size() {
        let (_, mut modal) = fixture(false);
        modal.draft.system_prompt = "x".repeat(10 * 1024);
        modal.selected = modal.main_index(MainRow::Prompt);
        assert_eq!(modal.key(key(KeyCode::Enter)), Effect::Stay);
        assert!(matches!(modal.mode, Mode::Edit(_)));
        modal.paste(&"y".repeat(900 * 1024));
        assert_eq!(modal.error, None);
        modal.paste(&"z".repeat(4 * 1024 * 1024));
        assert_eq!(
            modal.error.as_deref(),
            Some(
                "The custom prompt is more than 4,194,304 bytes; the limit is 1,048,576 bytes \
                 (1 MiB)."
            )
        );
        assert!(matches!(modal.mode, Mode::Edit(_)));
        modal.key(key(KeyCode::Enter));
        assert!(matches!(modal.mode, Mode::Main));
        assert!(
            modal.draft.system_prompt
                == format!("{}{}", "x".repeat(10 * 1024), "y".repeat(900 * 1024))
        );
    }

    /// Without an editor the prompt shows read-only with how to edit it,
    /// scrolls by row and by page, stops with the last page full, and
    /// Escape goes back to its row.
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
        assert_eq!(rows.len(), 24);
        assert!(rows[19].starts_with(" Rule 15: "), "{rows:?}");
        assert_eq!(rows[20], "   line 1 of 800");
        assert_eq!(rows[rows.len() - 2], " ↑↓ scroll  escape/ctrl+c back");

        // A page is the 15 rows the view shows.
        modal.key(key(KeyCode::Down));
        modal.key(key(KeyCode::PageDown));
        let rows = text(&modal.rows(120, 24, Style::default(), Style::default()).0);
        assert!(rows[5].starts_with(" Rule 17: "), "{rows:?}");
        assert_eq!(rows[20], "   line 17 of 800");
        modal.key(key(KeyCode::End));
        modal.key(key(KeyCode::Down));
        modal.key(key(KeyCode::PageDown));
        assert_eq!(first(&modal), 785);
        let rows = text(&modal.rows(120, 24, Style::default(), Style::default()).0);
        assert!(rows[19].starts_with(" Rule 800: "), "{rows:?}");
        modal.key(key(KeyCode::Home));
        modal.key(key(KeyCode::Up));
        modal.key(key(KeyCode::PageUp));
        assert_eq!(first(&modal), 0);

        assert_eq!(modal.key(key(KeyCode::Esc)), Effect::Stay);
        assert!(matches!(modal.mode, Mode::Main));
        assert_eq!(modal.selected, modal.main_index(MainRow::Prompt));
    }

    /// A prompt written as one paragraph wraps to far more rows than the
    /// screen holds. The view scrolls through them to the last word and
    /// shows the paragraph whole, terminal-safe and not cut short.
    #[test]
    fn a_paragraph_longer_than_the_screen_scrolls_to_its_last_word() {
        let (_, mut modal) = fixture(false);
        let mut paragraph = String::from("FIRST\t\u{1b}[31mred\u{1b}[0m ");
        paragraph.push_str(&"keep each change small and say why. ".repeat(2_000));
        paragraph.push_str("ENDMARKER");
        modal.draft.system_prompt = paragraph;
        assert!(modal.long_prompt());
        assert!(!modal.open_long_prompt(None));
        let draw =
            |modal: &mut Modal| text(&modal.rows(120, 24, Style::default(), Style::default()).0);
        let rows = draw(&mut modal);
        assert!(rows[5].starts_with(" FIRST    red keep each"), "{rows:?}");
        assert_eq!(rows[20], "   line 1 of 1");

        let mut pages = 0;
        let rows = loop {
            let rows = draw(&mut modal);
            if rows.iter().any(|row| row.contains("ENDMARKER")) {
                break rows;
            }
            modal.key(key(KeyCode::PageDown));
            pages += 1;
            assert!(pages < 100, "the end is never shown");
        };
        assert!(pages > 30, "{pages}");
        assert!(rows[19].ends_with("ENDMARKER"), "{rows:?}");
        assert_eq!(rows[20], "   line 1 of 1");
        let last = first(&modal);
        modal.key(key(KeyCode::Up));
        assert!(!draw(&mut modal).iter().any(|row| row.contains("ENDMARKER")));
        modal.key(key(KeyCode::End));
        assert_eq!(first(&modal), last);
        modal.key(key(KeyCode::Home));
        assert!(draw(&mut modal)[5].starts_with(" FIRST"));

        let Mode::Prompt(view) = &modal.mode else {
            unreachable!()
        };
        let shown: String = view
            .rows
            .iter()
            .map(|row| &view.text[row.start..row.end])
            .collect();
        assert_eq!(shown, safe_text_whole(&modal.draft.system_prompt));
        assert!(shown.starts_with("FIRST    red keep") && shown.ends_with("why. ENDMARKER"));
        assert!(view.rows.iter().all(|row| row.end - row.start <= 118));
    }

    /// The rows follow the panel's width, and the text at the top stays
    /// there when the width changes.
    #[test]
    fn a_new_width_wraps_the_prompt_again_and_keeps_its_top_line() {
        let (_, mut modal) = fixture(false);
        modal.draft.system_prompt = long_prompt(800);
        assert!(!modal.open_long_prompt(None));
        modal.rows(120, 24, Style::default(), Style::default());
        for _ in 0..99 {
            modal.key(key(KeyCode::Down));
        }
        let rows = text(&modal.rows(60, 24, Style::default(), Style::default()).0);
        let body = rows
            .iter()
            .position(|row| row.starts_with(" Rule "))
            .expect("the prompt's rows");
        assert!(rows[body].starts_with(" Rule 100: keep"), "{rows:?}");
        assert_eq!(
            rows[body + 1],
            " keep each change small. keep each change small. "
        );
        assert!(rows[body + 2].starts_with(" Rule 101: keep"), "{rows:?}");
        assert!(rows.contains(&"   line 100 of 800".to_owned()), "{rows:?}");
        assert_eq!(first(&modal), 198);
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

    /// A settings source whose `external_editor` names an editor.
    struct SavedEditor;

    impl crate::settings::Source for SavedEditor {
        fn open(&self, _: &RuntimePaths) -> Result<crate::settings::Snapshot, String> {
            Err("this source only names an editor".into())
        }

        fn external_editor(&self, _: &RuntimePaths) -> Result<Option<String>, String> {
            Ok(Some("an-editor --wait".into()))
        }
    }

    /// The terminal's editor handoff, step by step as its loop takes it:
    /// Enter on a prompt over 64 KiB asks for the editor the settings name,
    /// the terminal takes the prompt's private file and reads it up to the
    /// prompt's read limit, and the result lands in the draft, never in the
    /// chat's composer. A refused result stays in the panel. Afterwards the
    /// handoff is the composer's again.
    #[test]
    fn the_terminal_hands_a_long_prompt_to_the_editor_and_back_to_the_draft() {
        let (_, mut modal) = fixture(false);
        let prompt = long_prompt(800);
        modal.draft.system_prompt = prompt.clone();
        let mut app = App {
            settings: Some(modal),
            paths: Some(RuntimePaths::new("/quip-test-state", "/quip-test-config").unwrap()),
            settings_source: Some(Arc::new(SavedEditor)),
            ..App::default()
        };
        let (actions, _) = tokio::sync::mpsc::channel(1);
        let enter = |app: &mut App| {
            let modal = app.settings.as_mut().unwrap();
            modal.selected = modal.main_index(MainRow::Prompt);
            let effect = modal.key(key(KeyCode::Enter));
            assert_eq!(effect, Effect::EditPrompt);
            app.settings_effect(effect, &actions);
            assert!(std::mem::take(&mut app.input.edit_external));
            let edit = app.prepare_external_editor().expect("the prompt's edit");
            assert_eq!(edit.program(), "an-editor");
            assert_eq!(app.external_editor_limit(), PROMPT_READ_LIMIT);
        };

        enter(&mut app);
        app.finish_external_edit(Ok(format!("{prompt}Rule 801.\n")));
        let modal = app.settings.as_ref().unwrap();
        assert_eq!(modal.draft.system_prompt, format!("{prompt}Rule 801.\n"));
        assert_eq!(modal.error, None);
        assert_eq!(app.editor.text(), "");

        enter(&mut app);
        app.finish_external_edit(Err(external_editor::Error::TextTooLong(PROMPT_READ_LIMIT)));
        let modal = app.settings.as_ref().unwrap();
        assert_eq!(modal.draft.system_prompt, format!("{prompt}Rule 801.\n"));
        assert!(
            modal
                .error
                .as_deref()
                .is_some_and(|error| error.starts_with("The custom prompt is more than ")),
            "{:?}",
            modal.error
        );
        assert_eq!(app.editor.text(), "");

        assert!(app.take_prompt_edit().is_none());
        assert_eq!(app.external_editor_limit(), crate::editor::MAX_INPUT_BYTES);
        assert_eq!(
            app.prepare_external_editor().err().as_deref(),
            Some("Wait for the chat to open before launching an external editor.")
        );
    }
}
