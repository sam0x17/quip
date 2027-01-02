use super::super::super::tests::{
    attached, chat_model_update, claude_state, key, model_state, on_claude, sent_change,
};
use super::super::{MainRow, Modal, Mode, SEARCH_LIMIT};
use super::*;
use crate::network::trust::Read;
use crate::settings::{
    Draft, PreferenceFuture, Preferences as Saved, ReplaceFuture, SaveFuture, Session, Snapshot,
    Source,
};
use crossterm::event::{Event, KeyCode, KeyModifiers, MouseButton, MouseEvent, MouseEventKind};
use quip_runtime::RuntimePaths;
use quip_types::ChatModelChange;
use ratatui::style::Style;
use std::sync::{Arc, Mutex};
use tokio::sync::watch;

mod remote;

/// A session that records the drafts it is asked to save and the keys the
/// terminal saved at once.
#[derive(Default)]
struct Recording {
    drafts: Mutex<Vec<Option<Draft>>>,
    noted: Mutex<Vec<String>>,
    /// How many keys had been noted when each draft save started.
    noted_before_save: Mutex<Vec<usize>>,
}

impl Session for Recording {
    fn validate(&self, _: &Draft) -> Result<(), String> {
        Ok(())
    }

    fn save(self: Arc<Self>, draft: Option<Draft>) -> SaveFuture {
        Box::pin(async move {
            let noted = self.noted.lock().unwrap().len();
            self.noted_before_save.lock().unwrap().push(noted);
            self.drafts.lock().unwrap().push(draft);
            Ok(crate::settings::Applied {
                message: "Settings saved.".into(),
                profile: None,
                retry: None,
            })
        })
    }

