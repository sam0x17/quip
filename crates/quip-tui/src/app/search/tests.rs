use super::*;
use crossterm::event::{KeyCode, KeyEventKind, KeyEventState, KeyModifiers};
use ratatui::{Terminal, backend::TestBackend};

fn press(code: KeyCode, modifiers: KeyModifiers) -> KeyEvent {
    KeyEvent::new_with_kind_and_state(code, modifiers, KeyEventKind::Press, KeyEventState::NONE)
}

impl Search {
    fn press(&mut self, event: KeyEvent) {
        let map = Keymap::defaults(crate::keymap::Platform::default());
        self.key(event, map.first_match(crate::keymap::order::INPUT, &event));
    }
}

fn typed(search: &mut Search, text: &str) {
    for ch in text.chars() {
        search.press(press(KeyCode::Char(ch), KeyModifiers::NONE));
    }
}

fn rows(text: &[&str]) -> Vec<Line<'static>> {
    text.iter().map(|row| Line::raw(row.to_string())).collect()
}

/// `rows` rows in a `height`-row viewport scrolled to `top`.
fn at(rows: usize, height: usize, top: usize) -> Scroll {
    let mut scroll = Scroll::laid_out(rows, height);
    scroll.scroll_to(top, false);
    scroll.layout(rows, height);
    scroll
}

fn text(line: &Line<'_>) -> String {
    line.spans
        .iter()
        .map(|span| span.content.as_ref())
        .collect()
}

/// The upstream `AltScreenSearchComponent.render` footer and button geometry.
fn reference_footer(width: usize) -> (String, Option<(usize, usize, usize, usize)>) {
    let inner = width - 2;
    let (mut previous, mut next, mut separator) = ("↑ Shift+Enter", "↓ Enter", " · ");
    let available = inner.saturating_sub(3);
    let mut controls = previous.width() + separator.width() + next.width();
    if controls > available {
        (previous, next, separator) = ("↑", "↓", " ");
        controls = 3;
    }
    let show = controls <= available;
    let gaps = if show { 2 } else { 0 };
    let right = usize::from(show && inner > controls + gaps);
    let left = inner - if show { controls } else { 0 } - gaps - right;
    let buttons = format!("{previous}{separator}{next}");
    let footer = if show {
        format!("└{} {buttons} {}┘", "─".repeat(left), "─".repeat(right))
    } else {
        format!("└{}┘", "─".repeat(left))
    };
    let start = 1 + left + 1;
    let previous_end = start + previous.width();
    let next_start = previous_end + separator.width();
    (
        footer,
        show.then_some((start, previous_end, next_start, next_start + next.width())),
    )
}

#[test]
fn panel_geometry_matches_upstream_at_wide_and_narrow_widths() {
    let wide = overlay_rect(Rect::new(0, 0, 100, 32)).unwrap();
    assert_eq!(wide, Rect::new(59, 1, 40, 3));
    let narrow = overlay_rect(Rect::new(0, 0, 28, 19)).unwrap();
    assert_eq!(narrow, Rect::new(1, 1, 26, 3));
    // floor(40%) wins above 80 columns; 32 is the minimum below.
    assert_eq!(overlay_rect(Rect::new(0, 0, 87, 10)).unwrap().width, 34);
    assert_eq!(overlay_rect(Rect::new(0, 0, 81, 10)).unwrap().width, 32);
    assert_eq!(
        overlay_rect(Rect::new(0, 0, 2, 10)).unwrap(),
        Rect::new(1, 1, 1, 3)
    );
    assert!(overlay_rect(Rect::new(0, 0, 1, 10)).is_none());

    for width in [26u16, 40, 32, 20, 5, 3, 2] {
        let search = Search::default();
        let (lines, buttons) = search.render(width);
        let (footer, geometry) = reference_footer(usize::from(width));
        assert_eq!(
            text(&lines[0]),
            format!("┌{}┐", "─".repeat(usize::from(width) - 2))
        );
        assert_eq!(text(&lines[2]), footer, "width {width}");
        assert_eq!(
            buttons.map(
                |Buttons {
                     row,
                     previous,
                     next,
                 }| {
                    assert_eq!(row, 2);
                    (
                        usize::from(previous.start),
                        usize::from(previous.end),
                        usize::from(next.start),
                        usize::from(next.end),
                    )
                }
            ),
            geometry,
            "width {width}"
        );
        for line in &lines {
            assert_eq!(line.width(), usize::from(width), "width {width}");
        }
    }
    let (lines, _) = Search::default().render(40);
    assert_eq!(text(&lines[2]), "└──────────── ↑ Shift+Enter · ↓ Enter ─┘");
    let (lines, _) = Search::default().render(26);
    assert_eq!(text(&lines[2]), "└────────────────── ↑ ↓ ─┘");
    let (lines, _) = Search::default().render(1);
    assert_eq!(lines.iter().map(text).collect::<Vec<_>>(), ["┌", "│", "└"]);
}

