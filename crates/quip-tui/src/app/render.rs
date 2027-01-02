//! Fullscreen chat layout. The transcript scrolls independently of the editor.

mod document;
#[cfg(any(test, feature = "native-secrets"))]
mod protected_input;
mod queued;
mod rotating_logo;
mod working;

pub(super) use document::{DocumentView, HistoryCells};

pub(super) const LOGO_FRAMES: usize = rotating_logo::FRAME_COUNT;

use super::{App, Screen};
use crate::{
    agents,
    goal::{card_status, status_label, visible_card},
    keymap::{Action::*, Hints},
    links::{self, RowLinks},
    network::ServiceNotice,
    palette::{editor_border, logo, role},
    row_source::RowSource,
    terminal::RowImage,
    transcript::{Live, safe_text, wrap_preview},
};
use quip_types::{QueuedInputKind, RunState, SessionShellActivity, TurnPhase};
use ratatui::{
    Frame,
    layout::Rect,
    style::{Modifier, Style},
    text::{Line, Span},
};
use std::{
    collections::HashMap,
    path::Path,
    time::{Duration, Instant},
};
use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;

/// The streaming reply's rows: its prompt mark, each call's ID with the first of its rows,
/// and where each row's text comes from.
#[derive(Default)]
struct Preview {
    lines: Vec<Line<'static>>,
    inspect: bool,
    mark: Option<usize>,
    calls: Vec<(String, usize)>,
    sources: Vec<RowSource>,
}

struct Surface<D = DocumentView> {
    document: D,
    /// Document rows where a user prompt or tool-free reply starts.
    prompts: Vec<usize>,
    dock: Vec<Line<'static>>,
    cursor: Option<(u16, u16)>,
}

// A status update or a modal must not hide the key that resumes input.
fn discard_notice(width: u16) -> Line<'static> {
    let text = [
        "Secret input discarded. Press Ctrl+G to continue. For private input, run quip private CHAT locally.",
        super::public_input::DISCARDED,
        "Discarded  Ctrl+G",
        "Ctrl+G",
        "^G",
        "!",
    ]
    .into_iter()
    .find(|text| text.len() <= usize::from(width))
    .unwrap_or_default();
    Line::styled(text, role("error"))
}

impl Surface {
    fn owned(self, focus: Option<std::ops::Range<usize>>) -> Surface<Vec<Line<'static>>> {
        let mut document = self.document.into_lines();
        if let Some(range) = focus {
            for line in &mut document[range] {
                super::focus::select(line, role("selectedBg"));
            }
        }
        Surface {
            document,
            prompts: self.prompts,
            dock: self.dock,
            cursor: self.cursor,
        }
    }
}

/// The startup instructions stay in the document for selection and search
/// even while only the editor logo is turning. The resource listing below
/// them has its own inputs and cache.
#[derive(Default)]
pub(super) struct HeaderCache {
    last: Option<HeaderLayout>,
    rows: Vec<Line<'static>>,
    #[cfg(test)]
    draws: usize,
}

impl App {
    fn continuous_meter(&self) -> bool {
        self.detector
            .as_ref()
            .is_some_and(|detector| detector.continuous_meter)
    }
}

struct HeaderLayout {
    width: u16,
    expanded: bool,
    frame: usize,
    quiet: quip_types::QuietStartup,
    hints: Hints,
    palette: u64,
}

impl HeaderCache {
    fn rows(
        &mut self,
        width: u16,
        expanded: bool,
        frame: usize,
        quiet: quip_types::QuietStartup,
        hints: &Hints,
    ) -> Vec<Line<'static>> {
        let palette = crate::palette::generation();
        let fresh = self.last.as_ref().is_some_and(|last| {
            last.width == width
                && last.expanded == expanded
                && last.frame == frame
                && last.quiet == quiet
                && last.hints.same_generation(hints)
                && last.palette == palette
        });
        if !fresh {
            self.rows = header(width, expanded, frame, quiet, hints);
            self.last = Some(HeaderLayout {
                width,
                expanded,
                frame,
                quiet,
                hints: hints.clone(),
                palette,
            });
            #[cfg(test)]
            {
                self.draws += 1;
            }
        }
        self.rows.clone()
    }
}

/// What the last frame showed besides the viewport itself.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(super) struct TranscriptView {
    /// Document rows where prompt jumps stop.
    pub prompts: Vec<usize>,
    /// Cells obscured by transient notices, including any clipped wide glyph.
    pub flashes: Vec<Rect>,
    /// The row and columns of the "Jump to latest message" button.
    pub jump_button: Option<(u16, std::ops::Range<u16>)>,
    pub model_tab: Option<(u16, std::ops::Range<usize>)>,
    /// The document rows that hold the transcript.
    pub transcript: std::ops::Range<usize>,
    /// The document rows of the loaded-resources listing below the startup
    /// header, collapsed or expanded, its blank rows included. A click on
    /// one of them that holds text expands or collapses it, as Ctrl+O does.
    pub listing: std::ops::Range<usize>,
    pub stream: Option<super::stream::Controls>,
    /// Job headers in document coordinates, independent of changing output.
    pub job_rows: Vec<(usize, quip_types::JobId)>,
    /// The document rows on screen.
    pub shown: std::ops::Range<usize>,
    /// The fullscreen frame's width, which the transcript was drawn at.
    pub width: u16,
    /// Whether the scrollbar takes the last column.
    pub scrollbar: bool,
    /// The document rows of the item Alt+O focused.
    pub focus: Option<std::ops::Range<usize>>,
    /// The screen cells of the transcript rows, the scrollbar column included. Mouse cells map
    /// to document rows through it.
    pub area: Rect,
    /// Every document row of the frame, which mouse selections read.
    pub document: DocumentView,
    pub generation: u64,
    /// Where the text of each document row comes from, which mouse selections copy.
    pub sources: DocumentView<RowSource>,
    /// Where the frame drew the editor's text, which mouse clicks move the cursor in.
    pub composer: Option<super::selection::ComposerArea>,
    /// The editor's text rows in the dock the surface built, before the frame placed them:
    /// the first dock row and how many follow.
    composer_dock: Option<(u16, u16)>,
    /// First row of the three-row Q. In regular mode this becomes an
    /// absolute row once we know the final document height.
    editor_logo: Option<usize>,
    /// The frame drew the editor taking keys: no dialog, picker or focus replaced it.
    pub editor_keys: bool,
    /// First row of a complete privacy panel in the composed document.
    pub notice_start: Option<usize>,
    /// First row of the complete removal confirmation, before inline clipping.
    pub removal_start: Option<usize>,
    /// First row of a complete engine restart warning, before inline clipping.
    pub restart_start: Option<usize>,
    /// First row of a complete context choice, before inline clipping.
    pub reduction_start: Option<usize>,
    /// First row of the entire Gent decision, including its destination.
    pub gent_start: Option<usize>,
}

/// Where drawing reads the time: the spinner frame and the picker's ages.
#[derive(Clone, Copy, Debug, Default)]
pub(super) enum Clock {
    #[default]
    System,
    /// A stopped clock for whole-screen goldens.
    #[cfg(test)]
    Fixed {
        /// What `App::started` has elapsed.
        since_start: Duration,
        /// The wall-clock time, in milliseconds since the Unix epoch.
        now_ms: u64,
    },
}

impl Clock {
    pub(super) fn since(self, started: Instant) -> Duration {
        match self {
            Self::System => started.elapsed(),
            #[cfg(test)]
            Self::Fixed { since_start, .. } => since_start,
        }
    }

    pub(super) fn now_ms(self) -> u64 {
        match self {
            Self::System => quip_runtime::now_ms(),
            #[cfg(test)]
            Self::Fixed { now_ms, .. } => now_ms,
        }
    }
}

impl App {
    pub(super) fn animating_logo(&self) -> bool {
        // An established chat must stop writing to the terminal at rest.
        // While the header is on screen it already owns a frame timer.
        self.logo_visible
            || (self.view.editor_logo.is_some()
                && (self.work_animates() || !self.active_agents().is_empty()))
    }

    /// Both marks use one clock. The header can stop independently when
    /// it reaches scrollback, even as the editor continues to animate.
    pub(super) fn advance_logos(&mut self, frame: usize) -> bool {
        let header = self.logo_visible && self.logo_frame != frame;
        let editor_frame = if self.animating_logo() { frame } else { 0 };
        let editor = self.view.editor_logo.is_some() && self.editor_logo_frame != editor_frame;
        if header {
            self.logo_frame = frame;
        }
        if editor {
            self.editor_logo_frame = editor_frame;
        }
        header || editor
    }

    pub(super) fn draw(&mut self, frame: &mut Frame) {
        self.transcript.begin_frame();
        let area = frame.area();
        #[cfg(any(test, feature = "native-secrets"))]
        self.protected.reset_notice();
        self.note_size(area.width, area.height);
        self.logo_visible = false;
        self.view.editor_logo = None;
        if area.width == 0 || area.height == 0 {
            self.history_cells = Default::default();
            return;
        }
        #[cfg(any(test, feature = "native-secrets"))]
        if self.protected.review().is_some() {
            return self.draw_approval(frame);
        }
        #[cfg(any(test, feature = "native-secrets"))]
        if self.protected.feedback().is_some() {
            return self.draw_protected(frame);
        }
        if self.public_input.blocked {
            self.history_cells = Default::default();
            self.composer_pointer = Default::default();
            self.view = Default::default();
            frame.render_widget(discard_notice(area.width), area);
            return;
        }
        if !self.gent.busy() && self.draw_image_viewer(frame) {
            return;
        }
        // Building the surface replaces the row sources. Remember the selection
        // while its text and Markdown still belong to the previous frame.
        self.selection
            .hold(&super::selection::Rows::view(&self.view));
        let mut surface = self.surface(area.width, area.height);
        let from = surface.dock.len().saturating_sub(usize::from(area.height));
        self.view.editor_logo = self.view.editor_logo.filter(|&row| row >= from);
        let dock_height = (surface.dock.len() - from) as u16;
        let standalone_picker = self.dock_only();
        let document_height = if standalone_picker {
            0
        } else {
            area.height - dock_height
        };

        // Keep pasted images with the editor, even while the user is
        // reading an older part of the transcript.
        let preview_height = self.draft_preview_height(document_height);
        let document_height = document_height - preview_height;
        let rows = surface.document.len();
        let height = usize::from(document_height);
        let previous_top = self.scroll.top();
        self.scroll.layout(rows, height);
        // Keep the image in reach when the tail grew behind the viewer.
        // With no new output the old following behaviour remains intact.
        if std::mem::take(&mut self.images.restore_top) && self.scroll.top() > previous_top {
            self.scroll.scroll_to(previous_top, true);
        }
        if height > 0
            && self.focus_allowed()
            && let Some(hit) = &self.view.stream
            && self.stream.reveal()
        {
            self.scroll.scroll_to(hit.rows.start, true);
        }
        self.reveal_saved(height);
        self.reveal_focus(height);
        if let Some(search) = &mut self.search {
            if !surface.document.same_generation(&self.view.document) {
                self.view.generation = self.view.generation.wrapping_add(1);
            }
            search.refresh_document(
                &surface.document,
                self.view.generation,
                &mut self.scroll,
                self.clock.since(self.started),
            );
        }
        let top = self.scroll.top();
        // Quip keeps the scrollbar while the view is not following output.
        let scrollbar = rows > height && !self.scroll.following();

        self.logo_visible = document_height > 0 && self.logo_in_view(area.width, top);
        if document_height > 0 {
            self.visible_document(frame, &surface.document, height, top, scrollbar);
        } else {
            self.history_cells = Default::default();
        }
        self.view.prompts = std::mem::take(&mut surface.prompts);
        self.view.jump_button = None;
        self.view.shown = top.min(rows)..(top + height).min(rows);
        // Search counts matches in the entire document, even offscreen.
        if self.fullscreen && self.search.is_none() {
            let offset = self.view.transcript.start;
            let start = self.view.shown.start.saturating_sub(offset);
            let end = self.view.shown.end.min(self.view.transcript.end);
            self.transcript
                .finish_viewport(start..end.saturating_sub(offset));
        }
        (self.view.width, self.view.scrollbar) = (area.width, scrollbar);
        self.view.area = Rect::new(area.x, area.y, area.width, document_height);
        self.view.document = std::mem::take(&mut surface.document);
        self.selection
            .follow(&super::selection::Rows::view(&self.view));
        // The cells of links, as drawn before overlays draw over some of them.
        let linked = links::link_cells(
            frame.buffer_mut(),
            Rect::new(
                area.x,
                area.y,
                area.width - u16::from(scrollbar),
                document_height,
            ),
            self.view
                .sources
                .iter()
                .skip(top)
                .map(|source| source.links.as_deref()),
        );
        // Images take the cells the transcript reserved, before overlays draw over any.
        self.find_images(
            frame.buffer_mut(),
            Rect::new(
                area.x,
                area.y,
                area.width - u16::from(scrollbar),
                document_height,
            ),
            top,
        );
        // Upstream highlights the scroll view before compositing overlays, and
        // leaves the scrollbar column alone.
        if let Some(search) = &self.search
            && document_height > 0
        {
            let width = area.width - u16::from(scrollbar);
            let transcript = Rect::new(area.x, area.y, width, document_height);
            search.highlight(frame.buffer_mut(), transcript, top);
        }
        if self.fullscreen && !self.scroll.following() && document_height > 0 {
            let row = area.y + document_height - 1;
            let right = area.right() - u16::from(scrollbar);
            self.view.jump_button = jump_button(
                frame.buffer_mut(),
                area,
                row,
                right,
                self.keymap.display(TuiAltScreenBottom),
            );
        }
        if preview_height > 0 {
            self.draw_draft_images(
                frame,
                Rect::new(area.x, area.y + document_height, area.width, preview_height),
            );
        }
        if dock_height > 0 {
            let offset = document_height + preview_height;
            let dock_y = area.y + offset;
            render_rows(frame, area, offset, surface.dock.split_off(from));
            if let Some((column, row)) = surface.cursor
                && usize::from(row) >= from
            {
                let column = area.x + column.min(area.width - 1);
                let row = dock_y + row - from as u16;
                if let Some(cell) = frame.buffer_mut().cell_mut((column, row)) {
                    cell.modifier.insert(self.cursor_modifier());
                }
            }
            self.agent_panel.place(area.x, dock_y, from);
            self.place_composer(frame.buffer_mut(), dock_y, from as u16);
        } else {
            self.view.composer = None;
        }
        if let Some(search) = &mut self.search {
            search.draw(frame);
        }
        self.draw_selection(frame.buffer_mut(), top);
        self.draw_flashes(frame.buffer_mut(), area);
        // Links wrap what the overlays left of them.
        links::wrap_runs(frame.buffer_mut(), &linked);
        let covered = self
            .search
            .as_ref()
            .and_then(|_| super::search::overlay_rect(area));
        self.place_images(frame.buffer_mut(), (area.width, area.height), covered);
        self.images.chat_frame = self.screen == Screen::Chat;
        self.images.dismissed = false;
        #[cfg(any(test, feature = "native-secrets"))]
        self.check_review_banner(frame.buffer_mut(), area.y + document_height);
    }

    /// Underline the moving end of a selection so it stays visible even on a reversed cell.
    fn cursor_modifier(&self) -> Modifier {
        if self.view.composer.is_some() && self.editor.selection().is_some() {
            Modifier::UNDERLINED
        } else {
            Modifier::REVERSED
        }
    }

    /// Place the editor's text on screen, now that the dock starts at screen row `dock_y` with
    /// its row `from`, and reverse the cells of its selection. Rows cut off the top of
    /// the dock take no clicks.
    fn place_composer(&mut self, buffer: &mut ratatui::buffer::Buffer, dock_y: u16, from: u16) {
        let (Some((row, rows)), Some(composer)) =
            (self.view.composer_dock.take(), self.view.composer.as_mut())
        else {
            self.view.composer = None;
            return;
        };
        let area = buffer.area;
        let hidden = from.saturating_sub(row);
        if hidden > 0 || rows == 0 {
            // A partly hidden editor is too short for its rows to map to the view.
            self.view.composer = None;
            return;
        }
        let x = area.x + composer.text_x.min(area.width.saturating_sub(1));
        composer.text_x = x;
        composer.area = Rect::new(area.x, dock_y + row - from, composer.area.width, rows);
        for (line, cells) in &composer.selected {
            let y = composer.area.y + line;
            for column in cells.clone() {
                if let Some(cell) = buffer.cell_mut((x + column, y)) {
                    cell.modifier.insert(Modifier::REVERSED);
                }
            }
        }
    }

    /// The `height` document rows from `top`, with a scrollbar in the last
    /// column when `scrollbar` is set.
    fn visible_document(
        &mut self,
        frame: &mut Frame,
        document: &DocumentView,
        height: usize,
        top: usize,
        scrollbar: bool,
    ) {
        let area = frame.area();
        let width = area.width - u16::from(scrollbar);
        let thumb = if scrollbar {
            let size = (height * height)
                .div_ceil(document.len())
                .clamp(height.min(2), height);
            let start = top * (height - size) / (document.len() - height);
            start..start + size
        } else {
            0..0
        };
        let visible = top..(top + height).min(document.len());
        let cache = if self.fullscreen && !self.ephemeral && !self.anonymous.active() {
            self.history_cells.prepare(document, visible.clone(), width)
        } else {
            self.history_cells = Default::default();
            false
        };
        for (index, row) in visible.enumerate() {
            let rect = Rect::new(area.x, area.y + index as u16, width, 1);
            let line = &document[row];
            if cache {
                self.history_cells.draw(frame, rect, document, row);
            } else {
                frame.render_widget(line, rect);
            }
            let mut style = line.style;
            if self
                .view
                .focus
                .as_ref()
                .is_some_and(|focus| focus.contains(&row))
            {
                let highlight = match role("selectedBg").bg {
                    Some(background) => Style::default().bg(background),
                    None => Style::default().add_modifier(Modifier::REVERSED),
                };
                frame.buffer_mut().set_style(rect, highlight);
                style = style.patch(highlight);
            }
            if scrollbar {
                let (glyph, bar) = if thumb.contains(&index) {
                    ("█", role("scrollbarThumb"))
                } else {
                    ("│", role("scrollbarTrack"))
                };
                frame.render_widget(
                    Span::styled(glyph, style.patch(bar)),
                    Rect::new(rect.right(), rect.y, 1, 1),
                );
            }
        }
    }

    fn surface(&mut self, width: u16, height: u16) -> Surface {
        self.view.stream = None;
        if self.public_input.blocked {
            self.view = Default::default();
            return Surface {
                document: DocumentView::default(),
                prompts: Vec::new(),
                dock: vec![discard_notice(width)],
                cursor: None,
            };
        }
        let mut surface = self.layout_surface(width, height);
        // A dialog, the picker or the focus that replaced the editor ends its selection.
        if !self.view.editor_keys {
            self.editor.clear_selection();
            self.composer_pointer.release();
        }
        // Decide after the dock is laid out. Its exact height depends on
        // the draft, menus and footer, and can change between frames.
        let available =
            usize::from(height).saturating_sub(surface.dock.len() + usize::from(!self.fullscreen));
        self.prepare_draft_images(width, available);
        let available =
            available.saturating_sub(usize::from(self.draft_preview_height(available as u16)));
        if surface.document.get(0).is_some() && self.transcript.saved_height(available) {
            (surface.document, surface.prompts) = self.document_view(width);
        }
        if let Some(hit) = &mut self.view.stream
            && hit.rows.len() > available
            && let Some(button) = surface.document.get(hit.rows.start).cloned()
        {
            let at = hit.rows.end - (surface.document.len() - surface.document.tail.len());
            surface.document.tail.insert(at, button);
            self.view.sources.tail.insert(at, RowSource::SYNTHETIC);
            for row in [
                &mut self.view.notice_start,
                &mut self.view.removal_start,
                &mut self.view.restart_start,
                &mut self.view.reduction_start,
                &mut self.view.gent_start,
            ]
            .into_iter()
            .flatten()
            {
                *row += 1;
            }
            // The repeated stream control sits before every job in the tail.
            for (row, _) in &mut self.view.job_rows {
                *row += 1;
            }
            hit.bottom = true;
        }
        for (line, source) in self.inline_draft_rows(width, available) {
            surface.document.tail.push(line);
            self.view.sources.tail.push(source);
        }
        surface
    }

    fn draft_view(
        &self,
        columns: super::preferences::EditorColumns,
        height: u16,
    ) -> crate::editor::EditorView {
        // Only a draft with bindings may need a source map. Check their
        // validity and expiry later, when applying the decorations.
        #[cfg(any(test, feature = "native-secrets"))]
        if self.protected.reserved() {
            return self.editor.display_with_source(
                columns.layout,
                height,
                columns.cursor_column(),
            );
        }
        columns.view(&self.editor, height)
    }

