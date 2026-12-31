//! Alt+O item focus (design 3.5, D11): the keyboard's way to show one more
//! level of one transcript item, as a click does, and the only one in
//! regular mode, which has no mouse.
//!
//! Alt+O focuses the newest item on screen: an activity, change, agent or
//! mail row, a tool box, a thinking run, a mail card, or a skill,
//! compaction or branch-summary card. The focused item takes the
//! `selectedBg` background. Up and Down move to the previous or next item,
//! and in fullscreen the view scrolls to keep the focused one shown. Alt+O
//! itself scrolls only when no row of the item is shown, so a view that
//! follows output keeps following it. Enter or Space shows one more level of
//! it, as a click does. Esc or Alt+O leaves, and neither aborts a turn. Any
//! other key, or a paste, leaves and is then handled as usual, so typed or
//! pasted text reaches the editor.
//!
//! In regular mode the rows above the rewind window are in scrollback,
//! where any change takes a full reprint, so focus starts on and moves among
//! only the items whose rows are all inside that window. An item that
//! output has since pushed above it keeps focus, and toggling it reprints
//! once: like Ctrl+O, the toggle first fetches the diffs it shows. Leaving
//! it, or moving off it, takes no reprint: the rows of it in scrollback keep
//! the highlight, as a live row there keeps its displayed time, until a full
//! reprint for another reason draws them again (design 3.13).

use super::{App, Screen, patches::Change};
use crate::keymap::Action::*;
use crate::{
    palette::role,
    transcript::{Drawn, Item},
};
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::{
    style::{Modifier, Style},
    text::Line,
};
use std::{
    hash::{DefaultHasher, Hash, Hasher},
    ops::Range,
};

/// Said when Alt+O finds no item to focus.
pub(super) const NOTHING_TO_INSPECT: &str = "No items to inspect on screen.";

/// The focused item, as last found among the drawn items.
#[derive(Clone, Debug)]
pub(super) struct Focus {
    pub(super) item: Item,
    /// The row the focused box can fold back into.
    from: Option<Item>,
    /// The item's first row, counted from the transcript's first, near
    /// which focus stays when the item is gone.
    row: usize,
    /// How the next fullscreen frame scrolls to show the item.
    reveal: Reveal,
}

/// How the next fullscreen frame scrolls to show the focused item.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Reveal {
    /// It leaves the view where it is: regular mode, or a frame after the
    /// one that showed the item.
    No,
    /// Only when no row of the item is shown, to its first row. Alt+O
    /// focuses an item on screen, often the newest one, of which a view
    /// that follows output may show only the tail; scrolling up to its
    /// first row would stop the view following output.
    Unseen,
    /// To its first row, and as much after it as fits: a move or a toggle.
    Start,
}

impl Reveal {
    /// `reveal`, in fullscreen; in regular mode, which does not scroll,
    /// none.
    fn when(fullscreen: bool, reveal: Self) -> Self {
        if fullscreen { reveal } else { Self::No }
    }
}

/// What regular mode's last draw gave the highlight, while it gave any.
#[derive(Debug, Default)]
pub(super) struct Printed {
    /// The terminal's width and height.
    size: (u16, u16),
    /// The document rows drawn with the highlight.
    rows: Vec<Range<usize>>,
    /// A hash of each document row as drawn, by which the next draw tells
    /// whether it changes any row in scrollback.
    hashes: Vec<u64>,
}

impl Focus {
    fn on(drawn: &Drawn<'_>, reveal: Reveal) -> Self {
        Self {
            item: drawn.region.item.clone(),
            from: drawn.region.from.clone(),
            row: drawn.covers.start,
            reveal,
        }
    }
}

impl App {
    /// Whether the transcript can take focus: the chat is shown with no
    /// dialog, modal, selector or search over it.
    pub(super) fn focus_allowed(&self) -> bool {
        self.screen == Screen::Chat
            && !self.switching
            && self.search.is_none()
            && self.settings.is_none()
            && !self.models.shown()
            && self.tree.is_none()
            && self.rename_dialog.is_none()
            && self.delete_dialog.is_none()
            && self.import_prompt.is_none()
            && self.directory_prompt.is_none()
    }

    /// Whether changing the rows `covers` of the transcript takes no full
    /// reprint: always in fullscreen, and in regular mode when they are all
    /// inside the rows the last draw left on the screen.
    fn in_window(&self, covers: &Range<usize>) -> bool {
        self.fullscreen || self.view.transcript.start + covers.start >= self.view.shown.start
    }