#[test]
fn input_row_shows_placeholder_query_and_result_at_exact_width() {
    let mut search = Search::default();
    let (lines, _) = search.render(40);
    assert_eq!(text(&lines[1]), "│ Find in transcript                   │");
    let cursor = &lines[1].spans[2];
    assert_eq!(cursor.content, "F");
    assert!(
        cursor
            .style
            .add_modifier
            .contains(Modifier::REVERSED | Modifier::DIM)
    );
    assert!(lines[1].spans[3].style.add_modifier.contains(Modifier::DIM));

    typed(&mut search, "opal");
    let document = rows(&[" opal", " OPAL", " x", " oPaL", " no", " opal"]);
    search.refresh(&document, &mut Scroll::laid_out(6, 6));
    let (lines, _) = search.render(40);
    assert_eq!(text(&lines[1]), "│ opal                             1/4 │");
    assert_eq!(lines[1].width(), 40);
    let result = lines[1]
        .spans
        .iter()
        .find(|span| span.content == " 1/4 ")
        .unwrap();
    assert!(result.style.add_modifier.contains(Modifier::DIM));
    assert_eq!(result.style.fg, None);
    let cursor = lines[1]
        .spans
        .iter()
        .find(|span| span.style.add_modifier.contains(Modifier::REVERSED))
        .unwrap();
    assert_eq!(cursor.content, " ");

    typed(&mut search, "q");
    search.refresh(&document, &mut Scroll::laid_out(6, 6));
    let (lines, _) = search.render(26);
    assert_eq!(text(&lines[1]), "│ opalq       No matches │");
    assert_eq!(lines[1].width(), 26);
}

#[test]
fn long_queries_scroll_horizontally_around_the_cursor() {
    let reversed = |spans: &[Span<'_>]| {
        spans
            .iter()
            .find(|span| span.style.add_modifier.contains(Modifier::REVERSED))
            .map(|span| span.content.to_string())
    };
    let spans = input_spans("abcdefghij", 10, 8);
    assert_eq!(
        spans.iter().map(|s| s.content.as_ref()).collect::<String>(),
        " efghij "
    );
    assert_eq!(reversed(&spans).as_deref(), Some(" "));
    let spans = input_spans("abcdefghij", 0, 8);
    assert_eq!(
        spans.iter().map(|s| s.content.as_ref()).collect::<String>(),
        " abcdefg"
    );
    assert_eq!(reversed(&spans).as_deref(), Some("a"));
    let spans = input_spans("ab漢字cdefgh", 2, 8);
    assert_eq!(spans.iter().map(Span::width).sum::<usize>(), 8);
    assert_eq!(reversed(&spans).as_deref(), Some("漢"));
    assert_eq!(slice_columns("ab漢字cd", 3, 4), "字c");
    assert_eq!(slice_columns("ab漢字cd", 2, 3), "漢");
}

