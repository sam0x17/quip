use super::*;
use crate::{
    app::{
        App,
        settings::{AppearanceRow, MainRow, Modal, tests::fixture},
        tests::{attached, drawn_screen},
    },
    network::Action,
    palette::{ActiveStyles, Reports, with_styles},
    theme::{
        BUILTINS, builtin,
        controller::ThemeController,
        registry::{self, Registry, Sources},
        tokens,
    },
};
use ratatui::{Terminal, backend::TestBackend, style::Color};
use std::{fs, path::PathBuf};
use tokio::sync::mpsc;

const NAMES: [&str; 4] = ["system", "dark", "light", "solarized"];

fn names() -> Vec<String> {
    NAMES.map(str::to_owned).to_vec()
}

fn key(code: KeyCode) -> KeyEvent {
    KeyEvent::new(code, KeyModifiers::NONE)
}

/// The menu's rows as text, without trailing spaces.
fn text(menu: &Menu, width: u16) -> Vec<String> {
    menu.rows(width, 40)
        .0
        .iter()
        .map(|line| line.to_string().trim_end().to_owned())
        .collect()
}

#[test]
fn rebound_theme_keys_update_the_hint_and_control_the_preview() {
    let mut menu = Menu::open("dark", names(), Appearance::Dark);
    let map = Keymap::test_bindings(&[
        (TuiSelectDown, "f1"),
        (TuiSelectConfirm, "f2"),
        (TuiSelectCancel, "f3"),
        (TuiSelectPageDown, "f4"),
    ]);
    let lines = menu.rows_with(100, 30, &map).0;
    assert!(
        lines
            .iter()
            .any(|line| line.to_string().contains("f2 to select · f3 to go back"))
    );
    for code in [
        KeyCode::Char('j'),
        KeyCode::Down,
        KeyCode::Enter,
        KeyCode::Esc,
        KeyCode::PageDown,
    ] {
        assert_eq!(menu.key_with(key(code), &map), Outcome::Stay);
        assert_eq!(menu.preview(), None);
    }
    menu.key_with(key(KeyCode::F(1)), &map);
    assert_eq!(menu.preview(), Some("light"));
    menu.key_with(key(KeyCode::F(4)), &map);
    assert_eq!(menu.preview(), Some("solarized"));
    assert_eq!(
        menu.key_with(key(KeyCode::F(2)), &map),
        Outcome::Choose("solarized".into())
    );
    assert_eq!(menu.key_with(key(KeyCode::F(3)), &map), Outcome::Cancel);
}

#[test]
fn single_mode_lists_system_then_automatic_then_the_themes_as_upstream_does() {
    let menu = Menu::open("dark", names(), Appearance::Dark);
    assert_eq!(
        text(&menu, 80),
        [
            " Theme",
            "",
            " Select a theme, or choose automatic to follow terminal appearance.",
            "",
            "     system     Theme created from your terminal's colors",
            "     automatic  Use separate themes for light and dark terminal appearance",
            " → ✓ dark",
            "     light",
            "     solarized",
            "",
            "   enter to select · escape/ctrl+c to go back",
        ]
    );
    assert_eq!(menu.preview(), None);
    // Without a setting, `system` is checked and highlighted.
    let menu = Menu::open("system", names(), Appearance::Dark);
    assert_eq!(
        text(&menu, 80)[4],
        " → ✓ system     Theme created from your terminal's colors"
    );
    // A theme no file defines, and an unusable setting, check and highlight `system`, as
    // the upstream `preferredTheme` falls back to it.
    for setting in ["absent", "a/b/c", ""] {
        let menu = Menu::open(setting, names(), Appearance::Dark);
        let rows = text(&menu, 80);
        assert!(rows[4].starts_with(" → ✓ system"), "{setting}: {rows:?}");
        assert_eq!(rows.iter().filter(|row| row.contains('✓')).count(), 1);
    }
}

