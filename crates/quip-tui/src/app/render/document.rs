//! A frame owns its short-lived header, live calls and preview. It
//! shares the transcript's immutable rows with the item cache and the
//! preceding frame. Selections can still read rows outside the viewport.

use ratatui::{Frame, buffer::Cell, layout::Rect, text::Line};
use std::{
    ops::{Index, Range},
    sync::{Arc, Weak},
};

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(in crate::app) struct DocumentView<T = Line<'static>> {
    header: Vec<T>,
    history: Arc<Vec<T>>,
    at: usize,
    live: Vec<T>,
    /// An inspected stream's stable prefix. Only the new tail is drawn
    /// from the ordinary watch on each redraw.
    pub(super) inspected: Option<Arc<Vec<T>>>,
    pub(super) tail: Vec<T>,
}

impl<T> DocumentView<T> {
    pub(in crate::app) fn new(
        header: Vec<T>,
        history: Arc<Vec<T>>,
        at: usize,
        live: Vec<T>,
    ) -> Self {
        debug_assert!(at <= history.len());
        Self {
            header,
            history,
            at,
            live,
            inspected: None,
            tail: Vec::new(),
        }
    }

    pub(in crate::app) fn len(&self) -> usize {
        self.header.len()
            + self.history.len()
            + self.live.len()
            + self.inspected.as_ref().map_or(0, |rows| rows.len())
            + self.tail.len()
    }

    pub(in crate::app) fn get(&self, row: usize) -> Option<&T> {
        let Some(row) = row.checked_sub(self.header.len()) else {
            return self.header.get(row);
        };
        if row < self.at {
            return self.history.get(row);
        }
        if let Some(item) = self.live.get(row - self.at) {
            return Some(item);
        }
        let row = row - self.live.len();
        if row < self.history.len() {
            self.history.get(row)
        } else {
            let row = row - self.history.len();
            if let Some(rows) = &self.inspected {
                return if row < rows.len() {
                    rows.get(row)
                } else {
                    self.tail.get(row - rows.len())
                };
            }
            self.tail.get(row)
        }
    }

    pub(in crate::app) fn iter(
        &self,
    ) -> impl ExactSizeIterator<Item = &T> + DoubleEndedIterator + Clone {
        (0..self.len()).map(|row| &self[row])
    }
}

impl<T> Index<usize> for DocumentView<T> {
    type Output = T;

    fn index(&self, row: usize) -> &Self::Output {
        self.get(row).expect("document row in range")
    }
}

impl DocumentView {
    /// Live rows can move the history suffix without changing its contents.
    fn history_index(&self, row: usize) -> Option<usize> {
        let offset = row.checked_sub(self.header.len())?;
        if offset < self.at {
            return Some(offset);
        }
        let index = offset.checked_sub(self.live.len())?;
        (self.at..self.history.len())
            .contains(&index)
            .then_some(index)
    }

    /// Only the rows outside the transcript need comparison. This covers
    /// the logo, listing, live overlay, preview, shells, status, tree,
    /// queued input and mail, including any text derived from clocks.
    pub(super) fn same_generation(&self, previous: &Self) -> bool {
        Arc::ptr_eq(&self.history, &previous.history)
            && self.at == previous.at
            && self.header == previous.header
            && self.live == previous.live
            && match (&self.inspected, &previous.inspected) {
                (None, None) => true,
                (Some(a), Some(b)) => Arc::ptr_eq(a, b),
                _ => false,
            }
            && self.tail == previous.tail
    }

    /// Regular mode and exit need an owned document to write to scrollback.
    pub(super) fn into_lines(self) -> Vec<Line<'static>> {
        let mut lines = self.header;
        lines.reserve(self.history.len() + self.live.len() + self.tail.len());
        lines.extend_from_slice(&self.history[..self.at]);
        lines.extend(self.live);
        lines.extend_from_slice(&self.history[self.at..]);
        if let Some(rows) = self.inspected {
            lines.extend_from_slice(&rows);
        }
        lines.extend(self.tail);
        lines
    }
}