#[test]
fn query_selects_the_first_match_at_or_below_the_view_and_navigation_wraps() {
    let document = rows(&[" opal", " x", " x", " opal", " x", " x", " opal", " x"]);
    let mut search = Search::default();
    // Rows 3..6 are on screen: the anchor is the viewport's top row.
    let mut viewport = at(document.len(), 3, 3);
    typed(&mut search, "OPAL");
    assert!(!search.refresh(&document, &mut viewport));
    assert_eq!(search.selected, Some(1));
    assert_eq!(search.result(), "2/3");

    search.navigate(Direction::Next);
    search.refresh(&document, &mut viewport);
    assert_eq!(search.selected, Some(2));
    search.navigate(Direction::Next);
    search.refresh(&document, &mut viewport);
    assert_eq!(search.selected, Some(0), "next wraps to the first match");
    search.navigate(Direction::Previous);
    search.refresh(&document, &mut viewport);
    assert_eq!(search.selected, Some(2), "previous wraps to the last match");

    // A changed query anchors at the previous selection rather than the view.
    search.press(press(KeyCode::Backspace, KeyModifiers::NONE));
    search.refresh(&document, &mut viewport);
    assert_eq!(search.selected, Some(2));
    // Below every match, the first one is selected.
    let mut search = Search::default();
    typed(&mut search, "opal");
    let mut bottom = Scroll::laid_out(document.len(), 1);
    search.refresh(&document, &mut bottom);
    assert_eq!(search.selected, Some(0));
}

#[test]
fn navigation_without_a_selection_picks_an_end() {
    let document = rows(&[" opal", " opal", " opal"]);
    let mut viewport = Scroll::laid_out(3, 3);
    let mut search = Search::default();
    search.navigate(Direction::Next);
    assert_eq!(search.mode, Mode::Retain, "an empty query cannot navigate");
    typed(&mut search, "opal");
    search.selected = None;
    search.mode = Mode::Next;
    search.refresh(&document, &mut viewport);
    assert_eq!(search.selected, Some(0));
    search.selected = None;
    search.key = None;
    search.mode = Mode::Previous;
    search.index.forget();
    search.refresh(&document, &mut viewport);
    assert_eq!(search.selected, Some(2));
}

#[test]
fn reveals_hidden_matches_a_third_down_and_leaves_visible_ones_alone() {
    let mut text = vec![" filler"; 60];
    text[10] = " target";
    text[45] = " target";
    text[47] = " target";
    let document = rows(&text);
    // Following the end: rows 48..60 are visible.
    let mut viewport = Scroll::laid_out(60, 12);
    let mut search = Search::default();
    typed(&mut search, "target");
    // Anchored at the top row (48), no match follows, so the first one wins.
    assert!(search.refresh(&document, &mut viewport));
    assert_eq!(search.selected, Some(0));
    assert_eq!((viewport.top(), viewport.following()), (10 - 4, false));

    search.navigate(Direction::Next);
    assert!(search.refresh(&document, &mut viewport));
    assert_eq!(viewport.top(), 45 - 4);
    // Selecting a match already on screen does not scroll.
    search.navigate(Direction::Next);
    assert!(!search.refresh(&document, &mut viewport));
    assert_eq!(search.selected, Some(2));
    assert_eq!(viewport.top(), 41);
    // A match near the end clamps to the last page and, like the upstream
    // `disableFollow`, holds the view there instead of following output.
    let mut text = vec![" filler"; 30];
    text[29] = " target";
    let document = rows(&text);
    let mut viewport = at(30, 4, 1);
    let mut search = Search::default();
    typed(&mut search, "target");
    assert!(search.refresh(&document, &mut viewport));
    assert_eq!((viewport.top(), viewport.following()), (26, false));
    viewport.layout(34, 4);
    assert_eq!((viewport.top(), viewport.following()), (26, false));
}

