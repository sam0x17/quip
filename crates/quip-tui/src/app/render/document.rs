//! A frame owns its short-lived header, live calls and preview. It
//! shares the transcript's immutable rows with the item cache and the
//! preceding frame. Selections can still read rows outside the viewport.

use ratatui::text::Line;
use std::{ops::Index, sync::Arc};

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(in crate::app) struct DocumentView<T = Line<'static>> {
    header: Vec<T>,
    history: Arc<Vec<T>>,
    at: usize,
    live: Vec<T>,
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
            tail: Vec::new(),
        }
    }

    pub(in crate::app) fn len(&self) -> usize {
        self.header.len() + self.history.len() + self.live.len() + self.tail.len()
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
            self.tail.get(row - self.history.len())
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
    /// Only the rows outside the transcript need comparison. This covers
    /// the logo, listing, live overlay, preview, shells, status, tree,
    /// queued input and mail, including any text derived from clocks.
    pub(super) fn same_generation(&self, previous: &Self) -> bool {
        Arc::ptr_eq(&self.history, &previous.history)
            && self.at == previous.at
            && self.header == previous.header
            && self.live == previous.live
            && self.tail == previous.tail
    }

    /// Regular mode and exit need an owned document to write to scrollback.
    pub(super) fn into_lines(self) -> Vec<Line<'static>> {
        let mut lines = self.header;
        lines.reserve(self.history.len() + self.live.len() + self.tail.len());
        lines.extend_from_slice(&self.history[..self.at]);
        lines.extend(self.live);
        lines.extend_from_slice(&self.history[self.at..]);
        lines.extend(self.tail);
        lines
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
