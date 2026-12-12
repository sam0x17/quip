use super::super::tests::{
    attached, chat_model_update, claude_state, key, model_state, on_claude, panel_text, sent_change,
};
use super::*;
use crate::settings::{CatalogModelState, ModelCatalog};
use std::collections::BTreeMap;

/// Each palette role as a color of its own, which the model controls draw
/// with in unit tests.
pub(in crate::app) fn role(name: &str) -> ratatui::style::Style {
    use std::hash::{DefaultHasher, Hash, Hasher};
    let mut hasher = DefaultHasher::new();
    name.hash(&mut hasher);
    let [red, green, blue, ..] = hasher.finish().to_le_bytes();
    ratatui::style::Style::new().fg(ratatui::style::Color::Rgb(red, green, blue))
}

/// A model switch without a level takes the level saved for the new model,
/// so a level the user chose travels with the switch even when the chat
/// already has it.
#[test]
fn a_chosen_level_goes_with_a_model_switch_even_when_the_chat_has_it() {
    let mut app = attached();
    let state = model_state(&app);
    assert_eq!(state.preferences.thinking, Some(ReasoningLevel::High));
    chat_model_update(&mut app, &state, None);
    let (actions, mut messages) = mpsc::channel(4);
    app.command("/model", &actions);
    app.key(key(KeyCode::Down, KeyModifiers::NONE), &actions);
    app.key(key(KeyCode::Tab, KeyModifiers::NONE), &actions);
    app.key(key(KeyCode::Left, KeyModifiers::NONE), &actions);
    app.key(key(KeyCode::Right, KeyModifiers::NONE), &actions);
    app.key(key(KeyCode::Enter, KeyModifiers::NONE), &actions);
    assert_eq!(
        sent_change(&mut messages),
        ChatModelChange::Batch(vec![
            ChatModelChange::Model("qwen-standard".into()),
            ChatModelChange::Thinking(ReasoningLevel::High),
        ])
    );
}

/// A switch to a Claude or Codex model carries an effort the user chose
/// on the effort row even when it matches the row's preview, which does not
/// show an effort `[thinking.models]` saves for the model.
#[test]
fn a_chosen_effort_goes_with_a_switch_to_an_external_model() {
    let mut app = attached();
    let state = claude_state(&app);
    chat_model_update(&mut app, &state, None);
    let (actions, mut messages) = mpsc::channel(4);
    app.command("/model", &actions);
    for _ in 0..3 {
        app.key(key(KeyCode::Down, KeyModifiers::NONE), &actions);
    }
    app.key(key(KeyCode::Tab, KeyModifiers::NONE), &actions);
    app.key(key(KeyCode::Right, KeyModifiers::NONE), &actions);
    app.key(key(KeyCode::Left, KeyModifiers::NONE), &actions);
    let text = panel_text(&app, 110);
    assert!(text.contains("Effort   low · ●medium · high"), "{text}");
    app.key(key(KeyCode::Enter, KeyModifiers::NONE), &actions);
    assert_eq!(
        sent_change(&mut messages),
        ChatModelChange::Batch(vec![
            ChatModelChange::Model("claude/claude-opus-5-5".into()),
            ChatModelChange::Effort(Some("medium".into())),
        ])
    );
}

/// The effort row of a highlighted model other than the chat's shows the
/// level the daemon reports a switch gives, such as a saved default that
/// replaces the chat's own level, and Enter leaves the daemon to apply it.
#[test]
fn the_effort_row_previews_the_level_a_switch_gives() {
    let mut app = attached();
    let mut state = model_state(&app);
    assert_eq!(state.preferences.thinking, Some(ReasoningLevel::High));
    state.switch_thinking = BTreeMap::from([("qwen-standard".into(), ReasoningLevel::Low)]);
    chat_model_update(&mut app, &state, None);
    let (actions, mut messages) = mpsc::channel(4);
    app.command("/model", &actions);
    assert!(panel_text(&app, 110).contains("  Effort   off · low · ●high · xhigh"));
    app.key(key(KeyCode::Down, KeyModifiers::NONE), &actions);
    assert!(panel_text(&app, 110).contains("  Effort   off · ●low · high · xhigh"));
    app.key(key(KeyCode::Enter, KeyModifiers::NONE), &actions);
    assert_eq!(
        sent_change(&mut messages),
        ChatModelChange::Model("qwen-standard".into())
    );
}