/// The last visible slice of immutable history, before any overlays. Holding a weak
/// reference distinguishes replacements without keeping the transcript alive.
#[derive(Default)]
pub(in crate::app) struct HistoryCells {
    history: Weak<Vec<Line<'static>>>,
    rows: Range<usize>,
    width: u16,
    cells: Vec<Cell>,
}

impl HistoryCells {
    const MAX_CELLS: usize = 16_384;

    /// Start caching only when a viewport repeats. A single frame during
    /// scrolling, resize or initial attach has no cells to copy or allocate.
    pub(super) fn prepare(
        &mut self,
        doc: &DocumentView,
        visible: Range<usize>,
        width: u16,
    ) -> bool {
        let mut indices = visible.filter_map(|row| doc.history_index(row));
        let Some(first) = indices.next() else {
            *self = Self::default();
            return false;
        };
        let rows = first..indices.next_back().unwrap_or(first) + 1;
        let count = rows.len().saturating_mul(usize::from(width));
        if count == 0 || count > Self::MAX_CELLS {
            *self = Self::default();
            return false;
        }
        let history = Arc::downgrade(&doc.history);
        if self.width != width || self.rows != rows || !self.history.ptr_eq(&history) {
            self.history = history;
            self.rows = rows;
            self.width = width;
            self.cells.clear();
            return false;
        }
        if self.cells.is_empty() {
            self.cells.reserve_exact(count);
        }
        true
    }

