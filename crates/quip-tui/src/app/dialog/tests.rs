//! Expected rows come from the reference agent 1.8.0's own components (the
//! reference TUI `SelectList`, `ExtensionSelectorComponent` and the MCP
//! manager's `frame()`), rendered with Node at the same widths. Trailing spaces
//! are trimmed.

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

/// The reference agent's test theme marks: `<…>` for the selected row, `{…}`
/// for muted text.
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
fn list_rows_follow_the_reference_columns_and_drop_descriptions_at_narrow_widths() {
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
fn long_wide_and_missing_labels_and_descriptions_are_cut_like_the_reference() {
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
fn a_rebound_list_updates_the_frame_and_skips_unbound_actions() {
    let mut list = SelectList::menu(vec![
        SelectItem::new("a", "", ""),
        SelectItem::new("b", "", ""),
    ]);
    let keys = Keymap::test_bindings(&[
        (TuiSelectDown, "f1"),
        (TuiSelectConfirm, "f2"),
        (TuiSelectCancel, ""),
    ]);
    for code in [KeyCode::Down, KeyCode::Enter, KeyCode::Esc] {
        assert_eq!(list.key_with(key(code), &keys), ListKey::Ignored);
    }
    assert_eq!(list.selected_index(), 0);
    assert_eq!(list.key_with(key(KeyCode::F(1)), &keys), ListKey::Moved);
    assert_eq!(list.selected_index(), 1);
    assert_eq!(list.key_with(key(KeyCode::F(2)), &keys), ListKey::Confirm);
    let lines = Frame::menu("servers", &list, "", "manage", "close", &keys).render(70);
    assert!(
        lines
            .iter()
            .any(|line| line.to_string().trim() == "f2 manage")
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
    // A modified arrow is another key, Shift included.
    for ignored in [
        key(KeyCode::Char('j')),
        ctrl('p'),
        key(KeyCode::Tab),
        KeyEvent::new(KeyCode::Down, KeyModifiers::SHIFT),
    ] {
        assert_eq!(list.key(ignored), ListKey::Ignored, "{ignored:?}");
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
fn a_list_drawn_within_rows_says_which_items_it_shows() {
    let many: Vec<_> = (0..12)
        .map(|index| SelectItem::new(format!("v{index}"), format!("item{index}"), ""))
        .collect();
    let mut list = SelectList::new(many, 10);
    let (lines, shown) = list.render_within(80, 20);
    assert_eq!(shown, 0..10);
    assert_eq!(lines.len(), 11, "ten items and the position line");
    list.set_selected_index(11);
    assert_eq!(list.render_within(80, 20).1, 2..12);
    // A narrow dock keeps one item and the position line.
    let (lines, shown) = list.render_within(80, 1);
    assert_eq!(shown, 11..12);
    assert_eq!(plain(&lines)[1], "  (12/12)");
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
    // The reference agent's exposure menu indents its labels; the reference TUI
    // shows them as given.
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
fn a_frame_draws_menus_loading_and_status_screens() {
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
    let menu = Frame::menu(
        "MCP servers",
        &list,
        "unused",
        "manage",
        "close",
        &Keymap::defaults(Default::default()),
    )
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
        &Keymap::defaults(Default::default()),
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
        footer: vec![Hint::new("escape/ctrl+c", "cancel")],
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
fn frame_styles_follow_the_reference_and_footer_separators_keep_the_default_color() {
    let list = servers();
    let lines = Frame::menu(
        "Title \u{1b}[31mred",
        &list,
        "",
        "manage",
        "close",
        &Keymap::defaults(Default::default()),
    )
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
    let spans: Vec<_> = hint_spans(
        &[
            Hint::new("enter", "manage"),
            Hint::new("escape/ctrl+c", "close"),
        ],
        " • ",
    )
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
    let frame = Frame::menu(
        "MCP servers",
        &list,
        "",
        "manage",
        "close",
        &Keymap::defaults(Default::default()),
    );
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
    let fits = Frame::menu(
        "MCP servers",
        &short,
        "",
        "manage",
        "close",
        &Keymap::defaults(Default::default()),
    );
    assert_eq!(fits.render_within(60, 8), fits.render(60));
}

#[test]
fn a_selector_matches_the_reference_wrapping_scrolling_and_hints() {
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

/// The selector questions that sessions and `/import` ask, with their expected
/// rows from the reference agent 1.8.0.
mod questions {
    use super::*;

    fn text(lines: &[Line<'_>]) -> Vec<String> {
        lines
            .iter()
            .map(|line| line.to_string().trim_end().to_owned())
            .collect()
    }

    fn missing_directory(fallback: &str) -> Selector {
        Selector::new(
            "Session cwd does not exist: /Users/sam/work/old-project-with-a-long-name",
            vec![
                format!("Continue in {fallback} (asks again next time)"),
                format!("Fork into {fallback} (new session ID, original kept)"),
                "Cancel".into(),
            ],
        )
    }

    fn press(code: KeyCode, modifiers: KeyModifiers) -> KeyEvent {
        KeyEvent::new(code, modifiers)
    }

    #[test]
    fn the_missing_directory_question_wraps_like_the_reference_text_at_each_width() {
        let selector = missing_directory("/Users/sam/work/quip");
        let rule = |width| "─".repeat(width);
        assert_eq!(
            text(&selector.render(80)),
            [
                rule(80).as_str(),
                "",
                " Session cwd does not exist: /Users/sam/work/old-project-with-a-long-name",
                "",
                " → Continue in /Users/sam/work/quip (asks again next time)",
                "   Fork into /Users/sam/work/quip (new session ID, original kept)",
                "   Cancel",
                "",
                " ↑↓ navigate  enter select  escape/ctrl+c cancel",
                "",
                rule(80).as_str(),
            ]
        );
        // The design's 60-column example: the path moves whole to its own
        // row, and "kept)" continues at the padding column.
        assert_eq!(
            text(&selector.render(60)),
            [
                rule(60).as_str(),
                "",
                " Session cwd does not exist:",
                " /Users/sam/work/old-project-with-a-long-name",
                "",
                " → Continue in /Users/sam/work/quip (asks again next time)",
                "   Fork into /Users/sam/work/quip (new session ID, original",
                " kept)",
                "   Cancel",
                "",
                " ↑↓ navigate  enter select  escape/ctrl+c cancel",
                "",
                rule(60).as_str(),
            ]
        );
        // A token wider than the row is split where it must be.
        assert_eq!(
            text(&selector.render(40)),
            [
                rule(40).as_str(),
                "",
                " Session cwd does not exist:",
                " /Users/sam/work/old-project-with-a-lon",
                " g-name",
                "",
                " → Continue in /Users/sam/work/quip",
                " (asks again next time)",
                "   Fork into /Users/sam/work/quip (new",
                " session ID, original kept)",
                "   Cancel",
                "",
                " ↑↓ navigate  enter select",
                " escape/ctrl+c cancel",
                "",
                rule(40).as_str(),
            ]
        );
    }

    #[test]
    fn rows_use_the_reference_roles_for_borders_title_selection_and_hints() {
        let selector = missing_directory("/here");
        let lines = selector.render(80);
        assert_eq!(lines[0].style, role("border"));
        let title = lines[2]
            .spans
            .iter()
            .find(|span| span.content.contains("Session"))
            .unwrap();
        assert_eq!(title.style, role("accent").add_modifier(Modifier::BOLD));
        let selected: Vec<_> = lines[4]
            .spans
            .iter()
            .filter(|span| !span.content.trim().is_empty())
            .collect();
        assert!(selected.iter().all(|span| span.style == role("accent")));
        let other = lines[5]
            .spans
            .iter()
            .find(|span| span.content.contains("Fork"))
            .unwrap();
        assert_eq!(other.style, role("text"));
        // Keys in `dim` and labels in `muted`, which the default palette
        // draws alike, so the wrapper joins them into one span per hint.
        let hint = &lines[8];
        let style = |text: &str| {
            hint.spans
                .iter()
                .find(|span| span.content.contains(text))
                .unwrap()
                .style
        };
        assert_eq!(style("↑↓"), role("dim"));
        assert_eq!(style("navigate"), role("muted"));
        assert_eq!(style("enter"), role("dim"));
        assert_eq!(style("escape/ctrl+c"), role("dim"));
        assert_eq!(style("cancel"), role("muted"));
        let gaps: Vec<_> = hint
            .spans
            .iter()
            .filter(|span| span.content == "  ")
            .collect();
        assert_eq!(gaps.len(), 2);
        assert!(gaps.iter().all(|span| span.style == Default::default()));
    }

    #[test]
    fn twelve_options_show_ten_around_the_selection_with_its_position() {
        let options: Vec<String> = (1..=12).map(|index| format!("Option {index}")).collect();
        let mut selector = Selector::new("Pick one", options);
        let shown = |selector: &Selector| {
            let rows = text(&selector.render(40));
            let options: Vec<String> = rows
                .iter()
                .filter(|row| row.contains("Option"))
                .map(|row| row.trim_start_matches([' ', '→']).to_owned())
                .collect();
            let position = rows
                .iter()
                .find(|row| row.starts_with("  (") && row.ends_with(')'))
                .cloned();
            (options, position)
        };
        let (options, position) = shown(&selector);
        assert_eq!(options.first().unwrap(), "Option 1");
        assert_eq!(options.last().unwrap(), "Option 10");
        assert_eq!(position.as_deref(), Some("  (1/12)"));
        for _ in 0..7 {
            selector.key(press(KeyCode::Down, KeyModifiers::NONE));
        }
        // Centered on the eighth option and clamped to the end of the list.
        let (options, position) = shown(&selector);
        assert_eq!(options.first().unwrap(), "Option 3");
        assert_eq!(options.last().unwrap(), "Option 12");
        assert_eq!(position.as_deref(), Some("  (8/12)"));
        let rows = selector.render(40);
        let scroll = rows.iter().find(|row| row.to_string().contains("(8/12)"));
        assert_eq!(scroll.unwrap().style, role("muted"));
        // Three options need no position line.
        assert_eq!(shown(&missing_directory("/here")).1, None);
    }

    #[test]
    fn keys_move_stop_at_the_ends_confirm_and_cancel() {
        let mut selector = missing_directory("/here");
        let none = KeyModifiers::NONE;
        assert_eq!(selector.key(press(KeyCode::Up, none)), SelectorKey::Moved);
        assert_eq!(selector.selected_index(), 0);
        assert_eq!(
            selector.key(press(KeyCode::Char('j'), none)),
            SelectorKey::Moved
        );
        assert_eq!(selector.key(press(KeyCode::Down, none)), SelectorKey::Moved);
        assert_eq!(selector.key(press(KeyCode::Down, none)), SelectorKey::Moved);
        assert_eq!(selector.selected_index(), 2);
        assert_eq!(
            selector.key(press(KeyCode::Char('k'), none)),
            SelectorKey::Moved
        );
        assert_eq!(selector.selected_index(), 1);
        assert_eq!(
            selector.key(press(KeyCode::Enter, none)),
            SelectorKey::Confirm
        );
        assert_eq!(
            selector.key(press(KeyCode::Char('j'), KeyModifiers::CONTROL)),
            SelectorKey::Confirm
        );
        assert_eq!(selector.key(press(KeyCode::Esc, none)), SelectorKey::Cancel);
        assert_eq!(
            selector.key(press(KeyCode::Char('c'), KeyModifiers::CONTROL)),
            SelectorKey::Cancel
        );
        assert_eq!(
            selector.key(press(KeyCode::Char('o'), KeyModifiers::CONTROL)),
            SelectorKey::ToggleTools
        );
        assert_eq!(
            selector.key(press(KeyCode::Char('x'), none)),
            SelectorKey::Ignored
        );
        // Alt+J is not a plain `j`.
        assert_eq!(
            selector.key(press(KeyCode::Char('j'), KeyModifiers::ALT)),
            SelectorKey::Ignored
        );
        assert_eq!(selector.selected_index(), 1);
    }
}