/// A daemon from before `switch_thinking` keeps the chat's own level on a
/// model that offers it, so the preview does too.
#[test]
fn the_effort_row_keeps_the_chat_level_for_an_older_daemon() {
    let mut app = attached();
    let state = model_state(&app);
    assert!(state.switch_thinking.is_empty());
    chat_model_update(&mut app, &state, None);
    let (actions, _messages) = mpsc::channel(4);
    app.command("/model", &actions);
    app.key(key(KeyCode::Down, KeyModifiers::NONE), &actions);
    assert!(panel_text(&app, 110).contains("  Effort   off · low · ●high · xhigh"));
}

fn ctrl_s() -> KeyEvent {
    key(KeyCode::Char('s'), KeyModifiers::CONTROL)
}

/// The thinking selector names its keys from the keybindings and marks the
/// global default, which the daemon reports as `thinking_default`.
#[test]
fn the_thinking_selector_names_its_keys_and_marks_the_saved_default() {
    let mut app = attached();
    let mut state = model_state(&app);
    state.thinking_default = Some("xhigh".into());
    chat_model_update(&mut app, &state, None);
    let (actions, _messages) = mpsc::channel(4);
    app.command("/thinking", &actions);
    let (rows, _) = app.model_rows(110, 40).unwrap();
    let text: Vec<_> = rows.iter().map(ToString::to_string).collect();
    assert!(text.contains(&" Shift+Tab cycles thinking levels in-session".to_owned()));
    let hint = rows.last().unwrap();
    assert_eq!(
        hint.to_string(),
        "  Enter to select · Ctrl+S to set as default in /settings · Escape/Ctrl+C to cancel"
    );
    // Upstream draws the hint with theme.fg("dim"), which is fainter than muted.
    assert_ne!(role("dim"), role("muted"));
    assert_eq!(hint.style, role("dim"));
    let marked: Vec<_> = text
        .iter()
        .filter(|row| row.ends_with(" · default"))
        .collect();
    assert_eq!(marked, ["    xhigh  Extra-high reasoning · default"]);
    // The search reads the marker, as the upstream filter reads the description.
    app.key(key(KeyCode::Char('d'), KeyModifiers::NONE), &actions);
    app.key(key(KeyCode::Char('e'), KeyModifiers::NONE), &actions);
    app.key(key(KeyCode::Char('f'), KeyModifiers::NONE), &actions);
    assert!(panel_text(&app, 110).contains("→   xhigh  Extra-high reasoning · default"));

    // A default the model does not offer, or none from an older daemon,
    // marks nothing.
    for default in [Some("medium"), None] {
        state.thinking_default = default.map(Into::into);
        chat_model_update(&mut app, &state, None);
        app.command("/thinking", &actions);
        assert!(!panel_text(&app, 110).contains(" · default"));
    }
}