#[test]
fn a_pair_opens_the_automatic_menu_with_the_upstream_rows_and_descriptions() {
    let menu = Menu::open(" light / solarized ", names(), Appearance::Dark);
    assert_eq!(
        text(&menu, 80),
        [
            " Automatic Theme",
            "",
            " Choose themes for terminal light and dark appearance.",
            " Light/dark detection requires terminal support.",
            "",
            " → Light theme  light",
            "   Dark theme   solarized",
            "   Apply        save and go back",
            "   Change mode  switch to single theme",
            "",
            "   Theme to use in automatic mode when the terminal is light",
            "",
            "   enter/space to change · escape/ctrl+c to cancel",
        ]
    );
    // A narrow panel wraps the description and cuts the hint as the upstream TUI does.
    let rows = text(&menu, 40);
    let description = rows
        .iter()
        .position(|row| row.contains("Theme to use"))
        .unwrap();
    assert_eq!(
        rows[description..],
        [
            "   Theme to use in automatic mode when",
            "   the terminal is light",
            "",
            "   enter/space to change · escape/ctr...",
        ]
    );
}

#[test]
fn a_page_key_that_leaves_the_highlight_previews_nothing() {
    let mut menu = Menu::open("system", names(), Appearance::Dark);
    assert_eq!(menu.key(key(KeyCode::PageUp)), Outcome::Stay);
    assert_eq!(menu.preview(), None);
    menu.key(key(KeyCode::PageDown));
    assert_eq!(menu.preview(), Some("solarized"));
    menu.key(key(KeyCode::Up));
    menu.key(key(KeyCode::PageDown));
    assert_eq!(menu.preview(), Some("solarized"));
}

#[test]
fn moving_the_highlight_previews_it_and_the_lists_wrap_around() {
    let mut menu = Menu::open("dark", names(), Appearance::Dark);
    assert_eq!(menu.key(key(KeyCode::Down)), Outcome::Stay);
    assert_eq!(menu.preview(), Some("light"));
    menu.key(key(KeyCode::Down));
    assert_eq!(menu.preview(), Some("solarized"));
    // Down from the last theme wraps to `system`; Up from it wraps back.
    menu.key(key(KeyCode::Down));
    assert_eq!(menu.preview(), Some("system"));
    menu.key(key(KeyCode::Up));
    assert_eq!(menu.preview(), Some("solarized"));
    // `automatic` previews the pair that automatic mode would start with.
    menu.key(key(KeyCode::PageUp));
    menu.key(key(KeyCode::Down));
    assert_eq!(menu.preview(), Some("dark/dark"));
    // The wheel moves without wrapping.
    menu.wheel(false);
    menu.wheel(false);
    assert_eq!(menu.preview(), Some("system"));
    // j, k and Space are not the upstream list keys, and leave the highlight.
    for code in [KeyCode::Char('j'), KeyCode::Char('k'), KeyCode::Char(' ')] {
        assert_eq!(menu.key(key(code)), Outcome::Stay);
    }
    assert_eq!(
        text(&menu, 80)[4],
        " →   system     Theme created from your terminal's colors"
    );
    assert_eq!(
        menu.key(key(KeyCode::Enter)),
        Outcome::Choose("system".into())
    );
    assert_eq!(menu.key(key(KeyCode::Esc)), Outcome::Cancel);
    assert_eq!(
        menu.key(KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL)),
        Outcome::Cancel
    );
}