    fn layout_surface(&mut self, width: u16, height: u16) -> Surface {
        self.view.model_tab = None;
        self.view.job_rows.clear();
        self.view.composer = None;
        self.view.composer_dock = None;
        self.view.editor_logo = None;
        self.agent_panel.clear_hits();
        self.view.editor_keys = false;
        self.view.focus = None;
        #[cfg(any(test, feature = "native-secrets"))]
        if let Some(feedback) = self.protected.feedback() {
            return self.protected_surface(width, height, feedback);
        }
        // Gent consumes all typing during handoff and return. Give the
        // instructions for releasing input priority over delayed dialogs.
        if let Some(dock) = self.gent_transition(width) {
            let (document, prompts) = if self.dock_only() {
                (DocumentView::default(), Vec::new())
            } else {
                self.document_view(width)
            };
            if dock.len() + usize::from(!self.fullscreen) <= usize::from(height) {
                self.view.gent_start = Some(document.len());
            }
            return Surface {
                document,
                prompts,
                dock,
                cursor: None,
            };
        }
        // Before any chat is shown, the trust question is the whole screen.
        if self.trust_startup() {
            return Surface {
                document: DocumentView::default(),
                prompts: Vec::new(),
                dock: self.trust_startup_rows(width),
                cursor: None,
            };
        }
        if self.startup_surface() {
            return Surface {
                document: DocumentView::default(),
                prompts: Vec::new(),
                dock: self.startup_rows(width),
                cursor: None,
            };
        }
        let (document, prompts) = self.document_view(width);
        if self.screen == Screen::Picker {
            let (dock, cursor) = self.picker(width, height);
            return Surface {
                document,
                prompts,
                dock,
                cursor: Some(cursor),
            };
        }

        // The trust dialogs take the editor's place before any other dock.
        if let Some(rows) = self.trust_rows(width) {
            let mut dock = vec![Line::raw("")];
            dock.extend(rows);
            dock.extend(self.footer(width));
            return Surface {
                document,
                prompts,
                dock,
                cursor: None,
            };
        }
        if let Some(prompt) = &self.anonymous.prompt {
            let mut dock = prompt.selector.render_with(width, &self.keymap);
            dock.extend(self.footer(width));
            return Surface {
                document,
                prompts,
                dock,
                cursor: None,
            };
        }
        if let Some(target) = &self.delete_dialog {
            let mut dock = vec![Line::raw(""), rule(width, role("border")), Line::raw("")];
            dock.extend(
                self.delete_dialog_lines(target, self.ephemeral, width)
                    .into_iter()
                    .map(|line| clip_line(line, usize::from(width))),
            );
            dock.push(Line::raw(""));
            if visible_status(&self.status) {
                dock.push(clip_line(
                    Line::styled(safe_text(&self.status), role("muted")),
                    usize::from(width),
                ));
            }
            dock.push(rule(width, role("border")));
            dock.extend(self.footer(width));
            return Surface {
                document,
                prompts,
                dock,
                cursor: None,
            };
        }
        if let Some(editor) = &self.rename_dialog {
            let view = editor.display(width.saturating_sub(3).max(1), 1);
            let mut dock = vec![
                Line::raw(""),
                rule(width, role("border")),
                Line::raw(""),
                Line::from(vec![
                    Span::raw(" "),
                    Span::styled("Rename this chat", role("accent")),
                ]),
                Line::raw(""),
                Line::raw(format!(
                    "> {}",
                    view.lines.first().map(String::as_str).unwrap_or_default()
                )),
                Line::raw(""),
                super::settings::hint(
                    &[
                        (self.keymap.text(TuiInputSubmit), "submit"),
                        (self.keymap.text(TuiSelectCancel), "cancel"),
                    ],
                    role("muted"),
                ),
                Line::raw(""),
            ];
            if visible_status(&self.status) {
                dock.push(Line::styled(safe_text(&self.status), role("muted")));
            }
            dock.push(rule(width, role("border")));
            dock.extend(self.footer(width));
            return Surface {
                document,
                prompts,
                dock,
                cursor: Some((view.cursor.0 + 2, 5)),
            };
        }
        let prompt = match (&self.directory_prompt, &self.import_prompt) {
            (Some(prompt), _) => Some(prompt.rows(width, &self.keymap)),
            (None, Some(prompt)) => Some(prompt.rows(width, &self.keymap)),
            (None, None) => self
                .restart_rows(width, height, document.len() + 1)
                .or_else(|| self.removal_rows(width, height, document.len() + 1))
                .or_else(|| self.reduction_rows(width, height, document.len() + 1)),
        };
        if let Some(rows) = prompt {
            let mut dock = vec![Line::raw("")];
            dock.extend(rows);
            dock.extend(self.footer(width));
            return Surface {
                document,
                prompts,
                dock,
                cursor: None,
            };
        }
        let open_chat = self.session.as_ref().map(|session| super::probe::OpenChat {
            name: &session.name,
            used: self.context_used(),
            ceiling: self
                .models
                .state()
                .filter(|state| state.session_id == session.id)
                .and_then(|state| state.preferences.context_tokens),
        });
        if let Some(body) = self.probe.rows(
            width,
            height.saturating_sub(5),
            self.spinner(),
            open_chat,
            &self.keymap,
            self.clock.since(self.started),
        ) {
            let border = role("border");
            let mut dock = vec![Line::raw(""), rule(width, border)];
            dock.extend(
                body.into_iter()
                    .map(|line| clip_line(line, usize::from(width))),
            );
            dock.push(rule(width, border));
            dock.extend(self.footer(width));
            return Surface {
                document,
                prompts,
                dock,
                cursor: None,
            };
        }
        // An install screen draws over `/model`, which shows again when it
        // closes.
        if let Some((body, complete)) = self.install_frame(width, height.saturating_sub(5)) {
            if complete && self.search.is_none() && self.flashes.is_empty() {
                self.view.notice_start = Some(document.len() + 2);
            }
            let border = role("border");
            let mut dock = vec![Line::raw(""), rule(width, border)];
            dock.extend(
                body.into_iter()
                    .map(|line| clip_line(line, usize::from(width))),
            );
            dock.push(rule(width, border));
            dock.extend(self.footer(width));
            return Surface {
                document,
                prompts,
                dock,
                cursor: None,
            };
        }
        if let Some((rows, cursor)) = self.login_rows(width) {
            let mut dock = vec![Line::raw("")];
            dock.extend(
                rows.into_iter()
                    .map(|line| clip_line(line, usize::from(width))),
            );
            dock.extend(self.footer(width));
            return Surface {
                document,
                prompts,
                dock,
                cursor: cursor.map(|(column, row)| (column, row.saturating_add(1))),
            };
        }
        if let Some((body, cursor)) = self
            .model_rows(width, height)
            .or_else(|| self.permission_rows(width, height))
        {
            let border = role("border");
            let mut dock = vec![Line::raw(""), rule(width, border)];
            dock.extend(
                body.into_iter()
                    .map(|line| clip_line(line, usize::from(width))),
            );
            dock.push(rule(width, border));
            self.locate_allocation_tab(width, height, dock.len());
            dock.extend(self.footer(width));
            return Surface {
                document,
                prompts,
                dock,
                cursor: (!self.allocation_open() && !self.choosing_effort())
                    .then_some((cursor.0, cursor.1.saturating_add(2))),
            };
        }
        if let Some(dialog) = &mut self.input.observer {
            let border = role("border");
            let mut dock = vec![Line::raw(""), rule(width, border)];
            dock.extend(dialog.rows(width, height.saturating_sub(5), &self.keymap));
            dock.push(rule(width, border));
            dialog.body_origin = i64::from(height) - dock.len() as i64;
            dock.extend(self.footer(width));
            return Surface {
                document,
                prompts,
                dock,
                cursor: None,
            };
        }
        if let Some(modal) = &mut self.settings {
            let border = role("border");
            let (body, cursor) = modal.rows_with(
                width,
                height.saturating_sub(5),
                logo()[0],
                role("muted"),
                &self.keymap,
            );
            let mut dock = vec![Line::raw(""), rule(width, border)];
            dock.extend(body);
            dock.push(rule(width, border));
            // Two footer rows follow the dock; two rows precede the modal body.
            modal.body_origin = i64::from(height) - dock.len() as i64;
            if modal.allocation && !modal.pending() {
                self.locate_allocation_tab(width, height, dock.len());
            }
            dock.extend(self.footer(width));
            return Surface {
                document,
                prompts,
                dock,
                cursor: cursor.map(|(column, row)| (column, row.saturating_add(2))),
            };
        }
        if let Some(tree) = &mut self.tree
            && !tree.summary_running()
        {
            let (mut dock, cursor) = tree.rows(width, height, &self.keymap);
            dock.extend(self.footer(width));
            return Surface {
                document,
                prompts,
                dock,
                cursor,
            };
        }

        let max_visible_lines = (height.saturating_mul(3) / 10)
            .max(5)
            .min(height.saturating_sub(5).max(1));
        // Keep at least 40 editor cells, including the cursor column.
        // A narrow terminal keeps the original full-width editor.
        let editor_width = if width >= 40 + EDITOR_LOGO_COLUMNS
            && height >= 5 + u16::from(!self.fullscreen)
            && self.input.queue_picker.is_none()
        {
            width - EDITOR_LOGO_COLUMNS
        } else {
            width
        };
        let columns = self.editor_columns(editor_width);
        let mut view = self.draft_view(columns, max_visible_lines);
        let lines_count = view.lines.len() as u16;
        let working = self.is_working();
        let mut dock = vec![Line::raw("")];
        // The upstream status indicator: manual compaction, a retry's backoff, then
        // automatic compaction or plain work.
        let progress = self
            .connection_progress()
            .or_else(|| {
                self.compaction
                    .as_ref()
                    .map(|state| ("accent", state.progress(&self.cancel_hint(), self.clock.since(self.started))))
            })
            .or_else(|| {
                self.retry_progress()
                    .map(|message| ("warning", message))
            })
            .or_else(|| {
                working.then(|| match self.preview.as_ref() {
                    Some(preview) if preview.phase == TurnPhase::Compacting => {
                        let elapsed = self.steps.compacting(self.clock.since(self.started));
                        let mut label = crate::transcript::timed_label("Auto-compacting", elapsed);
                        let hint = self.cancel_hint();
                        if let Some(bytes) = preview.summarized_bytes.filter(|&n| n > 0) {
                            let size = quip_types::models::human_bytes(bytes);
                            let detail = format!(" {size} summarized");
                            // Keep room for the spinner, editor rule and cancel key.
                            let used = label.width() + detail.width() + hint.width() + 8;
                            if used <= usize::from(editor_width) {
                                label.push_str(&detail);
                            }
                        }
                        ("accent", format!("{label}{hint}"))
                    }
                    Some(preview) if preview.phase == TurnPhase::WaitingForSettings => (
                        "accent",
                        format!(
                            "Waiting for settings.toml ({}). quip doctor shows the problem.",
                            preview.settings_keys.as_deref().unwrap_or("unreadable")
                        ),
                    ),
                    Some(preview) if preview.settings_keys.is_some() => (
                        "accent",
                        format!(
                            "Working. settings.toml ({}): wider permissions wait until it is fixed.",
                            preview.settings_keys.as_deref().unwrap_or_default()
                        ),
                    ),
                    _ => match self.wait_progress(editor_width) {
                        Some(message) => ("accent", message),
                        None => ("accent", self.working_label(editor_width)),
                    },
                })
            });
        let upper_rule = self.layout_progress(&mut dock, progress, width, editor_width);
        // The reference agent's `/mcp` manager and selector replace the editor
        // and keep the loader above.
        if let Some(manager) = self.mcp_rows(width, height, dock.len()) {
            dock.extend(manager);
            dock.extend(self.footer(width));
            return Surface {
                document,
                prompts,
                dock,
                cursor: None,
            };
        }
        // So does the reference agent's reload box.
        if let Some(rows) = self.reload_rows(width) {
            dock.extend(rows);
            dock.extend(self.footer(width));
            return Surface {
                document,
                prompts,
                dock,
                cursor: None,
            };
        }
        if let Some(dock) = self.gent_panel(width, height, document.len()) {
            return Surface {
                document,
                prompts,
                dock,
                cursor: None,
            };
        }
        if let Some(dock) = self.media_panel(width, height) {
            return Surface {
                document,
                prompts,
                dock,
                cursor: None,
            };
        }
        if let Some(review) = &mut self.migration.review {
            return Surface {
                document,
                prompts,
                dock: review.rows(
                    width,
                    height.saturating_sub(u16::from(!self.fullscreen)),
                    &self.keymap,
                ),
                cursor: None,
            };
        }
        if let Some(picker) = &self.input.wake_picker {
            dock.extend(self.wake_picker_rows(
                picker,
                width,
                usize::from(height).saturating_sub(dock.len()),
            ));
            return Surface {
                document,
                prompts,
                dock,
                cursor: None,
            };
        }
        if let Some(picker) = &self.input.queue_picker {
            dock.push(upper_rule.unwrap_or_else(|| rule(width, self.border_style())));
            self.push_queue_picker(&mut dock, &picker.list, width, height);
            return Surface {
                document,
                prompts,
                dock,
                cursor: None,
            };
        }
        if let Some(banner) = &self.probe.banner {
            // Interrupting work takes priority over dismissing the banner.
            let dismiss = if working
                || self.compaction.is_some()
                || self.standalone_timer().is_some()
                || self.running_shell().is_some()
                || self.extension_running.is_some()
                || !self.editor.is_empty()
            {
                ""
            } else {
                self.turn_interrupt_hint()
            };
            dock.extend(super::probe::banner_rows(banner, width, dismiss));
            dock.push(Line::raw(""));
        }
        self.push_agents(&mut dock, width, height, lines_count);
        if let Some(advice) = self.engine_recovery() {
            dock.extend(crate::transcript::text_rows(
                &advice,
                width,
                role("warning"),
            ));
        }
        self.push_update_notes(&mut dock, width, height, lines_count);
        #[cfg(any(test, feature = "native-secrets"))]
        if let Some(banner) = self.review_banner() {
            dock.extend(crate::transcript::text_rows(
                &banner,
                width,
                role("warning"),
            ));
        }
        let border = self.input_border(editor_width < width);
        dock.push(upper_rule.unwrap_or_else(|| rule(editor_width, border)));
        let editor_row = dock.len() as u16;
        #[cfg(any(test, feature = "native-secrets"))]
        let marks = self.protected.decorations(&self.editor);
        #[cfg(any(test, feature = "native-secrets"))]
        if !marks.is_empty() {
            debug_assert_eq!(view.source.len(), view.lines.len());
            dock.extend(
                std::mem::take(&mut view.lines)
                    .into_iter()
                    .zip(&view.source)
                    .map(|(text, source)| {
                        columns.indent(protected_input::highlight(text, source, &marks))
                    }),
            );
        }
        dock.extend(
            std::mem::take(&mut view.lines)
                .into_iter()
                .map(|line| columns.indent(Line::raw(line))),
        );
        #[cfg(any(test, feature = "native-secrets"))]
        let lower =
            protected_input::sealed_rule(editor_width, border, self.editor.cursor(), &marks);
        #[cfg(not(any(test, feature = "native-secrets")))]
        let lower = rule(editor_width, border);
        dock.push(lower);
        if editor_width < width {
            // Anchor the Q at the bottom of a multiline draft. The rule,
            // prompt and cursor never move as its apparent width changes.
            let first = usize::from(editor_row) - 1;
            self.view.editor_logo = Some(dock.len() - 3);
            close_editor(
                &mut dock[first..],
                editor_width,
                border,
                self.editor_logo_frame,
            );
        }
        // Completions sit below the logo and can use the whole terminal.
        let menu = self.editor_columns(width);
        dock.extend(
            self.completion_rows(menu.content, role("accent"), role("muted"))
                .into_iter()
                .map(|line| menu.indent(line)),
        );

        // Keys go to the focused item, not the editor, and so do clicks.
        let cursor = (self.focus.is_none() && self.agent_panel.focus.is_none()).then_some((
            view.cursor.0.saturating_add(columns.padding),
            view.cursor.1.saturating_add(editor_row),
        ));
        if self.focus.is_none() {
            self.view.editor_keys = true;
            self.view.composer = Some(super::selection::ComposerArea {
                area: Rect::new(0, 0, editor_width, 0),
                text_x: columns.padding,
                size: (columns.layout, max_visible_lines, columns.cursor_column()),
                selected: view.selected,
            });
            self.view.composer_dock = Some((editor_row, lines_count));
        }
        // Keep the location, branch and chat name visible over SSH.
        // Leave the last two rows for the regular footer.
        if self.show_ssh_tip()
            && self.attachments.transfer().is_none()
            && dock.len() + 3 < usize::from(height)
        {
            let key = self.keymap.text(AppInterrupt);
            let tip = format!(
                "Use quip connect on your computer for automatic SSH reconnects · {key} dismiss"
            );
            let width = usize::from(width);
            let tip = if tip.width() <= width {
                tip
            } else {
                format!("quip connect · {key} dismiss")
            };
            dock.push(Line::styled(truncate(&tip, width, "…"), role("dim")));
        }
        // No dock modal is open, so the footer shows a running model job.
        dock.extend(self.footer_with_jobs(width, true));
        Surface {
            document,
            prompts,
            dock,
            cursor,
        }
    }

    #[cfg(test)]
    fn document(&mut self, width: u16) -> (Vec<Line<'static>>, Vec<usize>) {
        let (document, prompts) = self.document_view(width);
        (document.into_lines(), prompts)
    }

