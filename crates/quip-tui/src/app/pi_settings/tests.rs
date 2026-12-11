use super::super::tests::{attached, chat_model_update, key, model_state, sent_change};
use super::*;
use crate::settings::{
    Draft, PreferenceFuture, Preferences as Saved, ReplaceFuture, SaveFuture, Session, Source,
};
use crossterm::event::MouseEvent;
use quip_runtime::RuntimePaths;
use quip_types::ChatModelChange;
use ratatui::style::Style;
use std::sync::{Arc, Mutex};
use tokio::sync::watch;

/// Each palette role as a color of its own, as the model controls' tests
/// resolve them.
pub(super) fn role(name: &str) -> ratatui::style::Style {
    use std::hash::{DefaultHasher, Hash, Hasher};
    let mut hasher = DefaultHasher::new();
    name.hash(&mut hasher);
    let [red, green, blue, ..] = hasher.finish().to_le_bytes();
    ratatui::style::Style::new().fg(ratatui::style::Color::Rgb(red, green, blue))
}

const HINT: &str = "  Type to search · enter/space to change · escape/ctrl+c to cancel";

struct Refusing;

impl Session for Refusing {
    fn validate(&self, _: &Draft) -> Result<(), String> {
        Ok(())
    }

    fn save(self: Arc<Self>, _: Option<Draft>) -> SaveFuture {
        Box::pin(async { Err("unused".into()) })
    }
}

/// One write: the key, the value it expected ([`ANY`] for a write over
/// whatever is saved), the value it saves.
type Recorded = (String, Option<String>, Option<String>);

/// What a write over whatever is saved, such as Ctrl+T's, records as the
/// value it expected.
const ANY: &str = "<any>";

/// A settings source that records each write and answers it once `lock`
/// reads `true`, refusing the writes `refusals` lists in turn.
struct Host {
    preferences: Saved,
    hide_thinking: bool,
    writes: Mutex<Vec<Recorded>>,
    refusals: Mutex<VecDeque<PreferenceRefusal>>,
    lock: watch::Receiver<bool>,
}

impl Source for Host {
    fn open(&self, _paths: &RuntimePaths) -> Result<Snapshot, String> {
        let mut draft = Draft::default();
        draft.appearance.hide_thinking = self.hide_thinking;
        Ok(Snapshot {
            draft,
            models: Vec::new(),
            max_instances: None,
            session: Arc::new(Refusing),
            preferences: self.preferences.clone(),
            overview: Default::default(),
        })
    }

    fn replace_preference(
        &self,
        _paths: &RuntimePaths,
        path: &str,
        expected: Option<&str>,
        value: Option<&str>,
    ) -> ReplaceFuture {
        self.writes.lock().unwrap().push((
            path.to_owned(),
            expected.map(str::to_owned),
            value.map(str::to_owned),
        ));
        let refusal = self.refusals.lock().unwrap().pop_front();
        let mut lock = self.lock.clone();
        Box::pin(async move {
            let _ = lock.wait_for(|released| *released).await;
            refusal.map_or(Ok(()), Err)
        })
    }

    fn set_preference(
        &self,
        _paths: &RuntimePaths,
        path: &str,
        value: Option<&str>,
    ) -> PreferenceFuture {
        self.writes.lock().unwrap().push((
            path.to_owned(),
            Some(ANY.to_owned()),
            value.map(str::to_owned),
        ));
        let refusal = self.refusals.lock().unwrap().pop_front();
        let mut lock = self.lock.clone();
        Box::pin(async move {
            let _ = lock.wait_for(|released| *released).await;
            match refusal {
                None => Ok(()),
                Some(PreferenceRefusal::Failed(reason)) => Err(reason),
                Some(PreferenceRefusal::Changed) => Err("changed".into()),
            }
        })
    }
}

impl Host {
    fn writes(&self) -> Vec<Recorded> {
        std::mem::take(&mut self.writes.lock().unwrap())
    }
}

fn recorded(path: &str, expected: &str, value: &str) -> Recorded {
    (path.into(), Some(expected.into()), Some(value.into()))
}

/// Ctrl+T's write of `hide`, over whatever is saved.
fn hide_thinking(hide: bool) -> Recorded {
    recorded("appearance.hide_thinking", ANY, &hide.to_string())
}

/// Ctrl+T, with the list closed.
fn toggle_thinking(app: &mut App, actions: &mpsc::Sender<Action>) {
    assert!(app.pi_settings.panel.is_none());
    assert!(!app.key(key(KeyCode::Char('t'), KeyModifiers::CONTROL), actions));
}

/// An attached app over `preferences` whose writes wait until the returned
/// sender sends `true` when `held`.
fn with_host(
    preferences: Saved,
    held: bool,
    refusals: Vec<PreferenceRefusal>,
) -> (App, Arc<Host>, watch::Sender<bool>) {
    let mut app = attached();
    let (release, lock) = watch::channel(!held);
    let host = Arc::new(Host {
        preferences,
        hide_thinking: false,
        writes: Mutex::default(),
        refusals: Mutex::new(refusals.into()),
        lock,
    });
    app.paths = Some(RuntimePaths::new("/quip-test/state", "/quip-test/config").unwrap());
    app.settings_source = Some(host.clone());
    // The terminal shows thinking as the saved settings say.
    app.thinking = !host.hide_thinking;
    (app, host, release)
}

/// An attached app with `/pi-settings` open over the default settings.
fn opened(held: bool, refusals: Vec<PreferenceRefusal>) -> (App, Arc<Host>, watch::Sender<bool>) {
    let (mut app, host, release) = with_host(Saved::default(), held, refusals);
    let (actions, _) = mpsc::channel(4);
    app.command("/pi-settings", &actions);
    assert!(app.pi_settings.panel.is_some(), "{}", app.status);
    (app, host, release)
}

