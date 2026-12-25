//! Fullscreen mouse gestures in the prompt editor, as Codex's composer takes them.
//!
//! A left click moves the cursor to the grapheme drawn under the pointer, a drag selects from
//! the press, and a double or triple click selects a word or the logical line, a drag after
//! either extending by words or lines. Releasing the button copies the selection while
//! `[ui] copy_on_select` is on, and the selection stays so the next key replaces it. A right
//! click copies it too.

use super::{CLICK_INTERVAL, CopySource, Unit, word_bytes};
use crate::{app::App, editor::Hit, network::Action};
use crossterm::event::{KeyModifiers, MouseButton, MouseEvent, MouseEventKind};
use ratatui::layout::{Position, Rect};
use std::{ops::Range, time::Instant};
use tokio::sync::mpsc;

/// Where the last fullscreen frame drew the editor's text, and the size of the view it drew.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(in crate::app) struct ComposerArea {
    /// The screen cells of the text rows across the whole width, the padding included: a
    /// click there lands on the nearest text.
    pub area: Rect,
    /// The screen column where the text starts, after the left padding.
    pub text_x: u16,
    /// The view's wrap width and row limit, and whether a column after the width holds the
    /// cursor.
    pub size: (u16, u16, bool),
    /// The dock row of the first text row and the selected cells, which the frame reverses.
    pub selected: Vec<(u16, Range<u16>)>,
}

/// A press in the editor and the clicks before it.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(in crate::app) struct ComposerPointer {
    /// The left button went down in the editor and has not come up.
    pub(super) pressed: bool,
    unit: Unit,
    /// The word or line a double or triple click selected, which a drag keeps selected.
    initial: Option<Range<usize>>,
    /// The last press: when, how many clicks, and the word under it.
    clicks: Option<(Instant, u8, Range<usize>)>,
}

impl ComposerPointer {
    /// Count a press on `word`, as the transcript counts them: presses on the same word
    /// within the interval count one to three, then start over.
    fn count(&mut self, word: Option<Range<usize>>, now: Instant) -> u8 {
        let count = match (&word, &self.clicks) {
            (Some(word), Some((at, count, previous)))
                if now.saturating_duration_since(*at) <= CLICK_INTERVAL && previous == word =>
            {
                count % 3 + 1
            }
            _ => 1,
        };
        self.clicks = word.map(|word| (now, count, word));
        count
    }

    /// End a press without forgetting the clicks.
    pub(in crate::app) fn release(&mut self) {
        self.pressed = false;
    }
}

/// The logical line around byte `at` of `text`, with its newline.
fn line_at(text: &str, at: usize) -> Range<usize> {
    let start = text[..at].rfind('\n').map_or(0, |index| index + 1);
    let end = text[at..]
        .find('\n')
        .map_or(text.len(), |index| at + index + 1);
    start..end
}

/// The word around byte `at` of `text`, joined across the transcript's word characters.
fn word_around(text: &str, at: usize) -> Option<Range<usize>> {
    let line = line_at(text, at);
    let content = text[line.clone()].trim_end_matches('\n');
    if at >= line.start + content.len() {
        return None;
    }
    word_bytes(content, at - line.start).map(|word| line.start + word.start..line.start + word.end)
}

impl App {
    /// The editor's part of `mouse()`: presses, drags and releases that start in its text,
    /// and a right click there. Returns `None` for events it leaves to the transcript, and
    /// otherwise whether to redraw.
    pub(in crate::app) fn composer_mouse(
        &mut self,
        mouse: MouseEvent,
        actions: &mpsc::Sender<Action>,
    ) -> Option<bool> {
        if !self.fullscreen {
            return None;
        }
        let composer = self.view.composer.clone();
        let inside = composer.as_ref().is_some_and(|composer| {
            composer
                .area
                .contains(Position::new(mouse.column, mouse.row))
        });
        match mouse.kind {
            MouseEventKind::Down(MouseButton::Left) if inside => {
                let composer = composer?;
                // Codex takes a plain press only; a Shift+click in the editor does nothing.
                if mouse.modifiers != KeyModifiers::NONE {
                    return Some(false);
                }
                // A press here ends the transcript's selection, and the completion menu,
                // which was for the text before the cursor's old place.
                self.selection.clear();
                self.input.menu.close();
                let hit = self.composer_hit(&composer, mouse, false);
                let text = self.editor.text();
                let word = (!hit.past_end)
                    .then(|| word_around(text, hit.byte))
                    .flatten();
                let line = line_at(text, hit.byte);
                let count = self.composer_pointer.count(word.clone(), Instant::now());
                let range = match (count, word) {
                    (2, Some(word)) => Some((Unit::Word, word)),
                    (3, Some(_)) => Some((Unit::Line, line)),
                    _ => None,
                };
                let pointer = &mut self.composer_pointer;
                pointer.pressed = true;
                pointer.unit = range.as_ref().map_or(Unit::Char, |range| range.0);
                pointer.initial = range.as_ref().map(|range| range.1.clone());
                if let Some((_, range)) = range {
                    self.editor.select(range.start, range.end);
                }
                Some(true)
            }
            MouseEventKind::Drag(MouseButton::Left) if self.composer_pointer.pressed => {
                let composer = composer?;
                self.composer_pointer.clicks = None;
                self.input.menu.close();
                let hit = self.composer_hit(&composer, mouse, true);
                if let Some(initial) = self.composer_pointer.initial.clone() {
                    let text = self.editor.text();
                    let range = match self.composer_pointer.unit {
                        Unit::Word => word_around(text, hit.byte),
                        _ => Some(line_at(text, hit.byte)),
                    }
                    .unwrap_or(hit.byte..hit.byte);
                    if range.start < initial.start {
                        self.editor.select(initial.end, range.start);
                    } else {
                        self.editor
                            .select(initial.start, range.end.max(initial.end));
                    }
                }
                Some(true)
            }
            MouseEventKind::Up(MouseButton::Left) if self.composer_pointer.pressed => {
                self.composer_pointer.pressed = false;
                // Codex copies an editor selection on release too, and keeps it so the next
                // key replaces it.
                if self.preferences.ui.copy_on_select
                    && let Some(text) = self.editor.selected_text().map(str::to_owned)
                {
                    self.copy_text(
                        text,
                        self.draft_selection().map(CopySource::Release),
                        actions,
                    );
                }
                Some(true)
            }
            MouseEventKind::Down(MouseButton::Right) if inside => {
                let text = self.editor.selected_text()?.to_owned();
                self.copy_text(text, Some(CopySource::Composer), actions);
                Some(true)
            }
            _ => None,
        }
    }

    /// Move the editor's cursor to the cell under `mouse`, held to the row above or below the
    /// text for a drag past it.
    fn composer_hit(&mut self, composer: &ComposerArea, mouse: MouseEvent, extend: bool) -> Hit {
        let area = composer.area;
        let row = (i32::from(mouse.row) - i32::from(area.y)).clamp(-1, i32::from(area.height));
        let column = mouse.column.saturating_sub(composer.text_x);
        self.editor.click(composer.size, row, column, extend)
    }
}

#[cfg(test)]
mod tests;