    /// Draw again what changed since the last frame, so the drawn items hold
    /// every key so far.
    pub(super) fn refresh_transcript(&mut self) {
        self.transcript.set_live(self.is_working() && !self.older);
        // Focus may rebuild the rows before the next frame. Include new
        // completion times in that layout and its viewport deadlines.
        if self.fullscreen {
            self.transcript
                .refresh_finish_labels(self.clock.now_ms(), 0, self.view.width);
        }
        self.transcript.refresh(self.view.width);
    }

    /// Alt+O: focus the newest item on screen. In fullscreen, when no item
    /// starts on screen, that is the newest above it, or else the first.
    pub(super) fn start_focus(&mut self) {
        self.input.menu.close();
        self.refresh_transcript();
        let bottom = self
            .view
            .shown
            .end
            .saturating_sub(self.view.transcript.start);
        let reveal = Reveal::when(self.fullscreen, Reveal::Unseen);
        let newest = self
            .transcript
            .drawn()
            .rev()
            .find(|drawn| self.in_window(&drawn.covers) && drawn.covers.start < bottom)
            .or_else(|| {
                self.transcript
                    .drawn()
                    .find(|drawn| self.in_window(&drawn.covers))
            })
            .map(|drawn| Focus::on(&drawn, reveal));
        match newest {
            Some(focus) => self.focus = Some(focus),
            None => self.status = NOTHING_TO_INSPECT.into(),
        }
    }

    /// A key while an item has focus. Returns whether focus took it. Any
    /// other key ends focus first, and the caller handles it as usual.
    pub(super) fn focus_key(&mut self, key: KeyEvent) -> bool {
        if !self.focus_allowed() || self.menu_shown() {
            self.focus = None;
            return false;
        }
        match self.keymap.first_match(
            &[
                AppItemsInspect,
                AppInterrupt,
                TuiSelectUp,
                TuiSelectDown,
                TuiSelectConfirm,
            ],
            &key,
        ) {
            Some(AppItemsInspect | AppInterrupt) => self.focus = None,
            Some(direction @ (TuiSelectUp | TuiSelectDown)) => {
                self.move_focus(direction == TuiSelectDown)
            }
            Some(TuiSelectConfirm) => self.toggle_focus(),
            None if key.code == KeyCode::Char(' ')
                && (key.modifiers - KeyModifiers::SHIFT).is_empty() =>
            {
                self.toggle_focus();
            }
            _ if self.keymap.matches(AppImagesView, &key) => return false,
            _ => {
                self.focus = None;
                return false;
            }
        }
        true
    }

    /// Move focus to the next item down or up, inside the window in regular
    /// mode. At either end it stays.
    fn move_focus(&mut self, down: bool) {
        self.refresh_transcript();
        let Some(current) = self.resolve_focus() else {
            return;
        };
        let reveal = Reveal::when(self.fullscreen, Reveal::Start);
        let mut items = self
            .transcript
            .drawn()
            .filter(|drawn| self.in_window(&drawn.covers));
        let next = if down {
            items.find(|drawn| drawn.covers.start > current.start)
        } else {
            items.rev().find(|drawn| drawn.covers.start < current.start)
        }
        .map(|drawn| Focus::on(&drawn, reveal));
        match next {
            Some(next) => self.focus = Some(next),
            None => {
                if let Some(focus) = &mut self.focus {
                    focus.reveal = reveal;
                }
            }
        }
    }

    /// Show one more level of the focused item, as a click on it does.
    fn toggle_focus(&mut self) {
        self.refresh_transcript();
        if self.resolve_focus().is_none() {
            return;
        }
        let Some(focus) = &mut self.focus else {
            return;
        };
        focus.reveal = Reveal::when(self.fullscreen, Reveal::Start);
        let item = focus.item.clone();
        if matches!(item, Item::Saved { .. }) {
            self.transcript.toggle(&item);
            return;
        }
        self.change_display(Change::Item(item));
    }

    /// Find the focused item among the drawn items and return the rows it
    /// covers, counted from the transcript's first. A row's box takes its
    /// place once a toggle opens it, and the row the box's last toggle
    /// returns to takes the box's. When the item is gone, focus moves to
    /// the drawn item nearest to where it was (inside the window, in
    /// regular mode), or ends when there is none. Nothing is allocated.
    fn resolve_focus(&mut self) -> Option<Range<usize>> {
        let focus = self.focus.as_ref()?;
        let transcript = &self.transcript;
        let found = transcript
            .drawn()
            .find(|drawn| drawn.region.item == focus.item)
            .or_else(|| {
                transcript
                    .drawn()
                    .find(|drawn| drawn.region.from.as_ref() == Some(&focus.item))
            })
            .or_else(|| {
                let from = focus.from.as_ref()?;
                transcript.drawn().find(|drawn| drawn.region.item == *from)
            })
            .or_else(|| {
                transcript
                    .drawn()
                    .filter(|drawn| self.in_window(&drawn.covers))
                    .min_by_key(|drawn| drawn.covers.start.abs_diff(focus.row))
            })
            .map(|drawn| (Focus::on(&drawn, focus.reveal), drawn.covers));
        match found {
            Some((found, covers)) => {
                self.focus = Some(found);
                Some(covers)
            }
            None => {
                self.focus = None;
                None
            }
        }
    }