fn rows(app: &mut App, width: u16) -> Vec<String> {
    app.pi_settings_rows(width)
        .expect("the list is open")
        .0
        .iter()
        .map(ToString::to_string)
        .collect()
}

fn row(label: &str, value: &str, selected: bool) -> String {
    format!("{}{label:<32}  {value}", if selected { "→ " } else { "  " })
}

fn press(app: &mut App, code: KeyCode, actions: &mpsc::Sender<Action>) {
    assert!(!app.key(key(code, KeyModifiers::NONE), actions));
}

fn type_text(app: &mut App, text: &str, actions: &mpsc::Sender<Action>) {
    for character in text.chars() {
        press(app, KeyCode::Char(character), actions);
    }
}

fn select(app: &mut App, setting: Setting, actions: &mpsc::Sender<Action>) {
    while app.pi_settings.panel.as_ref().unwrap().shown
        [app.pi_settings.panel.as_ref().unwrap().selected]
        != setting
    {
        press(app, KeyCode::Down, actions);
    }
}

fn value(app: &App, setting: Setting) -> &str {
    app.pi_settings.panel.as_ref().unwrap().value(setting)
}

/// Lets the spawned writes finish and hands their results to the app.
async fn finish_writes(app: &mut App, actions: &mpsc::Sender<Action>) {
    for _ in 0..200 {
        app.poll_settings(actions);
        if !app.pi_settings.saving() {
            return;
        }
        tokio::task::yield_now().await;
    }
    panic!("the settings writes did not finish");
}

/// The oracle's rows at 100 columns: the search row, a blank line, the rows
/// with the value column at 36, the description and the hint. Ten rows
/// need no position.
#[test]
fn the_list_draws_pi_rows_with_the_value_column_at_36() {
    let (mut app, _, _) = opened(false, Vec::new());
    let expected = [
        "> ".to_owned(),
        String::new(),
        row("Auto-compact", "true", true),
        row("Block images", "false", false),
        row("Editor padding", "0", false),
        row("Autocomplete max items", "5", false),
        row("Hide thinking", "false", false),
        row("Quiet startup", "false", false),
        row("Double-escape action", "tree", false),
        row("Tree filter mode", "default", false),
        row("Default thinking level per model", "none", false),
        row("TUI mode", "regular", false),
        String::new(),
        "  Automatically compact context when it gets too large".into(),
        String::new(),
        HINT.into(),
    ];
    assert_eq!(rows(&mut app, 100), expected);
    let value_column: String = rows(&mut app, 100)[2].chars().skip(36).collect();
    assert_eq!(value_column, "true");
    let (lines, cursor) = app.pi_settings_rows(100).unwrap();
    assert_eq!(cursor, Some((2, 0)));
    let selected = &lines[2].spans;
    assert!(
        selected
            .iter()
            .all(|span| span.content.trim().is_empty() || span.style == role("accent"))
    );
    let unselected = &lines[3].spans;
    assert_eq!(unselected[1].style, ratatui::style::Style::default());
    assert_eq!(unselected[3].style, role("muted"));
    assert_eq!(lines[13].style, role("dim"));
    assert_eq!(lines[15].style, role("dim"));
}

/// The list takes the editor's place: a blank row and the list between two
/// rules. The footer's two rows follow, which places the search cursor and
/// the rows the mouse finds.
#[test]
fn the_dock_puts_the_list_between_two_rules() {
    let (mut app, _, _) = opened(false, Vec::new());
    let (dock, cursor) = app.pi_settings_dock(100, 32).unwrap();
    let text: Vec<String> = dock.iter().map(ToString::to_string).collect();
    let rule = "─".repeat(100);
    assert_eq!(text[..2], [String::new(), rule.clone()]);
    assert_eq!(text[2..text.len() - 1], rows(&mut app, 100));
    assert_eq!(text.last(), Some(&rule));
    assert_eq!(dock[1].style, role("border"));
    assert_eq!(cursor, Some((2, 2)));
    let origin = 32 - dock.len() as i64;
    assert_eq!(app.pi_settings.panel.as_ref().unwrap().origin, origin);
    assert_eq!(app.pi_settings_dock(100, 40).unwrap().0.len(), dock.len());
    assert_eq!(app.pi_settings.panel.as_ref().unwrap().origin, origin + 8);
}

/// The rows show the saved values, Hide thinking what the transcript shows,
/// TUI mode the live layout, and the per-model row Pi's summary.
#[test]
fn the_rows_show_saved_values_and_the_live_layout() {
    let mut preferences = Saved::default();
    preferences.context.auto_compaction = false;
    preferences.images.block_images = true;
    preferences.ui.editor_padding_x = 2;
    preferences.ui.autocomplete_max_visible = 15;
    preferences.ui.quiet_startup = QuietStartup::Header;
    preferences.ui.double_escape_action = DoubleEscapeAction::None;
    preferences.ui.tree_filter_mode = TreeFilterMode::LabeledOnly;
    preferences.ui.tui_mode = TuiMode::Regular;
    preferences.thinking.models = [("a".into(), "low".into()), ("b".into(), "off".into())].into();
    let (mut app, _, _) = with_host(preferences, false, Vec::new());
    app.thinking = false;
    app.fullscreen = true;
    let (actions, _) = mpsc::channel(4);
    app.command("/pi-settings", &actions);
    let text = rows(&mut app, 100);
    for (index, (label, value)) in [
        ("Auto-compact", "false"),
        ("Block images", "true"),
        ("Editor padding", "2"),
        ("Autocomplete max items", "15"),
        ("Hide thinking", "true"),
        ("Quiet startup", "header"),
        ("Double-escape action", "none"),
        ("Tree filter mode", "labeled-only"),
        ("Default thinking level per model", "2 configured"),
        ("TUI mode", "fullscreen"),
    ]
    .into_iter()
    .enumerate()
    {
        assert_eq!(text[index + 2], row(label, value, index == 0));
    }
}