#[test]
fn the_light_and_dark_lists_preview_the_highlighted_name_alone() {
    let mut menu = Menu::open("light/dark", names(), Appearance::Dark);
    // j and k do nothing; Space opens the row as Enter does in the upstream TUI's SettingsList.
    assert_eq!(menu.key(key(KeyCode::Char('j'))), Outcome::Stay);
    assert_eq!(text(&menu, 80)[5], " → Light theme  light");
    assert_eq!(menu.key(key(KeyCode::Char(' '))), Outcome::Stay);
    let rows = text(&menu, 80);
    assert_eq!(rows[0], " Automatic Theme");
    assert_eq!(rows[5], " Light Theme");
    assert_eq!(
        rows[7],
        " Select the theme to use for light terminal appearance"
    );
    assert_eq!(
        rows[9],
        "     system     Theme created from your terminal's colors"
    );
    assert_eq!(rows[11], " → ✓ light");
    assert!(!rows.iter().any(|row| row.contains("automatic")));
    menu.key(key(KeyCode::Down));
    assert_eq!(menu.preview(), Some("solarized"));
    assert_eq!(menu.key(key(KeyCode::Enter)), Outcome::Stay);
    assert_eq!(menu.preview(), Some("solarized/dark"));
    // The automatic menu keeps the row that opened the list.
    assert_eq!(text(&menu, 80)[5], " → Light theme  solarized");
    menu.key(key(KeyCode::Down));
    menu.key(key(KeyCode::Enter));
    assert_eq!(text(&menu, 80)[5], " Dark Theme");
    menu.key(key(KeyCode::Up));
    assert_eq!(menu.preview(), Some("system"));
    // Leaving the list previews the pair as it was.
    assert_eq!(menu.key(key(KeyCode::Esc)), Outcome::Stay);
    assert_eq!(menu.preview(), Some("solarized/dark"));
    assert_eq!(text(&menu, 80)[6], " → Dark theme   dark");
    menu.key(key(KeyCode::Down));
    assert_eq!(
        menu.key(key(KeyCode::Enter)),
        Outcome::Choose("solarized/dark".into())
    );
    assert_eq!(menu.key(key(KeyCode::Esc)), Outcome::Cancel);
}

#[test]
fn change_mode_and_automatic_switch_between_the_two_menus() {
    for (terminal, active) in [(Appearance::Dark, "dark"), (Appearance::Light, "light")] {
        let mut menu = Menu::open("light/dark", names(), terminal);
        menu.key(key(KeyCode::Up));
        assert_eq!(menu.key(key(KeyCode::Enter)), Outcome::Stay);
        assert_eq!(menu.preview(), Some(active));
        let rows = text(&menu, 80);
        assert_eq!(rows[0], " Theme");
        assert!(rows.contains(&format!(" → ✓ {active}")), "{rows:?}");
        // Choosing automatic again previews the pair and opens the automatic menu on its first
        // row.
        for _ in 0..NAMES.len() {
            if menu.preview() == Some("light/dark") {
                break;
            }
            menu.key(key(KeyCode::Up));
        }
        assert_eq!(
            text(&menu, 80)[5],
            " →   automatic  Use separate themes for light and dark terminal appearance"
        );
        menu.key(key(KeyCode::Enter));
        assert_eq!(text(&menu, 80)[5], " → Light theme  light");
    }
}

#[test]
fn clicks_choose_the_row_under_the_pointer() {
    let mut menu = Menu::open("dark", names(), Appearance::Dark);
    let (_, hits) = menu.rows(80, 40);
    assert_eq!(hits, [(4, 0), (5, 1), (6, 2), (7, 3), (8, 4)]);
    assert_eq!(menu.click(3), Outcome::Choose("light".into()));
    assert_eq!(menu.preview(), Some("light"));
    let mut menu = Menu::open("dark", names(), Appearance::Dark);
    assert_eq!(menu.click(1), Outcome::Stay);
    assert_eq!(menu.rows(80, 40).1, [(5, 0), (6, 1), (7, 2), (8, 3)]);
    assert_eq!(menu.click(2), Outcome::Choose("dark/dark".into()));
    // A short panel shows fewer themes, with the upstream position line.
    let menu = Menu::open("dark", names(), Appearance::Dark);
    let (rows, hits) = menu.rows(80, 9);
    assert_eq!(hits, [(4, 1), (5, 2)]);
    assert_eq!(rows[6].to_string(), "   (3/5)");
}

#[test]
fn theme_names_reach_the_terminal_without_escape_sequences() {
    let evil = "evil\u{1b}]0;title\u{7}\u{1b}[2J";
    let names = vec!["system".to_owned(), evil.to_owned()];
    let mut menu = Menu::open(evil, names.clone(), Appearance::Dark);
    let rows = text(&menu, 80);
    assert!(rows.iter().all(|row| !row.contains('\u{1b}')), "{rows:?}");
    assert!(rows.contains(&" → ✓ evil".to_owned()), "{rows:?}");
    // The setting chosen keeps the name as written.
    assert_eq!(menu.key(key(KeyCode::Enter)), Outcome::Choose(evil.into()));
    let menu = Menu::open(&format!("{evil}/{evil}"), names, Appearance::Dark);
    let rows = text(&menu, 80);
    assert!(rows.iter().all(|row| !row.contains('\u{1b}')), "{rows:?}");
    assert_eq!(rows[5], " → Light theme  evil");
}