#[test]
fn every_reveal_stops_following_even_when_the_match_is_visible() {
    let document = rows(&[" x", " x", " opal", " x"]);
    // The whole transcript fits and follows output.
    let mut viewport = Scroll::laid_out(4, 4);
    let mut search = Search::default();
    typed(&mut search, "opal");
    assert!(!search.refresh(&document, &mut viewport));
    assert_eq!((viewport.top(), viewport.following()), (0, false));
    // Retained selections do not reveal: following again stays following.
    viewport.scroll_to_end();
    let mut grown = document.clone();
    grown.extend(rows(&[" x", " x"]));
    viewport.layout(grown.len(), 4);
    assert!(!search.refresh(&grown, &mut viewport));
    assert_eq!((viewport.top(), viewport.following()), (2, true));
    // Navigating again reveals the visible match, which stops following on
    // the last page without moving the view.
    search.navigate(Direction::Next);
    assert!(!search.refresh(&grown, &mut viewport));
    assert_eq!((viewport.top(), viewport.following()), (2, false));
    // A cleared query reveals nothing and leaves the view alone.
    viewport.scroll_to_end();
    viewport.layout(grown.len(), 4);
    search.press(press(KeyCode::Char('u'), KeyModifiers::CONTROL));
    assert!(!search.refresh(&grown, &mut viewport));
    assert!(viewport.following());
}

#[test]
fn transcript_changes_keep_the_selected_match_without_moving_the_view() {
    let mut text = vec![" opal one", " x", " opal two", " x"];
    let mut viewport = Scroll::laid_out(4, 4);
    let mut search = Search::default();
    typed(&mut search, "opal");
    search.refresh(&rows(&text), &mut viewport);
    search.navigate(Direction::Next);
    search.refresh(&rows(&text), &mut viewport);
    assert_eq!(search.selected, Some(1));
    // Output streams in below: same key, same index, no reveal.
    text.extend([" opal three", " x"]);
    let mut grown = at(text.len(), 4, 0);
    assert!(!search.refresh(&rows(&text), &mut grown));
    assert_eq!(search.selected, Some(1));
    assert_eq!(grown.top(), 0);
    // Rows inserted above shift the key; the index is kept.
    text.insert(0, " opal zero");
    assert!(!search.refresh(&rows(&text), &mut grown));
    assert_eq!(search.selected, Some(1));
    assert_eq!(search.result(), "2/4");
    // Fewer matches clamp the selection.
    let text = [" opal"];
    search.refresh(&rows(&text), &mut Scroll::laid_out(1, 4));
    assert_eq!(search.selected, Some(0));
    // Clearing the query clears the result.
    search.press(press(KeyCode::Char('u'), KeyModifiers::CONTROL));
    search.refresh(&rows(&text), &mut Scroll::laid_out(1, 4));
    assert_eq!((search.selected, search.result()), (None, String::new()));
}

#[test]
fn input_uses_single_line_editor_bindings_and_cleans_pastes() {
    let mut search = Search::default();
    typed(&mut search, "ab cd");
    search.press(press(KeyCode::Char('w'), KeyModifiers::CONTROL));
    assert_eq!(search.input.text(), "ab ");
    search.press(press(KeyCode::Char('a'), KeyModifiers::CONTROL));
    search.press(press(KeyCode::Char('X'), KeyModifiers::SHIFT));
    assert_eq!(search.input.text(), "Xab ");
    search.press(press(KeyCode::End, KeyModifiers::NONE));
    search.press(press(KeyCode::Backspace, KeyModifiers::NONE));
    assert_eq!(search.input.text(), "Xab");
    search.press(press(KeyCode::Char('-'), KeyModifiers::CONTROL));
    assert_eq!(search.input.text(), "Xab ");
    // Keys without an input binding change nothing.
    for code in [KeyCode::Up, KeyCode::Down, KeyCode::Tab, KeyCode::Char('j')] {
        search.press(press(code, KeyModifiers::CONTROL));
        search.press(press(code, KeyModifiers::NONE));
    }
    assert_eq!(search.input.text(), "Xab j");
    search.input = Editor::new();
    search.paste("OP\r\nAL\tx\ny");
    assert_eq!(search.input.text(), "OPAL    xy");
    assert_eq!(search.mode, Mode::Query);
}