/// An eleventh row shows Pi's position, and the visible rows follow the
/// selection.
#[test]
fn eleven_rows_show_the_position() {
    let (mut app, _, _) = opened(false, Vec::new());
    let panel = app.pi_settings.panel.as_mut().unwrap();
    panel.items.push(Setting::AutoCompact);
    panel.filter();
    let text = rows(&mut app, 100);
    assert_eq!(text[2], row("Auto-compact", "true", true));
    assert_eq!(text[12], "  (1/11)");
    assert_eq!(text[13], "");
    let (actions, _) = mpsc::channel(4);
    press(&mut app, KeyCode::Up, &actions);
    let text = rows(&mut app, 100);
    assert_eq!(text[2], row("Block images", "false", false));
    assert_eq!(text[11], row("Auto-compact", "true", true));
    assert_eq!(text[12], "  (11/11)");
}

/// Up and Down wrap; the page keys move by ten and stop at the ends.
#[test]
fn up_and_down_wrap_and_page_keys_stop_at_the_ends() {
    let (mut app, _, _) = opened(false, Vec::new());
    let (actions, _) = mpsc::channel(4);
    let selected = |app: &App| app.pi_settings.panel.as_ref().unwrap().selected;
    press(&mut app, KeyCode::Up, &actions);
    assert_eq!(selected(&app), 9);
    press(&mut app, KeyCode::Down, &actions);
    assert_eq!(selected(&app), 0);
    press(&mut app, KeyCode::PageDown, &actions);
    assert_eq!(selected(&app), 9);
    press(&mut app, KeyCode::PageDown, &actions);
    assert_eq!(selected(&app), 9);
    press(&mut app, KeyCode::Up, &actions);
    press(&mut app, KeyCode::PageUp, &actions);
    assert_eq!(selected(&app), 0);
}

/// Typing searches the labels with Pi's fuzzy filter and selects the first
/// match; Space activates only with an empty search, and otherwise types.
#[tokio::test]
async fn space_activates_only_with_an_empty_search() {
    let (mut app, host, _) = opened(false, Vec::new());
    let (actions, _) = mpsc::channel(4);
    press(&mut app, KeyCode::Down, &actions);
    type_text(&mut app, "block", &actions);
    let text = rows(&mut app, 100);
    assert_eq!(text[0], "> block");
    assert_eq!(text[2], row("Block images", "false", true));
    assert_eq!(text[3], "");
    assert_eq!(text[4], "  Prevent images from being sent to LLM providers");
    press(&mut app, KeyCode::Char(' '), &actions);
    assert_eq!(rows(&mut app, 100)[0], "> block ");
    assert_eq!(value(&app, Setting::BlockImages), "false");
    for _ in 0..6 {
        press(&mut app, KeyCode::Backspace, &actions);
    }
    assert_eq!(rows(&mut app, 100)[2], row("Auto-compact", "true", true));
    press(&mut app, KeyCode::Char(' '), &actions);
    assert_eq!(value(&app, Setting::AutoCompact), "false");
    finish_writes(&mut app, &actions).await;
    assert_eq!(
        host.writes(),
        [recorded("context.auto_compaction", "true", "false")]
    );
}

/// A search without matches says so above the hint.
#[test]
fn a_search_without_matches_says_so() {
    let (mut app, _, _) = opened(false, Vec::new());
    let (actions, _) = mpsc::channel(4);
    type_text(&mut app, "zzz", &actions);
    assert_eq!(
        rows(&mut app, 100),
        ["> zzz", "", "  No matching settings", "", HINT]
    );
    // Enter and the arrows have nothing to act on.
    press(&mut app, KeyCode::Down, &actions);
    press(&mut app, KeyCode::Enter, &actions);
    assert!(app.pi_settings.panel.is_some());
}

/// Descriptions wrap at four columns less than the width, and a narrow
/// width cuts rows with Pi's ellipsis.
#[test]
fn descriptions_wrap_and_narrow_rows_end_in_an_ellipsis() {
    let (mut app, _, _) = opened(false, Vec::new());
    let text = rows(&mut app, 30);
    assert_eq!(text[2], format!("→ {:<25}...", "Auto-compact"));
    let description: Vec<_> = text[13..text.len() - 2].to_vec();
    assert_eq!(
        description,
        [
            "  Automatically compact",
            "  context when it gets too",
            "  large",
        ]
    );
    assert_eq!(text.last().unwrap(), "  Type to search · enter/sp...");
    assert_eq!(wrap("abcdefgh", 3), ["abc", "def", "gh"]);
    assert_eq!(fit(Line::raw("abcdef"), 2).to_string(), "..");
}

/// Escape and Ctrl+C close the list.
#[test]
fn escape_and_ctrl_c_close_the_list() {
    let (actions, _) = mpsc::channel(4);
    for (code, modifiers) in [
        (KeyCode::Esc, KeyModifiers::NONE),
        (KeyCode::Char('c'), KeyModifiers::CONTROL),
    ] {
        let (mut app, _, _) = opened(false, Vec::new());
        assert!(!app.key(key(code, modifiers), &actions));
        assert!(app.pi_settings.panel.is_none());
    }
}