#[test]
fn the_submenus_draw_in_the_upstream_select_list_and_settings_list_colors() {
    let mint = {
        let mut document: serde_json::Value = serde_json::from_str(BUILTINS[0].1).unwrap();
        document["name"] = "mint".into();
        document["colors"]["accent"] = "#00ff88".into();
        document["colors"]["muted"] = "#336655".into();
        document["colors"]["dim"] = "#224433".into();
        crate::theme::file::parse("mint", document.to_string().as_bytes()).unwrap()
    };
    for theme in [builtin("dark").unwrap(), builtin("light").unwrap(), mint] {
        let color = |token| theme.color(tokens::find(token).unwrap()).terminal(true);
        let styles = ActiveStyles::theme(theme.style_table(true), &Reports::default(), true);
        with_styles(styles, || {
            // The style of the cell where `text` starts, on the first row that holds `row`.
            let at = |menu: &Menu, row: &str, text: &str| {
                let mut terminal = Terminal::new(TestBackend::new(80, 20)).unwrap();
                let (rows, _) = menu.rows(80, 20);
                terminal
                    .draw(|frame| {
                        frame.render_widget(ratatui::widgets::Paragraph::new(rows), frame.area())
                    })
                    .unwrap();
                let buffer = terminal.backend().buffer();
                let (x, y) = (0..20)
                    .find_map(|y| {
                        let drawn: String = (0..80).map(|x| buffer[(x, y)].symbol()).collect();
                        let start = drawn.find(row)?;
                        let byte = start + drawn[start..].find(text)?;
                        Some((drawn[..byte].chars().count() as u16, y))
                    })
                    .unwrap_or_else(|| panic!("{row:?} is not drawn"));
                buffer[(x, y)].style()
            };
            let cell = |menu: &Menu, text: &str| at(menu, text, text);
            let menu = Menu::open("dark", names(), Appearance::Dark);
            let title = cell(&menu, "Theme");
            assert_eq!(title.fg, Some(color("accent")), "{}", theme.name);
            assert!(title.add_modifier.contains(Modifier::BOLD));
            assert_eq!(cell(&menu, "Select a theme").fg, Some(color("muted")));
            assert_eq!(cell(&menu, "→ ✓ dark").fg, Some(color("accent")));
            assert_eq!(cell(&menu, "Theme created").fg, Some(color("muted")));
            assert_eq!(cell(&menu, "solarized").fg, Some(Color::Reset));
            assert_eq!(cell(&menu, "enter to select").fg, Some(color("dim")));
            let menu = Menu::open("light/dark", names(), Appearance::Dark);
            assert_eq!(cell(&menu, "Automatic Theme").fg, Some(color("accent")));
            assert_eq!(cell(&menu, "→ Light").fg, Some(color("accent")));
            assert_eq!(
                at(&menu, "Light theme  light", "light").fg,
                Some(color("accent"))
            );
            assert_eq!(cell(&menu, "Dark theme").fg, Some(Color::Reset));
            assert_eq!(cell(&menu, "save and go back").fg, Some(color("muted")));
            assert_eq!(cell(&menu, "Theme to use").fg, Some(color("dim")));
            assert_eq!(cell(&menu, "enter/space").fg, Some(color("dim")));
        });
    }
}

/// A registry with the custom theme `mint`, the upstream dark theme with the accent `#00ff88`.
fn mint_registry() -> (tempfile::TempDir, Registry) {
    let root = tempfile::tempdir().unwrap();
    let dir = root.path().join("config/themes");
    fs::create_dir_all(&dir).unwrap();
    let mut document: serde_json::Value = serde_json::from_str(BUILTINS[0].1).unwrap();
    document["name"] = "mint".into();
    document["colors"]["accent"] = "#00ff88".into();
    fs::write(dir.join("mint.json"), document.to_string()).unwrap();
    let registry = registry::build(&Sources {
        config: &root.path().join("config"),
        agent_dir: None,
        home: None,
        cwd: root.path(),
        settings: &[],
        cli: &[] as &[PathBuf],
        no_themes: false,
    });
    (root, registry)
}