    fn document_view(&mut self, width: u16) -> (DocumentView, Vec<usize>) {
        let mut lines = self.header.rows(
            width,
            self.startup_expanded,
            self.logo_frame,
            self.preferences.quiet_startup,
            &self.keymap.hints,
        );
        let listing = lines.len();
        lines.extend_from_slice(self.loaded_resources(width));
        self.follow_image_protocol();
        self.transcript.set_image_display(self.image_display());
        let offset = lines.len();
        self.view.listing = listing..offset;
        // Inside tmux, whether it forwards links is asked once the chat shows something that may
        // link, not before the first frame.
        let hyperlinks = if self.transcript.is_empty() && self.preview.is_none() {
            self.capabilities.hyperlinks
        } else {
            self.capabilities().hyperlinks
        };
        let cwd = self.session.as_ref().map(|session| session.effective_cwd());
        self.transcript
            .set_links(hyperlinks, cwd, self.home.as_deref());
        // The calls of a live run that have not settled are drawn on every
        // frame, where they go among the cached rows (design 3.6).
        self.transcript.set_live(self.is_working() && !self.older);
        let scrollback = if self.fullscreen {
            0
        } else {
            self.view.shown.start.saturating_sub(offset)
        };
        self.transcript
            .refresh_finish_labels(self.clock.now_ms(), scrollback, width);
        let cached = self.transcript.rows(width).len();
        let at = self.transcript.live_row().unwrap_or(cached).min(cached);
        let now = self.clock.since(self.started);
        // In regular mode, a live row the last draw left in scrollback keeps
        // its last elapsed time. Updating it would
        // take a full reprint on every frame. Visible timers keep advancing.
        let still: HashMap<String, Duration> = if self.fullscreen {
            HashMap::new()
        } else {
            self.live_drawn
                .iter()
                .filter(|(_, (row, _))| *row < self.view.shown.start)
                .map(|(id, (_, time))| (id.clone(), *time))
                .collect()
        };
        let expanded = self.stream_rows(width);
        let time = |id: Option<&str>| id.and_then(|id| still.get(id).copied()).unwrap_or(now);
        let elapsed = |id: &str| self.steps.tool(id, time(Some(id)));
        let live = Live { elapsed: &elapsed };
        let overlay = self.transcript.live_rows(width, &live);
        let shift = overlay.len();
        let mut document = DocumentView::new(lines, self.transcript.shared_rows(), at, overlay);
        let mut live_sources = self.transcript.live_row_sources().to_vec();
        live_sources.resize(shift, RowSource::default());
        let mut sources = DocumentView::new(
            vec![RowSource::default(); offset],
            self.transcript.shared_sources(),
            at,
            live_sources,
        );
        let tail_start = document.len();
        self.view.transcript = offset..tail_start;
        let lines = &mut document.tail;
        self.view.width = width;
        let mut drawn: HashMap<String, (usize, Duration)> = self
            .transcript
            .live_call_rows()
            .iter()
            .map(|(id, row)| (id.clone(), (offset + at + row, time(Some(id)))))
            .collect();
        let mut prompts: Vec<usize> = self
            .transcript
            .prompt_rows()
            .iter()
            .map(|&row| row + offset + if row >= at { shift } else { 0 })
            .collect();
        // In regular mode, changing the header of a long expanded
        // thought after it entered scrollback would reprint the whole
        // document each second. Keep its last frame until the reply saves.
        let thinking_row = tail_start
            + 1
            + usize::from(
                self.preview
                    .as_ref()
                    .is_some_and(|preview| preview.truncated),
            );
        self.thinking_drawn = match self.steps.thinking(now) {
            Some(elapsed) if !self.fullscreen && thinking_row < self.view.shown.start => {
                Some(self.thinking_drawn.unwrap_or(elapsed).min(elapsed))
            }
            elapsed => elapsed,
        };
        if !self.older {
            if let Some((earlier, tail)) = expanded {
                let after = tail_start + earlier.lines.len();
                document.inspected = Some(earlier.lines);
                sources.inspected = Some(earlier.sources);
                lines.extend(tail.lines);
                sources.tail.extend(tail.sources);
                self.view.stream = self.stream_controls(tail_start..after + lines.len());
                if self.streaming_reply() == Some(0) {
                    prompts.push(tail_start + 1);
                }
                lines.extend(self.transcript.streaming_notice_rows(width, ..));
            } else {
                let Preview {
                    lines: preview,
                    inspect,
                    mark,
                    calls,
                    sources: preview_sources,
                } = self.preview_rows(width, &live);
                sources.tail.resize(lines.len(), RowSource::default());
                sources.tail.extend(preview_sources);
                prompts.extend(mark.map(|row| row + tail_start));
                drawn.extend(
                    calls
                        .into_iter()
                        .map(|(id, row)| (id.clone(), (tail_start + row, time(Some(&id))))),
                );
                lines.extend(preview);
                if inspect {
                    self.view.stream = self.stream_controls(tail_start..tail_start + lines.len());
                }
            }
            for shell in &self.shells {
                let (rows, shell_sources) =
                    self.transcript
                        .shell_preview_sourced(shell, self.spinner(), width);
                sources.tail.resize(lines.len(), RowSource::default());
                sources.tail.extend(shell_sources);
                lines.extend(rows);
            }
        }
        // The picker draws the status under its list; the transcript behind
        // it must not repeat it.
        let showing_send = self.prompt_in_transit.is_some()
            && matches!(
                self.status.as_str(),
                "Queueing prompt..." | "Sending agent guidance..."
            );
        if !showing_send && visible_status(&self.status) && self.screen != Screen::Picker {
            lines.push(Line::raw(""));
            lines.extend(
                wrap_preview(&self.status, width.saturating_sub(1))
                    .into_iter()
                    .map(|line| pad_line(line, role("dim"))),
            );
        }
        if let Some(message) = self
            .tree
            .as_ref()
            .and_then(|tree| tree.summary_progress(&self.cancel_hint()))
        {
            lines.push(Line::raw(""));
            lines.push(super::tree::summary::progress_row(
                self.spinner(),
                "accent",
                message,
            ));
        }
        self.push_queued(lines, &mut sources.tail, width);
        self.push_sending(lines, width);
        if self.show_unsent_hint() {
            let hint = match self.keymap.display(TuiInputSubmit) {
                "" => "Draft not sent.".into(),
                key => format!("Draft not sent. Press {key} again."),
            };
            lines.push(clip_line(
                Line::styled(hint, role("warning")),
                usize::from(width),
            ));
        }
        if self.standalone_timer().is_some() && !self.pending {
            let hint = format!("Waiting on a timer{}", self.cancel_hint());
            lines.push(clip_line(
                Line::styled(hint, role("dim")),
                usize::from(width),
            ));
        }
        self.view.job_rows.clear();
        if let Some(summary) = &self.mailbox {
            let agent_lines =
                crate::agent_lines::pending(summary, |id| self.transcript.shows_monitor(id));
            let mut jobs = crate::agent_lines::background_jobs(summary).peekable();
            if !agent_lines.is_empty() || jobs.peek().is_some() {
                let width = usize::from(width);
                let dim = role("dim");
                lines.push(Line::raw(""));
                lines.extend(agent_lines.iter().map(|line| {
                    clip_line(Line::styled(safe_text(line).replace('\n', " "), dim), width)
                }));
                // The inspected prefix belongs to the document but is shared
                // separately from the mutable tail that contains these rows.
                let first_tail =
                    tail_start + document.inspected.as_ref().map_or(0, |rows| rows.len());
                for job in jobs {
                    if self.fullscreen {
                        self.view.job_rows.push((first_tail + lines.len(), job.id));
                    }
                    let expanded = self.tools ^ self.job_toggles.contains(&job.id);
                    push_job(lines, job, self.clock.now_ms(), expanded, width);
                }
            }
            if let Some(progress) = &summary.media_progress {
                lines.extend(super::media::progress(progress, width));
            }
            // Put the decision after routine notices so the commands stay
            // next to the editor. Never clip the destination or billing.
            if let Some(request) = &summary.child_model_review {
                lines.push(Line::raw(""));
                for text in crate::agent_lines::model_review(request) {
                    lines.extend(crate::transcript::text_rows(&text, width, role("accent")));
                }
            }
        }
        self.live_drawn = drawn;
        sources.tail.resize(lines.len(), RowSource::default());
        self.draw_focus(document.len(), offset);
        self.view.sources = sources;
        (document, prompts)
    }

    /// The prompt and reply tokens of the last measured request since
    /// the latest checkpoint, or zero until the next measurement.
    pub(super) fn context_used(&self) -> u64 {
        self.usage.as_ref().map_or(0, |usage| {
            prompt_tokens(usage, self.model.as_deref()).saturating_add(usage.output)
        })
    }

    /// Whether the logo is on screen when the first row shown is
    /// `first_visible`. Fullscreen animates any part of it on screen. Regular
    /// mode animates it only while all of it is on screen: a frame that
    /// changed a row in scrollback would take a full reprint.
    fn logo_in_view(&self, width: u16, first_visible: usize) -> bool {
        let limit = match (self.fullscreen, wide_logo(width, self.startup_expanded)) {
            (true, true) => 5,
            (true, false) => 3,
            (false, _) => 1,
        };
        self.screen == Screen::Chat
            && self.preferences.quiet_startup != quip_types::QuietStartup::On
            && self.settings.is_none()
            // A probe started from /model keeps the panel open underneath.
            && (self.probe.showing_progress()
                || (self.probe.modal.is_none() && !self.models.shown()))
            && self.permissions.selector.is_none()
            && self.input.observer.is_none()
            && self.tree.is_none()
            && self.rename_dialog.is_none()
            && self.import_prompt.is_none()
            && !self.mcp.is_open()
            && self.login.dialog.is_none()
            && self.directory_prompt.is_none()
            && !self.trust_open()
            && width >= 7
            && first_visible < limit
    }