/// A change applies in this terminal at once and saves over the value the
/// terminal read, with no status but its own.
#[tokio::test]
async fn a_change_applies_here_and_saves_at_once() {
    let (mut app, host, _) = opened(false, Vec::new());
    let (actions, _) = mpsc::channel(4);
    app.status = "before".into();
    select(&mut app, Setting::EditorPadding, &actions);
    press(&mut app, KeyCode::Enter, &actions);
    press(&mut app, KeyCode::Enter, &actions);
    assert_eq!(app.preferences.ui.editor_padding_x, 2);
    select(&mut app, Setting::AutocompleteMaxVisible, &actions);
    press(&mut app, KeyCode::Enter, &actions);
    assert_eq!(app.input.menu.max_visible.rows(), 7);
    select(&mut app, Setting::QuietStartup, &actions);
    press(&mut app, KeyCode::Enter, &actions);
    assert_eq!(app.preferences.ui.quiet_startup, QuietStartup::On);
    press(&mut app, KeyCode::Enter, &actions);
    assert_eq!(app.preferences.ui.quiet_startup, QuietStartup::Header);
    // The header keeps what the terminal started with, as in Pi.
    assert_eq!(app.preferences.quiet_startup, QuietStartup::Off);
    select(&mut app, Setting::DoubleEscapeAction, &actions);
    press(&mut app, KeyCode::Enter, &actions);
    assert_eq!(
        app.preferences.ui.double_escape_action,
        DoubleEscapeAction::Fork
    );
    select(&mut app, Setting::TreeFilterMode, &actions);
    press(&mut app, KeyCode::Enter, &actions);
    assert_eq!(app.preferences.ui.tree_filter_mode, TreeFilterMode::NoTools);
    select(&mut app, Setting::HideThinking, &actions);
    press(&mut app, KeyCode::Enter, &actions);
    assert!(!app.thinking);
    select(&mut app, Setting::BlockImages, &actions);
    press(&mut app, KeyCode::Enter, &actions);
    finish_writes(&mut app, &actions).await;
    assert_eq!(
        host.writes(),
        [
            recorded("ui.editor_padding_x", "0", "1"),
            recorded("ui.editor_padding_x", "1", "2"),
            recorded("ui.autocomplete_max_visible", "5", "7"),
            // The second change replaced the first one's queued write.
            recorded("ui.quiet_startup", "false", "header"),
            recorded("ui.double_escape_action", "tree", "fork"),
            recorded("ui.tree_filter_mode", "default", "no-tools"),
            recorded("appearance.hide_thinking", "false", "true"),
            recorded("images.block_images", "false", "true"),
        ]
    );
    assert_eq!(app.status, "before");
    // The list reads the saved settings again when it opens.
    press(&mut app, KeyCode::Esc, &actions);
    app.command("/pi-settings", &actions);
    assert_eq!(value(&app, Setting::EditorPadding), "0");
    assert_eq!(value(&app, Setting::HideThinking), "true");
}

/// One write runs at a time, and a newer change to a key replaces its
/// queued write; each write expects what the one before it saved. The
/// writes finish after the list closes.
#[tokio::test]
async fn writes_run_one_at_a_time_and_a_newer_change_replaces_a_queued_one() {
    let (mut app, host, release) = opened(true, Vec::new());
    let (actions, _) = mpsc::channel(4);
    for _ in 0..3 {
        press(&mut app, KeyCode::Enter, &actions);
    }
    press(&mut app, KeyCode::Down, &actions);
    press(&mut app, KeyCode::Enter, &actions);
    press(&mut app, KeyCode::Esc, &actions);
    tokio::task::yield_now().await;
    assert_eq!(
        host.writes(),
        [recorded("context.auto_compaction", "true", "false")]
    );
    assert!(app.pi_settings.saving());
    // Reopening shows the values on their way.
    app.command("/pi-settings", &actions);
    assert_eq!(value(&app, Setting::AutoCompact), "false");
    assert_eq!(value(&app, Setting::BlockImages), "true");
    release.send(true).unwrap();
    finish_writes(&mut app, &actions).await;
    assert_eq!(
        host.writes(),
        [
            recorded("context.auto_compaction", "false", "false"),
            recorded("images.block_images", "false", "true"),
        ]
    );
}

/// Quitting waits for the writes still running or queued, so changes made
/// just before quitting are saved; a write that does not finish holds the
/// exit only until the limit.
#[tokio::test]
async fn quitting_waits_for_the_writes_not_finished() {
    let (mut app, host, release) = opened(true, Vec::new());
    let (actions, _) = mpsc::channel(4);
    for setting in [
        Setting::EditorPadding,
        Setting::AutocompleteMaxVisible,
        Setting::HideThinking,
        Setting::QuietStartup,
    ] {
        select(&mut app, setting, &actions);
        press(&mut app, KeyCode::Enter, &actions);
    }
    press(&mut app, KeyCode::Esc, &actions);
    app.finish_pi_writes(&actions, Duration::from_millis(20))
        .await;
    assert!(app.pi_settings.saving());
    assert_eq!(host.writes(), [recorded("ui.editor_padding_x", "0", "1")]);
    release.send(true).unwrap();
    app.finish_pi_settings(&actions).await;
    assert!(!app.pi_settings.saving());
    assert_eq!(
        host.writes(),
        [
            recorded("ui.autocomplete_max_visible", "5", "7"),
            recorded("appearance.hide_thinking", "false", "true"),
            recorded("ui.quiet_startup", "false", "true"),
        ]
    );
    assert_eq!(app.preferences.ui.editor_padding_x, 1);
}

/// A refused write restores the value its key showed before the first
/// change not yet saved, here and in the list, and drops the key's queued
/// write; the status says why.
#[tokio::test]
async fn a_refused_write_restores_the_value_and_says_why() {
    for (refusal, status) in [
        (PreferenceRefusal::Changed, CHANGED_ELSEWHERE.to_owned()),
        (
            PreferenceRefusal::Failed("disk full".into()),
            "Could not save settings: disk full".to_owned(),
        ),
    ] {
        let (mut app, host, release) = opened(true, vec![refusal]);
        let (actions, _) = mpsc::channel(4);
        select(&mut app, Setting::EditorPadding, &actions);
        press(&mut app, KeyCode::Enter, &actions);
        press(&mut app, KeyCode::Enter, &actions);
        assert_eq!(app.preferences.ui.editor_padding_x, 2);
        release.send(true).unwrap();
        finish_writes(&mut app, &actions).await;
        assert_eq!(host.writes(), [recorded("ui.editor_padding_x", "0", "1")]);
        assert_eq!(value(&app, Setting::EditorPadding), "0");
        assert_eq!(app.preferences.ui.editor_padding_x, 0);
        assert_eq!(app.status, status);
    }
}

