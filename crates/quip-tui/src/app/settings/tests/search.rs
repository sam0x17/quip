use super::*;

#[test]
fn space_opens_a_settings_page_only_when_search_is_empty() {
    let (_, mut modal) = fixture(false);
    modal.selected = modal.main_index(MainRow::Appearance);
    modal.key(key(KeyCode::Char(' ')));
    assert!(matches!(modal.mode, Mode::Appearance));
    modal.key(key(KeyCode::Esc));
    assert_eq!(modal.main_rows()[modal.selected], MainRow::Appearance);
    modal.paste("appear");
    modal.key(key(KeyCode::Char(' ')));
    assert!(matches!(modal.mode, Mode::Main));
    assert_eq!(modal.search.text(), "appear ");
}

#[test]
fn settings_search_respects_the_tab_and_opens_the_selected_submenu_row() {
    let (host, mut modal) = fixture(false);
    for (tab, query, label) in [
        (Tab::Interface, "collapse mail", "Collapse agent mail"),
        (Tab::Tools, "allow browser", "Allow browser tools"),
        (Tab::Model, "compaction", "Automatic compaction"),
        (
            Tab::Model,
            "reconstruction tokens",
            "Reconstruction target (tokens)",
        ),
    ] {
        modal.switch_tab(Tab::Prompt);
        modal.paste(query);
        assert!(modal.main_options().is_empty());
        modal.switch_tab(tab);
        modal.paste(query);
        let lines = screen(&mut modal, 100, 34);
        let y = lines.iter().position(|s| s.contains(label)).unwrap();
        assert_eq!(modal.click_at(3, y as u16), Effect::Stay);
        assert!(modal.list_page().unwrap().options[modal.selected].contains(label));
        assert!(modal.draft == host.initial);
        modal.key(key(KeyCode::Esc));
        assert_eq!(modal.search.text(), query);
        assert!(modal.main_options()[modal.selected].contains(label));
    }
}

#[test]
fn main_search_uses_labels_and_activates_only_matching_rows() {
    let (_, mut modal) = fixture(false);
    let before = modal.draft.gent_enabled;
    modal.key(key(KeyCode::Down));
    let lines = screen(&mut modal, 100, 34);
    let old_row = lines
        .iter()
        .position(|s| s.contains("External model"))
        .unwrap();
    for ch in "gnt mcp".chars() {
        modal.key(key(KeyCode::Char(ch)));
    }
    assert_eq!(modal.selected, 0);
    assert_eq!(modal.main_rows()[0], MainRow::Gent);
    assert!(modal.main_options()[1].starts_with("Max children per agent · "));
    assert_eq!(modal.draft.gent_enabled, before);
    assert!(!modal.clickable_at(2, old_row as u16));
    modal.key(key(KeyCode::Enter));
    assert_ne!(modal.draft.gent_enabled, before);
    let lines = screen(&mut modal, 100, 34);
    let index = lines.iter().position(|s| s.contains("Gent MCP")).unwrap();
    assert_eq!(modal.click_at(3, index as u16), Effect::Stay);
    assert_eq!(modal.draft.gent_enabled, before);
    modal.key(key(KeyCode::Tab));
    assert!(modal.search.is_empty());
    modal.paste("local-qwen4");
    assert!(
        modal.main_rows().is_empty(),
        "the model value is not a setting name"
    );
}

#[test]
fn skill_sources_and_exclusions_are_searchable_on_the_prompt_tab() {
    let (_, mut modal) = fixture(false);
    for (query, row) in [
        ("claude plugin", MainRow::ClaudePluginSkills),
        ("built-in", MainRow::BuiltinSkills),
        ("disabled skills", MainRow::DisabledSkills),
    ] {
        modal.switch_tab(Tab::Tools);
        modal.paste(query);
        assert!(!modal.main_rows().contains(&row));
        modal.switch_tab(Tab::Prompt);
        modal.paste(query);
        assert_eq!(modal.main_rows()[0], row);
        modal.key(key(KeyCode::Enter));
        if row == MainRow::DisabledSkills {
            modal.paste("private-name");
            modal.key(key(KeyCode::Enter));
            assert_eq!(option(&modal, row), "Disabled skills: 1");
        }
        assert_eq!(modal.main_rows()[modal.selected], row);
    }
    assert!(!modal.draft.builtin_skills && !modal.draft.claude_plugin_skills);
    assert!(modal.draft.claude_skills && modal.draft.skills_enabled);
    assert_eq!(modal.draft.disabled_skills, ["private-name"]);
    modal.switch_tab(Tab::All);
    modal.paste("private-name");
    assert!(modal.main_rows().is_empty());
}