    /// Record the focused item's rows for painting, including the document
    /// offset. Focus ends while the transcript cannot take it.
    pub(super) fn draw_focus(&mut self, count: usize, offset: usize) {
        self.view.focus = None;
        if self.fullscreen {
            self.printed = Printed::default();
        }
        if self.focus.is_none() {
            return;
        }
        if !self.focus_allowed() {
            self.focus = None;
            return;
        }
        let Some(covers) = self.resolve_focus() else {
            return;
        };
        let rows = (offset + covers.start).min(count)..(offset + covers.end).min(count);
        self.view.focus = Some(rows);
    }

    /// Regular mode, for a `size` terminal: give the rows of `document`
    /// (without the dock) that the last draw highlighted and left in
    /// scrollback the highlight again, so that focus leaving them or moving
    /// off them takes no full reprint, which would also clear the
    /// terminal's scrollback. They lose it when a row above the window
    /// changes, since that takes a full reprint anyway, or the terminal's
    /// size does. Then remember what this draw highlights.
    pub(super) fn hold_highlight(&mut self, document: &mut [Line<'static>], size: (u16, u16)) {
        let printed = std::mem::take(&mut self.printed);
        let above = self.view.shown.start;
        let mut rows: Vec<Range<usize>> = self.view.focus.iter().cloned().collect();
        let held: Vec<Range<usize>> = printed
            .rows
            .iter()
            .map(|rows| rows.start..rows.end.min(above))
            .filter(|rows| !rows.is_empty())
            .collect();
        if printed.size == size
            && !held.is_empty()
            && above <= document.len()
            && above <= printed.hashes.len()
        {
            let selected = role("selectedBg");
            let originals: Vec<Line<'static>> = held
                .iter()
                .flat_map(|rows| document[rows.clone()].iter().cloned())
                .collect();
            for row in held.iter().cloned().flatten() {
                select(&mut document[row], selected);
            }
            let unchanged = document[..above]
                .iter()
                .zip(&printed.hashes)
                .all(|(line, &hash)| digest(line) == hash);
            if unchanged {
                rows.extend(held);
            } else {
                for (row, line) in held.iter().cloned().flatten().zip(originals) {
                    document[row] = line;
                }
            }
        }
        if !rows.is_empty() {
            self.printed = Printed {
                size,
                rows,
                hashes: document.iter().map(digest).collect(),
            };
        }
    }

    /// Scroll a fullscreen view `height` rows tall to show the focused item
    /// when a key asked for it: its first row, and as much after it as fits
    /// above the last row, where the jump button sits while the view does
    /// not follow output. Alt+O asks only when no row of the item is shown.
    pub(super) fn reveal_focus(&mut self, height: usize) {
        let Some(focus) = self
            .focus
            .as_mut()
            .filter(|focus| focus.reveal != Reveal::No)
        else {
            return;
        };
        let reveal = std::mem::replace(&mut focus.reveal, Reveal::No);
        let Some(rows) = self.view.focus.clone() else {
            return;
        };
        let top = self.scroll.top();
        let shown = top..top + height.saturating_sub(usize::from(!self.scroll.following()));
        if reveal == Reveal::Unseen && rows.start < shown.end && rows.end > shown.start {
            return;
        }
        if rows.start < top {
            self.scroll.scroll_to(rows.start, false);
        } else if rows.end >= top + height {
            self.scroll
                .scroll_to((rows.end + 1).saturating_sub(height).min(rows.start), false);
        }
    }
}

/// A hash of `line` as drawn: its text and styles.
fn digest(line: &Line<'_>) -> u64 {
    let mut hasher = DefaultHasher::new();
    line.hash(&mut hasher);
    hasher.finish()
}

/// Give `line` the `selected` background, over the backgrounds of a box or
/// card. A terminal that reports no colors gets no background roles, so it
/// shows the item in reverse video instead.
pub(super) fn select(line: &mut Line<'static>, selected: Style) {
    match selected.bg {
        Some(background) => {
            line.style.bg = Some(background);
            for span in &mut line.spans {
                if span.style.bg.is_some() {
                    span.style.bg = Some(background);
                }
            }
        }
        None => line.style = line.style.add_modifier(Modifier::REVERSED),
    }
}

#[cfg(test)]
#[path = "focus_tests.rs"]
mod tests;