/// Auto-compact changes the footer's `(auto)` at once, and a saved change
/// reads the chat's model state again.
#[tokio::test]
async fn auto_compact_changes_the_footer_at_once() {
    let (mut app, _, _) = opened(false, Vec::new());
    let state = model_state(&app);
    chat_model_update(&mut app, &state, None);
    assert!(app.effective_profile().unwrap().automatic_compaction);
    let (actions, mut messages) = mpsc::channel(4);
    press(&mut app, KeyCode::Enter, &actions);
    assert!(!app.effective_profile().unwrap().automatic_compaction);
    finish_writes(&mut app, &actions).await;
    let Ok(Action::ReadChatModels(session_id)) = messages.try_recv() else {
        panic!("expected a chat model read");
    };
    assert_eq!(
        Some(session_id),
        app.session.as_ref().map(|session| session.id)
    );
}

/// TUI mode asks the event loop for the other layout and shows Pi's status,
/// unless another overlay is open; a refused save switches back.
#[tokio::test]
async fn tui_mode_switches_unless_an_overlay_is_open() {
    let (mut app, host, release) = opened(true, vec![PreferenceRefusal::Changed]);
    let (actions, _) = mpsc::channel(4);
    press(&mut app, KeyCode::Up, &actions);
    app.rename_dialog = Some(Editor::new());
    press(&mut app, KeyCode::Enter, &actions);
    assert_eq!(app.status, OVERLAYS_OPEN);
    assert_eq!(value(&app, Setting::TuiMode), "regular");
    assert_eq!(app.pi_settings.take_layout(), None);
    assert!(!app.pi_settings.saving());
    app.rename_dialog = None;
    press(&mut app, KeyCode::Enter, &actions);
    assert_eq!(app.status, "TUI mode: fullscreen");
    assert_eq!(value(&app, Setting::TuiMode), "fullscreen");
    assert_eq!(app.preferences.ui.tui_mode, TuiMode::Fullscreen);
    assert_eq!(
        app.pi_settings.take_layout(),
        Some(TerminalMode::Fullscreen)
    );
    assert_eq!(app.pi_settings.take_layout(), None);
    release.send(true).unwrap();
    finish_writes(&mut app, &actions).await;
    assert_eq!(
        host.writes(),
        [recorded("ui.tui_mode", "fullscreen", "fullscreen")]
    );
    assert_eq!(app.status, CHANGED_ELSEWHERE);
    assert_eq!(value(&app, Setting::TuiMode), "regular");
    assert_eq!(app.pi_settings.take_layout(), Some(TerminalMode::Regular));
}

/// In fullscreen the wheel moves the selection, a press selects a row and
/// its release activates it; the search row takes events, the blank row
/// and rows outside the list leave them to the transcript.
#[tokio::test]
async fn the_mouse_selects_and_activates_rows() {
    let (mut app, host, _) = opened(false, Vec::new());
    let (actions, _) = mpsc::channel(4);
    rows(&mut app, 100);
    app.pi_settings.panel.as_mut().unwrap().origin = 10;
    let event = |kind, row| MouseEvent {
        kind,
        column: 4,
        row,
        modifiers: KeyModifiers::NONE,
    };
    let left = MouseButton::Left;
    assert!(app.pi_settings_mouse(event(MouseEventKind::Down(left), 10)));
    assert!(!app.pi_settings_mouse(event(MouseEventKind::Down(left), 11)));
    assert!(!app.pi_settings_mouse(event(MouseEventKind::ScrollDown, 9)));
    assert!(!app.pi_settings_mouse(event(MouseEventKind::ScrollDown, 26)));
    assert!(app.pi_settings_mouse(event(MouseEventKind::ScrollUp, 20)));
    assert_eq!(app.pi_settings.panel.as_ref().unwrap().selected, 0);
    assert!(app.pi_settings_mouse(event(MouseEventKind::ScrollDown, 20)));
    assert_eq!(app.pi_settings.panel.as_ref().unwrap().selected, 1);
    assert!(app.pi_settings_mouse(event(MouseEventKind::Down(left), 14)));
    assert_eq!(app.pi_settings.panel.as_ref().unwrap().selected, 2);
    assert!(app.pi_settings_mouse(event(MouseEventKind::Up(left), 15)));
    assert_eq!(value(&app, Setting::EditorPadding), "1");
    finish_writes(&mut app, &actions).await;
    assert_eq!(host.writes(), [recorded("ui.editor_padding_x", "0", "1")]);
}

/// Without a settings source the command says so, and an unreadable file
/// leaves the list closed with the reason.
#[test]
fn the_list_needs_readable_settings() {
    let mut app = attached();
    let (actions, _) = mpsc::channel(4);
    app.command("/pi-settings", &actions);
    assert!(app.pi_settings.panel.is_none());
    assert_eq!(app.status, "Global settings are unavailable.");
}

/// A model ID is one quoted key, whatever it holds.
#[test]
fn a_model_id_is_one_quoted_key() {
    assert_eq!(
        Target::Level("org/qwen.3 \"a\\b\"\n".into()).path(),
        "thinking.models.\"org/qwen.3 \\\"a\\\\b\\\"\\u000A\""
    );
    assert_eq!(Target::Setting(Setting::TuiMode).path(), "ui.tui_mode");
}

/// Opens the per-model submenu over the fixture's models, with the saved
/// default `global`.
fn levels_open(global: Option<PiThinkingLevel>) -> (App, Arc<Host>) {
    let mut preferences = Saved::default();
    preferences.thinking.default = global;
    let (mut app, host, _) = with_host(preferences, false, Vec::new());
    let mut state = model_state(&app);
    state.thinking_default = Some("low".into());
    chat_model_update(&mut app, &state, None);
    let (actions, _) = mpsc::channel(4);
    app.command("/pi-settings", &actions);
    select(&mut app, Setting::ModelThinking, &actions);
    press(&mut app, KeyCode::Enter, &actions);
    (app, host)
}