/// Ctrl+S sets the chat's level at once, as Enter does, and opens
/// `/settings` on the default thinking level with that level chosen, so the
/// panel's save is the only writer of the default. The settings file is
/// left alone.
#[tokio::test]
async fn ctrl_s_sets_the_chat_level_and_opens_the_default_in_settings() {
    let mut app = attached();
    app.paths =
        Some(quip_runtime::RuntimePaths::new("/quip-test/state", "/quip-test/config").unwrap());
    app.settings_source = Some(super::super::settings::test_source());
    let mut state = model_state(&app);
    chat_model_update(&mut app, &state, None);
    let (actions, mut messages) = mpsc::channel(4);
    app.command("/thinking", &actions);
    app.key(key(KeyCode::Down, KeyModifiers::NONE), &actions);
    app.key(ctrl_s(), &actions);
    assert!(app.models.modal.is_none());
    let change = sent_change(&mut messages);
    assert_eq!(change, ChatModelChange::Thinking(ReasoningLevel::Xhigh));
    assert!(app.models.saving);
    assert!(messages.try_recv().is_err());
    let modal = app.settings.as_mut().expect("/settings opens");
    let (rows, _) = modal.rows(100, 40, Default::default(), Default::default());
    let text: Vec<_> = rows.iter().map(ToString::to_string).collect();
    assert_eq!(
        text[1], " Default thinking level for new chats",
        "{text:#?}"
    );
    let selected: Vec<_> = text.iter().filter(|row| row.contains('▸')).collect();
    assert_eq!(selected.len(), 1, "{text:#?}");
    assert!(selected[0].starts_with(" ▸ xhigh"), "{text:#?}");
    // The receipt reports the chat's level, as after Enter, and leaves the
    // panel open.
    state.preferences.thinking = Some(ReasoningLevel::Xhigh);
    state.display.thinking = "xhigh".into();
    chat_model_update(&mut app, &state, Some(change));
    assert!(!app.models.saving);
    assert_eq!(app.status, "Thinking level: xhigh");
    assert!(app.settings.is_some());

    // Without a settings source, Ctrl+S still sets the chat's level and
    // says why `/settings` did not open, then adds the level once the
    // receipt is in.
    let mut app = attached();
    let mut state = model_state(&app);
    chat_model_update(&mut app, &state, None);
    app.command("/thinking", &actions);
    app.key(key(KeyCode::Down, KeyModifiers::NONE), &actions);
    app.key(ctrl_s(), &actions);
    assert!(app.settings.is_none());
    assert!(app.models.modal.is_some());
    assert_eq!(app.status, "Global settings are unavailable.");
    let change = sent_change(&mut messages);
    assert_eq!(change, ChatModelChange::Thinking(ReasoningLevel::Xhigh));
    state.preferences.thinking = Some(ReasoningLevel::Xhigh);
    state.display.thinking = "xhigh".into();
    chat_model_update(&mut app, &state, Some(change));
    assert!(app.models.modal.is_none());
    assert_eq!(
        app.status,
        "Thinking level: xhigh · Global settings are unavailable."
    );
    // A later change reports only itself.
    app.command("/thinking", &actions);
    app.key(key(KeyCode::Enter, KeyModifiers::NONE), &actions);
    let change = sent_change(&mut messages);
    chat_model_update(&mut app, &state, Some(change));
    assert_eq!(app.status, "Thinking level: xhigh");
    assert!(messages.try_recv().is_err());
}