    /// The regular-mode document for a `width` x `height` terminal. Until
    /// [`App::inline_drawn`] says otherwise, it assumes the screen will show
    /// its last `height - 1` rows.
    pub(super) fn inline_document(&mut self, width: u16, height: u16) -> Vec<Line<'static>> {
        self.transcript.begin_frame();
        #[cfg(any(test, feature = "native-secrets"))]
        if self.protected.review().is_some() {
            return Vec::new();
        }
        self.history_cells = Default::default();
        self.note_size(width, height);
        let top_on_screen = self.inline_top_on_screen();
        let mut surface = self.surface(width, height).owned(self.view.focus.clone());
        self.hold_highlight(&mut surface.document, (width, height));
        let first_visible = (surface.document.len() + surface.dock.len())
            .saturating_sub(usize::from(height.saturating_sub(1)));
        self.view.shown = first_visible.min(surface.document.len())..surface.document.len();
        self.view.editor_logo = self
            .view
            .editor_logo
            .map(|row| row + surface.document.len())
            .filter(|&row| row >= first_visible);
        self.logo_visible = height > 0 && self.logo_in_view(width, first_visible);
        // A logo that stops turning goes back to its front face while its
        // rows can still be rewritten. Otherwise a turned frame would freeze
        // into scrollback, where only the upstream full reprint, which also clears
        // the terminal's scrollback, could change it.
        if !self.logo_visible && self.logo_frame != 0 && top_on_screen {
            self.logo_frame = 0;
            let rows = header(
                width,
                self.startup_expanded,
                0,
                self.preferences.quiet_startup,
                &self.keymap.hints,
            );
            for (line, row) in surface.document.iter_mut().zip(rows) {
                *line = row;
            }
        }
        self.compose(surface)
    }

    /// The regular-mode frame for a `width` x `height` terminal: [`App::inline_document`], with the
    /// links and images on its first rows.
    pub(super) fn inline_frame(
        &mut self,
        width: u16,
        height: u16,
    ) -> (Vec<Line<'static>>, Vec<RowLinks>, Vec<Option<RowImage>>) {
        let mut document = self.inline_document(width, height);
        let images = self.inline_images(&mut document);
        (document, self.composed_links(), images)
    }

    /// Every row at this size, as the upstream `render(width)` returns them: the document, then the
    /// dock with the editor cursor drawn in. The standalone picker has only its dock. Regular
    /// mode writes these rows, and `/debug` records them.
    pub(super) fn composed_lines(&mut self, width: u16, height: u16) -> Vec<Line<'static>> {
        #[cfg(any(test, feature = "native-secrets"))]
        if self.protected.review().is_some() {
            return Vec::new();
        }
        let surface = self.surface(width, height).owned(self.view.focus.clone());
        self.compose(surface)
    }

    /// The regular terminal writes styled spans directly, without the fullscreen cell buffer.
    fn compose(&self, mut surface: Surface<Vec<Line<'static>>>) -> Vec<Line<'static>> {
        if let (Some((top, _)), Some(composer)) = (self.view.composer_dock, &self.view.composer) {
            let x = usize::from(composer.text_x);
            for (row, cells) in &composer.selected {
                let line = &mut surface.dock[usize::from(top) + usize::from(*row)];
                paint_inline_cells(
                    line,
                    x + usize::from(cells.start)..x + usize::from(cells.end),
                    Modifier::REVERSED,
                );
            }
        }
        if let Some((column, row)) = surface.cursor
            && let Some(line) = surface.dock.get_mut(usize::from(row))
        {
            let column = usize::from(column);
            paint_inline_cells(line, column..column + 1, self.cursor_modifier());
        }
        if self.dock_only() {
            return surface.dock;
        }
        surface.document.extend(surface.dock);
        surface.document
    }

    /// The links on the first rows [`App::composed_lines`] or [`App::inline_document`] returned:
    /// the document's, as the surface just drew them. The dock under it has none.
    pub(super) fn composed_links(&self) -> Vec<RowLinks> {
        if self.dock_only() {
            return Vec::new();
        }
        let linked = self
            .view
            .sources
            .iter()
            .rposition(|source| source.links.is_some())
            .map_or(0, |last| last + 1);
        self.view
            .sources
            .iter()
            .take(linked)
            .map(|source| source.links.clone())
            .collect()
    }

    /// Whether the surface is its dock alone: the standalone picker, the
    /// startup surface of a missing directory's question, or the trust
    /// question before any chat is shown.
    pub(super) fn dock_only(&self) -> bool {
        (self.screen == Screen::Picker && self.session.is_none())
            || self.startup_surface()
            || self.trust_startup()
    }

    /// Record that the terminal shows the regular-mode document from row
    /// `first_visible`. After the document shrinks the screen shows fewer
    /// than `height - 1` of its rows, and the rest are in scrollback.
    pub(super) fn inline_drawn(&mut self, width: u16, first_visible: usize) {
        self.images.chat_frame = self.screen == Screen::Chat;
        self.images.dismissed = false;
        // A shrink can leave more rows in scrollback than the size implies.
        for start in [
            &mut self.view.notice_start,
            &mut self.view.removal_start,
            &mut self.view.restart_start,
            &mut self.view.reduction_start,
            &mut self.view.gent_start,
        ] {
            *start = start.filter(|row| *row >= first_visible);
        }
        let end = self.view.shown.end;
        self.view.shown = first_visible.clamp(self.view.shown.start, end)..end;
        self.logo_visible &= self.logo_in_view(width, first_visible);
        self.view.editor_logo = self.view.editor_logo.filter(|&row| row >= first_visible);
    }

    /// Whether the last regular-mode draw left the document's first row,
    /// and so the whole logo, on the screen, where the next draw can still
    /// rewrite it.
    fn inline_top_on_screen(&self) -> bool {
        self.view.shown.start == 0
    }

    /// Remember the terminal's size for `/debug`. A zero width, seen during a resize, keeps the
    /// last known size.
    pub(super) fn note_size(&mut self, width: u16, height: u16) {
        if width > 0 {
            self.screen_size = Some((width, height));
        }
    }

    pub(super) fn exit_connect_command(&self, command: Option<&str>) -> Option<String> {
        if !self.paths.as_ref()?.is_remote()
            || self.ephemeral
            || self.anonymous.active()
            || self.fresh.id.is_some()
        {
            return None;
        }
        let session = self.session.as_ref().filter(|session| !session.archived)?;
        Some(crate::reconnect_hint(command, session.id))
    }

    /// The document the terminal is left with on exit, with the logo on its
    /// front face. Regular mode turns it back only while its rows are on the
    /// screen: upstream does not draw on exit, and a logo row in scrollback could
    /// change only through a full reprint, which would also clear the
    /// terminal's scrollback. A logo that left the screen is already on its
    /// front face ([`App::inline_document`]).
    pub(super) fn exit_document(&mut self, width: u16, height: u16) -> Vec<Line<'static>> {
        if self.anonymous.active() {
            return Vec::new();
        }
        if self.fullscreen || self.inline_top_on_screen() {
            self.logo_frame = 0;
        }
        if self.session.is_none() {
            return Vec::new();
        }
        if self.fullscreen || self.view.editor_logo.is_some() {
            self.editor_logo_frame = 0;
        }
        self.input.disarm_close();
        self.lay_out_images_for_exit();
        // Leave the daemon's queue visible. Local drafts, pending sends
        // and slash commands disappear with this client.
        let pending = self.prompt_in_transit.take();
        let goals = std::mem::take(&mut self.input.goal_commands);
        let editor = std::mem::take(&mut self.editor);
        let menu = std::mem::take(&mut self.input.menu);
        let mut surface = self.surface(width, height).owned(self.view.focus.clone());
        self.input.menu = menu;
        self.editor = editor;
        self.input.goal_commands = goals;
        self.prompt_in_transit = pending;
        if !self.fullscreen {
            // Rows in scrollback keep the highlight they were printed with.
            self.hold_highlight(&mut surface.document, (width, height));
        }
        let mut lines: Vec<_> = surface.document.into_iter().chain(surface.dock).collect();
        if let Some(session) = &self.session
            && !self.paths.as_ref().is_some_and(|paths| paths.is_remote())
            && self.fresh.id.is_none()
            && (!self.transcript.is_empty()
                || self.goal.is_some()
                || self.started_goal.is_some()
                || self.unconfirmed_input()
                || self.input.goal_commands.in_flight.is_some())
        {
            lines.push(Line::styled("To resume this session:", role("dim")));
            lines.push(Line::raw(format!("quip resume {}", session.id)));
        }
        lines
    }

    /// The footer under a dock modal, which leaves out the running model
    /// job's segment: the modal is what the user looks at.
    fn footer(&self, width: u16) -> [Line<'static>; 2] {
        self.footer_with_jobs(width, false)
    }

    pub(super) fn show_ssh_tip(&self) -> bool {
        self.ssh_tip
            && self.screen == Screen::Chat
            && !self.is_working()
            && !self.pending
            && !self.switching
            && self.running_shell().is_none()
            && self.standalone_timer().is_none()
            && visible_card(self.goal.as_ref()).is_none()
            && self.service_notice.is_none()
            && self.extension_running.is_none()
            && self.editor.is_empty()
            && self.probe.banner.is_none()
            && !self.keymap.text(AppInterrupt).is_empty()
            && !self.attachments.reading
    }

    fn checkout_location(&self, width: usize, room: usize) -> String {
        let directory = self.session.as_ref().map_or_else(
            || short_path(&self.launch_cwd.to_string_lossy()),
            |session| short_path(session.effective_cwd()),
        );
        let mut cwd = safe_text(&directory).replace('\n', " ");
        let mut suffix = String::new();
        if let Some(session) = &self.session
            && !session.name.is_empty()
        {
            let name = safe_text(&session.name);
            if session.parent_id.is_some() {
                let name = name.split_whitespace().collect::<Vec<_>>().join(" ");
                cwd = format!("{} • {cwd}", truncate(&name, (width / 2).max(1), "…"));
            } else {
                suffix = format!(" • {}", name.replace('\n', " "));
            }
        }
        if let Some(label) = &self.git_branch {
            // Keep the commit whole. A narrow footer can still show the
            // branch alone, or leave the space for the chat and its controls.
            let label = safe_text(label).replace('\n', " ");
            let branch = label
                .split_once(" • ")
                .map_or(label.as_str(), |(name, _)| name);
            let available = room.saturating_sub(cwd.width() + 3 + suffix.width());
            if label.width() <= available {
                cwd.push_str(&format!(" ({label})"));
            } else if branch.width() <= available {
                cwd.push_str(&format!(" ({branch})"));
            }
        }
        cwd.push_str(&suffix);
        cwd
    }

    fn footer_with_jobs(&self, width: u16, jobs: bool) -> [Line<'static>; 2] {
        let width = usize::from(width);
        // Reserve room before appending the other controls. Their
        // status and any attachment transfer still take priority.
        let cwd_prefix = if self.anonymous.active() {
            "[anonymous · RAM only] "
        } else if self.fresh.id.is_some() {
            "[unsaved] "
        } else {
            ""
        };
        let controls = jobs && !self.dialog_open() && self.search.is_none();
        let chat = self.keymap.text(TuiInputSubmit);
        let can_chat = controls
            && !self.is_working()
            && self
                .session
                .as_ref()
                .zip(self.branch.as_ref())
                .is_some_and(|(session, branch)| self.can_chat(session, branch));
        const RESUME: &str = " · /goal resume";
        let mut primary = String::new();
        let mut goal_chat = false;
        let mut required = 0;
        let mut action_hint = None;
        if self.live_goal().is_none()
            && let Some(run) = &self.run
            && matches!(run.state, RunState::Interrupted | RunState::Blocked)
        {
            let state = if run.state == RunState::Interrupted {
                "interrupted"
            } else {
                "blocked"
            };
            let mut hint = state.to_owned();
            let unknown = self.visible_unknown(run.id);
            if self.ephemeral && unknown {
                primary.push_str(" · /new");
            } else if (!can_chat || !unknown) && self.engine_recovery().is_none() {
                primary.push_str(" · /run-resume");
            }
            hint.push_str(&primary);
            required = cwd_prefix.width() + hint.width();
            action_hint = Some(hint);
        } else if let Some(goal) = self.live_goal().filter(|_| controls) {
            if self.active_goal() {
                let key = self.keymap.text(AppClear);
                if !key.is_empty() {
                    primary = format!(" · {key} pause");
                }
            } else if !self.is_working() && self.started_goal.is_none() {
                goal_chat = can_chat;
                if self.engine_recovery().is_none() {
                    primary.push_str(RESUME);
                }
            }
            required = cwd_prefix.width()
                + "goal ".width()
                + status_label(goal.status).width()
                + primary.width();
        }
        let load = if self.connection.is_none() && !self.unconfirmed_input() {
            // Update notices take precedence over model activity. Keep the
            // running client's version if it fits beside the notice, even
            // when a connected host is on a different revision.
            match self.models.load_label(Instant::now()) {
                Some(_) if self.service_notice.is_some() => {
                    Some(super::models::LoadLabel::VersionOnly)
                }
                label => label,
            }
        } else {
            None
        };
        // Reserve the primary action first, then any loading or error
        // notice. The version only uses room left after the other controls.
        let mut right = match &load {
            Some(super::models::LoadLabel::Status(text))
                if text.width() + required.max(10) + 2 <= width =>
            {
                Line::styled(text.clone(), role("accent"))
            }
            _ => Line::default(),
        };
        let mut left_width = if right.spans.is_empty() {
            width
        } else {
            width - right.width() - 2
        };
        // Reserve the service notice before optional hints and the path.
        // A notice that cannot fit beside the primary action waits.
        let notice = self.service_notice.as_ref().and_then(|notice| {
            let room = left_width.saturating_sub(required.max(cwd_prefix.width()) + 3);
            let label = notice.label(self.background_job_count() > 0, room);
            (!label.is_empty() && (required == 0 || label.width() <= room)).then_some(label)
        });
        let service_width = notice.as_ref().map_or(0, |s| s.width() + 3);
        let available = left_width.saturating_sub(cwd_prefix.width() + service_width);
        if let Some(hint) = &mut action_hint
            && can_chat
            && !chat.is_empty()
            && !self.ephemeral
        {
            let extra = format!(" · {chat} chat");
            if hint.width() + extra.width() <= available {
                hint.push_str(&extra);
            }
        }
        let mut trailing = None;
        if let Some(goal) = visible_card(self.goal.as_ref()) {
            let goal_action = if goal.status.is_terminal() {
                ""
            } else {
                primary.as_str()
            };
            let room = available.saturating_sub(goal_action.width());
            let status = safe_text(&card_status(goal)).replace('\n', " ");
            let mut caption = format!("goal {}", status.trim_end_matches(RESUME));
            if caption.width() > room && !goal_action.is_empty() {
                let label = format!("goal {}", status_label(goal.status));
                caption = if room > label.width() + 2 {
                    truncate(&caption, room, "…")
                } else {
                    label
                };
            }
            if goal_chat {
                for (key, action) in [
                    (chat, "chat"),
                    (self.keymap.text(AppMessageFollowUp), "queue for goal"),
                ] {
                    let hint = format!(" · {key} {action}");
                    if !key.is_empty() && caption.width() + hint.width() <= room {
                        caption.push_str(&hint);
                    }
                }
            }
            caption.push_str(goal_action);
            if !goal.status.is_terminal() && controls {
                action_hint = Some(caption);
            } else {
                trailing = Some(caption);
            }
        }
        // Fit whole status items before shortening the directory. Appending
        // them after sizing the action could truncate the command itself.
        let mut suffix = String::new();
        let hint_width = action_hint.as_deref().map_or(0, UnicodeWidthStr::width);
        let mut append = |label: &str| {
            let label = safe_text(label).replace('\n', " ");
            if action_hint.is_none() || hint_width + suffix.width() + 3 + label.width() <= available
            {
                suffix.push_str(" • ");
                suffix.push_str(&label);
            }
        };
        if let Some(caption) = trailing {
            append(&caption);
        }
        if let Some(agent) = &self.agent {
            append(&format!("agent {}", agents::state_label(agent.state)));
        }
        if let Some(wait) = &self.gpu_wait
            && self.is_working()
        {
            append(&format!("waiting for GPU: {wait}"));
        }
        if let Some(model) = self.loading_model() {
            append(&format!("loading {model}"));
        }
        if let Some(probe) = self.probe.footer(self.clock.since(self.started)) {
            append(&probe);
        }
        if jobs && let Some(models) = self.model_jobs_footer() {
            append(&models);
        }
        if let Some(notice) = notice {
            suffix.push_str(" • ");
            suffix.push_str(&notice);
        }
        // A short version without a revision may fit when a loading
        // notice does not. Never display it in place of that notice.
        if !right.spans.is_empty()
            || matches!(
                load,
                Some(super::models::LoadLabel::Idle(_) | super::models::LoadLabel::VersionOnly)
            )
        {
            let controls = cwd_prefix.width() + hint_width + suffix.width();
            left_width = add_client_version(&mut right, left_width, controls);
        }
        let cells = left_width.saturating_sub(cwd_prefix.width() + suffix.width());
        let room = if action_hint.is_some() {
            cells.saturating_sub(hint_width + 3)
        } else {
            cells
        };
        let mut cwd = self.checkout_location(width, room);
        if let Some(hint) = action_hint {
            cwd = if hint.width() > cells
                && let Some(shortcut) = primary.strip_prefix(" · ")
                && shortcut.width() <= cells
            {
                shortcut.to_owned()
            } else if room >= 4 && !cwd.is_empty() {
                format!("{} • {hint}", truncate(&cwd, room, "…"))
            } else {
                hint
            };
        } else if !suffix.is_empty() {
            cwd = truncate(&cwd, cells, "…");
        }
        if cwd.is_empty() {
            cwd = suffix.trim_start_matches(" • ").to_owned();
        } else {
            cwd.push_str(&suffix);
        }

        if let Some(transfer) = self.attachments.transfer() {
            cwd = transfer;
        }

        let mut parts = Vec::new();
        let session = self.session.as_ref().map(|session| session.id);
        if let Some(id) = self.anonymous.id
            && session == Some(id)
            && !self.anonymous.lost
            && let Some(label) = self.totals.anonymous_label(id)
        {
            parts.push(label.into());
        }
        let totals = self.totals.shown(session);
        if totals.input > 0 {
            parts.push(format!("↑{}", format_tokens(totals.input)));
        }
        if totals.output > 0 {
            parts.push(format!("↓{}", format_tokens(totals.output)));
        }
        for (prefix, count) in [("R", totals.cache_read), ("W", totals.cache_write)] {
            if count > 0 {
                parts.push(format!("{prefix}{}", format_tokens(count)));
            }
        }
        let latest = self
            .preview
            .as_ref()
            // The last live preview can outlast the checkpoint, even on
            // reconnect. Wait for a measured reply on the new context.
            .filter(|preview| self.pending_context.is_none() && preview.usage.prompt(false) > 0)
            .map(|preview| {
                (
                    &preview.usage,
                    preview
                        .usage
                        .prompt(self.preview_cache_apart.unwrap_or_default()),
                )
            })
            .or_else(|| {
                self.usage
                    .as_ref()
                    .map(|usage| (usage, prompt_tokens(usage, self.model.as_deref())))
            });
        if let Some((usage, prompt)) = latest
            && prompt > 0
            && (usage.cache_read > 0
                || usage.cache_write > 0
                || totals.cache_read > 0
                || totals.cache_write > 0)
        {
            parts.push(format!(
                "CH{:.1}%",
                usage.cache_read as f64 / prompt as f64 * 100.0
            ));
        }
        let (context, auto_compact) = self.effective_profile().map_or((0, false), |profile| {
            (profile.context_tokens, profile.automatic_compaction)
        });
        let used = latest.map_or(0, |(usage, prompt)| prompt.saturating_add(usage.output));
        let meter = if self.pending_context.is_some() {
            Line::default()
        } else {
            context_meter(used, context, self.continuous_meter())
        };
        let reading_model = !self.show_default_model && self.models.state().is_none();
        let (mut context_stat, show_compaction) = if let Some(reason) = self.pending_context {
            (reason.to_owned(), false)
        } else if reading_model {
            ("…".to_owned(), false)
        } else if context == 0 {
            ("?/0".to_owned(), false)
        } else {
            let percent = used as f64 / context as f64 * 100.0;
            (format!("{percent:.1}%"), auto_compact)
        };
        let window = footer_context_window(context);
        let current = self.models.footer_model();
        let mut model = self
            .effective_profile()
            .map(|profile| {
                // An external model shows its label: `(Claude) claude-opus-5-5`.
                let name = current
                    .as_ref()
                    .map_or(profile.model.as_str(), |row| row.label);
                if !current
                    .as_ref()
                    .map_or(self.models.state().is_none(), |row| row.reasoning)
                {
                    return name.to_owned();
                }
                let thinking = if profile.thinking == "off" {
                    "thinking off"
                } else {
                    &profile.thinking
                };
                format!("{name} • {thinking}")
            })
            .or_else(|| {
                if !reading_model {
                    return self.model.clone();
                }
                Some(if self.models.read_failed {
                    "Model unavailable · /model to retry".into()
                } else {
                    "Reading chat model…".into()
                })
            })
            .unwrap_or_else(|| "no-model".into());

        let mut counters = parts.join(" ");
        // Keep the running model distinct from the draft above the levels.
        let prefix = if self.choosing_effort() && !self.allocation_open() {
            "Active: "
        } else {
            ""
        };
        let mut idle = match &load {
            Some(super::models::LoadLabel::Idle(time)) if width > 80 => Some(time.as_str()),
            _ => None,
        };
        // With a meter, one space follows it and one separates the model.
        // Without it both spaces separate the model. Count both so the
        // "combined" qualifier always fits with its rate.
        let mut reserved = prefix.width()
            + counters.width()
            + usize::from(!counters.is_empty())
            + meter.width()
            + 2
            + context_stat.width()
            + window.width()
            + if window.is_empty() { 0 } else { 3 };
        // Reserve speed alongside the ordinary counters before spending
        // spare columns on the unload timer or the longer model name.
        let combined = self
            .mailbox
            .as_ref()
            .filter(|summary| !summary.active_agents.is_empty())
            .and_then(|summary| summary.combined_milli_tokens_per_second);
        let model_width = safe_text(&model).width();
        if let Some(speed) = combined
            .map(|milli| format!(" {}tok/s combined", format_rate(milli as f64 / 1000.0)))
            .or_else(|| {
                self.totals
                    .rate(self.models.profile())
                    .map(|rate| format!(" {}tok/s", format_rate(rate)))
            })
            && reserved + model_width + speed.width() <= width
        {
            counters.push_str(&speed);
            reserved += speed.width();
        }
        if let Some(time) = idle {
            let extra = " • ".width() + IDLE_COUNTDOWN.width() + time.width();
            if reserved + model_width + extra <= width {
                reserved += extra;
            } else {
                idle = None;
            }
        }
        let fits = |name: &str| reserved + safe_text(name).width() <= width;
        let expanded = current.as_ref().and_then(|row| {
            let full = row.expanded?;
            let suffix = model.strip_prefix(row.label)?;
            Some(format!("{full}{suffix}"))
        });
        let qualified = current.and_then(|row| row.provider).and_then(|provider| {
            expanded
                .iter()
                .chain([&model])
                .map(|name| format!("({provider}) {name}"))
                .find(|name| fits(name))
        });
        model = qualified
            .or_else(|| expanded.filter(|name| fits(name)))
            .unwrap_or(model);
        model = safe_text(&model);
        // The policy is independent of the window. Give the model and
        // live counters priority over this optional label.
        const COMPACTION: &str = " (auto-compact)";
        if show_compaction && reserved + model.width() + COMPACTION.width() <= width {
            context_stat.push_str(COMPACTION);
        }
        model.insert_str(0, prefix);
        let stats = footer_stats(
            &counters,
            meter,
            &context_stat,
            &model,
            &window,
            idle,
            width,
        );
        let location = if self.input.closing {
            let waiting = match self.input.close_target {
                _ if self.unconfirmed_input() => "Message delivery unconfirmed",
                _ if self.needs_close_slot() => "Waiting to send stop request…",
                super::close::Target::CancellingAgents(_) => "Waiting for agent cancellation…",
                super::close::Target::CancellingTimer(_) => "Waiting for timer cancellation…",
                super::close::Target::Idle | super::close::Target::Confirmed => {
                    "Waiting for the current command…"
                }
                _ => "Waiting for pause confirmation…",
            };
            let hint = format!(
                "{} detach now · closing after {}s · {waiting}",
                self.keymap.text(AppClear),
                super::close::RECEIPT_WAIT.as_secs()
            );
            Line::styled(truncate(&hint, width, "…"), role("accent"))
        } else if self.input.close_deadline.is_some() {
            Line::styled(
                truncate(
                    &format!(
                        "Press {} again to {}",
                        self.keymap.text(AppClear),
                        if self.anonymous.active() {
                            "close and discard this anonymous chat"
                        } else if self.unconfirmed_input() && !self.editor.is_empty() {
                            if self.input.close_agents.is_some()
                                || !matches!(self.input.close_target, super::close::Target::Idle)
                            {
                                "stop work and close · your local draft will be discarded"
                            } else {
                                "close and discard the draft · message delivery unconfirmed"
                            }
                        } else if self.input.close_agents.is_some() {
                            if self.input_queue.as_ref().is_some_and(|(_, items)| {
                                items.iter().any(|item| item.waiting_for_workspace)
                            }) {
                                "cancel agents and close · queued messages can still run"
                            } else {
                                "stop work, cancel agents and close · /close leaves work running"
                            }
                        } else if matches!(self.input.close_target, super::close::Target::Timer(_))
                        {
                            "cancel timer and close · /close leaves it running"
                        } else if matches!(self.input.close_target, super::close::Target::Turn(_)) {
                            "pause and close · /close leaves saved work running"
                        } else {
                            "close"
                        }
                    ),
                    width,
                    "...",
                ),
                role("accent"),
            )
        } else if let Some(hint) = self.selection_hint(width) {
            // Reuse a footer row so the text under the pointer stays put.
            Line::styled(hint, role("accent"))
        } else {
            cwd.insert_str(0, cwd_prefix);
            let cwd = safe_text(&cwd);
            if !right.spans.is_empty() {
                let left = Line::styled(truncate(&cwd, left_width, "…"), role("dim"));
                pair(left, right, width)
            } else {
                Line::styled(truncate(&cwd, width, "..."), role("dim"))
            }
        };
        [location, stats]
    }

    fn input_border(&self, beside_logo: bool) -> Style {
        if beside_logo && !self.shell_draft() {
            // Match the ring without applying the mark's bold face to the rule.
            Style {
                fg: logo()[0].fg,
                ..Style::default()
            }
        } else {
            self.border_style()
        }
    }

    fn border_style(&self) -> Style {
        if self.shell_draft() {
            return role("bashMode");
        }
        editor_border(
            self.effective_profile()
                .map_or("off", |profile| &profile.thinking),
        )
    }

    pub(super) fn branch_summary_working(&self) -> bool {
        self.tree
            .as_ref()
            .is_some_and(super::tree::Picker::summary_running)
    }

    pub(super) fn spinner(&self) -> char {
        spinner_at(self.clock.since(self.started), 80)
    }

    /// The tool calls of the reply streaming below the transcript, or `None`
    /// when no reply streams. A notice that arrives meanwhile follows it.
    pub(super) fn streaming_reply(&self) -> Option<usize> {
        self.preview
            .as_ref()
            .filter(|preview| preview.phase == TurnPhase::Generating)
            .map(|preview| preview.tools.len())
    }

    /// The streaming reply, and its prompt mark: like the upstream
    /// streaming assistant message, a reply without tool calls marks its first row.
    /// Its calls are drawn as the transcript draws calls that have not
    /// settled: live rows, or pending boxes. Also returns the ID of
    /// each call drawn, with the first of its rows. The notices that arrived
    /// while it streamed follow its text and the tool calls it showed then,
    /// also once it stopped until it is saved.
    fn preview_rows(&self, width: u16, live: &Live<'_>) -> Preview {
        let Some(preview) = &self.preview else {
            return Preview {
                lines: self.transcript.streaming_notice_rows(width, ..),
                ..Preview::default()
            };
        };
        let mut lines = Vec::new();
        let mut calls = Vec::new();
        let mut sources = Vec::new();
        // Only execution replaces streamed tool IDs with the durable ID of
        // the current call. A settings hold can keep the old ID before
        // dispatch, and compaction can keep a discarded or settled call.
        // Neither should add a live row alongside the journal.
        if preview.phase != TurnPhase::Generating {
            if preview.phase == TurnPhase::ExecutingTool
                && let Some(tool) = preview.tools.first()
                && !self.transcript.shows_call(&tool.call_id)
            {
                let spaced = !self.transcript.ends_with_row();
                let (rows, row_sources, _) = self.transcript.tool_preview_rows(
                    &tool.name,
                    &tool.arguments,
                    width,
                    spaced,
                    live,
                    &tool.call_id,
                );
                calls.push((tool.call_id.clone(), usize::from(spaced)));
                lines.extend(rows);
                sources = row_sources;
            }
            lines.extend(self.transcript.streaming_notice_rows(width, ..));
            sources.resize(lines.len(), RowSource::default());
            return Preview {
                lines,
                calls,
                sources,
                ..Preview::default()
            };
        }
        let (reply, reply_sources, clipped) = self.transcript.streaming_rows(
            &preview.text,
            &preview.thinking,
            self.thinking,
            self.thinking_drawn,
            width,
            preview.thinking_offset != 0,
        );
        let inspect = preview.truncated || clipped || self.stream.open();
        if inspect {
            lines.push(self.stream_button(width));
        }
        let first = lines.len();
        sources.resize(first, RowSource::default());
        if first != 0 {
            sources[0] = RowSource::SYNTHETIC;
        }
        sources.extend(reply_sources);
        lines.extend(reply);
        let mark = (preview.tools.is_empty() && lines.len() > first).then_some(first);
        let mut spaced = !lines.is_empty() || !self.transcript.ends_with_row();
        for (call, tool) in preview.tools.iter().enumerate() {
            let notices = self.transcript.streaming_notice_rows(width, call..=call);
            if !notices.is_empty() {
                lines.extend(notices);
                spaced = true;
            }
            let (rows, row_sources, row) = self.transcript.tool_preview_rows(
                &tool.name,
                &tool.arguments,
                width,
                spaced,
                live,
                &tool.call_id,
            );
            calls.push((tool.call_id.clone(), lines.len() + usize::from(spaced)));
            sources.resize(lines.len(), RowSource::default());
            sources.extend(row_sources);
            lines.extend(rows);
            spaced = !row;
        }
        lines.extend(
            self.transcript
                .streaming_notice_rows(width, preview.tools.len()..),
        );
        sources.resize(lines.len(), RowSource::default());
        Preview {
            lines,
            inspect,
            mark,
            calls,
            sources,
        }
    }

    fn picker(&mut self, width: u16, height: u16) -> (Vec<Line<'static>>, (u16, u16)) {
        let view = self.editor.display(width.saturating_sub(2).max(1), 1);
        let query = view.lines.first().cloned().unwrap_or_default();
        let input = Line::raw(format!("> {query}"));
        if self.picker_rename.is_some() {
            let mut lines = vec![
                Line::raw(""),
                rule(width, role("accent")),
                Line::raw(""),
                Line::styled(" Rename Session", Style::new().add_modifier(Modifier::BOLD)),
                Line::raw(""),
                input,
                Line::raw(""),
                Line::styled(
                    format!(
                        " {} to save · {} to cancel",
                        self.keymap.text(TuiInputSubmit),
                        self.keymap.text(TuiSelectCancel)
                    ),
                    role("dim"),
                ),
            ];
            if visible_status(&self.status) {
                lines.push(Line::styled(safe_text(&self.status), role("dim")));
            }
            lines.extend([Line::raw(""), rule(width, role("accent"))]);
            lines.extend(self.footer(width));
            return (lines, (view.cursor.0 + 2, 5));
        }
        let listing = self.picker_rows();
        let rows = &listing.items;
        let standalone = self.session.is_none();
        let compact = standalone && height < 20;
        let cwd_scope = !self.picker_all;
        let title = if cwd_scope {
            "Resume Session (Current Folder)"
        } else {
            "Resume Session (All)"
        };
        let right = Line::from(vec![
            Span::styled(
                if cwd_scope {
                    "◉ Current Folder"
                } else {
                    "○ Current Folder"
                },
                role(if cwd_scope { "accent" } else { "muted" }),
            ),
            Span::styled(" | ", role("muted")),
            Span::styled(
                if cwd_scope { "○ All" } else { "◉ All" },
                role(if cwd_scope { "muted" } else { "accent" }),
            ),
            Span::raw("  "),
            Span::styled("Name: ", role("muted")),
            Span::styled(
                if self.picker_named { "Named" } else { "All" },
                role("accent"),
            ),
            Span::raw("  "),
            Span::styled("Sort: ", role("muted")),
            Span::styled(self.picker_sort_mode().label(), role("accent")),
        ]);
        let path = if self.picker_paths { "on" } else { "off" };
        let mut key_spans = Vec::new();
        for (action, title) in [
            (AppSessionToggleSort, "sort"),
            (AppSessionToggleNamedFilter, "named"),
            (AppSessionDelete, "delete"),
            (AppSessionTogglePath, &format!("path ({path})")),
            (AppSessionRename, "rename"),
        ] {
            let key = self.keymap.text(action);
            if key.is_empty() || (action == AppSessionRename && self.session.is_none()) {
                continue;
            }
            if !key_spans.is_empty() {
                key_spans.push(Span::styled(" · ", role("muted")));
            }
            key_spans.push(Span::styled(key.to_owned(), role("dim")));
            key_spans.push(Span::styled(format!(" {title}"), role("muted")));
        }
        let threaded = self.picker_sort_mode() == super::PickerSort::Threaded
            && self.picker_rename.is_none()
            && self.editor.is_empty();
        if threaded && rows.iter().any(|row| row.coordination.child_count > 0) {
            key_spans.extend([
                Span::styled(" · ", role("muted")),
                Span::styled("←/→", role("dim")),
                Span::styled(" collapse/expand", role("muted")),
            ]);
        }
        let deleting = self.picker_delete.as_ref().map(|(session, _)| session.id);
        let confirming = self.picker_delete.as_ref().filter(|_| !self.pending);
        let (first_hint, second_hint) = if let Some((session, ephemeral)) = confirming {
            // The upstream confirmation header, with Quip's default-No keys.
            let [question, keys] = self.picker_delete_hint(session, *ephemeral, usize::from(width));
            (question, clip_line(keys, usize::from(width)))
        } else if self
            .paths
            .as_ref()
            .is_some_and(quip_runtime::RuntimePaths::is_remote)
            && let Some((style, message)) = self.connection_progress()
        {
            (Line::styled(message, role(style)), Line::from(key_spans))
        } else if self.orphaned_draft.is_some()
            && !self.keymap.display(AppCopyRemoteDraft).is_empty()
        {
            let key = self.keymap.display(AppCopyRemoteDraft);
            (
                Line::styled(
                    format!(
                        "Chat deleted remotely · {key} copy draft text before opening another chat"
                    ),
                    role("warning"),
                ),
                Line::from(key_spans),
            )
        } else if let Some(flash) = self.live_flash() {
            (
                Line::styled(
                    truncate(&flash.text, usize::from(width), "…"),
                    flash.style(),
                ),
                Line::raw(""),
            )
        } else {
            let scope = self.keymap.text(TuiInputTab);
            let mut help = Vec::new();
            if !scope.is_empty() {
                help.push(Span::styled(scope.to_owned(), role("dim")));
                help.push(Span::styled(" scope · ", role("muted")));
            }
            help.push(Span::styled(
                "re:<pattern> regex · \"phrase\" exact",
                role("muted"),
            ));
            (Line::from(help), Line::from(key_spans))
        };
        // The scope is already shown on the right. Drop its duplicate
        // before clipping the title on narrower terminals.
        let title = if title.width() + 1 + right.width() <= usize::from(width) {
            title
        } else {
            "Resume Session"
        };
        let title = pair(
            Line::styled(title, Style::new().add_modifier(Modifier::BOLD)),
            right,
            usize::from(width),
        );
        let mut lines = Vec::new();
        if !compact {
            lines.extend([Line::raw(""), rule(width, role("accent")), Line::raw("")]);
        }
        if !compact || height >= 8 {
            lines.push(title);
        }
        if !compact || height >= 12 || confirming.is_some() || self.live_flash().is_some() {
            lines.extend([first_hint, second_hint]);
        }
        if !compact {
            lines.push(Line::raw(""));
        }
        let input_row = lines.len() as u16;
        lines.push(input);
        if !compact {
            lines.push(Line::raw(""));
        }

        let show_status = !compact && visible_status(&self.status);
        let show_count = !compact || height >= 8;
        let available = if standalone {
            // One trailing terminal row in regular mode, then any status,
            // scroll counter and bottom border. Keep the choice visible.
            let reserved = lines.len()
                + 1
                + usize::from(show_count)
                + usize::from(show_status)
                + if compact { 0 } else { 2 };
            usize::from(height).saturating_sub(reserved).max(1)
        } else {
            usize::from(height).saturating_sub(12).clamp(1, 10)
        };
        let window = listing.window(self.selected, available);
        if rows.is_empty() {
            let mut empty = match (self.picker_named, cwd_scope) {
                (true, true) => "  No named sessions in current folder.",
                (true, false) => "  No named sessions found.",
                (false, true) => "  No sessions in current folder.",
                (false, false) => "  No sessions found",
            }
            .to_owned();
            let mut suggestions = Vec::new();
            for (enabled, action, label) in [
                (self.picker_named, AppSessionToggleNamedFilter, "show all"),
                (cwd_scope, TuiInputTab, "view all"),
            ] {
                let key = self.keymap.text(action);
                if enabled && !key.is_empty() {
                    suggestions.push(format!("{key} to {label}"));
                }
            }
            if !suggestions.is_empty() {
                empty.push_str(&format!(" Press {}.", suggestions.join(", or ")));
            }
            lines.push(Line::styled(empty, role("dim")));
        }
        for index in window.clone() {
            if available > 1
                && let Some(title) = listing.heading(index, window.start)
            {
                lines.push(Line::styled(
                    format!(" {title}"),
                    role("accent").add_modifier(Modifier::BOLD),
                ));
            }
            let row = rows[index];
            let selected = index == self.selected;
            let cwd = short_path(&row.session.cwd);
            let agent = row.coordination.agent.as_ref();
            let agent_state = row.coordination.state_label();
            let goal = visible_card(row.goal.as_ref());
            let objective = goal
                .map(|goal| goal.objective.as_str())
                .or_else(|| agent.map(|agent| agent.objective.as_str()));
            let title = if row.session.name.is_empty() {
                row.first_prompt
                    .as_deref()
                    .or(objective)
                    .or_else(|| row.shell.map(|_| "Shell command"))
                    .unwrap_or("(empty session)")
            } else {
                &row.session.name
            };
            let mut name_style = if row.session.name.is_empty() {
                Style::default()
            } else {
                role("warning")
            };
            if self
                .session
                .as_ref()
                .is_some_and(|session| session.id == row.session.id)
            {
                name_style = role("accent");
            }
            let confirming = deleting == Some(row.session.id);
            if confirming {
                name_style = role("error");
            }
            if selected {
                name_style = name_style.add_modifier(Modifier::BOLD);
            }
            let name = match objective.filter(|objective| *objective != title) {
                Some(objective) => format!("{title} · {objective}"),
                None => title.to_owned(),
            };
            let name = safe_text(&name)
                .split_whitespace()
                .collect::<Vec<_>>()
                .join(" ");
            let state = match row
                .run
                .as_ref()
                .filter(|_| !row.assignment_closed())
                .map(|run| run.state)
            {
                Some(RunState::Running) => " running",
                Some(RunState::Waiting)
                    if row.run.as_ref().is_some_and(super::retry::backing_off) =>
                {
                    " retrying"
                }
                Some(RunState::Waiting) => " waiting",
                Some(RunState::Paused) => " paused",
                Some(RunState::Blocked) => " blocked",
                Some(RunState::Interrupted) => " interrupted",
                _ => "",
            };
            let mut marker = if row.ephemeral {
                "[ephemeral] ".to_owned()
            } else {
                String::new()
            };
            if threaded {
                if agent.is_some() {
                    let indent = row
                        .coordination
                        .depth
                        .saturating_sub(1)
                        .saturating_mul(2)
                        .min(usize::from(width) / 4);
                    marker.push_str(&" ".repeat(indent));
                }
                if row.session.parent_id.is_some() {
                    marker.push_str("└─ ");
                }
                if row.coordination.child_count > 0 {
                    marker.push_str(if self.picker_collapsed.contains(&row.session.id) {
                        "▸ "
                    } else {
                        "▾ "
                    });
                }
            }
            let cursor = if selected { "› " } else { "  " };
            let age = format_age(row.last_activity(), self.clock.now_ms());
            let right = if self.picker_paths {
                format!("{} {} {} {age}", cwd, row.session.id, row.message_count)
            } else if !cwd_scope {
                let project = row
                    .coordination
                    .project
                    .as_deref()
                    .map(short_path)
                    .unwrap_or(cwd);
                let project = picker_project(&project, usize::from(width) / 3);
                format!("{project} {} {age}", row.message_count)
            } else {
                format!("{} {age}", row.message_count)
            };
            let state = if agent_state == Some(state.trim()) {
                ""
            } else {
                state
            };
            let mut right = match goal {
                Some(goal) => {
                    let status = status_label(goal.status);
                    let run_state = if state.trim_start() == status {
                        ""
                    } else {
                        state
                    };
                    format!("{right}{run_state} goal {status}")
                }
                None => format!("{right}{state}"),
            };
            if row.shell == Some(SessionShellActivity::Running) {
                right.push_str(" shell running");
            }
            let badges = row
                .coordination
                .mail
                .as_ref()
                .map(crate::agent_lines::resume_badges)
                .unwrap_or_default();
            let right = if badges.is_empty() {
                right
            } else {
                format!("{badges} · {right}")
            };
            let counts = row.coordination.agent_counts();
            let right = if counts.is_empty() {
                right
            } else {
                format!("{counts} · {right}")
            };
            // Show what keeps a turnless chat active even when there is
            // little room for the path, counts and badges.
            let background = row.coordination.background;
            let right = match (background.running_job, background.standalone_timer) {
                _ if row.assignment_closed() => right,
                (true, true) => format!("background job · timer · {right}"),
                (true, false) => format!("background job · {right}"),
                (false, true) => format!("timer · {right}"),
                (false, false) => right,
            };
            // Keep the assignment state ahead of counts and mail badges
            // so a narrow screen still distinguishes a finished parent
            // from its active descendants.
            let right = match agent.zip(agent_state) {
                Some((agent, label)) if row.assignment_closed() => {
                    format!("history · {label} · {} · {right}", agent.model)
                }
                Some((agent, label)) => format!("agent {label} · {} · {right}", agent.model),
                None => right,
            };
            let name_width = usize::from(width)
                .saturating_sub(cursor.width() + marker.width() + right.width() + 2)
                .max(10);
            let left = Line::from(vec![
                Span::styled(cursor, role("accent")),
                Span::styled(marker, role("dim")),
                Span::styled(truncate(&name, name_width, "…"), name_style),
            ]);
            let left_width = left.width();
            let mut spans = left.spans;
            spans.push(Span::raw(
                " ".repeat(
                    usize::from(width)
                        .saturating_sub(left_width + right.width())
                        .max(1),
                ),
            ));
            let occupied: usize = spans.iter().map(Span::width).sum();
            let available = usize::from(width).saturating_sub(occupied);
            spans.push(Span::styled(
                truncate(&safe_text(&right), available, "..."),
                role(if confirming { "error" } else { "dim" }),
            ));
            let row = clip_line(Line::from(spans), usize::from(width));
            lines.push(if selected {
                row.style(role("selectedBg"))
            } else {
                row
            });
        }
        if show_count && window.len() < rows.len() {
            lines.push(Line::styled(
                format!("  ({}/{})", self.selected + 1, rows.len()),
                role("dim"),
            ));
        }
        if show_status {
            lines.push(Line::styled(safe_text(&self.status), role("dim")));
        }
        if !compact {
            lines.extend([Line::raw(""), rule(width, role("accent"))]);
        }
        if self.session.is_some() {
            lines.extend(self.footer(width));
        }
        (lines, (view.cursor.0 + 2, input_row))
    }
}