fn level_row(label: &str, description: &str, selected: bool) -> String {
    format!(
        "{}{label:<12}{description}",
        if selected { "→ " } else { "  " }
    )
}

/// Step 1 lists `<id> [<provider>]`, the chat's model first and then by
/// provider, with a level saved for a model as its description; step 2
/// lists the model's levels with Quip's descriptions, and finishing it
/// saves the level, applies it to the chat when it is the chat's model, and
/// starts step 1 again.
#[tokio::test]
async fn the_submenu_saves_a_level_per_model_and_loops() {
    let (mut app, host) = levels_open(None);
    let (actions, mut messages) = mpsc::channel(8);
    app.status = "before".into();
    let step_one = [
        "Per-Model Thinking Level",
        "",
        "Step 1/2 · Select a model to configure",
        "",
        "> ",
        "",
        "→ qwen-abliterated [local]",
        "  non-reasoning [external]",
        "  qwen-standard [local]",
        "",
        "  Type to filter · enter to select · escape/ctrl+c to go back",
    ];
    assert_eq!(rows(&mut app, 100), step_one);
    let (lines, cursor) = app.pi_settings_rows(100).unwrap();
    assert_eq!(cursor, Some((2, 4)));
    assert_eq!(
        lines[0].style,
        role("accent").add_modifier(ratatui::style::Modifier::BOLD)
    );
    assert_eq!(lines[2].style, role("muted"));
    assert_eq!(lines[10].style, role("dim"));
    let styles: Vec<_> = lines[6].spans.iter().map(|span| span.style).collect();
    assert_eq!(styles, [role("accent"), role("accent"), role("muted")]);
    let styles: Vec<_> = lines[7].spans.iter().map(|span| span.style).collect();
    assert_eq!(styles, [Style::default(), Style::default(), role("muted")]);
    // The mouse does nothing in a submenu, as in Pi.
    app.pi_settings.panel.as_mut().unwrap().origin = 0;
    assert!(!app.pi_settings_mouse(MouseEvent {
        kind: MouseEventKind::Down(MouseButton::Left),
        column: 2,
        row: 6,
        modifiers: KeyModifiers::NONE,
    }));

    press(&mut app, KeyCode::Enter, &actions);
    assert_eq!(
        rows(&mut app, 100),
        [
            "Thinking Level for qwen-abliterated [local]".to_owned(),
            String::new(),
            "Step 2/2 · Select default thinking level for this model".into(),
            String::new(),
            level_row("  off", "No reasoning", true),
            level_row("  low", "Light reasoning", false),
            level_row("  high", "Deep reasoning", false),
            level_row("  xhigh", "Extra-high reasoning", false),
            String::new(),
            "  enter to select · escape/ctrl+c to go back".into(),
        ]
    );
    assert_eq!(app.pi_settings_rows(100).unwrap().1, None);
    press(&mut app, KeyCode::Down, &actions);
    press(&mut app, KeyCode::Down, &actions);
    press(&mut app, KeyCode::Enter, &actions);
    assert_eq!(
        sent_change(&mut messages),
        ChatModelChange::Thinking(ReasoningLevel::High)
    );
    // Back on step 1, the model shows its level.
    let text = rows(&mut app, 100);
    assert_eq!(text[0], "Per-Model Thinking Level");
    assert_eq!(text[6], format!("→ {:<26}high", "qwen-abliterated [local]"));
    let styles: Vec<_> = app.pi_settings_rows(100).unwrap().0[6]
        .spans
        .iter()
        .map(|span| span.style)
        .collect();
    assert_eq!(
        styles,
        [
            role("accent"),
            role("accent"),
            role("muted"),
            Style::default()
        ]
    );
    finish_writes(&mut app, &actions).await;
    assert_eq!(
        host.writes(),
        [(
            "thinking.models.\"qwen-abliterated\"".to_owned(),
            None,
            Some("high".to_owned())
        )]
    );
    assert_eq!(app.status, "before");
    let state = model_state(&app);
    chat_model_update(
        &mut app,
        &state,
        Some(ChatModelChange::Thinking(ReasoningLevel::High)),
    );
    assert_eq!(app.status, "before");

    // Step 2 marks the saved level, preselects it and offers to clear it.
    press(&mut app, KeyCode::Enter, &actions);
    let text = rows(&mut app, 100);
    // The clear row widens the first column.
    assert_eq!(text[4], format!("  {:<20}No reasoning", "  off"));
    assert_eq!(text[6], format!("→ {:<20}Deep reasoning", "✓ high"));
    assert_eq!(
        text[8],
        format!(
            "  {:<20}Revert to global default (low)",
            "  (clear override)"
        )
    );
    press(&mut app, KeyCode::Up, &actions);
    press(&mut app, KeyCode::Up, &actions);
    press(&mut app, KeyCode::Up, &actions);
    press(&mut app, KeyCode::Enter, &actions);
    finish_writes(&mut app, &actions).await;
    assert_eq!(
        host.writes(),
        [(
            "thinking.models.\"qwen-abliterated\"".to_owned(),
            Some("high".to_owned()),
            None
        )]
    );
    // Escape on step 1 returns to the list on the per-model row.
    press(&mut app, KeyCode::Esc, &actions);
    let text = rows(&mut app, 100);
    assert_eq!(
        text[10],
        row("Default thinking level per model", "none", true)
    );
}