    fn note_preference(&self, path: &str) {
        self.noted.lock().unwrap().push(path.to_owned());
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
    session: Arc<Recording>,
    writes: Mutex<Vec<Recorded>>,
    refusals: Mutex<VecDeque<PreferenceRefusal>>,
    lock: watch::Receiver<bool>,
}

impl Source for Host {
    fn open(&self, _paths: &RuntimePaths) -> Result<Snapshot, String> {
        let mut draft = Draft::default();
        draft.appearance.hide_thinking = self.hide_thinking;
        draft.context = self.preferences.context;
        draft.thinking_default = self.preferences.thinking.default;
        Ok(Snapshot {
            draft,
            models: Vec::new(),
            max_instances: None,
            instance_report: None,
            memory: None,
            hardware_probe: None,
            session: self.session.clone(),
            preferences: self.preferences.clone(),
            overview: Default::default(),
            theme_paths: Vec::new(),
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

/// Ctrl+T, with `/settings` closed.
fn toggle_thinking(app: &mut App, actions: &mpsc::Sender<Action>) {
    assert!(app.settings.is_none());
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
        session: Arc::default(),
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

/// An attached app with `/settings` open over the default settings.
fn opened(held: bool, refusals: Vec<PreferenceRefusal>) -> (App, Arc<Host>, watch::Sender<bool>) {
    let (mut app, host, release) = with_host(Saved::default(), held, refusals);
    let (actions, _) = mpsc::channel(4);
    app.command("/settings", &actions);
    assert!(app.settings.is_some(), "{}", app.status);
    (app, host, release)
}

fn modal(app: &App) -> &Modal {
    app.settings.as_ref().expect("/settings is open")
}

fn press(app: &mut App, code: KeyCode, actions: &mpsc::Sender<Action>) {
    assert!(!app.key(key(code, KeyModifiers::NONE), actions));
}

/// Moves to row `index` of the page shown and presses Enter.
fn choose(app: &mut App, index: usize, actions: &mpsc::Sender<Action>) {
    while modal(app).selected != index {
        let step = if index < modal(app).selected {
            KeyCode::Up
        } else {
            KeyCode::Down
        };
        press(app, step, actions);
    }
    press(app, KeyCode::Enter, actions);
}

/// Opens a page of the main page, from the main page.
fn open(app: &mut App, row: MainRow, actions: &mpsc::Sender<Action>) {
    assert!(matches!(modal(app).mode, Mode::Main));
    let index = modal(app).main_index(row);
    choose(app, index, actions);
}

/// Changes `setting` on the Terminal interface page, which is open.
fn change(app: &mut App, setting: Setting, actions: &mpsc::Sender<Action>) {
    assert!(matches!(modal(app).mode, Mode::Interface));
    let row = modal(app)
        .interface
        .rows()
        .position(|candidate| candidate == setting)
        .unwrap();
    choose(app, row, actions);
}

fn options(app: &App) -> Vec<String> {
    modal(app).list_page().expect("a list page").options
}

fn screen(app: &mut App, width: u16) -> Vec<String> {
    let modal = app.settings.as_mut().expect("/settings is open");
    let (rows, _) = modal.rows(width, 40, Style::default(), Style::default());
    rows.iter().map(ToString::to_string).collect()
}

fn value(app: &App, setting: Setting) -> &str {
    modal(app).shown.value(setting)
}

/// Lets the spawned writes finish and hands their results to the app.
async fn finish_writes(app: &mut App, actions: &mpsc::Sender<Action>) {
    for _ in 0..200 {
        app.poll_settings(actions);
        if !app.preference_writes.saving() {
            return;
        }
        tokio::task::yield_now().await;
    }
    panic!("the settings writes did not finish");
}

/// The Terminal interface page lists its rows with the saved values in
/// Quip's words, says that changes save at once, describes the selected
/// row and names Space and Enter as changing it.
#[tokio::test]
async fn the_terminal_interface_page_lists_its_rows() {
    let (mut app, _, _) = opened(false, Vec::new());
    let (actions, _) = mpsc::channel(4);
    open(&mut app, MainRow::Interface, &actions);
    assert_eq!(
        options(&app),
        [
            "Skill commands: true",
            "Editor padding: 0",
            "Autocomplete rows: 5",
            "Steering mode: all",
            "Follow-up mode: all",
            "Quiet startup: off",
            "Default project trust: Ask",
            "Double Escape: open /tree",
            "Tree filter: default",
            "TUI mode: regular",
            "Fullscreen copy on select: true",
            "Back to settings",
        ]
    );
    let text = screen(&mut app, 100);
    assert_eq!(text[1], " Terminal interface");
    assert_eq!(text[2], " Each change applies and saves at once.");
    // The values start after the longest label. Each note describes the
    // highlighted row, including when both image rows are absent.
    assert_eq!(
        text[4..25],
        [
            " ▸ Skill commands              true",
            "",
            "   Editor padding              0",
            "",
            "   Autocomplete rows           5",
            "",
            "   Steering mode               all",
            "",
            "   Follow-up mode              all",
            "",
            "   Quiet startup               off",
            "",
            "   Default project trust       Ask",
            "",
            "   Double Escape               open /tree",
            "",
            "   Tree filter                 default",
            "",
            "   TUI mode                    regular",
            "",
            "   Fullscreen copy on select   true",
        ]
    );
    let description = text
        .iter()
        .position(|row| row == " Register skills as /skill:name commands")
        .expect("the selected row's description");
    assert_eq!(
        text[description + 2],
        " ↑↓ move  space/enter change  esc back"
    );
    // The way back has neither a description nor the change hint.
    let back = modal(&app).interface.rows().count();
    choose(&mut app, back, &actions);
    assert!(matches!(modal(&app).mode, Mode::Main));
    assert_eq!(
        modal(&app).selected,
        modal(&app).main_index(MainRow::Interface)
    );
}

#[tokio::test]
async fn searching_for_image_controls_opens_the_right_setting_without_toggling_it() {
    use crate::terminal_caps::{Detector, Environment};

    for (program, supported) in [("kitty", true), ("Apple_Terminal", false)] {
        let mut preferences = Saved::default();
        preferences.ui.terminal.show_images = false;
        let (mut app, host, _) = with_host(preferences, false, Vec::new());
        app.apply_ui(host.preferences.ui);
        app.detect_terminal(Detector::new(
            Environment::of(&[("TERM_PROGRAM", program)]),
            || None,
        ));
        let (actions, _) = mpsc::channel(4);
        app.command("/settings", &actions);
        for ch in "image".chars() {
            press(&mut app, KeyCode::Char(ch), &actions);
        }
        let results = options(&app);
        let block = results
            .iter()
            .position(|label| label == "Block images · Context policy")
            .unwrap();
        let show = results
            .iter()
            .position(|label| label == "Show images · Terminal interface");
        let width = results
            .iter()
            .position(|label| label == "Image width · Terminal interface");
        assert_eq!(show.is_some(), supported);
        assert_eq!(width.is_some(), supported);
        for (position, setting) in [
            (Some(block), Setting::BlockImages),
            (width, Setting::ImageWidth),
            (show, Setting::ShowImages),
        ] {
            let Some(position) = position else {
                continue;
            };
            choose(&mut app, position, &actions);
            assert_eq!(modal(&app).preference_row(), Some(setting));
            assert!(!app.image_display().shown());
            assert!(host.writes().is_empty());
            press(&mut app, KeyCode::Esc, &actions);
            assert_eq!(modal(&app).selected, position);
            assert_eq!(options(&app), results);
        }
        if supported {
            press(&mut app, KeyCode::Enter, &actions);
            press(&mut app, KeyCode::Enter, &actions);
            finish_writes(&mut app, &actions).await;
            assert!(app.image_display().shown());
            assert_eq!(
                host.writes(),
                [recorded("ui.terminal.show_images", "false", "true")]
            );
        }
    }
}

#[tokio::test]
async fn image_controls_follow_the_protocol_even_with_show_images_off() {
    use crate::terminal_caps::{Detector, Environment, ImageProtocol};

    let mut preferences = Saved::default();
    preferences.ui.terminal.show_images = false;
    preferences.ui.terminal.image_width_cells = 73;
    let (mut app, host, _) = with_host(preferences, false, Vec::new());
    app.apply_ui(host.preferences.ui);
    app.detect_terminal(Detector::new(
        Environment::of(&[("TERM_PROGRAM", "kitty")]),
        || None,
    ));
    assert_eq!(app.capabilities.images, Some(ImageProtocol::Kitty));
    assert!(!app.image_display().shown());
    let (actions, _) = mpsc::channel(4);
    app.command("/settings", &actions);
    open(&mut app, MainRow::Interface, &actions);
    assert_eq!(
        &options(&app)[..3],
        [
            "Show images: false",
            "Image width: 73",
            "Skill commands: true"
        ]
    );
    assert_eq!(
        modal(&app).preference_note().unwrap(),
        "Render images inline in terminal"
    );
    // A custom value is shown as saved. The first change takes the first
    // standard width, with no effect on the model's Block images setting.
    for (from, to) in [(73, 60), (60, 80), (80, 120), (120, 60)] {
        change(&mut app, Setting::ImageWidth, &actions);
        assert_eq!(
            modal(&app).preference_note().unwrap(),
            "Preferred inline image width in terminal cells"
        );
        assert_eq!(app.image_display().width_cells, to);
        assert!(!app.image_display().shown());
        finish_writes(&mut app, &actions).await;
        assert_eq!(
            host.writes(),
            [recorded(
                "ui.terminal.image_width_cells",
                &from.to_string(),
                &to.to_string()
            )]
        );
    }
    change(&mut app, Setting::ShowImages, &actions);
    assert!(app.image_display().shown());
    change(&mut app, Setting::ShowImages, &actions);
    assert!(!app.image_display().shown());
    assert_eq!(options(&app)[1], "Image width: 60");
    assert_eq!(value(&app, Setting::BlockImages), "false");
    finish_writes(&mut app, &actions).await;
    assert_eq!(
        host.writes(),
        [
            recorded("ui.terminal.show_images", "false", "true"),
            recorded("ui.terminal.show_images", "true", "false"),
        ]
    );

    // iTerm2 still supports images in regular mode even when the current
    // fullscreen layout must show a fallback.
    press(&mut app, KeyCode::Esc, &actions);
    press(&mut app, KeyCode::Esc, &actions);
    app.fullscreen = true;
    app.capabilities.images = Some(ImageProtocol::Iterm2);
    app.command("/settings", &actions);
    open(&mut app, MainRow::Interface, &actions);
    assert_eq!(
        &options(&app)[..2],
        ["Show images: false", "Image width: 73"]
    );
}

#[tokio::test]
async fn skills_delivery_and_copy_follow_the_active_shortcuts_and_save_independently() {
    use crate::keymap::{KeyId, Platform};
    let (mut app, host, _) = with_host(Saved::default(), false, Vec::new());
    app.keymap = Keymap::new(
        Platform::default(),
        vec![
            (
                KeyAction::AppThinkingToggle,
                vec![KeyId::parse("f8").unwrap()],
            ),
            (
                KeyAction::AppMessageFollowUp,
                vec![KeyId::parse("f7").unwrap()],
            ),
            (
                KeyAction::AppMessageCopy,
                vec![KeyId::parse("ctrl+y").unwrap()],
            ),
        ],
    );
    let (actions, _) = mpsc::channel(4);
    app.command("/settings", &actions);
    open(&mut app, MainRow::Appearance, &actions);
    assert_eq!(
        modal(&app).preference_note().unwrap(),
        "Saves at once. F8 switches it too."
    );
    press(&mut app, KeyCode::Esc, &actions);
    open(&mut app, MainRow::Interface, &actions);
    change(&mut app, Setting::SkillCommands, &actions);
    assert!(!app.input.menu.skill_commands);
    change(&mut app, Setting::SteeringMode, &actions);
    assert_eq!(
        modal(&app).preference_note().unwrap(),
        "Enter while streaming queues steering messages. 'one-at-a-time': deliver one, wait for response. 'all': deliver all at once."
    );
    assert_eq!(value(&app, Setting::SteeringMode), "one-at-a-time");
    assert_eq!(value(&app, Setting::FollowUpMode), "all");
    change(&mut app, Setting::FollowUpMode, &actions);
    assert_eq!(value(&app, Setting::FollowUpMode), "one-at-a-time");
    assert_eq!(
        modal(&app).preference_note().unwrap(),
        "F7 queues follow-up messages until agent stops. 'one-at-a-time': deliver one, wait for response. 'all': deliver all at once."
    );
    change(&mut app, Setting::CopyOnSelect, &actions);
    assert_eq!(
        modal(&app).preference_note().unwrap(),
        "Automatically copy selected text in fullscreen mode. When off, copy transcript selections with Ctrl+Y"
    );
    assert!(!app.preferences.ui.copy_on_select);
    assert!(modal(&app).original == modal(&app).draft);
    finish_writes(&mut app, &actions).await;
    assert_eq!(
        host.writes(),
        [
            recorded("ui.skill_commands", "true", "false"),
            recorded("steering_mode", "all", "one-at-a-time"),
            recorded("follow_up_mode", "all", "one-at-a-time"),
            recorded("ui.copy_on_select", "true", "false"),
        ]
    );
}

#[test]
fn unbound_shortcuts_have_complete_descriptions() {
    let keys = Keymap::new(
        Default::default(),
        vec![
            (KeyAction::AppThinkingToggle, Vec::new()),
            (KeyAction::TuiInputSubmit, Vec::new()),
            (KeyAction::AppMessageFollowUp, Vec::new()),
            (KeyAction::AppMessageCopy, Vec::new()),
        ],
    );
    let interface = Interface::new(false, &keys);
    for setting in [
        Setting::HideThinking,
        Setting::SteeringMode,
        Setting::FollowUpMode,
        Setting::CopyOnSelect,
    ] {
        assert!(
            setting
                .description(&interface)
                .contains("shortcut is bound.")
        );
    }
}

#[tokio::test]
async fn refusing_a_skill_copy_or_delivery_change_restores_the_row_and_effect() {
    let (mut app, _, _) = opened(false, vec![PreferenceRefusal::Changed; 3]);
    let (actions, _) = mpsc::channel(4);
    open(&mut app, MainRow::Interface, &actions);
    let original = options(&app);
    change(&mut app, Setting::SkillCommands, &actions);
    change(&mut app, Setting::CopyOnSelect, &actions);
    change(&mut app, Setting::FollowUpMode, &actions);
    assert!(!app.input.menu.skill_commands);
    assert!(!app.preferences.ui.copy_on_select);
    finish_writes(&mut app, &actions).await;
    assert!(app.input.menu.skill_commands);
    assert!(app.preferences.ui.copy_on_select);
    assert_eq!(options(&app), original);
    assert_eq!(app.status, CHANGED_ELSEWHERE);
}

/// The rows show the saved values, Show thinking what the transcript shows,
/// TUI mode the live layout, and the per-model row how many levels are
/// saved.
#[tokio::test]
async fn the_rows_show_saved_values_and_the_live_layout() {
    let mut preferences = Saved::default();
    preferences.context.auto_compaction = false;
    preferences.images.block_images = true;
    preferences.ui.skill_commands = false;
    preferences.ui.copy_on_select = false;
    preferences.queue.follow_up = QueueMode::OneAtATime;
    preferences.ui.editor_padding_x = 2;
    preferences.ui.autocomplete_max_visible = 15;
    preferences.ui.quiet_startup = QuietStartup::Header;
    preferences.ui.double_escape_action = DoubleEscapeAction::None;
    preferences.ui.tree_filter_mode = TreeFilterMode::LabeledOnly;
    preferences.ui.tui_mode = TuiMode::Regular;
    preferences.default_project_trust = DefaultProjectTrust::Never;
    preferences.thinking.models = [("a".into(), "low".into()), ("b".into(), "off".into())].into();
    let (mut app, _, _) = with_host(preferences, false, Vec::new());
    app.thinking = false;
    app.fullscreen = true;
    let (actions, _) = mpsc::channel(4);
    app.command("/settings", &actions);
    let main = modal(&app).main_options();
    assert_eq!(
        main[modal(&app).main_index(MainRow::Context)],
        "Context policy: compaction off"
    );
    assert_eq!(
        main[modal(&app).main_index(MainRow::ModelThinking)],
        "Thinking per model: 2 configured"
    );
    open(&mut app, MainRow::Interface, &actions);
    assert_eq!(
        options(&app)[..11],
        [
            "Skill commands: false",
            "Editor padding: 2",
            "Autocomplete rows: 15",
            "Steering mode: all",
            "Follow-up mode: one-at-a-time",
            "Quiet startup: header only",
            "Default project trust: Never trust",
            "Double Escape: nothing",
            "Tree filter: labeled-only",
            "TUI mode: fullscreen",
            "Fullscreen copy on select: false",
        ]
    );
    press(&mut app, KeyCode::Esc, &actions);
    open(&mut app, MainRow::Context, &actions);
    assert_eq!(
        options(&app)[..2],
        ["[ ]  Automatic compaction", "[✔]  Block images"]
    );
    press(&mut app, KeyCode::Esc, &actions);
    open(&mut app, MainRow::Appearance, &actions);
    assert_eq!(options(&app)[0], "[ ]  Show thinking");
    // Nothing that saves at once counts as an unsaved change.
    assert!(modal(&app).original == modal(&app).draft);
}

/// A change applies in this terminal at once and saves over the value the
/// terminal read, with no status but its own, and never counts as an
/// unsaved change of the draft.
#[tokio::test]
async fn a_change_applies_here_and_saves_at_once() {
    let (mut app, host, _) = opened(false, Vec::new());
    let (actions, _) = mpsc::channel(4);
    app.status = "before".into();
    open(&mut app, MainRow::Interface, &actions);
    change(&mut app, Setting::EditorPadding, &actions);
    change(&mut app, Setting::EditorPadding, &actions);
    assert_eq!(app.preferences.ui.editor_padding_x, 2);
    change(&mut app, Setting::AutocompleteMaxVisible, &actions);
    assert_eq!(app.input.menu.max_visible.rows(), 7);
    // Quiet startup goes from off to on, then to header only.
    change(&mut app, Setting::QuietStartup, &actions);
    assert_eq!(app.preferences.ui.quiet_startup, QuietStartup::On);
    change(&mut app, Setting::QuietStartup, &actions);
    assert_eq!(app.preferences.ui.quiet_startup, QuietStartup::Header);
    // The header keeps what the terminal started with.
    assert_eq!(app.preferences.quiet_startup, QuietStartup::Off);
    change(&mut app, Setting::DoubleEscapeAction, &actions);
    assert_eq!(
        app.preferences.ui.double_escape_action,
        DoubleEscapeAction::Fork
    );
    change(&mut app, Setting::TreeFilterMode, &actions);
    assert_eq!(app.preferences.ui.tree_filter_mode, TreeFilterMode::NoTools);
    // Space changes a row too.
    press(&mut app, KeyCode::Char(' '), &actions);
    assert_eq!(
        app.preferences.ui.tree_filter_mode,
        TreeFilterMode::UserOnly
    );
    press(&mut app, KeyCode::Esc, &actions);
    open(&mut app, MainRow::Appearance, &actions);
    choose(&mut app, 0, &actions);
    assert!(!app.thinking);
    press(&mut app, KeyCode::Esc, &actions);
    open(&mut app, MainRow::Context, &actions);
    choose(&mut app, 1, &actions);
    assert_eq!(options(&app)[1], "[✔]  Block images");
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
            // So did Space's change of the tree filter.
            recorded("ui.tree_filter_mode", "default", "user-only"),
            recorded("appearance.hide_thinking", "false", "true"),
            recorded("images.block_images", "false", "true"),
        ]
    );
    assert_eq!(app.status, "before");
    assert!(modal(&app).original == modal(&app).draft);
    assert_eq!(screen(&mut app, 100)[1], " Context policy");
    // Each saved write told the panel's session, before the next started.
    assert_eq!(
        *host.session.noted.lock().unwrap(),
        [
            "ui.editor_padding_x",
            "ui.editor_padding_x",
            "ui.autocomplete_max_visible",
            "ui.quiet_startup",
            "ui.double_escape_action",
            "ui.tree_filter_mode",
            "appearance.hide_thinking",
            "images.block_images",
        ]
    );
    // The panel reads the saved settings again when it opens.
    press(&mut app, KeyCode::Esc, &actions);
    press(&mut app, KeyCode::Esc, &actions);
    assert!(app.settings.is_none());
    app.command("/settings", &actions);
    assert_eq!(value(&app, Setting::EditorPadding), "0");
    assert_eq!(value(&app, Setting::HideThinking), "true");
}

/// One write runs at a time, and a newer change to a key replaces its
/// queued write; each write expects what the one before it saved. The
/// writes finish after the panel closes.
#[tokio::test]
async fn writes_run_one_at_a_time_and_a_newer_change_replaces_a_queued_one() {
    let (mut app, host, release) = opened(true, Vec::new());
    let (actions, _) = mpsc::channel(4);
    open(&mut app, MainRow::Context, &actions);
    for _ in 0..3 {
        press(&mut app, KeyCode::Enter, &actions);
    }
    choose(&mut app, 1, &actions);
    press(&mut app, KeyCode::Esc, &actions);
    press(&mut app, KeyCode::Esc, &actions);
    assert!(app.settings.is_none());
    tokio::task::yield_now().await;
    assert_eq!(
        host.writes(),
        [recorded("context.auto_compaction", "true", "false")]
    );
    assert!(app.preference_writes.saving());
    // Reopening shows the values on their way.
    app.command("/settings", &actions);
    assert_eq!(value(&app, Setting::AutoCompact), "false");
    assert_eq!(value(&app, Setting::BlockImages), "true");
    assert!(
        modal(&app).draft.context.auto_compaction == modal(&app).original.context.auto_compaction
    );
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
    open(&mut app, MainRow::Interface, &actions);
    for setting in [
        Setting::EditorPadding,
        Setting::AutocompleteMaxVisible,
        Setting::QuietStartup,
    ] {
        change(&mut app, setting, &actions);
    }
    press(&mut app, KeyCode::Esc, &actions);
    open(&mut app, MainRow::Appearance, &actions);
    choose(&mut app, 0, &actions);
    press(&mut app, KeyCode::Esc, &actions);
    press(&mut app, KeyCode::Esc, &actions);
    app.finish_preference_writes_within(&actions, Duration::from_millis(20))
        .await;
    assert!(app.preference_writes.saving());
    assert_eq!(host.writes(), [recorded("ui.editor_padding_x", "0", "1")]);
    release.send(true).unwrap();
    app.finish_preference_writes(&actions).await;
    assert!(!app.preference_writes.saving());
    assert_eq!(
        host.writes(),
        [
            recorded("ui.autocomplete_max_visible", "5", "7"),
            recorded("ui.quiet_startup", "false", "true"),
            recorded("appearance.hide_thinking", "false", "true"),
        ]
    );
    assert_eq!(app.preferences.ui.editor_padding_x, 1);
}

#[tokio::test]
async fn a_refused_second_width_restores_the_first_successful_save() {
    let (mut app, host, release) = with_host(Saved::default(), true, Vec::new());
    app.capabilities.images = Some(crate::terminal_caps::ImageProtocol::Kitty);
    let (actions, _) = mpsc::channel(4);
    app.command("/settings", &actions);
    open(&mut app, MainRow::Interface, &actions);
    change(&mut app, Setting::ImageWidth, &actions);
    host.refusals
        .lock()
        .unwrap()
        .push_back(PreferenceRefusal::Changed);
    change(&mut app, Setting::ImageWidth, &actions);
    assert_eq!(app.image_display().width_cells, 120);
    release.send(true).unwrap();
    finish_writes(&mut app, &actions).await;
    assert_eq!(
        host.writes(),
        [
            recorded("ui.terminal.image_width_cells", "60", "80"),
            recorded("ui.terminal.image_width_cells", "80", "120"),
        ]
    );
    assert_eq!(options(&app)[1], "Image width: 80");
    assert_eq!(app.image_display().width_cells, 80);
    assert_eq!(app.status, CHANGED_ELSEWHERE);
}

#[tokio::test]
async fn a_later_quiet_choice_survives_a_saved_then_refused_panel_write() {
    let (mut app, host, release) = opened(true, Vec::new());
    let (actions, _) = mpsc::channel(4);
    open(&mut app, MainRow::Appearance, &actions);
    choose(&mut app, 0, &actions);
    press(&mut app, KeyCode::Esc, &actions);
    press(&mut app, KeyCode::Esc, &actions);
    toggle_thinking(&mut app, &actions);
    assert!(app.thinking);
    host.refusals
        .lock()
        .unwrap()
        .push_back(PreferenceRefusal::Changed);
    app.command("/settings", &actions);
    open(&mut app, MainRow::Appearance, &actions);
    choose(&mut app, 0, &actions);
    assert!(!app.thinking);
    release.send(true).unwrap();
    finish_writes(&mut app, &actions).await;
    assert_eq!(app.status, CHANGED_ELSEWHERE);
    assert!(app.thinking);
    assert_eq!(value(&app, Setting::HideThinking), "false");
}

/// A refused write restores the value its key showed before the first
/// change not yet saved, here and in the panel, and drops the key's queued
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
        open(&mut app, MainRow::Interface, &actions);
        change(&mut app, Setting::EditorPadding, &actions);
        change(&mut app, Setting::EditorPadding, &actions);
        assert_eq!(app.preferences.ui.editor_padding_x, 2);
        release.send(true).unwrap();
        finish_writes(&mut app, &actions).await;
        assert_eq!(host.writes(), [recorded("ui.editor_padding_x", "0", "1")]);
        assert_eq!(options(&app)[1], "Editor padding: 0");
        assert_eq!(app.preferences.ui.editor_padding_x, 0);
        assert_eq!(app.status, status);
        assert!(host.session.noted.lock().unwrap().is_empty());
    }
}

/// The chat's trust reads asked for so far.
fn trust_reads(actions: &mut mpsc::Receiver<Action>) -> Vec<(SessionId, Read)> {
    std::iter::from_fn(|| actions.try_recv().ok())
        .filter_map(|action| match action {
            Action::ReadTrust { session_id, read } => Some((session_id, read)),
            _ => None,
        })
        .collect()
}

/// Default project trust goes from Ask to Always trust, Never trust and
/// back, saving each value over the one shown. Nothing changes in this
/// terminal, since the daemon reads the fallback at its next trust check,
/// but each saved value reads the chat's trust again, quietly, so the
/// listing follows. A refused save restores the row and reads nothing.
#[tokio::test]
async fn the_default_project_trust_row_cycles_and_saves_at_once() {
    let (mut app, host, _) = opened(false, Vec::new());
    let id = app.session.as_ref().map(|session| session.id).unwrap();
    let (actions, mut sent) = mpsc::channel(16);
    let before = app.preferences.ui;
    open(&mut app, MainRow::Interface, &actions);
    let row = modal(&app)
        .interface
        .rows()
        .position(|setting| setting == Setting::DefaultProjectTrust)
        .unwrap();
    for _ in 0..row {
        press(&mut app, KeyCode::Down, &actions);
    }
    let text = screen(&mut app, 100);
    assert!(
        text.contains(
            &" Fallback behavior when no saved trust decision decides project trust".into()
        ),
        "{text:#?}"
    );
    for (shown, previous, saved) in [
        ("Always trust", "ask", "always"),
        ("Never trust", "always", "never"),
        ("Ask", "never", "ask"),
    ] {
        press(&mut app, KeyCode::Enter, &actions);
        assert_eq!(
            options(&app)[row],
            format!("Default project trust: {shown}")
        );
        finish_writes(&mut app, &actions).await;
        assert_eq!(
            host.writes(),
            [recorded("default_project_trust", previous, saved)]
        );
        assert_eq!(trust_reads(&mut sent), [(id, Read::Fallback)]);
    }
    assert_eq!(app.preferences.ui, before);
    assert_eq!(app.status, "");
    assert!(modal(&app).original == modal(&app).draft);
    assert_eq!(
        *host.session.noted.lock().unwrap(),
        ["default_project_trust"; 3]
    );

    host.refusals
        .lock()
        .unwrap()
        .push_back(PreferenceRefusal::Changed);
    press(&mut app, KeyCode::Char(' '), &actions);
    finish_writes(&mut app, &actions).await;
    assert_eq!(
        host.writes(),
        [recorded("default_project_trust", "ask", "always")]
    );
    assert_eq!(options(&app)[row], "Default project trust: Ask");
    assert_eq!(app.status, CHANGED_ELSEWHERE);
    assert!(trust_reads(&mut sent).is_empty());
}

/// Automatic compaction changes the footer's `(auto-compact)` at once, and a saved
/// change reads the chat's model state again.
#[tokio::test]
async fn automatic_compaction_changes_the_footer_at_once() {
    let (mut app, _, _) = opened(false, Vec::new());
    let state = model_state(&app);
    chat_model_update(&mut app, &state, None);
    assert!(app.effective_profile().unwrap().automatic_compaction);
    let (actions, mut messages) = mpsc::channel(4);
    open(&mut app, MainRow::Context, &actions);
    press(&mut app, KeyCode::Char(' '), &actions);
    assert!(!app.effective_profile().unwrap().automatic_compaction);
    assert_eq!(
        modal(&app).main_options()[modal(&app).main_index(MainRow::Context)],
        "Context policy: compaction off"
    );
    finish_writes(&mut app, &actions).await;
    let Ok(Action::ReadChatModels(session_id)) = messages.try_recv() else {
        panic!("expected a chat model read");
    };
    assert_eq!(
        Some(session_id),
        app.session.as_ref().map(|session| session.id)
    );
}

#[tokio::test]
async fn context_header_follows_the_toggle_through_a_late_profile_and_refusal() {
    let (mut app, _, _) = opened(false, vec![PreferenceRefusal::Changed]);
    let (actions, _) = mpsc::channel(4);
    let before = super::super::tests::small_window();
    let (profile, read) = oneshot::channel();
    app.settings.as_mut().unwrap().live.refresh = Some(read);
    open(&mut app, MainRow::Context, &actions);
    choose(&mut app, super::super::context::LOOP_GUARD, &actions); // Keep an unsaved loop guard edit.
    choose(&mut app, 0, &actions);

    // The opening profile arrives after the change but before its save finishes.
    profile.send(Some(before)).unwrap();
    assert!(app.settings.as_mut().unwrap().poll_profile());
    assert_eq!(options(&app)[0], "[ ]  Automatic compaction");
    assert_eq!(
        screen(&mut app, 100)[2],
        " Effective limit 32,768 tokens · automatic compaction off"
    );

    finish_writes(&mut app, &actions).await;
    assert_eq!(app.status, CHANGED_ELSEWHERE);
    assert_eq!(options(&app)[0], "[✔]  Automatic compaction");
    assert_eq!(
        screen(&mut app, 100)[2],
        " Effective limit 32,768 tokens · compaction starts at 24,576"
    );
    assert!(!modal(&app).draft.reasoning.loop_guard);
    assert!(modal(&app).original.reasoning.loop_guard);
}

/// TUI mode asks the event loop for the other layout and says so, unless
/// another overlay is open; a refused save switches back.
#[tokio::test]
async fn tui_mode_switches_unless_an_overlay_is_open() {
    let (mut app, host, release) = opened(true, vec![PreferenceRefusal::Changed]);
    let (actions, _) = mpsc::channel(4);
    open(&mut app, MainRow::Interface, &actions);
    app.rename_dialog = Some(crate::editor::Editor::new());
    change(&mut app, Setting::TuiMode, &actions);
    assert_eq!(app.status, OVERLAYS_OPEN);
    assert_eq!(value(&app, Setting::TuiMode), "regular");
    assert_eq!(app.preference_writes.take_layout(), None);
    assert!(!app.preference_writes.saving());
    app.rename_dialog = None;
    change(&mut app, Setting::TuiMode, &actions);
    assert_eq!(app.status, "TUI mode: fullscreen");
    assert_eq!(value(&app, Setting::TuiMode), "fullscreen");
    assert_eq!(app.preferences.ui.tui_mode, TuiMode::Fullscreen);
    assert_eq!(
        app.preference_writes.take_layout(),
        Some(TerminalMode::Fullscreen)
    );
    assert_eq!(app.preference_writes.take_layout(), None);
    release.send(true).unwrap();
    finish_writes(&mut app, &actions).await;
    assert_eq!(
        host.writes(),
        [recorded("ui.tui_mode", "fullscreen", "fullscreen")]
    );
    assert_eq!(app.status, CHANGED_ELSEWHERE);
    assert_eq!(value(&app, Setting::TuiMode), "regular");
    assert_eq!(
        app.preference_writes.take_layout(),
        Some(TerminalMode::Regular)
    );
}

/// A click on a row changes it, as Enter does.
#[tokio::test]
async fn a_click_changes_a_row() {
    let (mut app, host, _) = opened(false, Vec::new());
    let (actions, _) = mpsc::channel(4);
    open(&mut app, MainRow::Interface, &actions);
    screen(&mut app, 100);
    let settings = app.settings.as_mut().unwrap();
    let autocomplete = settings
        .interface
        .rows()
        .position(|setting| setting == Setting::AutocompleteMaxVisible)
        .unwrap();
    settings.body_origin = 10;
    let &(row, _) = settings
        .hit_rows
        .iter()
        .find(|(_, index)| *index == autocomplete)
        .unwrap();
    let click = MouseEvent {
        kind: MouseEventKind::Down(MouseButton::Left),
        column: 4,
        row: 10 + row as u16,
        modifiers: KeyModifiers::NONE,
    };
    assert!(app.mouse(click, &actions));
    assert_eq!(options(&app)[autocomplete], "Autocomplete rows: 7");
    finish_writes(&mut app, &actions).await;
    assert_eq!(
        host.writes(),
        [recorded("ui.autocomplete_max_visible", "5", "7")]
    );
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

/// Opens the thinking level per model pages over the fixture's models,
/// with the saved default `global`.
fn levels_open(global: Option<ThinkingLevel>) -> (App, Arc<Host>) {
    let mut preferences = Saved::default();
    preferences.thinking.default = global;
    let (mut app, host, _) = with_host(preferences, false, Vec::new());
    let mut state = model_state(&app);
    state.thinking_default = Some("low".into());
    chat_model_update(&mut app, &state, None);
    let (actions, _) = mpsc::channel(4);
    app.command("/settings", &actions);
    open(&mut app, MainRow::ModelThinking, &actions);
    (app, host)
}

/// The first page lists `<id> [<provider>]` with each model's level, the
/// chat's model first and then by provider; a model's page lists its levels
/// with Quip's descriptions, and choosing one saves it, applies it to the
/// chat when it is the chat's model, and shows the first page again.
#[tokio::test]
async fn the_level_pages_save_a_level_per_model_and_return() {
    let (mut app, host) = levels_open(None);
    let (actions, mut messages) = mpsc::channel(8);
    app.status = "before".into();
    let text = screen(&mut app, 100);
    assert_eq!(text[1], " Thinking level per model");
    assert_eq!(
        options(&app),
        [
            "qwen-abliterated [local]: default",
            "non-reasoning [external]: default",
            "qwen-standard [local]: default",
            "Back to settings",
        ]
    );

    choose(&mut app, 0, &actions);
    assert_eq!(
        screen(&mut app, 100)[1],
        " Thinking level for qwen-abliterated [local]"
    );
    assert_eq!(
        options(&app),
        [
            "off: No reasoning",
            "low: Light reasoning",
            "high: Deep reasoning",
            "xhigh: Extra-high reasoning",
        ]
    );
    choose(&mut app, 2, &actions);
    assert_eq!(
        sent_change(&mut messages),
        ChatModelChange::Thinking(ReasoningLevel::High)
    );
    // Back on the first page, on the model, which shows its level.
    assert!(matches!(modal(&app).mode, Mode::Models));
    assert_eq!(modal(&app).selected, 0);
    assert_eq!(options(&app)[0], "qwen-abliterated [local]: high");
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

    // A model's page marks and selects its level and offers to clear it.
    press(&mut app, KeyCode::Enter, &actions);
    assert_eq!(modal(&app).selected, 2);
    assert_eq!(options(&app)[2], "high (current): Deep reasoning");
    assert_eq!(options(&app)[4], "Use the default (low)");
    choose(&mut app, 4, &actions);
    finish_writes(&mut app, &actions).await;
    assert_eq!(
        host.writes(),
        [(
            "thinking.models.\"qwen-abliterated\"".to_owned(),
            Some("high".to_owned()),
            None
        )]
    );
    // Escape on the first page returns to the main page on its row.
    press(&mut app, KeyCode::Esc, &actions);
    assert!(matches!(modal(&app).mode, Mode::Main));
    assert_eq!(
        modal(&app).selected,
        modal(&app).main_index(MainRow::ModelThinking)
    );
    assert_eq!(
        modal(&app).main_options()[modal(&app).main_index(MainRow::ModelThinking)],
        "Thinking per model: none"
    );
    assert!(modal(&app).original == modal(&app).draft);
}

/// A level for the chat's model sets the chat's level without a status,
/// and clearing it gives the chat the saved default clamped to the model;
/// a level for another model leaves the chat alone.
#[tokio::test]
async fn a_level_for_the_chats_model_applies_to_the_chat() {
    let (mut app, _) = levels_open(Some(ThinkingLevel::Medium));
    let (actions, mut messages) = mpsc::channel(8);
    app.status = "before".into();
    choose(&mut app, 0, &actions);
    choose(&mut app, 3, &actions);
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
    assert_eq!(options(&app)[4], "Use the default (medium)");
    choose(&mut app, 4, &actions);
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
    choose(&mut app, 1, &actions);
    assert_eq!(
        screen(&mut app, 100)[1],
        " Thinking level for non-reasoning [external]"
    );
    assert_eq!(options(&app), ["off: No reasoning"]);
    press(&mut app, KeyCode::Enter, &actions);
    finish_writes(&mut app, &actions).await;
    assert!(
        !std::iter::from_fn(|| messages.try_recv().ok())
            .any(|action| matches!(action, Action::SetChatModels(_)))
    );
    assert_eq!(modal(&app).shown.levels.len(), 1);
}

/// A Claude model is listed by its row label and provider and offers its
/// efforts, saved under its full ID. An effort for the chat's model applies
/// to the chat as `ChatModelChange::Effort` without a status, and clearing
/// it gives the chat the model's default effort.
#[tokio::test]
async fn a_claude_models_page_offers_its_efforts_and_applies_them_as_effort() {
    let (mut app, host, _) = with_host(Saved::default(), false, Vec::new());
    let mut state = claude_state(&app);
    on_claude(&mut state);
    chat_model_update(&mut app, &state, None);
    let (actions, mut messages) = mpsc::channel(8);
    app.command("/settings", &actions);
    open(&mut app, MainRow::ModelThinking, &actions);
    assert_eq!(options(&app)[0], "claude-opus-5-5 [Claude]: default");
    choose(&mut app, 0, &actions);
    assert_eq!(
        screen(&mut app, 100)[1],
        " Thinking level for claude-opus-5-5 [Claude]"
    );
    assert_eq!(options(&app), ["low", "medium", "high", "xhigh", "max"]);
    app.status = "before".into();
    choose(&mut app, 4, &actions);
    assert_eq!(
        sent_change(&mut messages),
        ChatModelChange::Effort(Some("max".into()))
    );
    assert_eq!(app.status, "before");
    state.preferences.effort = Some("max".into());
    state.display.thinking = "max".into();
    chat_model_update(
        &mut app,
        &state,
        Some(ChatModelChange::Effort(Some("max".into()))),
    );
    assert_eq!(app.status, "before");
    assert!(app.settings.is_some());
    finish_writes(&mut app, &actions).await;
    assert_eq!(
        host.writes(),
        [(
            "thinking.models.\"claude/claude-opus-5-5\"".to_owned(),
            None,
            Some("max".to_owned())
        )]
    );
    while messages.try_recv().is_ok() {}
    press(&mut app, KeyCode::Enter, &actions);
    assert_eq!(options(&app)[4], "max (current)");
    assert_eq!(options(&app)[5], "Use the model's default (medium)");
    choose(&mut app, 5, &actions);
    assert_eq!(
        sent_change(&mut messages),
        ChatModelChange::Effort(Some("medium".into()))
    );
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
    app.command("/settings", &actions);
    open(&mut app, MainRow::ModelThinking, &actions);
    let choose_xhigh = |app: &mut App| {
        choose(app, 0, &actions);
        choose(app, 3, &actions);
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
        if app.preference_writes.queue.running.is_none() {
            break;
        }
        tokio::task::yield_now().await;
    }
    assert_eq!(app.status, CHANGED_ELSEWHERE);
    assert!(modal(&app).shown.levels.is_empty());
    assert!(messages.try_recv().is_err());
    assert!(app.preference_writes.saving());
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
    assert!(!app.preference_writes.saving());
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

/// A refused effort for the chat's Claude model returns the chat to the
/// effort it had, quietly: the refusal stays in the status through the
/// receipts of both the effort and its return.
#[tokio::test]
async fn a_refused_effort_returns_the_chat_to_its_effort() {
    let refusals = vec![PreferenceRefusal::Changed];
    let (mut app, _, release) = with_host(Saved::default(), true, refusals);
    let mut state = claude_state(&app);
    on_claude(&mut state);
    chat_model_update(&mut app, &state, None);
    let (actions, mut messages) = mpsc::channel(8);
    app.command("/settings", &actions);
    open(&mut app, MainRow::ModelThinking, &actions);
    choose(&mut app, 0, &actions);
    choose(&mut app, 4, &actions);
    assert_eq!(
        sent_change(&mut messages),
        ChatModelChange::Effort(Some("max".into()))
    );

    // The refusal comes before the chat change's receipt, which the
    // chat's return waits for.
    release.send(true).unwrap();
    for _ in 0..200 {
        app.poll_settings(&actions);
        if app.preference_writes.queue.running.is_none() {
            break;
        }
        tokio::task::yield_now().await;
    }
    assert_eq!(app.status, CHANGED_ELSEWHERE);
    assert!(messages.try_recv().is_err());
    assert!(app.preference_writes.saving());
    state.preferences.effort = Some("max".into());
    state.display.thinking = "max".into();
    chat_model_update(
        &mut app,
        &state,
        Some(ChatModelChange::Effort(Some("max".into()))),
    );
    assert_eq!(app.status, CHANGED_ELSEWHERE);
    assert!(app.poll_settings(&actions));
    assert_eq!(sent_change(&mut messages), ChatModelChange::Effort(None));
    assert!(!app.preference_writes.saving());
    state.preferences.effort = None;
    state.display.thinking = "medium".into();
    chat_model_update(&mut app, &state, Some(ChatModelChange::Effort(None)));
    assert_eq!(app.status, CHANGED_ELSEWHERE);
    assert!(app.settings.is_some());
    assert!(messages.try_recv().is_err());
}

/// Typing filters the first page by model ID and provider and selects the
/// first match, Backspace edits the filter, and a model's page returns to
/// the filtered list. Up and Down wrap around, and Page Up and Page Down
/// move by ten rows and stop at the ends.
#[tokio::test]
async fn the_models_page_filters_and_pages_through_the_models() {
    let (mut app, _) = levels_open(None);
    let (actions, _) = mpsc::channel(4);
    let context = |app: &App| modal(app).list_page().unwrap().context;
    assert_eq!(context(&app)[2], "Type to filter the models.");
    let text = screen(&mut app, 100);
    assert!(
        text.contains(&" type filter  ↑↓ move  enter select  esc back".to_owned()),
        "{text:#?}"
    );
    press(&mut app, KeyCode::Down, &actions);
    for character in "std".chars() {
        press(&mut app, KeyCode::Char(character), &actions);
    }
    assert_eq!(context(&app)[2], "Filter: std");
    assert_eq!(
        options(&app),
        ["qwen-standard [local]: default", "Back to settings"]
    );
    assert_eq!(modal(&app).selected, 0);
    press(&mut app, KeyCode::Enter, &actions);
    assert!(matches!(modal(&app).mode, Mode::ModelLevel(2)));
    press(&mut app, KeyCode::Esc, &actions);
    assert!(matches!(modal(&app).mode, Mode::Models));
    assert_eq!(options(&app).len(), 2);
    // The provider matches too, and the filter keeps typed letters such as j
    // and k that move the selection on other pages.
    for _ in 0..3 {
        press(&mut app, KeyCode::Backspace, &actions);
    }
    assert_eq!(context(&app)[2], "Type to filter the models.");
    assert_eq!(options(&app).len(), 4);
    for character in "external".chars() {
        press(&mut app, KeyCode::Char(character), &actions);
    }
    assert_eq!(
        options(&app),
        ["non-reasoning [external]: default", "Back to settings"]
    );
    for _ in 0.."external".len() {
        press(&mut app, KeyCode::Backspace, &actions);
    }
    press(&mut app, KeyCode::Char('j'), &actions);
    press(&mut app, KeyCode::Char('k'), &actions);
    assert_eq!(context(&app)[2], "Filter: jk · no models match");
    assert_eq!(options(&app), ["Back to settings"]);
    press(&mut app, KeyCode::Backspace, &actions);
    press(&mut app, KeyCode::Backspace, &actions);

    // Up from the first row goes to the last, Down from the last to the
    // first, and the page keys stop at the ends.
    press(&mut app, KeyCode::Up, &actions);
    assert_eq!(modal(&app).selected, 3);
    press(&mut app, KeyCode::Down, &actions);
    assert_eq!(modal(&app).selected, 0);
    press(&mut app, KeyCode::PageDown, &actions);
    assert_eq!(modal(&app).selected, 3);
    press(&mut app, KeyCode::PageUp, &actions);
    assert_eq!(modal(&app).selected, 0);

    // A filter that keeps nothing leaves the row that goes back.
    press(&mut app, KeyCode::Char('z'), &actions);
    press(&mut app, KeyCode::Enter, &actions);
    assert!(matches!(modal(&app).mode, Mode::Main));
    // The filter starts empty when the page opens again.
    press(&mut app, KeyCode::Enter, &actions);
    assert!(matches!(modal(&app).mode, Mode::Models));
    assert_eq!(context(&app)[2], "Type to filter the models.");
}

#[tokio::test]
async fn editing_the_model_filter_invalidates_clicks_until_the_next_draw() {
    let (mut app, host) = levels_open(None);
    let (actions, mut messages) = mpsc::channel(4);
    app.editor.set_text("keep draft").unwrap();
    for paste in [false, true] {
        press(&mut app, KeyCode::Down, &actions);
        let row = screen(&mut app, 100)
            .iter()
            .position(|line| line.contains("qwen-abliterated"))
            .unwrap() as u16;
        assert!(modal(&app).clickable_at(4, row));
        if paste {
            app.event(Event::Paste("std\nlocal".into()), &actions);
        } else {
            for ch in "std".chars() {
                press(&mut app, KeyCode::Char(ch), &actions);
            }
        }
        assert_eq!(modal(&app).selected, 0);
        assert_eq!(
            options(&app),
            ["qwen-standard [local]: default", "Back to settings"]
        );
        // The previous first row now points at another model.
        app.mouse(
            MouseEvent {
                kind: MouseEventKind::Down(MouseButton::Left),
                column: 4,
                row,
                modifiers: KeyModifiers::NONE,
            },
            &actions,
        );
        assert!(matches!(modal(&app).mode, Mode::Models));
        let query = if paste { "std local" } else { "std" };
        assert_eq!(modal(&app).input_editor().unwrap().0.text(), query);
        screen(&mut app, 100);
        press(&mut app, KeyCode::Enter, &actions);
        assert!(matches!(modal(&app).mode, Mode::ModelLevel(2)));
        app.event(Event::Paste("ignore".into()), &actions);
        press(&mut app, KeyCode::Esc, &actions);
        assert_eq!(modal(&app).input_editor().unwrap().0.text(), query);
        screen(&mut app, 100);
        for _ in 0..query.len() {
            press(&mut app, KeyCode::Backspace, &actions);
        }
        assert!(modal(&app).hit_rows.is_empty());
    }
    assert_eq!(app.editor.text(), "keep draft");
    assert!(!app.preference_writes.saving());
    assert!(host.writes().is_empty() && messages.try_recv().is_err());
}

#[tokio::test]
async fn the_model_filter_rejects_oversized_pastes_and_keys_without_truncation() {
    let (mut app, _) = levels_open(None);
    let (actions, _) = mpsc::channel(4);
    let prefix = "a".repeat(SEARCH_LIMIT - 2);
    app.event(Event::Paste(prefix.clone()), &actions);
    app.event(Event::Paste("x界".into()), &actions);
    press(&mut app, KeyCode::Char('界'), &actions);
    assert_eq!(modal(&app).input_editor().unwrap().0.text(), prefix);
    app.event(Event::Paste("xy".into()), &actions);
    let query = modal(&app).input_editor().unwrap().0.text();
    assert_eq!(query.len(), SEARCH_LIMIT);
    assert!(query.ends_with("xy"));
}

#[tokio::test]
async fn rebound_paging_in_the_model_filter_stops_at_both_ends() {
    use crate::keymap::{Action::*, Keymap};
    let (mut app, _) = levels_open(None);
    let (actions, _) = mpsc::channel(4);
    app.set_keymap(Keymap::test_bindings(&[
        (TuiSelectPageDown, "f1"),
        (TuiSelectPageUp, "f2"),
    ]));
    for (code, index) in [
        (KeyCode::PageDown, 0),
        (KeyCode::F(1), 3),
        (KeyCode::F(1), 3),
        (KeyCode::PageUp, 3),
        (KeyCode::F(2), 0),
        (KeyCode::F(2), 0),
    ] {
        press(&mut app, code, &actions);
        assert_eq!(modal(&app).selected, index);
    }
}

/// Without the chat's models, the first page says how to get one, and Esc
/// on a model's page returns to the first page.
#[tokio::test]
async fn the_models_page_without_models_says_how_to_get_one() {
    let (mut app, _, _) = with_host(Saved::default(), false, Vec::new());
    let (actions, _) = mpsc::channel(4);
    app.command("/settings", &actions);
    open(&mut app, MainRow::ModelThinking, &actions);
    let page = modal(&app).list_page().unwrap();
    assert_eq!(
        page.context,
        [
            "No models available.",
            "Start the daemon or run quip setup to configure a model.",
        ]
    );
    assert_eq!(page.options, ["Back to settings"]);
    press(&mut app, KeyCode::Enter, &actions);
    assert!(matches!(modal(&app).mode, Mode::Main));

    let (mut app, _) = levels_open(None);
    choose(&mut app, 2, &actions);
    assert!(matches!(modal(&app).mode, Mode::ModelLevel(2)));
    press(&mut app, KeyCode::Esc, &actions);
    assert!(matches!(modal(&app).mode, Mode::Models));
    assert_eq!(modal(&app).selected, 2);
}

/// Ctrl+T saves only whether thinking is hidden, over whatever is saved,
/// one write at a time and the newest choice last: a newer choice replaces
/// the queued one.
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

/// Ctrl+T and **Show thinking** write on one queue, so their writes land in
/// the order they were made and the file ends with what the terminal shows.
/// Reopened while both wait, the panel shows the newest.
#[tokio::test]
async fn ctrl_t_and_show_thinking_write_in_the_order_they_were_made() {
    let (mut app, host, release) = opened(true, Vec::new());
    let (actions, _) = mpsc::channel(4);
    app.status = "before".into();
    open(&mut app, MainRow::Appearance, &actions);
    choose(&mut app, 0, &actions);
    assert!(!app.thinking);
    press(&mut app, KeyCode::Esc, &actions);
    press(&mut app, KeyCode::Esc, &actions);
    toggle_thinking(&mut app, &actions);
    assert!(app.thinking);
    tokio::task::yield_now().await;
    assert_eq!(
        host.writes(),
        [recorded("appearance.hide_thinking", "false", "true")]
    );
    app.command("/settings", &actions);
    assert_eq!(value(&app, Setting::HideThinking), "false");
    press(&mut app, KeyCode::Esc, &actions);
    app.status = "before".into();
    release.send(true).unwrap();
    finish_writes(&mut app, &actions).await;
    assert_eq!(host.writes(), [hide_thinking(false)]);
    assert!(app.thinking);
    assert_eq!(app.status, "before");
}

/// A refused **Show thinking** write restores the choice Ctrl+T made after
/// it, and Ctrl+T's queued write still saves.
#[tokio::test]
async fn a_refused_show_thinking_write_keeps_a_later_ctrl_t_choice() {
    let (mut app, host, release) = opened(true, vec![PreferenceRefusal::Changed]);
    let (actions, _) = mpsc::channel(4);
    open(&mut app, MainRow::Appearance, &actions);
    choose(&mut app, 0, &actions);
    press(&mut app, KeyCode::Esc, &actions);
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

/// The transcript preset changes the collapse switches in the draft and
/// whether thinking shows at once, as Show thinking does: the draft's save
/// carries the switches, and whether thinking shows never counts as a
/// change of the draft.
#[tokio::test]
async fn the_preset_saves_thinking_at_once_and_the_switches_with_the_draft() {
    let (mut app, host, _) = opened(false, Vec::new());
    let (actions, _) = mpsc::channel(4);
    open(&mut app, MainRow::Appearance, &actions);
    assert_eq!(options(&app)[2], "Transcript: custom");
    // From custom to compact, which keeps the switches and hides thinking.
    choose(&mut app, 2, &actions);
    assert_eq!(options(&app)[2], "Transcript: compact");
    assert_eq!(options(&app)[0], "[ ]  Show thinking");
    assert!(!app.thinking);
    finish_writes(&mut app, &actions).await;
    assert_eq!(
        host.writes(),
        [recorded("appearance.hide_thinking", "false", "true")]
    );
    assert!(modal(&app).original == modal(&app).draft);
    // From compact to full, which turns every switch off in the draft and
    // shows thinking at once.
    choose(&mut app, 2, &actions);
    assert_eq!(options(&app)[2], "Transcript: full");
    assert!(app.thinking);
    assert_eq!(
        modal(&app).draft.appearance.collapse,
        quip_types::Collapse::none()
    );
    assert!(modal(&app).original != modal(&app).draft);
    finish_writes(&mut app, &actions).await;
    assert_eq!(
        host.writes(),
        [recorded("appearance.hide_thinking", "true", "false")]
    );
    // The save carries the switches with the thinking choice the terminal
    // shows, which the host leaves out.
    press(&mut app, KeyCode::Esc, &actions);
    let index = modal(&app).main_index(MainRow::Save);
    choose(&mut app, index, &actions);
    for _ in 0..200 {
        if app.settings.is_none() {
            break;
        }
        app.poll_settings(&actions);
        tokio::task::yield_now().await;
    }
    assert!(app.settings.is_none());
    let drafts = host.session.drafts.lock().unwrap();
    let saved = drafts[0].as_ref().expect("a draft with changes");
    assert!(!saved.appearance.hide_thinking);
    assert_eq!(saved.appearance.collapse, quip_types::Collapse::none());
    assert!(host.writes().is_empty());
    assert!(app.thinking);
}

/// A draft save waits for the saves of the rows that save at once that
/// are still running or queued, so the panel's session has moved past
/// each of them before the draft's save compares the file. Escape while
/// it waits cancels it without saving.
#[tokio::test]
async fn a_draft_save_waits_for_the_writes_not_finished() {
    for cancel in [false, true] {
        let (mut app, host, release) = opened(true, Vec::new());
        let (actions, _) = mpsc::channel(4);
        open(&mut app, MainRow::Context, &actions);
        // Block images, then a draft change in the same table.
        choose(&mut app, 1, &actions);
        app.settings.as_mut().unwrap().draft.context.reserve_tokens = Some(4096);
        press(&mut app, KeyCode::Esc, &actions);
        let index = modal(&app).main_index(MainRow::Save);
        choose(&mut app, index, &actions);
        assert!(modal(&app).pending());
        for _ in 0..20 {
            app.poll_settings(&actions);
            tokio::task::yield_now().await;
        }
        assert!(host.session.drafts.lock().unwrap().is_empty());
        assert!(host.session.noted.lock().unwrap().is_empty());
        if cancel {
            press(&mut app, KeyCode::Esc, &actions);
        }
        release.send(true).unwrap();
        for _ in 0..200 {
            app.poll_settings(&actions);
            if !app.settings.as_ref().is_some_and(Modal::pending) && !app.preference_writes.saving()
            {
                break;
            }
            tokio::task::yield_now().await;
        }
        assert!(!app.preference_writes.saving());
        assert_eq!(
            host.writes(),
            [recorded("images.block_images", "false", "true")]
        );
        assert_eq!(*host.session.noted.lock().unwrap(), ["images.block_images"]);
        if cancel {
            assert!(host.session.drafts.lock().unwrap().is_empty());
            assert!(app.settings.is_some());
            assert_eq!(
                modal(&app).error.as_deref(),
                Some("Settings save cancelled.")
            );
        } else {
            assert!(app.settings.is_none());
            // The write was noted before the draft's save started.
            assert_eq!(*host.session.noted_before_save.lock().unwrap(), [1]);
            let drafts = host.session.drafts.lock().unwrap();
            let saved = drafts[0].as_ref().expect("a draft with changes");
            assert_eq!(saved.context.reserve_tokens, Some(4096));
        }
    }
}

/// `/settings` is the only settings command, and its completion entry the
/// only one.
#[test]
fn settings_is_the_only_settings_command() {
    let settings: Vec<_> = super::super::super::completion::COMMANDS
        .iter()
        .filter(|(name, _)| name.contains("settings"))
        .collect();
    assert_eq!(settings, [&("settings", "Open settings menu")]);
    let (mut app, _, _) = with_host(Saved::default(), false, Vec::new());
    let (actions, _) = mpsc::channel(4);
    app.command("/qwen-settings", &actions);
    assert!(app.settings.is_none());
}