/// Mark whole graphemes touching these display cells, preserving the span styles.
fn paint_inline_cells(line: &mut Line<'static>, cells: std::ops::Range<usize>, modifier: Modifier) {
    let mut cell = 0;
    let mut index = 0;
    while index < line.spans.len() {
        let span = &line.spans[index];
        let next = cell + span.width();
        if cells.start < next {
            let mut from = 0;
            let mut to = span.content.len();
            let mut offset = cell;
            for (byte, grapheme) in span.content.grapheme_indices(true) {
                if offset >= cells.end {
                    to = byte;
                    break;
                }
                offset += grapheme.width();
                if offset <= cells.start {
                    from = byte + grapheme.len();
                }
            }
            let mut replacement = Vec::with_capacity(3);
            if from > 0 {
                replacement.push(Span::styled(span.content[..from].to_owned(), span.style));
            }
            replacement.push(Span::styled(
                span.content[from..to].to_owned(),
                span.style.add_modifier(modifier),
            ));
            if to < span.content.len() {
                replacement.push(Span::styled(span.content[to..].to_owned(), span.style));
            }
            let count = replacement.len();
            line.spans.splice(index..=index, replacement);
            index += count;
        } else {
            index += 1;
        }
        cell = next;
        if cell >= cells.end {
            return;
        }
    }
    // A cursor can sit one cell beyond the text.
    line.spans
        .push(Span::raw(" ".repeat(cells.start.saturating_sub(cell))));
    line.spans
        .push(Span::styled(" ", Style::new().add_modifier(modifier)));
}

/// Draw the jump button on `row` between `area` and the scrollbar column at
/// `right`, the way upstream composites it over the transcript.
fn jump_button(
    buffer: &mut ratatui::buffer::Buffer,
    area: Rect,
    row: u16,
    right: u16,
    bottom: &str,
) -> Option<(u16, std::ops::Range<u16>)> {
    let label = truncate(
        &format!(" ↓ Jump to latest message · {bottom} "),
        usize::from(area.width),
        "",
    );
    let column = area.x + (area.width - label.width() as u16) / 2;
    let text = truncate(&label, usize::from(right.saturating_sub(column)), "");
    let end = column + text.width() as u16;
    if end == column {
        return None;
    }
    if column > area.x && buffer[(column - 1, row)].symbol().width() > 1 {
        buffer[(column - 1, row)].set_symbol(" ");
    }
    for x in column..end {
        buffer[(x, row)].reset();
    }
    let style = role("text").patch(role("selectedBg"));
    buffer.set_stringn(column, row, &text, usize::from(end - column), style);
    Some((row, column..end))
}
fn render_rows(frame: &mut Frame, area: Rect, offset: u16, lines: Vec<Line<'static>>) {
    for (row, line) in lines.into_iter().enumerate() {
        frame.render_widget(
            line,
            Rect::new(area.x, area.y + offset + row as u16, area.width, 1),
        );
    }
}

pub(super) fn visible_status(status: &str) -> bool {
    !matches!(
        status,
        "" | "Connecting to daemon..."
            | "Attached. /quit detaches. /pause pauses active work."
            | "Command accepted."
            | "Submitting prompt..."
            | "Search chats. Enter attaches without starting a turn; Esc returns."
    )
}

/// The title and the activity line share the same animation at different speeds.
pub(super) fn spinner_at(elapsed: Duration, frame_ms: u128) -> char {
    const FRAMES: [char; 10] = ['⠋', '⠙', '⠹', '⠸', '⠼', '⠴', '⠦', '⠧', '⠇', '⠏'];
    FRAMES[(elapsed.as_millis() / frame_ms) as usize % FRAMES.len()]
}

// One closing border, one blank column, and the nine-column Q.
const EDITOR_LOGO_COLUMNS: u16 = 11;

fn close_editor(lines: &mut [Line<'static>], width: u16, border: Style, frame: usize) {
    let last = lines.len() - 1;
    for (i, line) in lines.iter_mut().enumerate() {
        let spaces = usize::from(width).saturating_sub(line.width());
        if spaces != 0 {
            line.spans.push(Span::raw(" ".repeat(spaces)));
        }
        let edge = if i == 0 {
            "╮"
        } else if i == last {
            "╯"
        } else {
            "│"
        };
        line.spans.push(Span::styled(edge, border));
    }
    let [violet, blue] = logo();
    let marks = rotating_logo::render_footer_frame(frame, violet, blue);
    for (row, mark) in lines[last - 2..].iter_mut().zip(marks) {
        row.spans.push(Span::raw(" "));
        row.spans.extend(mark.spans);
    }
}

fn rule(width: u16, style: Style) -> Line<'static> {
    Line::styled("─".repeat(usize::from(width)), style)
}

/// The reference agent's startup header: the version, key hints and intro. The
/// listing of the chat's resources follows it. The upstream `quietStartup`
/// trims it: `header` keeps the logo, version and key hints, and `true` draws
/// no header at all. Either way the listing then shows only its diagnostics.
fn header(
    width: u16,
    expanded: bool,
    frame: usize,
    quiet: quip_types::QuietStartup,
    keys: &Hints,
) -> Vec<Line<'static>> {
    if quiet == quip_types::QuietStartup::On {
        return Vec::new();
    }
    let version = format!("v{}", env!("CARGO_PKG_VERSION"));
    let intro =
        "Quip can explain its own features and look up its docs. Ask it how to use or extend Quip.";
    let mut lines = vec![
        Line::raw(""),
        Line::from(Span::styled(version, role("dim"))),
    ];
    let key = |action| keys.text(action);
    let pair = |a, b| match (key(a), key(b)) {
        ("", key) | (key, "") => key.to_owned(),
        (a, b) => format!("{a}/{b}"),
    };
    if expanded {
        let twice = match key(AppClear) {
            "" => String::new(),
            clear => format!("{clear} twice"),
        };
        let cycle = pair(AppModelCycleForward, AppModelCycleBackward);
        let hints = [
            (key(AppInterrupt), "to interrupt"),
            (key(AppClear), "to clear"),
            (&twice, "to exit"),
            (key(AppExit), "to exit (empty)"),
            (key(AppSuspend), "to suspend"),
            (key(TuiEditorDeleteToLineEnd), "to delete to end"),
            (key(AppThinkingCycle), "to cycle thinking level"),
            (&cycle, "to cycle models"),
            (key(AppModelSelect), "to select model"),
            (key(AppToolsExpand), "to expand tools"),
            (key(AppThinkingToggle), "to expand thinking"),
            (key(AppEditorExternal), "for external editor"),
            ("/", "for commands"),
            ("!", "to run bash"),
            ("!!", "to run bash (no context)"),
            (key(AppMessageFollowUp), "to queue follow-up"),
            (key(AppMessageDequeue), "to edit all queued messages"),
            (
                key(AppClipboardPasteImage),
                "to paste files on macOS, images, or text",
            ),
            ("drop files", "to attach"),
        ];
        for (index, (key, text)) in hints
            .into_iter()
            .filter(|(key, _)| !key.is_empty())
            .enumerate()
        {
            let pad = if index == 0 { "" } else { " " };
            lines.push(Line::from(vec![
                Span::styled(format!("{pad}{key}"), role("dim")),
                Span::styled(format!(" {text}"), role("muted")),
            ]));
        }
    } else {
        let exit = pair(AppClear, AppExit);
        let label = match (key(AppClear), key(AppExit)) {
            ("", _) => "exit",
            (_, "") => "clear",
            _ => "clear/exit",
        };
        let hints = [
            (key(AppInterrupt), "interrupt"),
            (&exit, label),
            ("/", "commands"),
            ("!", "bash"),
            (key(AppToolsExpand), "more"),
        ];
        let mut first = Vec::new();
        for (key, text) in hints.into_iter().filter(|(key, _)| !key.is_empty()) {
            if !first.is_empty() {
                first.push(Span::styled(" · ", role("muted")));
            }
            first.push(Span::styled(key.to_owned(), role("dim")));
            first.push(Span::styled(format!(" {text}"), role("muted")));
        }
        lines.push(Line::from(first));
        let extra = if quiet == quip_types::QuietStartup::Off {
            " and loaded resources"
        } else {
            ""
        };
        let onboarding = match key(AppToolsExpand) {
            "" => "Use /hotkeys to show the keyboard shortcuts.".into(),
            expand => format!("Press {expand} to show full startup help{extra}."),
        };
        lines.push(Line::from(vec![
            Span::raw(" "),
            Span::styled(onboarding, role("dim")),
        ]));
    }
    lines.push(Line::raw(""));
    layout_header_help(&mut lines, width, expanded, frame);
    // The intro wraps at its spaces, as the reference agent's `Text` does.
    lines.extend(
        super::listing::wrap(
            &[Span::raw(intro)],
            usize::from(width.saturating_sub(1).max(1)),
            Style::default(),
        )
        .into_iter()
        .map(|line| pad_line(line, role("dim"))),
    );
    lines.push(Line::raw(""));
    lines
}

fn wide_logo(width: u16, expanded: bool) -> bool {
    width >= 96 || (expanded && width >= 64)
}

/// Share rows with the Q where possible. Leave the last column free
/// for the scrollbar when scrolling back to the expanded help.
fn layout_header_help(lines: &mut Vec<Line<'static>>, width: u16, expanded: bool, frame: usize) {
    let [violet, blue] = logo();
    let columns = usize::from(width.saturating_sub(1).max(1));
    let marks = if wide_logo(width, expanded) {
        Vec::from(rotating_logo::render_frame(frame, violet, blue))
    } else {
        let [top, bottom] = rotating_logo::render_compact_frame(frame, violet, blue);
        vec![Line::default(), top, bottom]
    };
    if !expanded {
        // Drop complete trailing hints until the row fits or only the
        // first shortcut and label remain.
        let row = &mut lines[2];
        let space = columns.saturating_sub(marks[2].width());
        while row.spans.len() > 2 && row.width() > space {
            row.spans.truncate(row.spans.len() - 3);
        }
    }
    let mut below = 0;
    if marks[2].width() <= columns {
        below = marks.len();
        for (index, mark) in marks.into_iter().enumerate() {
            if lines[index].width() + mark.width() <= columns {
                lines[index].spans.splice(0..0, mark.spans);
            } else {
                // Move the whole hint below the logo, keeping the key intact.
                lines.insert(index, mark);
            }
        }
    }
    for index in (below..lines.len()).rev() {
        if lines[index].width() > columns {
            let spans = &mut lines[index].spans;
            if let Some(first) = spans.first_mut() {
                first.content = first.content.trim_start().to_owned().into();
            }
            let indent = usize::from(columns > 1);
            let mut wrapped = super::listing::wrap(spans, columns - indent, Style::default());
            if indent > 0 {
                for line in &mut wrapped {
                    line.spans.insert(0, Span::raw(" "));
                }
            }
            lines.splice(index..=index, wrapped);
        }
    }
}