/// Finishing step 2 for the chat's model sets the chat's level without a
/// status, and clearing it gives the chat the global default clamped to
/// the model; a level for another model leaves the chat alone.
#[tokio::test]
async fn a_level_for_the_chats_model_applies_to_the_chat() {
    let (mut app, _) = levels_open(Some(PiThinkingLevel::Medium));
    let (actions, mut messages) = mpsc::channel(8);
    app.status = "before".into();
    press(&mut app, KeyCode::Enter, &actions);
    press(&mut app, KeyCode::Up, &actions);
    press(&mut app, KeyCode::Enter, &actions);
    assert_eq!(
        sent_change(&mut messages),
        ChatModelChange::Thinking(ReasoningLevel::Xhigh)
    );
    assert_eq!(app.status, "before");
    let mut state = model_state(&app);
    state.display.thinking = "xhigh".into();
    state.preferences.revision = 5;
    chat_model_update(
        &mut app,
        &state,
        Some(ChatModelChange::Thinking(ReasoningLevel::Xhigh)),
    );
    assert_eq!(app.status, "before");
    finish_writes(&mut app, &actions).await;
    while messages.try_recv().is_ok() {}
    // Clearing names the saved default, which this model lacks, and the
    // chat takes the nearest level above it.
    press(&mut app, KeyCode::Enter, &actions);
    let text = rows(&mut app, 100);
    assert!(
        text[8].ends_with("Revert to global default (medium)"),
        "{text:?}"
    );
    press(&mut app, KeyCode::Down, &actions);
    press(&mut app, KeyCode::Enter, &actions);
    assert_eq!(
        sent_change(&mut messages),
        ChatModelChange::Thinking(ReasoningLevel::High)
    );
    let state = model_state(&app);
    chat_model_update(
        &mut app,
        &state,
        Some(ChatModelChange::Thinking(ReasoningLevel::High)),
    );
    finish_writes(&mut app, &actions).await;
    while messages.try_recv().is_ok() {}
    // A model without reasoning offers `off` alone, and the chat keeps its
    // level.
    press(&mut app, KeyCode::Down, &actions);
    press(&mut app, KeyCode::Enter, &actions);
    let text = rows(&mut app, 100);
    assert_eq!(text[0], "Thinking Level for non-reasoning [external]");
    assert_eq!(text[4], level_row("  off", "No reasoning", true));
    assert_eq!(text[5], "");
    press(&mut app, KeyCode::Enter, &actions);
    finish_writes(&mut app, &actions).await;
    assert!(
        !std::iter::from_fn(|| messages.try_recv().ok())
            .any(|action| matches!(action, Action::SetChatModels(_)))
    );
    assert_eq!(app.pi_settings.panel.as_ref().unwrap().levels.len(), 1);
}

/// A refused level for the chat's model returns the chat to the level it
/// had, quietly, once the chat change the level made has its receipt; a
/// level another client set since stays.
#[tokio::test]
async fn a_refused_level_returns_the_chat_to_its_level() {
    let refusals = vec![PreferenceRefusal::Changed, PreferenceRefusal::Changed];
    let (mut app, _, release) = with_host(Saved::default(), true, refusals);
    let mut state = model_state(&app);
    chat_model_update(&mut app, &state, None);
    let (actions, mut messages) = mpsc::channel(8);
    app.command("/pi-settings", &actions);
    select(&mut app, Setting::ModelThinking, &actions);
    press(&mut app, KeyCode::Enter, &actions);
    let choose_xhigh = |app: &mut App| {
        press(app, KeyCode::Enter, &actions);
        press(app, KeyCode::Up, &actions);
        press(app, KeyCode::Enter, &actions);
    };
    choose_xhigh(&mut app);
    assert_eq!(
        sent_change(&mut messages),
        ChatModelChange::Thinking(ReasoningLevel::Xhigh)
    );

    // The refusal comes before the chat change's receipt, which the
    // chat's level waits for.
    release.send(true).unwrap();
    for _ in 0..200 {
        app.poll_settings(&actions);
        if app.pi_settings.writes.running.is_none() {
            break;
        }
        tokio::task::yield_now().await;
    }
    assert_eq!(app.status, CHANGED_ELSEWHERE);
    assert!(app.pi_settings.panel.as_ref().unwrap().levels.is_empty());
    assert!(messages.try_recv().is_err());
    assert!(app.pi_settings.saving());
    state.display.thinking = "xhigh".into();
    chat_model_update(
        &mut app,
        &state,
        Some(ChatModelChange::Thinking(ReasoningLevel::Xhigh)),
    );
    assert!(app.poll_settings(&actions));
    assert_eq!(
        sent_change(&mut messages),
        ChatModelChange::Thinking(ReasoningLevel::High)
    );
    assert!(!app.pi_settings.saving());
    state.display.thinking = "high".into();
    chat_model_update(
        &mut app,
        &state,
        Some(ChatModelChange::Thinking(ReasoningLevel::High)),
    );
    assert_eq!(app.status, CHANGED_ELSEWHERE);

    // The receipt comes first, and another client then sets the chat's
    // level: the refusal leaves that level.
    choose_xhigh(&mut app);
    assert_eq!(
        sent_change(&mut messages),
        ChatModelChange::Thinking(ReasoningLevel::Xhigh)
    );
    state.display.thinking = "xhigh".into();
    chat_model_update(
        &mut app,
        &state,
        Some(ChatModelChange::Thinking(ReasoningLevel::Xhigh)),
    );
    state.display.thinking = "low".into();
    chat_model_update(&mut app, &state, None);
    finish_writes(&mut app, &actions).await;
    assert_eq!(app.status, CHANGED_ELSEWHERE);
    assert!(messages.try_recv().is_err());
}

