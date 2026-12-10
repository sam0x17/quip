//! Expected rows come from Pi 1.8.0's own components (pi-tui `SelectList`,
//! `ExtensionSelectorComponent` and the MCP manager's `frame()`), rendered
//! with Node at the same widths. Trailing spaces are trimmed.

use super::*;
use ratatui::style::Color;

const SELECTED: Style = Style::new().fg(Color::Red);
const MUTED: Style = Style::new().fg(Color::Blue);

fn key(code: KeyCode) -> KeyEvent {
    KeyEvent::new(code, KeyModifiers::NONE)
}

fn ctrl(ch: char) -> KeyEvent {
    KeyEvent::new(KeyCode::Char(ch), KeyModifiers::CONTROL)
}

/// Pi's test theme marks: `<…>` for the selected row, `{…}` for muted text.
fn marked(line: &Line<'_>) -> String {
    let mark = |text: &str, style: Style| {
        if style == SELECTED {
            format!("<{text}>")
        } else if style == MUTED {
            format!("{{{text}}}")
        } else {
            text.to_owned()
        }
    };
    let body: String = line
        .spans
        .iter()
        .map(|span| mark(&span.content, span.style))
        .collect();
    mark(&body, line.style)
}

fn plain(lines: &[Line<'_>]) -> Vec<String> {
    lines
        .iter()
        .map(|line| line.to_string().trim_end().to_owned())
        .collect()
}

fn items(rows: &[(&str, &str, &str)]) -> Vec<SelectItem> {
    rows.iter()
        .map(|(value, label, description)| SelectItem::new(*value, label, description))
        .collect()
}

fn list_rows(list: &SelectList, width: u16) -> Vec<String> {
    list.view(list.max_visible)
        .rows(
            width,
            |row| {
                let item = &list.items[row];
                (item.display(), item.description.as_str())
            },
            SELECTED,
            MUTED,
        )
        .iter()
        .map(marked)
        .collect()
}

fn servers() -> SelectList {
    SelectList::menu(items(&[
        ("notes", "notes", "connected · 1 tool · direct · global"),
        (
            "broken",
            "broken",
            "failed: spawn /nope ENOENT · direct · global",
        ),
        ("off", "off", "disabled · direct · global"),
    ]))
}

#[test]
fn list_rows_follow_pi_columns_and_drop_descriptions_at_narrow_widths() {
    let mut list = servers();
    list.set_selected_index(1);
    assert_eq!(
        list_rows(&list, 100),
        [
            "  notes{                           connected · 1 tool · direct · global}",
            "<→ broken                          failed: spawn /nope ENOENT · direct · global>",
            "  off{                             disabled · direct · global}",
        ]
    );
    assert_eq!(
        list_rows(&list, 60),
        [
            "  notes{                           connected · 1 tool · dir}",
            "<→ broken                          failed: spawn /nope ENOE>",
            "  off{                             disabled · direct · glob}",
        ]
    );
    for width in [41, 40] {
        assert_eq!(list_rows(&list, width), ["  notes", "<→ broken>", "  off"]);
    }
    let themed = list.render(41);
    assert_eq!(plain(&themed), ["  notes", "→ broken", "  off"]);
    assert_eq!(themed[1].style, role("accent"));
}

#[test]
fn long_wide_and_missing_labels_and_descriptions_are_cut_like_pi() {
    let list = SelectList::new(
        items(&[
            (
                "a",
                "a-very-long-server-name-that-exceeds-the-column",
                "first line\nsecond line",
            ),
            ("b", "日本語のサーバー名前がとても長いですね本当に", "wide"),
            ("c", "c", ""),
            ("d", "", ""),
        ]),
        4,
    );
    assert_eq!(
        list_rows(&list, 80),
        [
            "<→ a-very-long-server-name-that-e  first line second line>",
            "  日本語のサーバー名前がとても長{  wide}",
            "  c",
            "  d",
        ]
    );
    assert_eq!(
        list_rows(&list, 50),
        [
            "<→ a-very-long-server-name-that-e  first line sec>",
            "  日本語のサーバー名前がとても長{  wide}",
            "  c",
            "  d",
        ]
    );
    assert_eq!(
        list_rows(&list, 44),
        [
            "<→ a-very-long-server-name-that-exceeds-the>",
            "  日本語のサーバー名前がとても長いですね本",
            "  c",
            "  d",
        ]
    );
    assert_eq!(
        list_rows(&list, 20),
        ["<→ a-very-long-serv>", "  日本語のサーバー", "  c", "  d"]
    );
}

#[test]
fn the_window_centers_on_the_selection_and_counts_rows_when_it_scrolls() {
    let many: Vec<_> = (0..15)
        .map(|index| {
            SelectItem::new(
                format!("v{index}"),
                format!("item{index}"),
                format!("desc {index}"),
            )
        })
        .collect();
    let mut list = SelectList::menu(many.clone());
    let row = |index: usize, selected: bool| {
        let label = format!("item{index}");
        let spacing = " ".repeat(32 - label.len());
        if selected {
            format!("<→ {label}{spacing}desc {index}>")
        } else {
            format!("  {label}{{{spacing}desc {index}}}")
        }
    };
    for (selected, first) in [(0, 0), (7, 1), (14, 3)] {
        list.set_selected_index(selected);
        let mut expected: Vec<_> = (first..first + 12)
            .map(|index| row(index, index == selected))
            .collect();
        expected.push(format!("{{  ({}/15)}}", selected + 1));
        assert_eq!(list_rows(&list, 60), expected, "selected {selected}");
    }

    let mut slash = SelectList::new(many, 5).with_columns(Columns::SLASH);
    slash.set_selected_index(13);
    assert_eq!(
        list_rows(&slash, 60),
        [
            "  item10{      desc 10}",
            "  item11{      desc 11}",
            "  item12{      desc 12}",
            "<→ item13      desc 13>",
            "  item14{      desc 14}",
            "{  (14/15)}",
        ]
    );
    assert_eq!(
        list_rows(&slash, 6),
        ["  it", "  it", "  it", "<→ it>", "  it", "{  (1}"]
    );
    assert_eq!(
        list_rows(&SelectList::new(Vec::new(), 5), 60),
        ["{  No matching commands}"]
    );
}

#[test]
fn list_keys_wrap_page_and_report_confirm_and_cancel() {
    let many: Vec<_> = (0..15)
        .map(|index| SelectItem::new(format!("v{index}"), format!("item{index}"), ""))
        .collect();
    let mut list = SelectList::new(many, 5);
    assert_eq!(list.key(key(KeyCode::Up)), ListKey::Moved);
    assert_eq!(list.selected_index(), 14);
    assert_eq!(list.key(key(KeyCode::Down)), ListKey::Moved);
    assert_eq!(list.selected_index(), 0);
    list.key(key(KeyCode::PageDown));
    assert_eq!(list.selected_index(), 5);
    list.key(key(KeyCode::PageDown));
    list.key(key(KeyCode::PageDown));
    assert_eq!(list.selected_index(), 14);
    list.key(key(KeyCode::PageUp));
    assert_eq!(list.selected_index(), 9);
    assert_eq!(list.key(key(KeyCode::Enter)), ListKey::Confirm);
    assert_eq!(list.selected_item().unwrap().value, "v9");
    assert_eq!(list.key(key(KeyCode::Esc)), ListKey::Cancel);
    assert_eq!(list.key(ctrl('c')), ListKey::Cancel);
    for ignored in [key(KeyCode::Char('j')), ctrl('p'), key(KeyCode::Tab)] {
        assert_eq!(list.key(ignored), ListKey::Ignored);
    }
    assert_eq!(list.selected_index(), 9);

    // The wheel stops at the ends instead of wrapping.
    list.set_selected_index(14);
    assert!(!list.wheel(true));
    assert!(list.wheel(false));
    assert_eq!(list.selected_index(), 13);
    list.set_selected_index(0);
    assert!(!list.wheel(false));

    assert!(list.select_value("v7"));
    assert_eq!(list.selected_index(), 7);
    assert!(!list.select_value("gone"));
    assert_eq!(list.selected_index(), 7);
    list.set_selected_index(99);
    assert_eq!(list.selected_index(), 14);

    let mut empty = SelectList::menu(Vec::new());
    assert_eq!(empty.key(key(KeyCode::Down)), ListKey::Moved);
    assert_eq!(empty.key(key(KeyCode::PageDown)), ListKey::Moved);
    assert_eq!(empty.key(key(KeyCode::Enter)), ListKey::Ignored);
    assert!(!empty.wheel(true));
    assert!(empty.selected_item().is_none());
}

#[test]
fn items_keep_untrusted_text_on_one_safe_line() {
    let item = SelectItem::new(
        "value",
        "evil\u{1b}[2J\nname",
        "\r\n line one\u{1b}]8;;https://bad.invalid\u{7}\n\nline two \n",
    );
    assert_eq!(item.label, "evil name");
    assert_eq!(item.description, "line one line two");
    assert_eq!(SelectItem::new("raw", "", "").display(), "raw");
    // A value shown for an empty label is made safe too, and kept as given.
    let raw = "srv\u{202e}\u{1b}[2J\nname\u{7}";
    let item = SelectItem::new(raw, "", "");
    assert_eq!(item.value, raw);
    assert_eq!(item.label, "");
    assert_eq!(item.display(), "srv name");
    assert_eq!(
        list_rows(&SelectList::new(vec![item], 5), 30),
        ["<→ srv name>"]
    );
}

#[test]
fn labels_keep_their_spaces_and_only_descriptions_are_trimmed() {
    // Pi's exposure menu indents its labels; pi-tui shows them as given.
    let item = SelectItem::new("codemode", "  codemode", "  run tools from code \n");
    assert_eq!(item.display(), "  codemode");
    assert_eq!(item.description, "run tools from code");
    assert_eq!(SelectItem::new(" a\nb ", "", "").display(), " a b ");
    assert_eq!(
        list_rows(&SelectList::new(vec![item], 5), 30),
        ["<→   codemode>"]
    );
}

#[test]
fn a_frame_draws_pi_menus_loading_and_status_screens() {
    let mut list = SelectList::menu(items(&[
        (
            "broken",
            "broken",
            "failed: spawn /nope ENOENT · direct · global",
        ),
        ("notes", "notes", "connected · 1 tool · direct · global"),
        ("off", "off", "disabled · direct · global"),
    ]));
    list.select_value("notes");
    let menu = Frame::menu("MCP servers", &list, "unused", "manage", "close")
        .with_details(vec!["Saved to /tmp/settings.toml.".into()])
        .with_error(Some("config: bad key\nsecond".into()));
    let rule = |width: usize| "─".repeat(width);
    assert_eq!(
        plain(&menu.render(60)),
        [
            &rule(60),
            " MCP servers",
            " Saved to /tmp/settings.toml.",
            " config: bad key",
            " second",
            "",
            "  broken                          failed: spawn /nope ENOE",
            "→ notes                           connected · 1 tool · dir",
            "  off                             disabled · direct · glob",
            "",
            " enter manage • escape/ctrl+c close",
            &rule(60),
        ]
    );
    assert_eq!(
        plain(&menu.render(30)),
        [
            &rule(30),
            " MCP servers",
            " Saved to /tmp/settings.toml.",
            " config: bad key",
            " second",
            "",
            "  broken",
            "→ notes",
            "  off",
            "",
            " enter manage • escape/ctrl+c",
            " close",
            &rule(30),
        ]
    );

    let empty = SelectList::menu(Vec::new());
    let tools = Frame::menu(
        "Tools of notes",
        &empty,
        "The server offers no tools.",
        "back",
        "back",
    );
    assert_eq!(
        plain(&tools.render(60)),
        [
            &rule(60),
            " Tools of notes",
            "",
            " The server offers no tools.",
            "",
            " escape/ctrl+c back",
            &rule(60),
        ]
    );
    assert_eq!(
        plain(&Frame::loading("MCP servers").render(30)),
        [&rule(30), " MCP servers", "", " Loading…", "", &rule(30)]
    );
    let status = Frame {
        footer: vec![Hint::cancel("cancel")],
        ..Frame::new("MCP sign-in", Body::Text("Waiting for the browser…"))
    };
    assert_eq!(
        plain(&status.render(60)),
        [
            &rule(60),
            " MCP sign-in",
            "",
            " Waiting for the browser…",
            "",
            " escape/ctrl+c cancel",
            &rule(60),
        ]
    );
}

#[test]
fn frame_styles_follow_pi_and_footer_separators_keep_the_default_color() {
    let list = servers();
    let lines = Frame::menu("Title \u{1b}[31mred", &list, "", "manage", "close")
        .with_details(vec!["detail".into()])
        .with_error(Some("failure".into()))
        .render(60);
    let accent = role("accent");
    assert_eq!(lines[0].style, accent);
    assert_eq!(lines[1].to_string().trim_end(), " Title red");
    assert!(
        lines[1]
            .spans
            .iter()
            .any(|span| span.style == accent.add_modifier(Modifier::BOLD))
    );
    assert!(
        lines[2]
            .spans
            .iter()
            .any(|span| span.content == "detail" && span.style == role("muted"))
    );
    assert!(
        lines[3]
            .spans
            .iter()
            .any(|span| span.content == "failure" && span.style == role("error"))
    );
    let footer = &lines[lines.len() - 2];
    assert_eq!(footer.to_string(), " enter manage • escape/ctrl+c close");
    assert!(
        footer
            .spans
            .iter()
            .any(|span| span.content == " • " && span.style == Style::default())
    );
    // The fallback palette draws `dim` and `muted` alike, so check the
    // spans before wrapping merges them.
    let spans: Vec<_> = hint_spans(&[Hint::confirm("manage"), Hint::cancel("close")], " • ")
        .into_iter()
        .map(|span| (span.content.into_owned(), span.style))
        .collect();
    assert_eq!(
        spans,
        [
            ("enter".to_owned(), role("dim")),
            (" manage".to_owned(), role("muted")),
            (" • ".to_owned(), Style::default()),
            ("escape/ctrl+c".to_owned(), role("dim")),
            (" close".to_owned(), role("muted")),
        ]
    );
    assert_eq!(lines.last().unwrap().style, accent);
}

#[test]
fn a_frame_list_shrinks_to_the_rows_it_is_given_but_keeps_one_item() {
    let many: Vec<_> = (0..20)
        .map(|index| SelectItem::new(format!("v{index}"), format!("item{index}"), ""))
        .collect();
    let list = SelectList::menu(many);
    let frame = Frame::menu("MCP servers", &list, "", "manage", "close");
    // Rule, title, blank, then the list, blank, footer and rule.
    assert_eq!(frame.render(60).len(), 3 + 13 + 3);
    let fitted = frame.render_within(60, 12);
    assert_eq!(fitted.len(), 12);
    assert_eq!(fitted[3].to_string(), "→ item0");
    assert_eq!(fitted[8].to_string(), "  (1/20)");
    let tight = frame.render_within(60, 2);
    assert_eq!(
        plain(&tight[3..5]),
        ["→ item0", "  (1/20)"],
        "one item and its position stay visible"
    );
    let short = SelectList::menu(items(&[("a", "a", ""), ("b", "b", "")]));
    let fits = Frame::menu("MCP servers", &short, "", "manage", "close");
    assert_eq!(fits.render_within(60, 8), fits.render(60));
}

#[test]
fn a_selector_matches_pi_wrapping_scrolling_and_hints() {
    let selector = Selector::new(
        "MCP server",
        vec![
            "broken".into(),
            "notes".into(),
            "a-really-long-option-name that wraps around the narrow width nicely".into(),
        ],
    );
    let rule = |width: usize| "─".repeat(width);
    assert_eq!(
        plain(&selector.render(40)),
        [
            &rule(40),
            "",
            " MCP server",
            "",
            " → broken",
            "   notes",
            "   a-really-long-option-name that wraps",
            " around the narrow width nicely",
            "",
            " ↑↓ navigate  enter select",
            " escape/ctrl+c cancel",
            "",
            &rule(40),
        ]
    );
    let lines = selector.render(40);
    assert_eq!(lines[0].style, role("border"));
    assert!(
        lines[4]
            .spans
            .iter()
            .filter(|span| !span.content.trim().is_empty())
            .all(|span| span.style == role("accent"))
    );

    let mut many = Selector::new(
        "Pick\nsecond title line",
        (0..12).map(|index| format!("opt{index}")).collect(),
    );
    for _ in 0..7 {
        assert_eq!(many.key(key(KeyCode::Down)), SelectorKey::Moved);
    }
    let mut expected = vec![
        rule(30),
        String::new(),
        " Pick".into(),
        " second title line".into(),
        String::new(),
    ];
    expected.extend((2..12).map(|index| {
        if index == 7 {
            " → opt7".to_owned()
        } else {
            format!("   opt{index}")
        }
    }));
    expected.extend(
        [
            "  (8/12)",
            "",
            " ↑↓ navigate  enter select",
            " escape/ctrl+c cancel",
            "",
        ]
        .map(String::from),
    );
    expected.push(rule(30));
    assert_eq!(plain(&many.render(30)), expected);
}

#[test]
fn a_selector_description_follows_the_title_after_a_blank_row() {
    let options = || vec!["broken".to_owned(), "notes".to_owned()];
    let rule = |width: usize| "─".repeat(width);
    let selector = Selector::new("MCP server", options())
        .with_description("Pick the server to reconnect. It will drop its open session first.");
    assert_eq!(
        plain(&selector.render(40)),
        [
            &rule(40),
            "",
            " MCP server",
            "",
            " Pick the server to reconnect. It will",
            " drop its open session first.",
            "",
            " → broken",
            "   notes",
            "",
            " ↑↓ navigate  enter select",
            " escape/ctrl+c cancel",
            "",
            &rule(40),
        ]
    );
    let lines = selector.render(40);
    assert!(
        lines[4..6]
            .iter()
            .flat_map(|line| &line.spans)
            .filter(|span| !span.content.trim().is_empty())
            .all(|span| span.style == role("text"))
    );
    let selector =
        Selector::new("MCP server", options()).with_description("line one\nline two\u{1b}[2J");
    assert_eq!(
        plain(&selector.render(30))[2..7],
        [" MCP server", "", " line one", " line two", ""]
    );
    assert_eq!(
        Selector::new("MCP server", options())
            .with_description("")
            .render(40),
        Selector::new("MCP server", options()).render(40)
    );
}

#[test]
fn selector_keys_stop_at_the_ends_and_pass_ctrl_o_on() {
    let mut selector = Selector::new("MCP server", vec!["a".into(), "b".into(), "c".into()]);
    assert_eq!(selector.key(key(KeyCode::Up)), SelectorKey::Moved);
    assert_eq!(selector.selected_index(), 0);
    selector.key(key(KeyCode::Char('j')));
    selector.key(key(KeyCode::Down));
    selector.key(key(KeyCode::Down));
    assert_eq!(selector.selected_option(), Some("c"));
    selector.key(key(KeyCode::Char('k')));
    assert_eq!(selector.selected_option(), Some("b"));
    assert_eq!(selector.key(key(KeyCode::Enter)), SelectorKey::Confirm);
    assert_eq!(selector.key(ctrl('j')), SelectorKey::Confirm);
    assert_eq!(selector.key(key(KeyCode::Esc)), SelectorKey::Cancel);
    assert_eq!(selector.key(ctrl('c')), SelectorKey::Cancel);
    assert_eq!(selector.key(ctrl('o')), SelectorKey::ToggleTools);
    assert_eq!(selector.key(ctrl('k')), SelectorKey::Ignored);
    assert_eq!(selector.key(key(KeyCode::Char('x'))), SelectorKey::Ignored);
    assert_eq!(selector.selected_option(), Some("b"));

    let mut empty = Selector::new("Nothing", Vec::new());
    assert_eq!(empty.key(key(KeyCode::Enter)), SelectorKey::Ignored);
    assert_eq!(empty.key(key(KeyCode::Down)), SelectorKey::Moved);
    assert!(empty.selected_option().is_none());
}