/// On a Claude model, `/thinking` lists its efforts, and Ctrl+S sends the
/// effort as `ChatModelChange::Effort` and opens `/settings` on the model's
/// own page of the thinking level per model, keyed by its full ID, with the
/// effort chosen: `[thinking].default` does not reach the model.
#[tokio::test]
async fn ctrl_s_on_an_effort_opens_the_models_own_level_in_settings() {
    let mut app = attached();
    app.paths =
        Some(quip_runtime::RuntimePaths::new("/quip-test/state", "/quip-test/config").unwrap());
    app.settings_source = Some(super::super::settings::test_source());
    let mut state = claude_state(&app);
    on_claude(&mut state);
    chat_model_update(&mut app, &state, None);
    let (actions, mut messages) = mpsc::channel(4);
    app.command("/thinking", &actions);
    let text = panel_text(&app, 110);
    assert!(text.contains("→ ✓ medium"), "{text}");
    app.key(key(KeyCode::Down, KeyModifiers::NONE), &actions);
    app.key(ctrl_s(), &actions);
    assert!(app.models.modal.is_none());
    let change = sent_change(&mut messages);
    assert_eq!(change, ChatModelChange::Effort(Some("high".into())));
    let modal = app.settings.as_mut().expect("/settings opens");
    let (rows, _) = modal.rows(100, 40, Default::default(), Default::default());
    let text: Vec<_> = rows.iter().map(ToString::to_string).collect();
    assert_eq!(
        text[1], " Thinking level for claude-opus-5-5 [Claude]",
        "{text:#?}"
    );
    let selected: Vec<_> = text.iter().filter(|row| row.contains('▸')).collect();
    assert_eq!(selected.len(), 1, "{text:#?}");
    assert!(selected[0].starts_with(" ▸ high"), "{text:#?}");
    // The receipt reports the effort, as after Enter, and leaves the panel
    // open.
    state.preferences.effort = Some("high".into());
    state.display.thinking = "high".into();
    chat_model_update(&mut app, &state, Some(change));
    assert_eq!(app.status, "Effort: high");
    assert!(app.settings.is_some());

    // Without a settings source, Ctrl+S still sets the chat's effort and
    // says why `/settings` did not open, then adds the effort once the
    // receipt is in.
    let mut app = attached();
    let mut state = claude_state(&app);
    on_claude(&mut state);
    chat_model_update(&mut app, &state, None);
    app.command("/thinking", &actions);
    app.key(key(KeyCode::Down, KeyModifiers::NONE), &actions);
    app.key(ctrl_s(), &actions);
    assert!(app.settings.is_none());
    assert!(app.models.modal.is_some());
    assert_eq!(app.status, "Global settings are unavailable.");
    let change = sent_change(&mut messages);
    assert_eq!(change, ChatModelChange::Effort(Some("high".into())));
    state.preferences.effort = Some("high".into());
    state.display.thinking = "high".into();
    chat_model_update(&mut app, &state, Some(change));
    assert!(app.models.modal.is_none());
    assert_eq!(
        app.status,
        "Effort: high · Global settings are unavailable."
    );
    // A later change reports only itself.
    app.command("/thinking", &actions);
    app.key(key(KeyCode::Enter, KeyModifiers::NONE), &actions);
    let change = sent_change(&mut messages);
    chat_model_update(&mut app, &state, Some(change));
    assert_eq!(app.status, "Effort: high");
    assert!(messages.try_recv().is_err());
}

/// The chat on the managed engine's model, with a Claude model beside it.
pub(in crate::app) fn managed_state(app: &App) -> ChatModelState {
    let mut state = claude_state(app);
    state
        .models
        .retain(|model| model.id != "qwen-standard" && model.id != "non-reasoning");
    let local = &mut state.models[0];
    local.id = "qwen4-abliterated".into();
    local.name = "Qwen4 35B A3B Uncensored (8-bit)".into();
    local.provider = "oMLX".into();
    state.display.model = "qwen4-abliterated".into();
    state
}

/// Both curated models: the abliterated one installed and served, the
/// standard one in `standard`.
pub(in crate::app) fn curated(standard: CatalogModelState) -> ModelCatalog {
    use crate::settings::CatalogModel;
    ModelCatalog::Managed(vec![
        CatalogModel {
            id: "qwen4-abliterated".into(),
            name: "Qwen4 35B A3B Uncensored (8-bit)".into(),
            size: "62.1 GB".into(),
            state: CatalogModelState::Installed,
        },
        CatalogModel {
            id: "qwen4-standard".into(),
            name: "Qwen4 35B A3B Standard (8-bit)".into(),
            size: "62.1 GB".into(),
            state: standard,
        },
    ])
}

fn managed_panel(standard: CatalogModelState) -> App {
    let mut app = attached();
    let state = managed_state(&app);
    chat_model_update(&mut app, &state, None);
    app.set_model_catalog(Some(curated(standard)));
    app
}

/// The rows of `text` that start with each of `expected`, in that order.
fn assert_in_order(text: &str, expected: &[&str]) {
    let rows: Vec<&str> = text.lines().collect();
    let mut from = 0;
    for wanted in expected {
        let Some(at) = rows[from..].iter().position(|row| row.starts_with(wanted)) else {
            panic!("missing {wanted:?} after row {from} in\n{text}");
        };
        from += at + 1;
    }
}

fn notices(app: &mut App) -> Vec<String> {
    app.transcript
        .rows(2_000)
        .iter()
        .map(ToString::to_string)
        .collect()
}