/// Step 1 filters on the label and description and selects the first match;
/// Escape on step 2 goes back to a fresh step 1.
#[test]
fn step_one_searches_and_step_two_goes_back() {
    let (mut app, _) = levels_open(None);
    let (actions, _) = mpsc::channel(4);
    type_text(&mut app, "standard", &actions);
    let text = rows(&mut app, 100);
    assert_eq!(text[4], "> standard");
    assert_eq!(text[6], "→ qwen-standard [local]");
    assert_eq!(text[7], "");
    press(&mut app, KeyCode::Enter, &actions);
    assert_eq!(
        rows(&mut app, 100)[0],
        "Thinking Level for qwen-standard [local]"
    );
    press(&mut app, KeyCode::Esc, &actions);
    let text = rows(&mut app, 100);
    assert_eq!(text[4], "> ");
    assert_eq!(text[6], "→ qwen-abliterated [local]");
    type_text(&mut app, "zzz", &actions);
    assert_eq!(rows(&mut app, 100)[6], "  No matching commands");
    press(&mut app, KeyCode::Enter, &actions);
    assert_eq!(rows(&mut app, 100)[0], "Per-Model Thinking Level");
    app.pi_settings_paste("\nstandard");
    assert_eq!(rows(&mut app, 100)[4], "> zzzstandard");
}

/// Without the chat's models, step 1 says how to get one, and choosing the
/// row does nothing.
#[test]
fn step_one_without_models_says_how_to_get_one() {
    let (mut app, _, _) = with_host(Saved::default(), false, Vec::new());
    let (actions, _) = mpsc::channel(4);
    app.command("/pi-settings", &actions);
    select(&mut app, Setting::ModelThinking, &actions);
    press(&mut app, KeyCode::Enter, &actions);
    let expected = format!(
        "→ {:<21}Start the daemon or run quip setup to configure a model",
        "No models available"
    );
    assert_eq!(rows(&mut app, 100)[6], expected);
    press(&mut app, KeyCode::Enter, &actions);
    assert_eq!(rows(&mut app, 100)[6], expected);
    // Narrow rows leave the description out.
    assert_eq!(rows(&mut app, 40)[6], "→ No models available");
}

/// Ctrl+T saves only whether thinking is hidden, as Pi saves
/// `hideThinkingBlock`, over whatever is saved, one write at a time and the
/// newest choice last: a newer choice replaces the queued one.
#[tokio::test]
async fn ctrl_t_saves_only_whether_thinking_is_hidden_and_the_latest_choice_last() {
    let (mut app, host, release) = with_host(Saved::default(), true, Vec::new());
    let (actions, _) = mpsc::channel(4);
    for _ in 0..3 {
        toggle_thinking(&mut app, &actions);
    }
    assert!(!app.thinking);
    tokio::task::yield_now().await;
    assert_eq!(host.writes(), [hide_thinking(true)]);
    release.send(true).unwrap();
    finish_writes(&mut app, &actions).await;
    assert_eq!(host.writes(), [hide_thinking(true)]);
    assert!(!app.thinking);
}

/// A refused Ctrl+T write, such as without a settings file, which a
/// preference write never creates, is silent and the choice still holds;
/// later choices still save.
#[tokio::test]
async fn a_refused_ctrl_t_save_is_silent_and_the_choice_still_holds() {
    let refusal = PreferenceRefusal::Failed("no settings file".into());
    let (mut app, host, _) = with_host(Saved::default(), false, vec![refusal]);
    let (actions, _) = mpsc::channel(4);
    app.status = "before".into();
    toggle_thinking(&mut app, &actions);
    finish_writes(&mut app, &actions).await;
    assert_eq!(host.writes(), [hide_thinking(true)]);
    assert!(!app.thinking);
    assert_eq!(app.status, "before");
    toggle_thinking(&mut app, &actions);
    finish_writes(&mut app, &actions).await;
    assert_eq!(host.writes(), [hide_thinking(false)]);
    assert!(app.thinking);
}

/// Ctrl+T and the list's **Hide thinking** row write on one queue, so their
/// writes land in the order they were made and the file ends with what the
/// terminal shows. Reopened while both wait, the list shows the newest.
#[tokio::test]
async fn ctrl_t_and_hide_thinking_write_in_the_order_they_were_made() {
    let (mut app, host, release) = opened(true, Vec::new());
    let (actions, _) = mpsc::channel(4);
    app.status = "before".into();
    select(&mut app, Setting::HideThinking, &actions);
    press(&mut app, KeyCode::Enter, &actions);
    assert!(!app.thinking);
    press(&mut app, KeyCode::Esc, &actions);
    toggle_thinking(&mut app, &actions);
    assert!(app.thinking);
    tokio::task::yield_now().await;
    assert_eq!(
        host.writes(),
        [recorded("appearance.hide_thinking", "false", "true")]
    );
    app.command("/pi-settings", &actions);
    assert_eq!(value(&app, Setting::HideThinking), "false");
    press(&mut app, KeyCode::Esc, &actions);
    release.send(true).unwrap();
    finish_writes(&mut app, &actions).await;
    assert_eq!(host.writes(), [hide_thinking(false)]);
    assert!(app.thinking);
    assert_eq!(app.status, "before");
}

/// A refused **Hide thinking** write restores the choice Ctrl+T made after
/// it, and Ctrl+T's queued write still saves.
#[tokio::test]
async fn a_refused_hide_thinking_write_keeps_a_later_ctrl_t_choice() {
    let (mut app, host, release) = opened(true, vec![PreferenceRefusal::Changed]);
    let (actions, _) = mpsc::channel(4);
    select(&mut app, Setting::HideThinking, &actions);
    press(&mut app, KeyCode::Enter, &actions);
    press(&mut app, KeyCode::Esc, &actions);
    toggle_thinking(&mut app, &actions);
    toggle_thinking(&mut app, &actions);
    assert!(!app.thinking);
    release.send(true).unwrap();
    finish_writes(&mut app, &actions).await;
    assert_eq!(
        host.writes(),
        [
            recorded("appearance.hide_thinking", "false", "true"),
            hide_thinking(true),
        ]
    );
    assert!(!app.thinking);
    assert_eq!(app.status, CHANGED_ELSEWHERE);
}