const MINT: Option<Color> = Some(Color::Rgb(0x00, 0xff, 0x88));

fn accent_of(name: &str) -> Option<Color> {
    Some(
        builtin(name)
            .unwrap()
            .color(tokens::find("accent").unwrap())
            .terminal(true),
    )
}

fn accent() -> Option<Color> {
    role("accent").fg
}

/// A chat whose saved theme is `setting`, run with `--use-theme` `run`, and its settings panel
/// open on the Appearance page with the Theme row selected.
fn chat(setting: Option<&str>, run: Option<&str>, fail: bool) -> (tempfile::TempDir, App) {
    let (root, registry) = mint_registry();
    let mut app = attached();
    app.theme = ThemeController::new(
        registry,
        setting.map(str::to_owned),
        run.map(str::to_owned),
        None,
    );
    app.capabilities.true_color = true;
    app.theme.set_truecolor(true);
    app.apply_theme();
    let (_, mut modal): (_, Modal) = fixture(fail);
    modal.draft.appearance.theme = setting.map(str::to_owned);
    modal.original = modal.draft.clone();
    modal.set_themes(app.settings_themes());
    modal.open_appearance();
    modal.selected = AppearanceRow::Theme.index();
    app.settings = Some(modal);
    (root, app)
}

fn press(app: &mut App, code: KeyCode) {
    let (actions, _receiver) = mpsc::channel::<Action>(8);
    app.key(key(code), &actions);
    app.sync_theme_preview();
}

fn appearance_rows(app: &mut App) -> Vec<String> {
    let modal = app.settings.as_mut().unwrap();
    modal
        .rows(80, 30, Style::default(), Style::default())
        .0
        .iter()
        .map(|line| line.to_string().trim_end().to_owned())
        .collect()
}

#[test]
fn the_panel_previews_the_highlight_and_restores_the_theme_when_it_closes() {
    let (_root, mut app) = chat(Some("dark"), None, false);
    assert_eq!(accent(), accent_of("dark"));
    assert!(
        appearance_rows(&mut app)
            .iter()
            .any(|row| row == " ▸ Theme         dark")
    );
    press(&mut app, KeyCode::Enter);
    // Opening the submenu previews nothing.
    assert_eq!(app.theme.previewing(), None);
    press(&mut app, KeyCode::Down);
    assert_eq!(accent(), accent_of("light"));
    press(&mut app, KeyCode::Down);
    assert_eq!(accent(), MINT);
    // Cancel shows the saved theme again.
    press(&mut app, KeyCode::Esc);
    assert_eq!(app.theme.previewing(), None);
    assert_eq!(accent(), accent_of("dark"));
    assert!(matches!(
        app.settings.as_ref().unwrap().mode,
        super::super::Mode::Appearance
    ));
    // A chosen theme stays previewed on the page, and is the draft; until it is saved the
    // row notes the theme this run returns to.
    press(&mut app, KeyCode::Enter);
    press(&mut app, KeyCode::Down);
    press(&mut app, KeyCode::Down);
    press(&mut app, KeyCode::Enter);
    assert_eq!(accent(), MINT);
    let modal = app.settings.as_ref().unwrap();
    assert_eq!(modal.draft.appearance.theme.as_deref(), Some("mint"));
    assert_eq!(modal.selected, AppearanceRow::Theme.index());
    assert!(
        appearance_rows(&mut app)
            .iter()
            .any(|row| row == " ▸ Theme         mint (this run: dark)")
    );
    // Discarding the draft ends the preview.
    press(&mut app, KeyCode::Esc);
    press(&mut app, KeyCode::Esc);
    assert!(app.settings.is_none());
    assert_eq!(app.theme.previewing(), None);
    assert_eq!(accent(), accent_of("dark"));
}