/// With the host's catalog, the daemon's local model is under Installed,
/// each external provider's models under its name, and the curated models
/// not installed under Available, with their size and a partial download.
#[test]
fn the_panel_lists_installed_provider_and_available_sections() {
    let mut app = managed_panel(CatalogModelState::NotDownloaded);
    let (actions, _messages) = mpsc::channel(4);
    app.command("/model", &actions);
    assert_in_order(
        &panel_text(&app, 110),
        &[
            " Select Model",
            "  Installed",
            "→ ✓ qwen4-abliterated  Qwen4 35B A3B Uncensored (8-bit)  [oMLX]",
            "  Claude",
            "    claude-opus-5-5  Claude Opus 5.5  [Claude]",
            "  Available",
            "    qwen4-standard  Qwen4 35B A3B Standard (8-bit) · 62.1 GB · not installed",
            "  Effort   off · low · ●high · xhigh",
        ],
    );

    let mut app = managed_panel(CatalogModelState::Partial("12.3 GB".into()));
    app.command("/model", &actions);
    let text = panel_text(&app, 110);
    assert!(
        text.contains(
            "    qwen4-standard  Qwen4 35B A3B Standard (8-bit) · 62.1 GB · partial 12.3 GB"
        ),
        "{text}"
    );

    // A model whose storage could not be read says so in a few words.
    let mut app = managed_panel(CatalogModelState::Unknown("permission denied".into()));
    app.command("/model", &actions);
    let text = panel_text(&app, 110);
    assert!(text.contains("62.1 GB · could not check"), "{text}");

    // A host without a catalog lists the daemon's models as before.
    let mut app = managed_panel(CatalogModelState::NotDownloaded);
    app.set_model_catalog(None);
    app.command("/model", &actions);
    let text = panel_text(&app, 110);
    assert!(
        !text.contains("Installed") && !text.contains("Available"),
        "{text}"
    );
    assert!(!text.contains("qwen4-standard"), "{text}");
}

/// Highlighting an Available row names the command that installs it and
/// how to switch to it, and the effort and context rows, which do not apply
/// to it, dim and cannot take focus.
#[test]
fn an_available_row_shows_its_command_and_dims_the_effort_and_context_rows() {
    let mut app = managed_panel(CatalogModelState::Partial("12.3 GB".into()));
    let (actions, mut messages) = mpsc::channel(4);
    app.command("/model", &actions);
    app.key(key(KeyCode::Down, KeyModifiers::NONE), &actions);
    app.key(key(KeyCode::Down, KeyModifiers::NONE), &actions);
    let (rows, _) = app.model_rows(110, 40).unwrap();
    let text = rows
        .iter()
        .map(ToString::to_string)
        .collect::<Vec<_>>()
        .join("\n");
    assert!(text.contains("→   qwen4-standard"), "{text}");
    assert!(
        text.contains(
            "  Qwen4 35B A3B Standard (8-bit) is partly downloaded (12.3 GB of 62.1 GB). Run `quip \
             model download\n  qwen4-standard` in a terminal to finish and verify it. Then switch \
             to it in /settings under Model for all\n  Quip agents."
        ),
        "{text}"
    );
    assert!(!text.contains("Effective ceiling"), "{text}");
    assert_eq!(
        rows.last().unwrap().to_string(),
        " ↑↓ navigate · enter copy command · escape cancel"
    );
    for row in rows.iter().filter(|row| {
        let row = row.to_string();
        row.starts_with("  Effort") || row.starts_with("  Context")
    }) {
        assert!(
            row.spans.iter().all(|span| span.style == role("dim")),
            "{row:?}"
        );
    }
    // Tab and Shift+Tab stay on the list, and Down from the last row goes
    // back to the first instead of to the effort row.
    app.key(key(KeyCode::Tab, KeyModifiers::NONE), &actions);
    app.key(key(KeyCode::BackTab, KeyModifiers::SHIFT), &actions);
    assert!(panel_text(&app, 110).contains("→   qwen4-standard"));
    app.key(key(KeyCode::Down, KeyModifiers::NONE), &actions);
    let text = panel_text(&app, 110);
    assert!(text.contains("→ ✓ qwen4-abliterated"), "{text}");
    assert!(
        text.contains("  Effort   off · low · ●high · xhigh"),
        "{text}"
    );
    assert!(text.contains("Effective ceiling"), "{text}");
    assert!(messages.try_recv().is_err());
}