#[test]
fn an_empty_search_result_has_no_click_or_keyboard_action() {
    let (host, mut modal) = fixture(false);
    modal.paste("missing\nsetting");
    assert_eq!(modal.search.text(), "missing setting");
    for code in [
        KeyCode::Up,
        KeyCode::Down,
        KeyCode::PageUp,
        KeyCode::PageDown,
        KeyCode::Enter,
        KeyCode::Char(' '),
    ] {
        assert_eq!(modal.key(key(code)), Effect::Stay);
        assert_eq!(modal.selected, 0);
    }
    let text = screen(&mut modal, 80, 24).join("\n");
    assert!(text.contains("No matching settings"), "{text}");
    assert!(modal.hit_rows.is_empty());
    assert!(modal.draft == host.initial);
    modal.paste(&"x".repeat(SEARCH_LIMIT));
    assert_eq!(modal.search.text(), "missing setting ");
    for _ in 0..modal.search.text().len() {
        modal.key(key(KeyCode::Backspace));
    }
    assert_eq!(modal.main_rows()[0], MainRow::Model);
    assert_eq!(modal.key(key(KeyCode::Esc)), Effect::Close);
}

#[test]
fn settings_search_tracks_the_cursor_and_returns_to_the_filtered_row() {
    let (_, mut modal) = fixture(false);
    modal.paste("appear");
    assert_eq!(modal.main_rows(), vec![MainRow::Appearance, MainRow::Save]);
    modal.key(key(KeyCode::Enter));
    assert!(matches!(modal.mode, Mode::Appearance));
    modal.key(key(KeyCode::Esc));
    let (rows, cursor) = modal.rows(80, 24, Style::default(), Style::default());
    assert_eq!(cursor, Some((8, 4)));
    assert_eq!(rows[4].to_string(), "> appear");
    assert_eq!(modal.main_rows()[modal.selected], MainRow::Appearance);
    modal.key(key(KeyCode::Tab));
    modal.paste(&"x".repeat(29));
    let (rows, cursor) = modal.rows(32, 20, Style::default(), Style::default());
    let (column, row) = cursor.unwrap();
    assert_eq!(column, 31);
    assert_eq!(
        rows[row as usize].to_string(),
        format!("> {}", "x".repeat(29))
    );
    modal.paste("x");
    let (rows, cursor) = modal.rows(32, 20, Style::default(), Style::default());
    let (column, row) = cursor.unwrap();
    assert!(column < 32 && rows[row as usize].to_string().contains('x'));
    modal.paste(&"界".repeat(80));
    let (rows, cursor) = modal.rows(32, 20, Style::default(), Style::default());
    let (column, row) = cursor.unwrap();
    assert!(column < 32 && rows[row as usize].to_string().contains('界'));
}

#[test]
fn filtered_settings_wrap_and_respect_the_configured_backspace() {
    use crate::keymap::{Action::TuiEditorDeleteCharBackward, KeyId, Platform};
    let (_, mut modal) = fixture(false);
    for ch in "skills".chars() {
        modal.key(key(KeyCode::Char(ch)));
    }
    assert_eq!(modal.search.text(), "skills");
    let count = modal.main_rows().len();
    assert!(count >= 4);
    modal.key(key(KeyCode::Up));
    assert_eq!(modal.selected, count - 1);
    modal.key(key(KeyCode::Down));
    assert_eq!(modal.selected, 0);
    let map = Keymap::new(
        Platform::default(),
        vec![(
            TuiEditorDeleteCharBackward,
            vec![KeyId::parse("f2").unwrap()],
        )],
    );
    modal.key_with(key(KeyCode::Backspace), &map);
    assert_eq!(modal.search.text(), "skills");
    modal.key_with(key(KeyCode::F(2)), &map);
    assert_eq!(modal.search.text(), "skill");
}