#[test]
fn choosing_system_clears_the_setting_and_the_run_theme_is_noted() {
    let (_root, mut app) = chat(Some("dark"), Some("light"), false);
    assert_eq!(accent(), accent_of("light"));
    assert!(
        appearance_rows(&mut app)
            .iter()
            .any(|row| row == " ▸ Theme         dark (this run: light)"),
        "{:?}",
        appearance_rows(&mut app)
    );
    press(&mut app, KeyCode::Enter);
    press(&mut app, KeyCode::PageUp);
    press(&mut app, KeyCode::Enter);
    let modal = app.settings.as_ref().unwrap();
    assert_eq!(modal.draft.appearance.theme, None);
    assert_eq!(modal.theme_preview().as_deref(), Some("system"));
    assert!(
        appearance_rows(&mut app)
            .iter()
            .any(|row| row == " ▸ Theme         system (this run: light)")
    );
    // The same theme as this run's shows no note.
    let (_root, mut app) = chat(Some("light"), Some("light"), false);
    assert!(
        appearance_rows(&mut app)
            .iter()
            .any(|row| row == " ▸ Theme         light")
    );
    let (_root, mut app) = chat(None, None, false);
    assert!(
        appearance_rows(&mut app)
            .iter()
            .any(|row| row == " ▸ Theme         system")
    );
}

#[test]
fn opening_the_panel_keeps_the_theme_this_run_shows_and_notes_a_hand_edit() {
    // `--use-theme` stays on screen while the panel shows the saved theme.
    let (_root, mut app) = chat(Some("dark"), Some("light"), false);
    assert!(!app.sync_theme_preview());
    assert_eq!(app.theme.previewing(), None);
    assert_eq!(accent(), accent_of("light"));
    // A theme edited by hand after the terminal started is the draft, and the row names the
    // theme the terminal still shows, which stays on screen until a theme is chosen.
    for (started, edited, row) in [
        (
            Some("dark"),
            Some("light"),
            " ▸ Theme         light (this run: dark)",
        ),
        (
            None,
            Some("mint"),
            " ▸ Theme         mint (this run: system)",
        ),
        (
            Some("mint"),
            None,
            " ▸ Theme         system (this run: mint)",
        ),
    ] {
        let (_root, mut app) = chat(started, None, false);
        let before = accent();
        let modal = app.settings.as_mut().unwrap();
        modal.draft.appearance.theme = edited.map(str::to_owned);
        modal.original = modal.draft.clone();
        let rows = appearance_rows(&mut app);
        assert!(rows.iter().any(|shown| shown == row), "{rows:?}");
        assert!(!app.sync_theme_preview());
        assert_eq!(accent(), before);
    }
}

#[test]
fn the_theme_row_draws_the_setting_and_the_run_theme_without_escape_sequences() {
    let evil = "evil\u{1b}]0;title\u{7}\u{1b}[2J";
    let (_root, mut app) = chat(Some(evil), Some(&format!("{evil}/{evil}")), false);
    let rows = appearance_rows(&mut app);
    assert!(
        rows.iter()
            .all(|row| !row.contains('\u{1b}') && !row.contains('\u{7}')),
        "{rows:?}"
    );
    assert!(
        rows.iter()
            .any(|row| row == " ▸ Theme         evil (this run: evil/evil)"),
        "{rows:?}"
    );
}

/// More presses than any page or theme list here has rows.
const PRESS_LIMIT: usize = 20;

/// Press `code` until `done` holds. The theme lists wrap around, so the presses stop at
/// [`PRESS_LIMIT`] and the test fails rather than hangs when the row never comes.
fn press_until(app: &mut App, code: KeyCode, done: impl Fn(&Modal) -> bool) {
    for _ in 0..PRESS_LIMIT {
        if done(app.settings.as_ref().unwrap()) {
            return;
        }
        press(app, code);
    }
    assert!(
        done(app.settings.as_ref().unwrap()),
        "not reached after {PRESS_LIMIT} presses of {code:?}"
    );
}

/// Check Expand tool output on the Appearance page, a setting the draft's save carries.
fn expand_tool_output(app: &mut App) {
    press_until(app, KeyCode::Up, |modal| {
        modal.selected == AppearanceRow::ExpandTools.index()
    });
    press(app, KeyCode::Char(' '));
}