/// Enter on an Available row installs nothing and changes nothing: it
/// closes the panel, copies the command and says how to install the model
/// and switch to it.
#[test]
fn enter_on_an_available_row_copies_the_command_and_says_how_to_install() {
    let mut app = managed_panel(CatalogModelState::NotDownloaded);
    let (actions, mut messages) = mpsc::channel(4);
    app.command("/model", &actions);
    app.key(key(KeyCode::Down, KeyModifiers::NONE), &actions);
    app.key(key(KeyCode::Down, KeyModifiers::NONE), &actions);
    assert!(panel_text(&app, 110).contains("→   qwen4-standard"));
    app.key(key(KeyCode::Enter, KeyModifiers::NONE), &actions);
    assert!(app.models.modal.is_none());
    assert!(matches!(
        messages.try_recv().unwrap(),
        Action::CopyText(command) if command == "quip model download qwen4-standard"
    ));
    assert!(messages.try_recv().is_err(), "no chat model change");
    let shown = notices(&mut app).join("\n");
    assert!(
        shown.contains(
            "To install Qwen4 35B A3B Standard (8-bit) (62.1 GB), run `quip model download \
             qwen4-standard` in a terminal."
        ),
        "{shown}"
    );
}

/// The search filters every section and keeps their order, so a query can
/// leave only an Available row, which Enter then explains.
#[test]
fn the_search_filters_every_section() {
    let mut app = managed_panel(CatalogModelState::NotDownloaded);
    let (actions, mut messages) = mpsc::channel(4);
    app.command("/model qwen4", &actions);
    let text = panel_text(&app, 110);
    assert_in_order(
        &text,
        &[
            "  Installed",
            "→ ✓ qwen4-abliterated",
            "  Available",
            "    qwen4-standard",
        ],
    );
    assert!(!text.contains("Claude"), "{text}");

    app.command("/model opus", &actions);
    let text = panel_text(&app, 110);
    assert_in_order(&text, &["  Claude", "→   claude-opus-5-5"]);
    assert!(
        !text.contains("Installed") && !text.contains("Available"),
        "{text}"
    );

    // An exact catalog ID is not a model the daemon serves, so it opens the
    // panel on its row.
    app.command("/model qwen4-standard", &actions);
    let text = panel_text(&app, 110);
    assert_in_order(&text, &["  Available", "→   qwen4-standard"]);
    assert!(!text.contains("Installed"), "{text}");
    app.key(key(KeyCode::Enter, KeyModifiers::NONE), &actions);
    assert!(matches!(messages.try_recv().unwrap(), Action::CopyText(_)));
    assert!(messages.try_recv().is_err());
}

/// An external endpoint serves its own models, so the panel says so in
/// place of the Available section.
#[test]
fn an_external_endpoint_shows_a_note_instead_of_available_models() {
    let mut app = managed_panel(CatalogModelState::NotDownloaded);
    app.set_model_catalog(Some(ModelCatalog::ExternalEndpoint));
    let (actions, _messages) = mpsc::channel(4);
    app.command("/model", &actions);
    let text = panel_text(&app, 110);
    assert_in_order(
        &text,
        &[
            "  Installed",
            "→ ✓ qwen4-abliterated",
            "  Claude",
            "    claude-opus-5-5",
            "  Models are managed by your inference server.",
        ],
    );
    assert!(
        !text.contains("Available") && !text.contains("qwen4-standard"),
        "{text}"
    );
}