/// Keep the same ten columns on every terminal. Round to the nearest
/// quarter cell, reserving the last quarter for a completely full window.
fn context_meter(used: u64, context: u64, solid: bool) -> Line<'static> {
    if context == 0 {
        return Line::default();
    }
    let cells: usize = if solid { 10 } else { 8 };
    let steps = cells * 4;
    let filled = if used >= context {
        steps
    } else {
        let quarters =
            (u128::from(used) * steps as u128 + u128::from(context / 2)) / u128::from(context);
        (quarters as usize).min(steps - 1)
    };
    // Put the same track under the partial block as under the empty cells.
    // A terminal otherwise paints the rest of that block in its default background.
    use ratatui::style::Color;
    let accent = role("accent");
    let ink = if solid {
        Color::Indexed(183)
    } else {
        accent.fg.unwrap_or(Color::Indexed(183))
    };
    let track = Style::new().bg(Color::Indexed(60)).fg(ink);
    let full = filled / 4;
    let edge = filled % 4;
    let mut bar = Line::default();
    if !solid {
        bar.push_span(Span::styled("◖", accent));
    }
    if full > 0 {
        bar.push_span(Span::styled(" ".repeat(full), Style::new().bg(ink)));
    }
    if edge > 0 {
        let block = ["", "▎", "▌", "▊"][edge];
        bar.push_span(Span::styled(block, track));
    }
    let empty = cells - full - usize::from(edge > 0);
    if empty > 0 {
        bar.push_span(Span::styled(" ".repeat(empty), track));
    }
    if !solid {
        bar.push_span(Span::styled("◗", accent));
    }
    bar
}

#[test]
fn solid_meter_paints_the_entire_track_and_reserves_the_last_quarter() {
    let meter = context_meter(99, 100, true);
    assert_eq!(meter.to_string(), "         ▊");
    assert_eq!(meter.width(), 10);
    assert!(meter.spans.iter().all(|span| span.style.bg.is_some()));
    assert_eq!(context_meter(50, 100, true).spans[0].width(), 5);
}

#[test]
fn context_meter_tracks_usage_even_at_large_or_overfull_windows() {
    for solid in [false, true] {
        assert_eq!(context_meter(0, 0, solid).width(), 0);
        let cells: usize = if solid { 10 } else { 8 };
        let track_cells = |used, context| {
            let line = context_meter(used, context, solid);
            assert_eq!(line.width(), 10);
            let mut spans = line.spans;
            if !solid {
                assert_eq!(spans.remove(0).content, "◖");
                assert_eq!(spans.pop().unwrap().content, "◗");
            }
            spans
                .into_iter()
                .flat_map(|span| {
                    let bg = span.style.bg.unwrap();
                    span.content.chars().map(|ch| (ch, bg)).collect::<Vec<_>>()
                })
                .collect::<Vec<_>>()
        };
        let empty = track_cells(0, 100)[0].1;
        let full = track_cells(100, 100)[0].1;
        assert_ne!(empty, full);
        for quarters in 0..=cells * 4 {
            let bar = track_cells(quarters as u64, (cells * 4) as u64);
            assert_eq!(bar.len(), cells);
            for (i, cell) in bar.into_iter().enumerate() {
                let expected = match quarters.saturating_sub(4 * i) {
                    0 => (' ', empty),
                    1 => ('▎', empty),
                    2 => ('▌', empty),
                    3 => ('▊', empty),
                    _ => (' ', full),
                };
                assert_eq!(cell, expected);
            }
        }
        assert_eq!(track_cells(99, 100).last(), Some(&('▊', empty)));
        assert_eq!(track_cells(u64::MAX, 100), vec![(' ', full); cells]);
        assert_eq!(track_cells(u64::MAX, u64::MAX), track_cells(1, 1));
        assert_eq!(track_cells(u64::MAX / 2, u64::MAX), track_cells(1, 2));
    }
}

/// Keep exact binary and decimal window sizes in their familiar units.
fn exact_window_label(tokens: u64) -> Option<String> {
    if tokens == 0 {
        return Some(String::new());
    }
    for (unit, label) in [(1 << 20, "M"), (1_000_000, "M"), (1024, "K"), (1000, "K")] {
        if tokens.is_multiple_of(unit) {
            return Some(format!("{}{label}", tokens / unit));
        }
    }
    None
}

/// Keep the exact setting available in the picker and change notices.
pub(super) fn context_window(tokens: u64) -> String {
    exact_window_label(tokens).unwrap_or_else(|| tokens.to_string())
}

pub(crate) fn footer_context_window(tokens: u64) -> String {
    if let Some(label) = exact_window_label(tokens) {
        return label;
    }
    if tokens < 1_000 {
        return tokens.to_string();
    }
    // Round to tenths, promoting 1000.0k to 1.0M.
    let (unit, suffix) = if tokens < 999_950 {
        (1_000, "k")
    } else {
        (1_000_000, "M")
    };
    let tenths = (u128::from(tokens) * 10 + unit / 2) / unit;
    format!("{}.{}{suffix}", tenths / 10, tenths % 10)
}

fn client_version(build: quip_runtime::BuildIdentity) -> String {
    let mut text = format!("v{}", build.version());
    if let Some(hash) = build.commit()
        && hash.len() >= 8
        && hash.bytes().all(|b| b.is_ascii_hexdigit())
    {
        text.push('-');
        text.push_str(&hash[..8].to_ascii_lowercase());
    }
    text
}

/// The same two cells separate the version from the model notice or
/// from the left-hand controls when there is no notice.
fn add_client_version(right: &mut Line<'static>, left_width: usize, controls: usize) -> usize {
    static VERSION: std::sync::LazyLock<String> =
        std::sync::LazyLock::new(|| client_version(quip_runtime::build_identity()));
    let reserved = VERSION.len() + 2;
    if left_width < controls.max(10) + reserved {
        return left_width;
    }
    if !right.spans.is_empty() {
        right.push_span("  ");
    }
    right.push_span(Span::styled(VERSION.as_str(), role("dim")));
    left_width - reserved
}

const IDLE_COUNTDOWN: &str = "automatically unloading in ";

fn footer_stats(
    counters: &str,
    meter: Line<'static>,
    gauge: &str,
    model: &str,
    window: &str,
    idle: Option<&str>,
    width: usize,
) -> Line<'static> {
    // Drop whole counters before clipping the model. Neither a clipped
    // window nor half a percentage would be a truthful number.
    const BULLET: &str = " • ";
    let between = if window.is_empty() { "" } else { BULLET };
    let model_width = model.width();
    // Keep the ordinary layout on narrow terminals. A countdown is
    // optional and must fit beside the whole model and context meter.
    let timed = idle
        .filter(|_| width > 80)
        .map(|time| format!("{window}{between}{IDLE_COUNTDOWN}{time}"))
        .filter(|label| {
            meter.width() + gauge.width() + 2 + model_width + BULLET.width() + label.width()
                <= width
        });
    let window = timed.as_deref().unwrap_or(window);
    let separator = if window.is_empty() { "" } else { BULLET };
    let right_width = model_width + separator.width() + window.width();
    let show_meter =
        !meter.spans.is_empty() && meter.width() + 1 + gauge.width() + right_width < width;
    let meter_width = if show_meter { meter.width() + 1 } else { 0 };
    let gauge = if gauge.width() + window.width() + 2 <= width {
        gauge
    } else if window.is_empty() {
        return Line::styled(truncate(gauge, width, ""), role("dim"));
    } else if window.width() > width {
        return Line::default();
    } else {
        ""
    };
    // Keep the meter anchored to the left as counters appear or grow.
    let mut line = Line::default().style(role("dim"));
    if show_meter {
        line.spans.extend(meter.spans);
        line.push_span(" ");
    }
    // A single gap can keep the full model name visible at 80 columns.
    let gap = if show_meter { 1 } else { 2 };
    let mut stats = gauge.to_owned();
    let mut left_width = meter_width + gauge.width();
    for counter in counters.split_whitespace() {
        let extra = 1 + counter.width();
        if left_width + extra + gap + right_width > width {
            break;
        }
        stats.push(' ');
        stats.push_str(counter);
        left_width += extra;
    }
    let room = width.saturating_sub(left_width + gap + separator.width() + window.width());
    // Short names can fit in fewer columns than a useful abbreviation.
    let right = if room < model_width.min(3) && !window.is_empty() {
        window.to_owned()
    } else {
        format!("{}{separator}{window}", truncate(model, room, "…"))
    };
    let padding = width.saturating_sub(left_width + right.width());
    line.push_span(format!("{stats}{}{right}", " ".repeat(padding)));
    line
}

impl ServiceNotice {
    fn label(&self, running_jobs: bool, width: usize) -> String {
        match self {
            Self::Connection(label) => truncate(&safe_text(label).replace('\n', " "), width, "…"),
            Self::Building => "building update".into(),
            Self::Installing(Some(revision)) => format!("installing update {revision}"),
            Self::Installing(None) => "installing an update".into(),
            Self::RollbackStartFailed => {
                truncate("update recovery · daemon start failed", width, "…")
            }
            Self::AwaitingActivation => "update awaiting activation".into(),
            Self::Queued(revision) => {
                let state = if running_jobs {
                    "waits for jobs"
                } else {
                    "queued"
                };
                if let Some(revision) = revision {
                    let label = format!("update {revision} {state}");
                    if label.width() <= width {
                        return label;
                    }
                }
                format!("update {state}")
            }
        }
    }
}

#[test]
fn ssh_update_progress_keeps_the_host_visible_without_moving_the_context_meter() {
    let mut app = super::tests::attached();
    app.git_branch = Some("long-branch".repeat(12));
    for width in [32, 80] {
        let before = app.footer_with_jobs(width, true);
        for label in ["local update ready", "remote update building"] {
            app.update(crate::network::Update::ServiceNotice(Some(
                ServiceNotice::Connection(label.into()),
            )));
            let [location, meter] = app.footer_with_jobs(width, true);
            assert!(location.to_string().ends_with(label), "{location}");
            assert!(location.width() <= usize::from(width));
            assert_eq!(meter, before[1]);
        }
        app.update(crate::network::Update::ServiceNotice(None));
        assert_eq!(app.footer_with_jobs(width, true), before);
    }
}

#[test]
fn checkout_yields_whole_fields_to_narrow_footer_controls() {
    let mut app = super::tests::attached();
    app.session.as_mut().unwrap().cwd = "/作業".into();
    app.git_branch = Some("main • 1234abcd".into());
    for name in ["", "A"] {
        app.session.as_mut().unwrap().name = name.into();
        let suffix = if name.is_empty() { "" } else { " • A" };
        let full = format!("/作業 (main • 1234abcd){suffix}");
        let branch = format!("/作業 (main){suffix}");
        let path = format!("/作業{suffix}");
        for width in path.width()..=full.width() + 1 {
            let text = app.footer(width as u16)[0].to_string();
            let expected = if width >= full.width() {
                &full
            } else if width >= branch.width() {
                &branch
            } else {
                &path
            };
            assert_eq!(text.trim_end(), expected);
        }
    }
}

#[test]
fn the_build_notice_survives_a_long_project_directory() {
    let mut app = super::fresh::tests::blank();
    app.git_branch = Some("long-branch".repeat(12));
    app.service_notice = Some(ServiceNotice::Building);
    for width in [40, 80] {
        let line = app.footer_with_jobs(width, true)[0].to_string();
        assert!(line.starts_with("[unsaved] "), "{line}");
        assert!(line.contains("building update"), "{line}");
        assert!(line.width() <= usize::from(width));
    }
    app.service_notice = None;
    assert!(
        !app.footer_with_jobs(80, true)[0]
            .to_string()
            .contains("building update")
    );
}

#[test]
fn connected_update_keeps_the_client_version_when_space_permits() {
    use crate::app::{models::tests::installed_state, tests::chat_model_update};
    use crate::network::Update;
    let mut app = super::tests::attached();
    let state = installed_state(&app);
    chat_model_update(&mut app, &state, None);
    app.update(Update::ModelLoad {
        session_id: state.session_id,
        model: state.display.model.clone(),
        observed: Instant::now(),
        load: quip_types::ModelLoad::Active,
    });
    let version = client_version(quip_runtime::build_identity());
    for label in [
        "Local · installing Quip",
        "Remote · update recovery · daemon start failed",
    ] {
        app.update(Update::ServiceNotice(Some(ServiceNotice::Connection(
            label.into(),
        ))));
        let [wide, _] = app.footer_with_jobs(120, true);
        assert!(
            wide.to_string().contains(label) && wide.to_string().ends_with(&version),
            "{wide}"
        );
        let [narrow, _] = app.footer_with_jobs((label.width() + 6) as u16, true);
        assert!(narrow.to_string().ends_with(label), "{narrow}");
    }
}

#[test]
fn failed_update_restart_replaces_the_install_notice_until_recovery() {
    use crate::network::Update;
    let mut app = super::tests::attached();
    let footer = |app: &App, width| app.footer_with_jobs(width, true)[0].to_string();
    app.update(Update::ServiceNotice(Some(ServiceNotice::Installing(None))));
    assert!(footer(&app, 80).contains("installing"));
    app.update(Update::ServiceNotice(Some(
        ServiceNotice::RollbackStartFailed,
    )));
    assert!(footer(&app, 80).ends_with("update recovery · daemon start failed"));
    let narrow = footer(&app, 32);
    assert!(narrow.contains("update recovery") && narrow.width() <= 32);
    app.update(Update::ServiceNotice(None));
    assert!(!footer(&app, 80).contains("recovery"));
}

#[test]
fn queued_update_tracks_jobs_without_waiting_for_another_service_poll() {
    use crate::network::Update;
    let mut app = super::tests::attached();
    let session_id = app.session.as_ref().unwrap().id;
    app.git_branch = Some("long-branch".repeat(12));
    let footer = |app: &App, width| app.footer_with_jobs(width, true)[0].to_string();
    let queued = ServiceNotice::Queued(Some("deadbeef".into()));
    app.update(Update::ServiceNotice(Some(queued)));
    assert!(footer(&app, 80).ends_with("update deadbeef queued"));
    app.update(Update::MailboxSummary {
        session_id,
        summary: Some(Box::new(quip_types::MailboxSummary {
            running_jobs: 1,
            ..Default::default()
        })),
    });
    assert!(footer(&app, 80).ends_with("update deadbeef waits for jobs"));
    assert!(footer(&app, 30).ends_with("update waits for jobs"));
    app.update(Update::ServiceNotice(Some(ServiceNotice::Building)));
    assert!(footer(&app, 80).ends_with("building update"));
    app.update(Update::ServiceNotice(Some(ServiceNotice::Queued(None))));
    assert!(footer(&app, 80).ends_with("update waits for jobs"));
    app.update(Update::MailboxSummary {
        session_id,
        summary: None,
    });
    assert!(footer(&app, 80).ends_with("update queued"));
    app.update(Update::ServiceNotice(None));
    assert!(!footer(&app, 80).contains("update"));
}

#[test]
fn footer_compaction_label_is_independent_of_the_window_choice() {
    use super::tests::{attached, chat_model_update, model_state};
    let mut app = attached();
    let mut state = model_state(&app);
    for (pin, window) in [(Some(524_288), "512K"), (None, "1M")] {
        for automatic in [true, false] {
            state.preferences.revision += 1;
            state.preferences.context_tokens = pin;
            state.display.context_tokens = pin.unwrap_or(state.context_limit);
            state.display.automatic_compaction = automatic;
            chat_model_update(&mut app, &state, None);
            let stats = app.footer(120)[1].to_string();
            assert!(stats.ends_with(window), "{stats}");
            assert_eq!(stats.contains("% (auto-compact)"), automatic, "{stats}");
            assert!(!stats.contains("(auto)"), "{stats}");
        }
    }
}

#[test]
fn footer_drops_the_compaction_label_before_the_meter_or_model() {
    use super::tests::{attached, chat_model_update, model_state};
    let mut app = attached();
    let mut state = model_state(&app);
    state.preferences.context_tokens = Some(524_288);
    state.display.context_tokens = 524_288;
    chat_model_update(&mut app, &state, None);
    for width in 0..=180 {
        let stats = app.footer(width)[1].to_string();
        assert!(stats.width() <= usize::from(width), "{width}: {stats}");
        if width >= 4 {
            assert!(stats.ends_with("512K"), "{width}: {stats}");
        }
        if width >= 10 {
            assert!(stats.contains("0.0%"), "{width}: {stats}");
        }
        if stats.contains("auto") {
            assert!(stats.contains("0.0% (auto-compact)"), "{width}: {stats}");
            assert!(
                stats.starts_with('◖') && stats.ends_with("high • 512K"),
                "{stats}"
            );
        }
    }
    app.pending_context = Some("Compacted · awaiting count");
    let pending = app.footer(120)[1].to_string();
    assert!(pending.starts_with("Compacted · awaiting count"));
    assert!(
        !pending.contains("auto") && pending.ends_with("512K"),
        "{pending}"
    );
}

#[test]
fn context_stays_at_column_zero_as_usage_counters_change() {
    for counters in ["", "↑3", "↑56 ↓10 R162M W12k CH80.0%", "counting… ↑3 ↓2"] {
        let stats = |width| {
            footer_stats(
                counters,
                context_meter(1, 2, false),
                "50.0%",
                "Qwen4 • high",
                "256K",
                None,
                width,
            )
            .to_string()
        };
        let prefix = "◖        ◗ 50.0%";
        let wide = stats(80);
        assert!(wide.starts_with(&format!("{prefix} {counters}")), "{wide}");
        assert!(wide.ends_with("Qwen4 • high • 256K"));
        let exact = stats(prefix.width() + 1 + "Qwen4 • high • 256K".width());
        assert_eq!(exact, format!("{prefix} Qwen4 • high • 256K"));
        let narrow = stats(exact.width() - 1);
        assert!(narrow.starts_with("50.0% "), "{narrow}");
        assert!(!narrow.contains(['◖', '◗']));
    }
}

#[test]
fn idle_timer_keeps_the_context_meter_and_window_at_narrow_widths() {
    let unknown = footer_stats("", Line::default(), "?/0", "Q", "", Some("4:57"), 100);
    assert!(
        unknown
            .to_string()
            .ends_with("Q • automatically unloading in 4:57")
    );
    for model in [
        "Q",
        "Q2",
        "qwen4-abliterated • xhigh",
        "長いモデル名 • high",
    ] {
        for width in 0..=180 {
            let stats = |idle| {
                footer_stats(
                    "↑56 ↓10 R162M W12k CH80.0%",
                    context_meter(1, 2, false),
                    "50.0%",
                    model,
                    "256K",
                    idle,
                    width,
                )
            };
            let line = stats(Some("4:57"));
            assert!(line.width() <= width);
            let text = line.to_string();
            let suffix = format!("{model} • 256K • automatically unloading in 4:57");
            let prefix = "◖        ◗ 50.0%";
            if width <= 80 || width < prefix.width() + 1 + suffix.width() {
                assert_eq!(line, stats(None), "{width} {text}");
            } else {
                assert!(
                    text.starts_with(prefix) && text.ends_with(&suffix),
                    "{width} {text}"
                );
            }
        }
    }
}

#[test]
fn context_windows_keep_their_units_and_survive_a_narrow_footer() {
    for (tokens, expected) in [
        (0, ""),
        (999, "999"),
        (262_144, "256K"),
        (200_000, "200K"),
        (726_400, "726.4k"),
        (726_449, "726.4k"),
        (726_450, "726.5k"),
        (999_949, "999.9k"),
        (999_950, "1.0M"),
        (1_048_576, "1M"),
        (1_234_567, "1.2M"),
    ] {
        assert_eq!(footer_context_window(tokens), expected);
    }
    for (tokens, expected) in [
        (0, ""),
        (131_072, "128K"),
        (262_144, "256K"),
        (1_048_576, "1M"),
        (200_000, "200K"),
        (1_000_000, "1M"),
        (123_456, "123456"),
    ] {
        assert_eq!(context_window(tokens), expected);
    }
    for width in 0..100 {
        let line = footer_stats(
            "↑56 ↓10",
            context_meter(235, 1000, false),
            "23.5%",
            "長いモデル • high",
            "256K",
            None,
            width,
        );
        assert!(line.width() <= width);
        if width >= 4 {
            assert!(line.to_string().ends_with("256K"));
        }
        let text = line.to_string();
        if width >= 11 {
            assert!(text.contains("23.5%"), "{width}: {text}");
        }
        if text.contains(['◖', '◗', '▊', '░']) || width >= 60 {
            assert!(text.starts_with("◖        ◗ 23.5%"), "{width}: {text}");
            assert!(
                text.ends_with("長いモデル • high • 256K"),
                "{width}: {text}"
            );
        }
    }
}

fn pair(left: Line<'static>, right: Line<'static>, width: usize) -> Line<'static> {
    let right = clip_line(right, width);
    let right_width = right.width();
    let left = clip_line(left, width.saturating_sub(right_width + 1));
    let spacing = width.saturating_sub(left.width() + right_width);
    let mut spans = left.spans;
    spans.push(Span::raw(" ".repeat(spacing)));
    spans.extend(right.spans);
    Line::from(spans)
}