/// From the Appearance page, choose "Save and apply changes" on the main page and wait for the
/// save to finish.
async fn save_and_wait(app: &mut App) {
    press(app, KeyCode::Esc);
    press_until(app, KeyCode::Down, |modal| {
        modal.selected == modal.main_index(MainRow::Save)
    });
    press(app, KeyCode::Enter);
    let (actions, _receiver) = mpsc::channel::<Action>(8);
    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        while app.settings.as_ref().is_some_and(Modal::pending) {
            app.poll_settings(&actions);
            app.sync_theme_preview();
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
}

/// Choose `mint` in the Theme submenu and save, then wait for the save to finish.
async fn choose_mint_and_save(app: &mut App) {
    press(app, KeyCode::Enter);
    press_until(app, KeyCode::Down, |modal| {
        modal.theme_preview().as_deref() == Some("mint")
    });
    press(app, KeyCode::Enter);
    save_and_wait(app).await;
}

#[tokio::test]
async fn a_saved_choice_applies_at_once_and_ends_the_run_theme() {
    let (_root, mut app) = chat(Some("dark"), Some("light"), false);
    choose_mint_and_save(&mut app).await;
    assert!(app.settings.is_none());
    assert_eq!(app.theme.previewing(), None);
    assert_eq!(app.theme.run_override(), None);
    assert_eq!(app.theme.active(), "mint");
    assert_eq!(accent(), MINT);
    // The panel opens next with no note, the saved theme being the one this run shows.
    assert_eq!(app.settings_themes().run_theme.as_deref(), Some("mint"));
}

#[tokio::test]
async fn a_failed_save_keeps_the_draft_and_its_preview() {
    let (_root, mut app) = chat(Some("dark"), Some("light"), true);
    choose_mint_and_save(&mut app).await;
    let modal = app.settings.as_ref().unwrap();
    assert_eq!(modal.error.as_deref(), Some("Settings changed elsewhere."));
    assert_eq!(modal.draft.appearance.theme.as_deref(), Some("mint"));
    assert_eq!(app.theme.previewing(), Some("mint"));
    assert_eq!(app.theme.run_override(), Some("light"));
    assert_eq!(accent(), MINT);
}

#[tokio::test]
async fn saving_other_settings_keeps_the_run_theme() {
    let (_root, mut app) = chat(Some("dark"), Some("light"), false);
    expand_tool_output(&mut app);
    save_and_wait(&mut app).await;
    assert!(app.settings.is_none());
    assert_eq!(app.theme.run_override(), Some("light"));
    assert_eq!(accent(), accent_of("light"));
    assert!(app.tools);
}

#[tokio::test]
async fn a_save_that_chose_no_theme_leaves_the_terminal_s_theme_alone() {
    let notices = |app: &mut App| {
        drawn_screen(app, 100, 40)
            .matches("Error: Failed to load theme \"absent\"")
            .count()
    };
    // A saved theme that cannot load reports once, at startup, and saving another setting
    // does not apply the theme again, as upstream re-applies it only when one is chosen.
    let (_root, mut app) = chat(Some("absent"), None, false);
    let modal = app.settings.take();
    assert_eq!(notices(&mut app), 1);
    app.settings = modal;
    expand_tool_output(&mut app);
    save_and_wait(&mut app).await;
    assert!(app.settings.is_none());
    assert!(app.tools);
    assert_eq!(notices(&mut app), 1);
    // A theme edited by hand after the terminal started takes effect in the next terminal,
    // even when another setting is saved from the panel.
    let (_root, mut app) = chat(Some("dark"), None, false);
    let modal = app.settings.as_mut().unwrap();
    modal.draft.appearance.theme = Some("light".into());
    modal.original = modal.draft.clone();
    expand_tool_output(&mut app);
    save_and_wait(&mut app).await;
    assert!(app.settings.is_none());
    assert_eq!(app.theme.active(), "dark");
    assert_eq!(accent(), accent_of("dark"));
}

#[test]
fn the_wheel_moves_the_theme_highlight_without_wrapping() {
    let (_root, mut app) = chat(None, None, false);
    press(&mut app, KeyCode::Enter);
    let modal = app.settings.as_mut().unwrap();
    assert_eq!(modal.wheel(false), super::super::Effect::Stay);
    assert_eq!(modal.theme_preview(), None);
    for _ in 0..10 {
        modal.wheel(true);
    }
    assert_eq!(modal.theme_preview().as_deref(), Some("mint"));
}