#[test]
fn navigation_labels_hover_and_click_while_wheel_events_fall_through() {
    let mut terminal = Terminal::new(TestBackend::new(100, 32)).unwrap();
    let mut search = Search::default();
    typed(&mut search, "opal");
    let document = rows(&[" opal", " opal"]);
    search.refresh(&document, &mut Scroll::laid_out(2, 2));
    terminal.draw(|frame| search.draw(frame)).unwrap();
    let buttons = search.buttons.clone().unwrap();
    assert_eq!(
        buttons,
        Buttons {
            row: 3,
            previous: 73..86,
            next: 89..96
        }
    );
    let at = |kind, column| MouseEvent {
        kind,
        column,
        row: 3,
        modifiers: KeyModifiers::NONE,
    };
    assert!(search.button_at(73, 3));
    assert!(!search.button_at(86, 3));
    assert!(search.button_at(95, 3));
    assert!(!search.button_at(95, 2));
    assert_eq!(search.hover, None);
    assert_eq!(search.mouse(at(MouseEventKind::Moved, 74)), (false, true));
    assert_eq!(search.hover, Some(Direction::Previous));
    assert_eq!(search.mouse(at(MouseEventKind::Moved, 75)), (false, false));
    terminal.draw(|frame| search.draw(frame)).unwrap();
    let buffer = terminal.backend().buffer();
    for x in 73..86 {
        assert!(buffer[(x, 3)].modifier.contains(Modifier::UNDERLINED));
    }
    assert!(!buffer[(89, 3)].modifier.contains(Modifier::UNDERLINED));
    assert_eq!(
        search.mouse(at(MouseEventKind::ScrollUp, 90)),
        (false, false)
    );
    assert_eq!(
        search.mouse(at(MouseEventKind::Down(MouseButton::Right), 90)),
        (false, true)
    );
    assert_eq!(
        search.mouse(at(MouseEventKind::Down(MouseButton::Left), 90)),
        (true, true)
    );
    assert_eq!(search.mode, Mode::Next);
    assert_eq!(search.mouse(at(MouseEventKind::Moved, 60)), (false, true));
    assert_eq!(search.hover, None);
    // Losing focus drops the underline, as the upstream focus-out does.
    assert!(!search.clear_hover());
    search.mouse(at(MouseEventKind::Moved, 90));
    assert!(search.clear_hover());
    assert_eq!(search.hover, None);
    terminal.draw(|frame| search.draw(frame)).unwrap();
    let buffer = terminal.backend().buffer();
    assert!((73..96).all(|x| !buffer[(x, 3)].modifier.contains(Modifier::UNDERLINED)));
}

#[test]
fn panel_clears_the_cells_beneath_it() {
    let mut terminal = Terminal::new(TestBackend::new(40, 6)).unwrap();
    let mut search = Search::default();
    terminal
        .draw(|frame| {
            let area = frame.area();
            let buffer = frame.buffer_mut();
            for y in 0..area.height {
                buffer.set_string(
                    0,
                    y,
                    "#".repeat(40),
                    Style::new().bg(ratatui::style::Color::Red),
                );
            }
            search.draw(frame);
        })
        .unwrap();
    let buffer = terminal.backend().buffer();
    let row = |y| {
        (0..40)
            .map(|x| buffer[(x, y)].symbol().to_string())
            .collect::<String>()
    };
    // floor(40% of 40) is below the 32-column minimum.
    assert_eq!(row(1), format!("{}┌{}┐#", "#".repeat(7), "─".repeat(30)));
    assert_eq!(
        row(2),
        format!("{}│ Find in transcript{}│#", "#".repeat(7), " ".repeat(11))
    );
    assert_eq!(buffer[(10, 2)].bg, ratatui::style::Color::Reset);
    assert_eq!(buffer[(0, 2)].bg, ratatui::style::Color::Red);
}