/// The preview lives in the pending area. It never becomes transcript history.
fn push_job(
    lines: &mut Vec<Line<'static>>,
    job: &quip_types::BackgroundJob,
    now: quip_types::TimestampMs,
    expanded: bool,
    width: usize,
) {
    let heading = crate::agent_lines::background_heading(job, now);
    let marker = if expanded { "[-] " } else { "[+] " };
    lines.push(clip_line(
        Line::from(vec![
            Span::styled(marker, role("accent")),
            Span::styled(safe_text(&heading).replace('\n', " "), role("dim")),
        ]),
        width,
    ));
    // Newer samples carry the last line as part of a short rolling window.
    // Keep a single-line preview useful with a partially populated sample.
    let output = if expanded && !job.recent_lines.is_empty() {
        job.recent_lines.as_slice()
    } else if let Some(latest) = job.last_line.as_ref().or_else(|| job.recent_lines.last()) {
        std::slice::from_ref(latest)
    } else {
        &[]
    };
    let mut count = 0;
    for text in &output[output.len().saturating_sub(12)..] {
        let safe = safe_text(text);
        let Some(line) = safe
            .lines()
            .rev()
            .map(str::trim_end)
            .find(|s| !s.is_empty())
        else {
            continue;
        };
        let prefix = if expanded { "  │ " } else { "  ↳ " };
        let preview = if expanded { line } else { line.trim_start() };
        lines.push(clip_line(
            Line::from(vec![
                Span::styled(prefix, role("accent")),
                Span::styled(truncate(preview, width.saturating_sub(4), "…"), role("dim")),
            ]),
            width,
        ));
        count += 1;
    }
    if expanded && count == 0 {
        lines.push(clip_line(
            Line::styled("  │ No output available", role("dim")),
            width,
        ));
    }
}