/// A downloaded curated model the daemon does not serve is installed, but
/// the panel cannot switch to it: Enter says where to.
#[test]
fn a_downloaded_model_the_daemon_does_not_serve_says_where_to_switch() {
    let mut app = managed_panel(CatalogModelState::Installed);
    let (actions, mut messages) = mpsc::channel(4);
    app.command("/model", &actions);
    let text = panel_text(&app, 110);
    assert_in_order(
        &text,
        &[
            "  Installed",
            "→ ✓ qwen4-abliterated",
            "    qwen4-standard  Qwen4 35B A3B Standard (8-bit) · 62.1 GB · downloaded",
            "  Claude",
        ],
    );
    assert!(!text.contains("Available"), "{text}");
    app.key(key(KeyCode::Down, KeyModifiers::NONE), &actions);
    assert!(panel_text(&app, 110).contains(" ↑↓ navigate · enter how to switch · escape cancel"));
    app.key(key(KeyCode::Enter, KeyModifiers::NONE), &actions);
    assert!(app.models.modal.is_none());
    assert!(messages.try_recv().is_err(), "nothing is copied or changed");
    let shown = notices(&mut app).join("\n");
    assert!(
        shown.contains(
            "Qwen4 35B A3B Standard (8-bit) is downloaded but this daemon does not serve it."
        ),
        "{shown}"
    );
}

/// A host whose catalog read blocks until released.
struct SlowCatalog {
    release: std::sync::Mutex<std::sync::mpsc::Receiver<Option<ModelCatalog>>>,
}

impl crate::settings::Source for SlowCatalog {
    fn open(
        &self,
        _paths: &quip_runtime::RuntimePaths,
    ) -> Result<crate::settings::Snapshot, String> {
        Err("not used".into())
    }

    fn model_catalog(&self, _paths: &quip_runtime::RuntimePaths) -> Option<ModelCatalog> {
        self.release.lock().unwrap().recv().unwrap()
    }
}

async fn poll_until_read(app: &mut App) {
    for _ in 0..500 {
        if app.poll_model_catalog() {
            return;
        }
        tokio::time::sleep(std::time::Duration::from_millis(2)).await;
    }
    panic!("the catalog read did not finish");
}

/// The panel opens at once and reads the catalog off the UI thread: the
/// first read shows that it is checking, its answer fills the sections, and
/// a later open shows the last answer while it reads again.
#[tokio::test]
async fn the_catalog_is_read_off_the_ui_thread_each_time_the_panel_opens() {
    let (release, released) = std::sync::mpsc::channel();
    let mut app = attached();
    let state = managed_state(&app);
    chat_model_update(&mut app, &state, None);
    app.paths =
        Some(quip_runtime::RuntimePaths::new("/quip-test/state", "/quip-test/config").unwrap());
    app.settings_source = Some(std::sync::Arc::new(SlowCatalog {
        release: std::sync::Mutex::new(released),
    }));
    let (actions, _messages) = mpsc::channel(4);
    app.command("/model", &actions);
    assert!(app.model_catalog_reading());
    let text = panel_text(&app, 110);
    assert!(text.contains("  Checking downloaded models…"), "{text}");
    assert!(!text.contains("Installed"), "{text}");
    assert!(!app.poll_model_catalog());

    release
        .send(Some(curated(CatalogModelState::NotDownloaded)))
        .unwrap();
    poll_until_read(&mut app).await;
    assert!(!app.model_catalog_reading());
    let text = panel_text(&app, 110);
    assert!(!text.contains("Checking"), "{text}");
    assert_in_order(
        &text,
        &[
            "  Installed",
            "→ ✓ qwen4-abliterated",
            "  Available",
            "    qwen4-standard",
        ],
    );

    // Reopened, the panel shows the last answer until the new one, which
    // here finds the model installed.
    app.key(key(KeyCode::Esc, KeyModifiers::NONE), &actions);
    app.command("/model", &actions);
    let text = panel_text(&app, 110);
    assert!(
        !text.contains("Checking") && text.contains("  Available"),
        "{text}"
    );
    release
        .send(Some(curated(CatalogModelState::Installed)))
        .unwrap();
    poll_until_read(&mut app).await;
    let text = panel_text(&app, 110);
    assert!(!text.contains("Available"), "{text}");
    assert!(text.contains("62.1 GB · downloaded"), "{text}");

    // A platform without curated models lists the daemon's models alone.
    app.key(key(KeyCode::Esc, KeyModifiers::NONE), &actions);
    app.command("/model", &actions);
    release.send(None).unwrap();
    poll_until_read(&mut app).await;
    let text = panel_text(&app, 110);
    assert!(
        !text.contains("Installed") && !text.contains("Checking"),
        "{text}"
    );
}