#[test]
fn highlights_visible_matches_and_marks_the_current_one() {
    let mut search = Search::default();
    typed(&mut search, "opal");
    let document = rows(&[" opal", " x", " opal opal", " x", " opal"]);
    // Show rows 1..4 with the second match selected.
    let mut viewport = at(5, 3, 1);
    search.refresh(&document, &mut viewport);
    assert_eq!(search.selected, Some(1));
    let mut buffer = Buffer::empty(Rect::new(0, 0, 9, 3));
    search.highlight(&mut buffer, Rect::new(0, 0, 9, 3), viewport.top());
    let current = Modifier::BOLD | Modifier::REVERSED;
    for x in 1..5 {
        assert!(buffer[(x, 1)].modifier.contains(current));
    }
    // The other match on the row is underlined but clipped before column 9.
    for x in 6..9 {
        assert!(buffer[(x, 1)].modifier.contains(Modifier::UNDERLINED));
        assert!(!buffer[(x, 1)].modifier.contains(Modifier::REVERSED));
    }
    assert!(buffer[(0, 1)].modifier.is_empty());
    assert!(buffer[(5, 1)].modifier.is_empty());
    assert!((0..9).all(|x| buffer[(x, 0)].modifier.is_empty()));
}

#[test]
fn a_deferred_search_does_not_highlight_unrelated_replacement_text() {
    use crate::app::render::DocumentView;
    let mut search = Search::default();
    let mut scroll = at(1, 1, 0);
    typed(&mut search, "opal");
    let document = |text| DocumentView::new(rows(&[text]), Default::default(), 0, Vec::new());
    search.refresh_document(&document("opal"), 1, &mut scroll, Duration::ZERO);
    assert_eq!(search.result(), "1/1");
    let changed = document("sand");
    search.refresh_document(&changed, 2, &mut scroll, Duration::from_millis(5));
    assert!(search.result().is_empty());
    let area = Rect::new(0, 0, 4, 1);
    let mut buffer = Buffer::empty(area);
    search.highlight(&mut buffer, area, 0);
    assert!(buffer.content().iter().all(|cell| cell.modifier.is_empty()));
    assert!(search.take_pending());
    search.refresh_document(&changed, 2, &mut scroll, Duration::from_millis(16));
    assert_eq!(search.result(), "No matches");
}

#[test]
fn search_refresh_coalesces_generations_and_navigation_uses_the_latest_rows() {
    use crate::app::render::DocumentView;
    let mut search = Search::default();
    let mut reference = Search::default();
    let mut scroll = at(6, 3, 2);
    let mut original = at(6, 3, 2);
    let mut lines = rows(&["opal", "stone", "notes", "opal", "quartz", "sky"]);
    typed(&mut search, "opal");
    typed(&mut reference, "opal");
    for (millis, generation, navigate, pending) in [
        (0, 1, false, false),
        (1, 1, false, false),
        (5, 2, false, true),
        (14, 3, false, true),
        (16, 3, false, false),
        (17, 4, true, false),
        (18, 4, true, false),
    ] {
        lines[1] = Line::raw(" opal".repeat(generation));
        let document = DocumentView::new(lines.clone(), Default::default(), 0, Vec::new());
        if navigate {
            search.navigate(Direction::Next);
            reference.navigate(Direction::Next);
        }
        let moved = search.refresh_document(
            &document,
            generation as u64,
            &mut scroll,
            Duration::from_millis(millis),
        );
        assert_eq!(search.take_pending(), pending);
        assert!(!search.take_pending());
        if !pending {
            assert_eq!(moved, reference.refresh(&lines, &mut original));
            assert_eq!(scroll.top(), original.top());
            assert_eq!(search.key, reference.key);
            assert_eq!(search.index.matches(), reference.index.matches());
        }
    }
    typed(&mut search, "s");
    typed(&mut reference, "s");
    let document = DocumentView::new(lines.clone(), Default::default(), 0, Vec::new());
    search.refresh_document(&document, 4, &mut scroll, Duration::from_millis(19));
    reference.refresh(&lines, &mut original);
    assert!(!search.take_pending());
    assert_eq!(search.index.matches(), reference.index.matches());
}