    pub(super) fn draw(&mut self, frame: &mut Frame, rect: Rect, doc: &DocumentView, row: usize) {
        let Some(index) = doc.history_index(row).filter(|i| self.rows.contains(i)) else {
            return frame.render_widget(&doc[row], rect);
        };
        let width = usize::from(rect.width);
        let start = frame.buffer_mut().index_of(rect.x, rect.y);
        let target = start..start + width;
        let from = (index - self.rows.start) * width;
        if let Some(cells) = self.cells.get(from..from + width) {
            frame.buffer_mut().content[target].clone_from_slice(cells);
        } else {
            // Fullscreen draws the document first on a blank frame. Save the
            // continuation cells of wide glyphs along with their leading cells.
            frame.render_widget(&doc[row], rect);
            let cells = &frame.buffer_mut().content[target];
            if cells.iter().any(|cell| cell.symbol().len() > 24) {
                // A single grapheme may contain arbitrarily many combining marks.
                *self = Self::default();
                return;
            }
            debug_assert_eq!(self.cells.len(), from);
            self.cells.extend_from_slice(cells);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app::{
        tests::{attached, running},
        tree,
    };
    use quip_types::*;

    #[test]
    fn history_cells_match_a_fresh_frame_around_live_rows_and_overlays() {
        use ratatui::{
            Terminal,
            backend::TestBackend,
            style::{Color, Style},
        };
        let mut app = attached();
        app.fullscreen = true;
        let history = Arc::new(vec![
            Line::raw("ab界 e\u{301}"),
            Line::raw("xxxx界"),
            Line::styled("after", Style::default().bg(Color::Blue)),
        ]);
        let mut terminal = Terminal::new(TestBackend::new(6, 4)).unwrap();
        let mut draw = |doc: &DocumentView, top: usize, focus, scrollbar| {
            app.view.focus = focus;
            let mut expected = Terminal::new(TestBackend::new(6, 4)).unwrap();
            let mut cold = attached();
            cold.view.focus = app.view.focus.clone();
            cold.fullscreen = true;
            cold.ephemeral = true;
            let expected = expected
                .draw(|frame| cold.visible_document(frame, doc, 4, top, scrollbar))
                .unwrap();
            for _ in 0..3 {
                let frame = terminal
                    .draw(|frame| app.visible_document(frame, doc, 4, top, scrollbar))
                    .unwrap();
                assert_eq!(frame.buffer, expected.buffer);
            }
            app.history_cells.cells.len()
        };
        let mut doc = DocumentView::new(
            vec![Line::raw("title")],
            history,
            1,
            vec![Line::raw("live")],
        );
        doc.tail.push(Line::raw("tail"));
        assert_eq!(draw(&doc, 0, Some(1..5), false), 12);
        doc.live[0] = Line::raw("tick");
        assert_eq!(draw(&doc, 0, None, false), 12);
        doc.live.push(Line::raw("next"));
        doc.header[0] = Line::raw("new");
        doc.tail[0] = Line::raw("reply");
        assert_eq!(draw(&doc, 0, None, false), 6);
        assert_eq!(draw(&doc, 0, None, true), 5);
        assert_eq!(draw(&doc, 2, None, true), 10);
        doc.history = Arc::new(vec![Line::raw("1"), Line::raw("2"), Line::raw("3")]);
        assert_eq!(draw(&doc, 2, None, true), 10);
        doc.tail[0] = Line::raw("done");
        assert_eq!(draw(&doc, 3, None, true), 10);
        assert_eq!(draw(&doc, 6, None, false), 0);
    }

    #[test]
    fn private_and_oversized_frames_release_cached_history_cells() {
        use ratatui::{Terminal, backend::TestBackend};
        let mut app = attached();
        app.fullscreen = true;
        let history = Arc::new(vec![Line::raw("hello")]);
        let mut doc = DocumentView::new(Vec::new(), history.clone(), 1, Vec::new());
        let mut terminal = Terminal::new(TestBackend::new(8, 1)).unwrap();
        let mut draw = |app: &mut crate::app::App, doc: &DocumentView| {
            for _ in 0..3 {
                terminal
                    .draw(|frame| app.visible_document(frame, doc, 1, 0, false))
                    .unwrap();
            }
            app.history_cells.cells.capacity()
        };
        assert!(draw(&mut app, &doc) >= 8);
        assert_eq!(Arc::strong_count(&history), 2);
        app.ephemeral = true;
        assert_eq!(draw(&mut app, &doc), 0);
        app.ephemeral = false;
        assert!(draw(&mut app, &doc) >= 8);
        app.history_cells.prepare(&doc, 0..1, u16::MAX);
        assert_eq!(app.history_cells.cells.capacity(), 0);
        doc.history = Arc::new(vec![Line::raw(format!("a{}", "\u{301}".repeat(32)))]);
        assert_eq!(draw(&mut app, &doc), 0);
    }

    #[test]
    fn cached_rows_are_borrowed_across_both_sides_of_a_live_overlay() {
        let history = Arc::new(vec![Line::raw("before"), Line::raw("after")]);
        let mut document = DocumentView::new(
            vec![Line::raw("heading")],
            history.clone(),
            1,
            vec![Line::raw("working")],
        );
        document.tail.push(Line::raw("preview"));
        assert!(std::ptr::eq(&document[1], &history[0]));
        assert!(std::ptr::eq(&document[3], &history[1]));
        assert!(document.get(5).is_none());
        assert_eq!(
            document.iter().map(ToString::to_string).collect::<Vec<_>>(),
            ["heading", "before", "working", "after", "preview"]
        );
        let mut changed = document.clone();
        changed.live[0] = Line::raw("next call");
        assert!(!changed.same_generation(&document));
        assert_eq!(
            document.iter().cloned().collect::<Vec<_>>(),
            document.clone().into_lines()
        );
    }

    #[test]
    fn a_focused_row_leaves_a_whole_column_for_the_scrollbar() {
        use crate::palette::TestPalette;
        use ratatui::{
            Terminal,
            backend::TestBackend,
            style::{Color, Modifier, Style},
            text::Span,
        };
        let mut app = attached();
        app.view.focus = Some(1..2);
        let line = Line::from(vec![
            Span::styled("abc", Style::default().bg(Color::Red)),
            Span::raw("界"),
        ]);
        let history = Arc::new(vec![Line::raw(""), line, Line::raw("")]);
        let document = DocumentView::new(Vec::new(), history.clone(), 3, Vec::new());
        for selected in [Style::default(), Style::default().bg(Color::Blue)] {
            let _theme = TestPalette::Dark.install_with("selectedBg", selected);
            let mut terminal = Terminal::new(TestBackend::new(5, 1)).unwrap();
            let frame = terminal
                .draw(|frame| app.visible_document(frame, &document, 1, 1, true))
                .unwrap();
            assert_eq!(frame.buffer[(0, 0)].symbol(), "a");
            assert_eq!(frame.buffer[(3, 0)].symbol(), " ");
            assert_eq!(frame.buffer[(4, 0)].symbol(), "█");
            for x in 0..4 {
                let cell = &frame.buffer[(x, 0)];
                if let Some(bg) = selected.bg {
                    assert_eq!(cell.bg, bg);
                } else {
                    assert!(cell.modifier.contains(Modifier::REVERSED));
                }
            }
            assert_eq!(history[1].spans[0].style.bg, Some(Color::Red));
        }
    }

    #[test]
    fn search_generation_tracks_the_rendered_history_and_every_live_section() {
        let mut app = attached();
        let branch = app.branch.clone().unwrap();
        let read = |app: &mut crate::app::App| app.document_view(100).0;
        let mut previous = read(&mut app);
        assert!(read(&mut app).same_generation(&previous));
        let mut changed = |app: &mut crate::app::App| {
            let next = read(app);
            assert!(!next.same_generation(&previous));
            assert_eq!(next.len(), app.view.sources.len());
            previous = next;
        };
        app.transcript.add_warning("history".into());
        changed(&mut app);
        app.status = "session problem".into();
        changed(&mut app);
        app.input_queue = Some((
            branch.id,
            vec![QueuedInputPreview {
                images: Vec::new(),
                observer_reply: false,
                reply_during_tool: None,
                waiting_for_workspace: false,
                id: None,
                goal_id: None,
                kind: QueuedInputKind::Steering,
                preview: "queued".into(),
            }],
        ));
        changed(&mut app);
        app.tree = Some(tree::Picker::summarizing(branch.session_id));
        changed(&mut app);
        app.shells.push(UserShellRecord {
            request: UserShellRequest {
                id: CommandId::new(),
                session_id: branch.session_id,
                branch_id: branch.id,
                command: "test".into(),
                exclude_from_context: false,
            },
            status: UserShellStatus::Running,
            output: "first output".into(),
            truncated: false,
            artifact: None,
            output_offset: 0,
            printed_bytes: None,
            output_raw_end: None,
        });
        changed(&mut app);
        app.shells[0].output = "second output".into();
        changed(&mut app);
        let run = running(&app);
        app.preview = Some(TurnPreview {
            steerable: true,
            settled_tools: None,
            cache_apart: None,
            lease: run.lease(),
            stream_id: "fixture".into(),
            revision: 1,
            phase: TurnPhase::Generating,
            text: "first part".into(),
            thinking: String::new(),
            tools: Vec::new(),
            usage: TokenUsage::default(),
            truncated: false,
            notices: Vec::new(),
            text_offset: 0,
            thinking_offset: 0,
            settings_keys: None,
            summarized_bytes: None,
            prefill: None,
            wait: None,
        });
        changed(&mut app);
        let preview = app.preview.as_mut().unwrap();
        preview.revision += 1;
        preview.text.push_str(" and more");
        changed(&mut app);
        let narrow = app.document_view(20).0;
        assert!(!narrow.same_generation(&previous));
        assert!(!Arc::ptr_eq(&narrow.history, &previous.history));
    }
}