fn clip_line(line: Line<'static>, width: usize) -> Line<'static> {
    let mut remaining = width;
    let mut spans = Vec::new();
    for span in line.spans {
        if remaining == 0 {
            break;
        }
        let text = truncate(&span.content, remaining, "");
        remaining -= text.width();
        spans.push(Span::styled(text, line.style.patch(span.style)));
    }
    Line::from(spans)
}

pub(super) fn pad_line(line: Line<'static>, style: Style) -> Line<'static> {
    Line::from(vec![Span::raw(" "), Span::styled(line.to_string(), style)])
}

pub(crate) fn truncate(text: &str, width: usize, ellipsis: &str) -> String {
    if text.width() <= width {
        return text.to_owned();
    }
    let ellipsis = if ellipsis.width() <= width {
        ellipsis
    } else {
        ""
    };
    let max = width.saturating_sub(ellipsis.width());
    let mut occupied = 0;
    let mut clipped = String::new();
    for grapheme in text.graphemes(true) {
        let columns = grapheme.width();
        if occupied + columns > max {
            break;
        }
        occupied += columns;
        clipped.push_str(grapheme);
    }
    clipped.push_str(ellipsis);
    clipped
}

/// Leave room for the session title and activity in the all-projects view.
/// Keep the end of the path where projects under a common parent differ.
fn picker_project(path: &str, width: usize) -> String {
    if width == 0 {
        return String::new();
    }
    let path = super::dialog::joined_lines(path);
    if path.width() <= width {
        return path;
    }
    let mut start = path.len();
    let mut remaining = width - "…".width();
    for (offset, grapheme) in path.grapheme_indices(true).rev() {
        let columns = grapheme.width();
        if columns > remaining {
            break;
        }
        remaining -= columns;
        start = offset;
    }
    format!("…{}", &path[start..])
}

pub(super) fn short_path(path: &str) -> String {
    let home = std::env::var_os("HOME");
    let Some(relative) = home
        .as_ref()
        .and_then(|home| Path::new(path).strip_prefix(home).ok())
    else {
        return path.to_owned();
    };
    if relative.as_os_str().is_empty() {
        "~".into()
    } else {
        format!("~/{}", relative.display())
    }
}

pub(crate) fn format_rate(rate: f64) -> String {
    if rate < 0.1 {
        return "<0.1".into();
    }
    format!("{rate:.1}")
}

pub(super) fn format_tokens(count: u64) -> String {
    match count {
        0..=999 => count.to_string(),
        1000..=9999 => format!("{:.1}k", count as f64 / 1000.0),
        10_000..=999_999 => format!("{}k", (count + 500) / 1000),
        1_000_000..=9_999_999 => format!("{:.1}M", count as f64 / 1_000_000.0),
        _ => format!("{}M", count.saturating_add(500_000) / 1_000_000),
    }
}

fn format_age(timestamp: u64, now: u64) -> String {
    let seconds = now.saturating_sub(timestamp) / 1000;
    match seconds {
        0..=59 => "now".into(),
        60..=3599 => format!("{}m", seconds / 60),
        3600..=86399 => format!("{}h", seconds / 3600),
        86400..=604799 => format!("{}d", seconds / 86400),
        604800..=2591999 => format!("{}w", seconds / 604800),
        2592000..=31535999 => format!("{}mo", seconds / 2592000),
        _ => format!("{}y", seconds / 31536000),
    }
}

fn prompt_tokens(usage: &quip_types::TokenUsage, model: Option<&str>) -> u64 {
    usage.prompt(quip_types::TokenUsage::cache_apart_for(model))
}

#[cfg(test)]
mod goal_footer_tests {
    use super::*;
    use crate::app::tests::{attached, running};
    use crate::network::Update;
    use quip_types::{GoalCard, GoalId, GoalStatusKind};

    #[test]
    fn clearing_a_goal_restores_the_idle_footer_even_after_reattachment() {
        let footer = |app: &App| app.footer_with_jobs(120, true)[0].to_string();
        for resumed in [false, true] {
            let mut app = attached();
            let idle = footer(&app);
            let session_id = app.session.as_ref().unwrap().id;
            let card = |id, status| Update::GoalCard {
                session_id,
                goal: Some(GoalCard {
                    id: Some(id),
                    objective: "Review".into(),
                    status,
                    blocked_on: None,
                }),
            };
            let id = GoalId::new();
            if !resumed {
                app.update(card(id, GoalStatusKind::Blocked));
                assert!(footer(&app).contains("goal blocked"));
            }
            app.update(card(id, GoalStatusKind::Cancelled));
            assert_eq!(footer(&app), idle);
            assert!(app.goal_loaded && app.displayed_goal_id().is_none());

            let next = GoalId::new();
            app.update(card(next, GoalStatusKind::Running));
            assert_eq!(app.displayed_goal_id(), Some(next));
            assert!(footer(&app).contains("goal running"));
            app.update(card(next, GoalStatusKind::Complete));
            assert!(footer(&app).contains("goal complete"));
        }
    }

    #[test]
    fn a_held_goal_explains_chat_and_follow_up_only_when_they_apply() {
        for status in [GoalStatusKind::Paused, GoalStatusKind::Blocked] {
            let mut app = attached();
            app.session.as_mut().unwrap().cwd = "/workspace".repeat(20);
            app.goal = Some(GoalCard {
                id: Some(GoalId::new()),
                objective: "Finish the fixture".into(),
                status,
                blocked_on: None,
            });
            let chat = format!("{} chat", app.keymap.text(TuiInputSubmit));
            let queue = format!("{} queue for goal", app.keymap.text(AppMessageFollowUp));
            let line = app.footer_with_jobs(80, true)[0].to_string();
            assert!(line.width() <= 80);
            assert!(line.contains(&format!("goal {}", status_label(status))));
            assert!(line.contains(&chat) && line.contains(&queue), "{line}");
            assert!(line.ends_with("/goal resume"), "{line}");
            app.run = Some(running(&app));
            let line = app.footer_with_jobs(80, true)[0].to_string();
            assert!(!line.contains(&queue) && !line.contains("/goal resume"));
            app.run.as_mut().unwrap().state = RunState::Blocked;
            let line = app.footer_with_jobs(80, true)[0].to_string();
            assert!(line.width() <= 80);
            assert!(line.contains(&chat) && line.contains(&queue), "{line}");
            assert!(line.ends_with("/goal resume"), "{line}");
            assert!(!line.contains("/run-resume"), "{line}");
            app.run.as_mut().unwrap().branch_id = quip_types::BranchId::new();
            let line = app.footer_with_jobs(80, true)[0].to_string();
            assert!(!line.contains(&chat) && !line.contains(&queue), "{line}");
        }
    }

    #[test]
    fn a_long_path_leaves_the_interrupted_run_action_visible_beside_the_version() {
        use crate::app::{models::tests::installed_state, tests::chat_model_update};
        let mut app = attached();
        app.session.as_mut().unwrap().cwd = "/workspace".repeat(20);
        let state = installed_state(&app);
        chat_model_update(&mut app, &state, None);
        app.update(Update::ModelLoad {
            session_id: state.session_id,
            model: state.display.model.clone(),
            observed: Instant::now(),
            load: quip_types::ModelLoad::Active,
        });
        let version = client_version(quip_runtime::build_identity());
        for (status, label) in [
            (RunState::Interrupted, "interrupted"),
            (RunState::Blocked, "blocked"),
        ] {
            let mut run = running(&app);
            run.state = status;
            app.run = Some(run);
            let hint = format!("{label} · /run-resume");
            let narrow = app.footer_with_jobs(11, true)[0].to_string();
            assert_eq!(narrow, "/run-resume");
            for width in [hint.width(), hint.width() + version.width() + 2, 80] {
                let [line, _] = app.footer_with_jobs(width as u16, true);
                let text = line.to_string();
                assert!(line.width() <= width && text.contains(&hint), "{text}");
                if width == 80 {
                    assert!(text.ends_with(&version), "{text}");
                }
                if width == hint.width() {
                    assert!(!text.contains(&version));
                }
            }
        }
    }

    #[test]
    fn goal_resume_and_other_controls_take_priority_over_the_version() {
        use crate::app::{models::tests::installed_state, tests::chat_model_update};
        use quip_types::ModelLoad;

        let mut app = attached();
        app.session.as_mut().unwrap().cwd = "/作業".repeat(80);
        let state = installed_state(&app);
        chat_model_update(&mut app, &state, None);
        let version = client_version(quip_runtime::build_identity());
        for status in [GoalStatusKind::Paused, GoalStatusKind::Blocked] {
            app.goal = Some(GoalCard {
                id: Some(GoalId::new()),
                objective: "Review".into(),
                status,
                blocked_on: Some("output limit · /goal resume".into()),
            });
            let minimal = format!("goal {} · /goal resume", status_label(status));
            for (load, notice) in [
                (ModelLoad::Unloaded, ""),
                (ModelLoad::Loading, "Loading model…"),
            ] {
                app.update(Update::ModelLoad {
                    session_id: state.session_id,
                    model: state.display.model.clone(),
                    observed: Instant::now(),
                    load,
                });
                let suffix = if notice.is_empty() {
                    version.clone()
                } else {
                    format!("{notice}  {version}")
                };
                for width in "/goal resume".width()..=140 {
                    let [line, _] = app.footer_with_jobs(width as u16, true);
                    assert!(line.width() <= width);
                    let text = line.to_string();
                    assert_eq!(text.matches("/goal resume").count(), 1, "{width}: {text}");
                    let show_notice =
                        !notice.is_empty() && minimal.width() + 2 + notice.width() <= width;
                    if !notice.is_empty() {
                        assert_eq!(text.contains(notice), show_notice, "{width}: {text}");
                    }
                    if text.contains(&version) {
                        assert!(text.ends_with(&suffix), "{width}: {text}");
                        assert_eq!(line.width(), width);
                    }
                    if width == 140 {
                        assert!(
                            text.contains("queue for goal") && text.ends_with(&suffix),
                            "{text}"
                        );
                    }
                    if notice.is_empty() {
                        // Compare the same action line without a model badge.
                        let saved = app.models.load.take();
                        let without_version =
                            app.footer_with_jobs(width as u16, true)[0].to_string();
                        app.models.load = saved;
                        for hint in [" chat", "queue for goal"] {
                            assert_eq!(
                                text.contains(hint),
                                without_version.contains(hint),
                                "{width}: {text}"
                            );
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn service_progress_and_expanded_tabs_never_clip_a_resume_command() {
        for shortcut in ["/goal resume", "/run-resume"] {
            let mut app = attached();
            app.session.as_mut().unwrap().cwd = "/a\tb/作業".repeat(20);
            if shortcut == "/goal resume" {
                app.goal = Some(GoalCard {
                    id: Some(GoalId::new()),
                    objective: "Review".into(),
                    status: GoalStatusKind::Blocked,
                    blocked_on: Some("check\tsettings".into()),
                });
            } else {
                let mut run = running(&app);
                run.state = RunState::Interrupted;
                app.run = Some(run);
            }
            for service in [None, Some(ServiceNotice::Building)] {
                app.service_notice = service;
                for width in shortcut.width()..=120 {
                    let [line, _] = app.footer_with_jobs(width as u16, true);
                    let text = line.to_string();
                    assert!(line.width() <= width, "{width} {text}");
                    assert_eq!(text.matches(shortcut).count(), 1, "{width} {text}");
                    if width == shortcut.width() {
                        assert_eq!(text, shortcut);
                    }
                    if width == 120 && app.service_notice.is_some() {
                        assert!(text.ends_with("building update"), "{text}");
                    }
                }
            }
        }
    }

    #[test]
    fn an_exact_fit_keeps_the_whole_remote_notice_after_resume() {
        let mut app = attached();
        app.goal = Some(GoalCard {
            id: Some(GoalId::new()),
            objective: "Review".into(),
            status: GoalStatusKind::Paused,
            blocked_on: None,
        });
        app.service_notice = Some(ServiceNotice::Connection("remote update building".into()));
        let expected = "goal paused · /goal resume • remote update building";
        let [line, _] = app.footer_with_jobs(expected.width() as u16, true);
        assert_eq!(line.to_string(), expected);
    }

    #[test]
    fn a_long_path_gives_way_to_the_gpu_wait_before_the_version() {
        use crate::app::{models::tests::installed_state, tests::chat_model_update};
        let mut app = attached();
        app.session.as_mut().unwrap().cwd = "/work".repeat(80);
        let state = installed_state(&app);
        chat_model_update(&mut app, &state, None);
        app.update(Update::ModelLoad {
            session_id: state.session_id,
            model: state.display.model.clone(),
            observed: Instant::now(),
            load: quip_types::ModelLoad::Active,
        });
        app.update(Update::Run(Some(running(&app))));
        app.update(Update::GpuWait(Some("another chat".into())));
        let wait = "waiting for GPU: another chat";
        let version = client_version(quip_runtime::build_identity());
        for width in wait.width()..=100 {
            let [line, _] = app.footer_with_jobs(width as u16, true);
            let text = line.to_string();
            assert!(
                line.width() <= width && text.contains(wait),
                "{width} {text}"
            );
            if width == 100 {
                assert!(text.ends_with(&version), "{text}");
            }
        }
    }

    #[test]
    fn a_blocked_goal_hints_once_even_with_an_older_output_limit_card() {
        let mut app = attached();
        app.goal = Some(GoalCard {
            id: Some(GoalId::new()),
            objective: "Finish the fixture".into(),
            status: GoalStatusKind::Blocked,
            blocked_on: Some("output limit · /goal resume".into()),
        });
        let mut run = running(&app);
        run.state = RunState::Blocked;
        app.run = Some(run);
        let chat = format!("{} chat", app.keymap.text(TuiInputSubmit));
        for width in [60, 80, 140] {
            let line = app.footer_with_jobs(width, true)[0].to_string();
            assert!(
                line.contains("goal blocked: output limit") && line.contains(&chat),
                "{line}"
            );
            assert_eq!(line.matches("/goal resume").count(), 1, "{line}");
            assert!(line.ends_with("/goal resume"), "{line}");
            assert!(!line.contains("/run-resume"), "{line}");
        }
        app.run.as_mut().unwrap().state = RunState::Running;
        let line = app.footer_with_jobs(140, true)[0].to_string();
        assert!(
            !line.contains(&chat) && !line.contains("/goal resume"),
            "{line}"
        );
    }
}

#[cfg(test)]
mod picker_tests {
    use super::*;
    use crate::network::{PickerRow, Update};

    #[test]
    fn the_picker_keeps_the_chat_without_its_cleared_goal_or_badge() {
        let session = crate::app::tests::attached().session.unwrap();
        let mut app = App::default();
        app.update(Update::Picker(vec![PickerRow {
            ephemeral: false,
            session,
            run: None,
            shell: None,
            goal: Some(quip_types::GoalCard {
                id: Some(quip_types::GoalId::new()),
                objective: "Old objective".into(),
                status: quip_types::GoalStatusKind::Cancelled,
                blocked_on: None,
            }),
            first_prompt: None,
            message_count: 0,
            coordination: Default::default(),
        }]));
        let (rows, _) = app.picker(120, 30);
        let row = rows
            .iter()
            .map(ToString::to_string)
            .find(|line| line.contains("A chat"))
            .unwrap();
        assert!(
            !row.contains("Old objective") && !row.contains("goal cancelled"),
            "{row}"
        );
    }

    #[test]
    fn project_suffix_uses_terminal_columns_and_whole_graphemes() {
        let path = "/work/界e\u{301}";
        assert_eq!(picker_project(path, 0), "");
        assert_eq!(picker_project(path, 1), "…");
        assert_eq!(picker_project(path, 3), "…e\u{301}");
        assert_eq!(picker_project(path, 4), "…界e\u{301}");
        assert_eq!(picker_project(path, path.width()), path);
    }

    #[test]
    fn all_projects_keeps_the_title_folder_and_activity_on_one_row() {
        let mut session = crate::app::tests::attached().session.unwrap();
        session.name = "Synthetic report 42".into();
        session.cwd = format!("/work/{}開発/cafe\u{301}", "shared/".repeat(20));
        let mut app = App::default();
        app.update(Update::Picker(vec![PickerRow {
            ephemeral: false,
            session,
            run: None,
            shell: Some(SessionShellActivity::Running),
            goal: None,
            first_prompt: None,
            message_count: 17,
            coordination: Default::default(),
        }]));
        for width in [80, 120] {
            let (rows, _) = app.picker(width, 30);
            let row = rows
                .iter()
                .find(|line| line.to_string().starts_with("› "))
                .unwrap();
            let text = row.to_string();
            assert!(text.starts_with("› Synthetic report 42 "), "{text}");
            assert!(
                text.contains('…') && text.contains("/開発/cafe\u{301} 17 "),
                "{text}"
            );
            assert!(text.ends_with(" shell running"), "{text}");
            assert!(row.width() <= usize::from(width), "{text}");
        }
    }
}

#[cfg(test)]
mod header_tests {
    use super::*;
    use quip_types::{QuietStartup, ResourceInventory};

    fn rows(lines: &[Line<'_>]) -> Vec<String> {
        lines
            .iter()
            .map(|line| line.to_string().trim_end().to_owned())
            .collect()
    }

    fn quiet_rows(quiet: QuietStartup, expanded: bool) -> Vec<String> {
        rows(&header(100, expanded, 0, quiet, &Hints::default()))
    }

    fn resources() -> ResourceInventory {
        ResourceInventory {
            instructions: vec!["/project/AGENTS.md".into()],
            templates: vec![quip_types::PromptTemplateInfo {
                name: "review".into(),
                description: "Review".into(),
                argument_hint: None,
                path: "/project/.quip/prompts/review.md".into(),
                scope: None,
            }],
            diagnostics: vec!["Context file is too large".into()],
            ..Default::default()
        }
    }

    #[test]
    fn the_startup_header_tracks_layout_shortcuts_and_palette() {
        use crate::{keymap::Keymap, palette::TestPalette};

        let mut app = crate::app::tests::attached();
        let check = |app: &mut App, width, draws| {
            let expected = header(
                width,
                app.startup_expanded,
                app.logo_frame,
                app.preferences.quiet_startup,
                &app.keymap.hints,
            );
            for _ in 0..2 {
                let (document, _) = app.document(width);
                assert_eq!(app.view.listing.start, expected.len());
                assert_eq!(&document[..expected.len()], expected.as_slice());
                assert_eq!(app.header.draws, draws);
            }
        };
        check(&mut app, 120, 1);
        check(&mut app, 72, 2);
        app.set_keymap(Keymap::test_bindings(&[(AppToolsExpand, "ctrl+q")]));
        check(&mut app, 72, 3);
        app.preferences.quiet_startup = QuietStartup::Header;
        check(&mut app, 72, 4);
        app.startup_expanded = true;
        check(&mut app, 72, 5);
        {
            let _palette = TestPalette::Dark.install();
            check(&mut app, 72, 6);
        }
        check(&mut app, 72, 7);
        app.preferences.quiet_startup = QuietStartup::On;
        check(&mut app, 72, 8);
    }

    #[test]
    fn the_client_chooses_both_logos_without_changing_their_layout() {
        use crate::terminal_caps::{Detector, Environment};

        let mut app = crate::app::tests::attached();
        let draw = |app: &mut App, step| {
            app.logo_frame = step;
            app.editor_logo_frame = step;
            rows(&app.inline_document(244, 63))
        };
        let normal = [draw(&mut app, 0), draw(&mut app, 7)];
        let editor = normal[0].iter().position(|row| row.contains('╯')).unwrap();
        assert_ne!(normal[0][..5], normal[1][..5]);
        assert_ne!(
            normal[0][editor - 2..=editor],
            normal[1][editor - 2..=editor]
        );
        for program in ["Apple_Terminal", "iTerm.app", "ghostty"] {
            app.detect_terminal(Detector::new(
                Environment::of(&[("TERM_PROGRAM", program)]),
                || None,
            ));
            for (step, expected) in [0, 7].into_iter().zip(&normal) {
                let frame = draw(&mut app, step);
                assert_eq!(frame.len(), expected.len());
                assert_eq!(frame[..5], expected[..5]);
                assert_eq!(frame[editor - 2..=editor], expected[editor - 2..=editor]);
            }
        }
    }

    #[test]
    fn both_dotted_marks_match_through_a_full_turn_on_mac_terminals() {
        use crate::terminal_caps::{Detector, Environment};

        let mut app = crate::app::tests::attached();
        let braille = |c: char| ('\u{2801}'..='\u{28ff}').contains(&c);
        for program in ["Apple_Terminal", "iTerm.app", "iTerm2", "ghostty"] {
            app.detect_terminal(Detector::new(
                Environment::of(&[("TERM_PROGRAM", program)]),
                || None,
            ));
            for step in 0..LOGO_FRAMES {
                app.logo_frame = step;
                app.editor_logo_frame = step;
                let frame = rows(&app.inline_document(244, 63));
                let end = frame.iter().position(|row| row.contains('╯')).unwrap();
                let [violet, blue] = logo();
                let header = rotating_logo::render_frame(step, violet, blue);
                let footer = rotating_logo::render_footer_frame(step, violet, blue);
                for (row, mark) in frame[..5].iter().zip(header) {
                    assert!(
                        row.starts_with(mark.to_string().trim_end()),
                        "{program} {step}"
                    );
                    assert!(mark.to_string().contains(braille));
                }
                for (row, mark) in frame[end - 2..=end].iter().zip(footer) {
                    assert!(
                        row.ends_with(mark.to_string().trim_end()),
                        "{program} {step}"
                    );
                    assert!(mark.to_string().contains(braille));
                }
            }
        }
    }

    #[test]
    fn typing_and_editor_animation_reuse_the_hidden_header_until_it_turns() {
        use crate::app::{
            Update,
            tests::{fullscreen_chat, redraw, running, screen},
        };

        let (mut app, mut terminal) = fullscreen_chat(32, 120, 40);
        assert!(!app.logo_visible);
        app.editor.set_text("draft").unwrap();
        redraw(&mut app, &mut terminal);
        app.update(Update::Run(Some(running(&app))));
        redraw(&mut app, &mut terminal);
        assert!(app.advance_logos(LOGO_FRAMES / 4));
        redraw(&mut app, &mut terminal);
        assert_eq!(app.editor_logo_frame, LOGO_FRAMES / 4);
        assert_eq!(app.header.draws, 1);

        app.scroll.scroll_to(0, true);
        redraw(&mut app, &mut terminal);
        assert!(app.logo_visible);
        let before = screen(&terminal);
        assert_eq!(app.header.draws, 1);
        assert!(app.advance_logos(LOGO_FRAMES / 2));
        redraw(&mut app, &mut terminal);
        assert_ne!(screen(&terminal)[..5], before[..5]);
        assert_eq!(app.header.draws, 2);
    }

    /// On a narrow screen the intro wraps at its spaces, and the hints that
    /// do not fit beside the logo are left out whole, the last first.
    #[test]
    fn a_narrow_header_wraps_its_intro_at_spaces_and_drops_whole_hints() {
        let shown = |width| {
            rows(&header(
                width,
                false,
                0,
                QuietStartup::Off,
                &Hints::default(),
            ))
        };
        let narrow = shown(80);
        assert!(
            narrow.iter().any(|row| row
                == " ▜▄▄▚▖ escape interrupt · ctrl+c/ctrl+d clear/exit · / commands · ! bash"),
            "{narrow:#?}"
        );
        let intro = narrow
            .iter()
            .position(|row| row.starts_with(" Quip can explain"))
            .unwrap();
        assert_eq!(
            narrow[intro..intro + 2],
            [
                " Quip can explain its own features and look up its docs. Ask it how to use or",
                " extend Quip.",
            ]
        );
        for width in [20, 40, 60, 80, 100, 120] {
            let lines = header(width, false, 0, QuietStartup::Off, &Hints::default());
            assert!(lines.iter().all(|line| line.width() <= usize::from(width)));
            let text: String = rows(&lines).join("\n");
            for word in ["Quip", "features", "extend"] {
                assert!(text.contains(word), "{width}: {text}");
            }
        }
        assert!(
            shown(120)
                .iter()
                .any(|row| row.ends_with("! bash · ctrl+o more"))
        );
        assert!(
            shown(20)
                .iter()
                .any(|row| row.ends_with("escape interrupt"))
        );
    }

    #[test]
    fn narrow_startup_keeps_complete_shortcuts_and_descriptions() {
        for width in [20, 24, 32, 40, 48, 60, 64, 80, 96, 120] {
            for expanded in [false, true] {
                let lines = header(width, expanded, 0, QuietStartup::Off, &Hints::default());
                let intro = lines
                    .iter()
                    .position(|row| row.to_string().contains("Quip can"))
                    .unwrap();
                let help = &lines[..intro];
                for row in help {
                    assert!(row.width() < usize::from(width), "{width}: {row}");
                }
                let text = rows(help)
                    .join(" ")
                    .split_whitespace()
                    .collect::<Vec<_>>()
                    .join(" ");
                if expanded {
                    assert!(
                        text.contains("to edit all queued messages"),
                        "{width}: {text}"
                    );
                    assert!(
                        text.contains("to paste files on macOS, images, or text"),
                        "{width}: {text}"
                    );
                    assert!(text.contains("drop files to attach"), "{width}: {text}");
                } else {
                    assert!(text.contains("escape interrupt"), "{width}: {text}");
                    assert!(
                        text.contains(
                            "Press ctrl+o to show full startup help and loaded resources."
                        ),
                        "{width}: {text}"
                    );
                }
            }
        }
    }

    #[test]
    fn quiet_startup_trims_the_header_or_drops_it() {
        let off = quiet_rows(QuietStartup::Off, false);
        assert!(off.iter().any(|row| {
            row.ends_with(" Press ctrl+o to show full startup help and loaded resources.")
        }));

        // `header`: the logo, version and hints stay, and the onboarding line
        // drops " and loaded resources".
        let trimmed = quiet_rows(QuietStartup::Header, false);
        let version = format!("v{}", env!("CARGO_PKG_VERSION"));
        assert!(trimmed.iter().any(|row| row.ends_with(&version)));
        assert!(trimmed.iter().any(|row| row.ends_with("ctrl+o more")));
        assert!(
            trimmed
                .iter()
                .any(|row| row.ends_with(" Press ctrl+o to show full startup help."))
        );
        assert!(!trimmed.iter().any(|row| row.contains("loaded resources")));
        assert_eq!(trimmed.len(), off.len());
        let expanded = quiet_rows(QuietStartup::Header, true);
        assert!(
            expanded
                .iter()
                .any(|row| row.ends_with(" ctrl+z to suspend"))
        );
        assert_eq!(expanded.last().map(String::as_str), Some(""));

        // `true`: no header at all.
        assert!(quiet_rows(QuietStartup::On, false).is_empty());
        assert!(quiet_rows(QuietStartup::On, true).is_empty());
    }

    #[test]
    fn a_quiet_startup_lists_only_the_diagnostics_below_the_header() {
        let mut app = crate::app::tests::attached();
        app.status.clear();
        app.resources = resources();
        app.extension_issues = vec!["Extension broken: extension could not start".into()];
        // A full startup lists the resources too, below the header.
        app.startup_expanded = true;
        let header_rows = quiet_rows(QuietStartup::Off, true);
        let (document, _) = app.document(100);
        let listed = rows(&document[header_rows.len()..]);
        for label in [
            "[Context]",
            "[Prompts]",
            "[Extension issues]",
            "[Resource diagnostics]",
        ] {
            assert!(listed.iter().any(|row| row == label), "{label} {listed:?}");
        }
        // Collapsed, each diagnostic section is a row of counts, the last
        // naming the key that expands them; expanded, it shows in full. An
        // older daemon's warnings, like these, may be about templates too.
        let collapsed = [
            " 1 problem loading extensions",
            " 1 problem loading prompts, context files or settings · ctrl+o for details",
            "",
        ];
        let expanded_diagnostics = [
            "[Extension issues]",
            "  Extension broken: extension could not start",
            "",
            "[Resource diagnostics]",
            "  Context file is too large",
            "",
        ];
        for quiet in [QuietStartup::Header, QuietStartup::On] {
            app.preferences.quiet_startup = quiet;
            for expanded in [false, true] {
                app.startup_expanded = expanded;
                let header_rows = quiet_rows(quiet, expanded);
                let (document, _) = app.document(100);
                let shown = rows(&document);
                assert_eq!(shown[..header_rows.len()], header_rows[..], "{quiet:?}");
                let diagnostics: &[&str] = if expanded {
                    &expanded_diagnostics
                } else {
                    &collapsed
                };
                assert_eq!(
                    shown[header_rows.len()..],
                    *diagnostics,
                    "{quiet:?} {expanded}"
                );
            }
        }
        // Without a quiet startup the count of what loaded comes first.
        app.preferences.quiet_startup = QuietStartup::Off;
        app.startup_expanded = false;
        let header_rows = quiet_rows(QuietStartup::Off, false);
        let (document, _) = app.document(100);
        assert_eq!(
            rows(&document)[header_rows.len()..],
            [" Loaded 1 prompt, 1 context file"]
                .into_iter()
                .chain(collapsed)
                .collect::<Vec<_>>()
        );
    }

    #[test]
    fn a_quiet_startup_draws_no_logo_and_starts_with_the_transcript() {
        let mut app = crate::app::tests::attached();
        app.status.clear();
        app.preferences.quiet_startup = QuietStartup::On;
        let (document, _) = app.document(100);
        assert!(document.is_empty(), "{document:?}");
        assert!(!app.logo_in_view(100, 0));
        app.preferences.quiet_startup = QuietStartup::Header;
        assert!(app.logo_in_view(100, 0));
        let (document, _) = app.document(100);
        let version = format!("v{}", env!("CARGO_PKG_VERSION"));
        assert!(
            document
                .iter()
                .any(|line| line.to_string().contains(&version))
        );
    }
}

#[cfg(test)]
mod editor_padding_tests {
    use super::*;

    #[test]
    fn regular_selection_wraps_with_the_draft_and_underlines_its_moving_end() {
        let mut app = crate::app::tests::attached();
        app.fullscreen = false;
        app.preferences.ui.editor_padding_x = 2;
        let text = "abc界e\u{301}def";
        app.editor.set_text(text).unwrap();
        // Six text cells on each row. The selection starts on a wide glyph,
        // includes a combining mark and ends in the following row.
        let (start, end) = (3, text.len() - 2);
        for (anchor, cursor, expected) in [(start, end, "e"), (end, start, "界")] {
            app.editor.select(anchor, cursor);
            let rows = app.inline_document(10, 24);
            let first = rows
                .iter()
                .rposition(|line| line.to_string().contains("abc界"))
                .unwrap();
            let draft = &rows[first..first + 2];
            let marked = |modifier| {
                draft
                    .iter()
                    .flat_map(|line| &line.spans)
                    .filter(|span| span.style.add_modifier.contains(modifier))
                    .map(|span| span.content.as_ref())
                    .collect::<String>()
            };
            assert_eq!(marked(Modifier::REVERSED), "界e\u{301}d");
            assert_eq!(marked(Modifier::UNDERLINED), expected);
        }
    }

    #[test]
    fn replacing_the_regular_editor_ends_its_selection() {
        let mut app = crate::app::tests::attached();
        app.fullscreen = false;
        app.editor.set_text("draft").unwrap();
        app.editor.select(0, 5);
        app.inline_document(80, 24);
        assert_eq!(app.editor.selected_text(), Some("draft"));
        app.rename_dialog = Some(crate::editor::Editor::new());
        app.inline_document(80, 24);
        assert!(app.editor.selection().is_none());
        assert_eq!(app.editor.text(), "draft");
    }

    #[test]
    fn editor_padding_indents_the_draft_its_cursor_and_the_menu() {
        let mut app = crate::app::tests::attached();
        app.status.clear();
        app.preferences.ui.editor_padding_x = 2;
        let text = "x".repeat(37);
        app.editor.set_text(&text).unwrap();
        let surface = app.surface(40, 30);
        // A blank row and the border precede the editor.
        let rows: Vec<String> = surface.dock.iter().map(ToString::to_string).collect();
        assert_eq!(rows[2], format!("  {}", "x".repeat(36)));
        assert_eq!(rows[3], "  x");
        assert_eq!(surface.cursor, Some((3, 3)));
        assert!(rows[4].starts_with('─'));

        // A draft that fills the row keeps one row, with the cursor in the
        // right padding, as upstream does.
        app.editor.set_text(&text[1..]).unwrap();
        let surface = app.surface(40, 30);
        let rows: Vec<String> = surface.dock.iter().map(ToString::to_string).collect();
        assert_eq!(rows[2], format!("  {}", "x".repeat(36)));
        assert!(rows[3].starts_with('─'));
        assert_eq!(surface.cursor, Some((38, 2)));

        app.editor.set_text("/").unwrap();
        app.refresh_completion();
        let surface = app.surface(40, 30);
        let rows: Vec<String> = surface.dock.iter().map(ToString::to_string).collect();
        assert_eq!(surface.cursor, Some((3, 2)));
        assert!(rows[4].starts_with("  → settings"), "{rows:?}");
        assert!(rows[5].starts_with("    model"), "{rows:?}");
        // The selected row's accent stays off the padding.
        assert_eq!(surface.dock[4].spans[0].style, Style::default());
        assert_eq!(surface.dock[4].spans[1].style, role("accent"));

        app.preferences.ui.editor_padding_x = 0;
        let surface = app.surface(40, 30);
        let rows: Vec<String> = surface.dock.iter().map(ToString::to_string).collect();
        assert_eq!(rows[2], "/");
        assert!(rows[4].starts_with("→ settings"), "{rows:?}");
        assert_eq!(surface.cursor, Some((1, 2)));

        // Without padding, the reserved last column holds the cursor.
        app.editor.set_text(&"x".repeat(39)).unwrap();
        app.refresh_completion();
        let surface = app.surface(40, 30);
        let rows: Vec<String> = surface.dock.iter().map(ToString::to_string).collect();
        assert_eq!(rows[2], "x".repeat(39));
        assert!(rows[3].starts_with('─'));
        assert_eq!(surface.cursor, Some((39, 2)));
    }
}

#[cfg(test)]
mod editor_logo_tests {
    use super::*;
    use crate::app::tests::{attached, running};
    use crate::network::Update;

    #[test]
    fn client_version_uses_eight_hex_digits_and_omits_missing_metadata() {
        use quip_runtime::BuildIdentity;
        for (source, expected) in [
            (None, "v0.1.0"),
            (Some("packaged"), "v0.1.0"),
            (Some("16AA3CC68C81"), "v0.1.0-16aa3cc6"),
            (
                Some("0698d8eafcb2f5d332c27ab96320fcfddd8b51d3"),
                "v0.1.0-0698d8ea",
            ),
        ] {
            assert_eq!(
                client_version(BuildIdentity::from_parts("0.1.0", source)),
                expected
            );
        }
    }

    #[test]
    fn three_rows_stay_flush_with_the_editor_above_a_full_width_footer() {
        let mut app = attached();
        app.status.clear();
        app.editor.set_text("show the index").unwrap();
        for width in [51, 60, 80, 120, 180] {
            let original = app.footer_with_jobs(width, true);
            let first = app.surface(width, 24);
            assert!(
                !first.dock[4]
                    .to_string()
                    .contains(concat!("Quip ", env!("CARGO_PKG_VERSION")))
            );
            assert_eq!(first.dock.len(), 6);
            assert_eq!(first.dock[4..], original);
            assert_eq!(first.cursor, Some((14, 2)));
            assert_eq!(first.dock[1].style.fg, logo()[0].fg);
            assert_eq!(first.dock[2].style, Style::default());
            assert_eq!(first.dock[2].spans[0].style, Style::default());
            let side = first.dock[2]
                .spans
                .iter()
                .find(|span| span.content == "│")
                .unwrap();
            assert_eq!(side.style.fg, logo()[0].fg);
            assert!(side.style.add_modifier.is_empty());
            let edge = usize::from(width - EDITOR_LOGO_COLUMNS);
            for frame in 0..LOGO_FRAMES {
                app.editor_logo_frame = frame;
                let current = app.surface(width, 24);
                assert_eq!(current.cursor, first.cursor);
                assert_eq!(current.dock[4..], original);
                for (line, corner) in current.dock[1..4].iter().zip(['╮', '│', '╯']) {
                    let text = line.to_string();
                    assert_eq!(line.width(), usize::from(width));
                    assert_eq!(text.chars().nth(edge), Some(corner));
                    assert_eq!(text.chars().nth(edge + 1), Some(' '));
                }
            }
        }
        for (width, height) in [(50, 24), (28, 12), (80, 4)] {
            let surface = app.surface(width, height);
            assert_eq!(surface.dock[1].to_string(), "─".repeat(usize::from(width)));
            assert!(app.view.editor_logo.is_none());
        }
    }

    #[test]
    fn a_wide_padded_draft_wraps_before_the_edge_and_the_mark_stays_at_the_bottom() {
        let mut app = attached();
        app.preferences.ui.editor_padding_x = 2;
        let draft = format!("{}\nsecond\nthird", "漢".repeat(34));
        app.editor.set_text(&draft).unwrap();
        let surface = app.surface(80, 24);
        let start = app.view.editor_logo.unwrap();
        let lines = &surface.dock[1..=start + 2];
        assert_eq!(lines.len(), 6);
        for line in lines {
            let text = line.to_string();
            let edge = text.find(['│', '╮', '╯']).unwrap();
            assert_eq!(text[..edge].width(), 69);
        }
        assert_eq!(surface.cursor, Some((7, 5)));
        assert_eq!(app.editor.text(), draft);
    }

    #[test]
    fn working_in_eighty_columns_keeps_both_shortcuts_on_the_input_border() {
        let mut app = attached();
        app.update(Update::Run(Some(running(&app))));
        let surface = app.surface(80, 24);
        let rule = surface.dock[1].to_string();
        assert!(rule.starts_with("── "), "{rule}");
        assert!(
            rule.contains("esc to interrupt, ctrl+d to detach"),
            "{rule}"
        );
        assert_eq!(rule.chars().nth(69), Some('╮'));
        assert_eq!(surface.dock.len(), 6);
    }

    #[test]
    fn regular_editor_animates_only_while_visible_and_rests_without_an_idle_timer() {
        let mut app = attached();
        app.fullscreen = false;
        app.update(Update::Run(Some(running(&app))));
        let at_rest = app.inline_document(80, 8);
        let top = app.view.editor_logo.unwrap();
        assert!(!app.logo_visible);
        assert!(app.animating_logo());
        assert!(app.advance_logos(LOGO_FRAMES / 4));
        assert_eq!(app.logo_frame, 0);
        let rotated = app.inline_document(80, 8);
        assert_eq!(at_rest[..top], rotated[..top]);
        assert_ne!(at_rest[top..top + 3], rotated[top..top + 3]);
        assert_eq!(at_rest[top + 3..], rotated[top + 3..]);
        app.inline_drawn(80, top + 1);
        assert!(!app.animating_logo());
        assert!(!app.advance_logos(LOGO_FRAMES / 2));
        app.inline_document(80, 8);
        app.update(Update::Run(None));
        app.inline_document(80, 8);
        assert!(!app.is_working());
        assert!(!app.logo_visible);
        assert!(!app.animating_logo());
        assert!(app.advance_logos(LOGO_FRAMES / 2));
        assert_eq!(app.editor_logo_frame, 0);
        assert!(!app.advance_logos(LOGO_FRAMES - 1));
    }
}
