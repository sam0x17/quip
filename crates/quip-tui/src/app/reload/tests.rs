use super::super::tests::{attached, key, running};
use super::*;
use crate::{
    keymap::Action as KeyAction,
    network::Update,
    palette::role,
    settings::{Draft, Session, Snapshot},
    theme::{BUILTINS, controller::ThemeController, registry::SYSTEM},
};
use crossterm::event::{Event, KeyCode, KeyModifiers};
use quip_types::{PromptTemplateInfo, RunLease, TokenUsage, TurnPreview};
use ratatui::style::Color;
use std::{ffi::OsString, path::Path, time::Duration};

/// A theme file copying Pi's dark theme, named `name`, with its own accent.
fn theme_file(dir: &Path, name: &str, accent: &str) {
    let mut document: serde_json::Value = serde_json::from_str(BUILTINS[0].1).unwrap();
    document["name"] = name.into();
    document["colors"]["accent"] = accent.into();
    std::fs::create_dir_all(dir).unwrap();
    std::fs::write(dir.join(format!("{name}.json")), document.to_string()).unwrap();
}

/// A settings host whose saved appearance is `appearance`.
struct Saved(Appearance);

struct Unsaved;

impl Session for Unsaved {
    fn validate(&self, _draft: &Draft) -> Result<(), String> {
        Ok(())
    }

    fn save(self: Arc<Self>, _draft: Option<Draft>) -> crate::settings::SaveFuture {
        Box::pin(async { Err("unused".into()) })
    }
}

impl Source for Saved {
    fn open(&self, _paths: &RuntimePaths) -> Result<Snapshot, String> {
        Ok(Snapshot {
            draft: Draft {
                appearance: self.0.clone(),
                ..Draft::default()
            },
            models: Vec::new(),
            max_instances: None,
            session: Arc::new(Unsaved),
            theme_paths: Vec::new(),
        })
    }
}

/// A settings host whose saved theme is `theme` and whose `theme_paths` are `paths`.
struct Listing {
    theme: &'static str,
    paths: Vec<PathBuf>,
}

impl Source for Listing {
    fn open(&self, paths: &RuntimePaths) -> Result<Snapshot, String> {
        let mut snapshot = Saved(Appearance {
            theme: Some(self.theme.into()),
            ..Appearance::default()
        })
        .open(paths)?;
        snapshot.theme_paths = self.paths.clone();
        Ok(snapshot)
    }
}

/// A settings host whose settings cannot be read, as while `settings.toml` is part way through
/// an edit.
struct Unreadable;

impl Source for Unreadable {
    fn open(&self, _paths: &RuntimePaths) -> Result<Snapshot, String> {
        Err("settings.toml: expected `=`".into())
    }
}

/// The terminal's files under a temporary config directory, read with an empty environment so
/// nothing outside it is read.
fn client_load(config: &Path, source: Option<&dyn Source>) -> ClientLoad {
    client_load_keeping(config, source, &[])
}

/// [`client_load`], with the saved `theme_paths` in use.
fn client_load_keeping(
    config: &Path,
    source: Option<&dyn Source>,
    kept_theme_paths: &[PathBuf],
) -> ClientLoad {
    let paths = RuntimePaths::new(config.join("state"), config).unwrap();
    ClientLoad::from(presentation::load_in(
        &paths,
        source,
        &Presentation::default(),
        Platform::default(),
        kept_theme_paths,
        |_: &str| None::<OsString>,
        config,
    ))
}

/// The terminal's half, read.
fn read(load: ClientLoad) -> Client {
    Client::Read(Some(Box::new(load)))
}

/// The transcript's lines, without blank ones.
fn lines(app: &mut App) -> Vec<String> {
    app.transcript
        .rows(100)
        .iter()
        .map(|row| row.to_string().trim().to_owned())
        .filter(|row| !row.is_empty())
        .collect()
}

fn exit_keys(app: &App) -> Vec<String> {
    app.keymap
        .keys(KeyAction::AppExit)
        .iter()
        .map(|key| key.raw().to_owned())
        .collect()
}

/// An attached chat whose theme setting names `mint`, a theme in its config directory, and
/// whose terminal shows it.
fn themed_chat(config: &Path) -> App {
    theme_file(&config.join("themes"), "mint", "#00ff88");
    let mut app = attached();
    let load = client_load(config, None);
    app.theme = ThemeController::new(load.themes, Some("mint".into()), None, None);
    app.theme.set_truecolor(true);
    app.apply_theme();
    app
}

/// Submit `/reload` from the editor.
fn reload(app: &mut App, actions: &mpsc::Sender<Action>) {
    app.editor.set_text("/reload").unwrap();
    app.key(key(KeyCode::Enter, KeyModifiers::NONE), actions);
}

#[test]
fn pi_refuses_while_a_response_streams_or_compaction_runs() {
    let (tx, mut rx) = mpsc::channel(4);
    let mut app = attached();
    app.run = Some(running(&app));
    reload(&mut app, &tx);
    assert!(rx.try_recv().is_err());
    assert!(!app.reloading());
    assert_eq!(app.editor.text(), "");
    assert_eq!(
        lines(&mut app),
        ["Warning: Wait for the current response to finish before reloading."]
    );
    assert_eq!(
        app.transcript.rows(100)[1].spans[1].style.fg,
        role("warning").fg
    );

    // Automatic compaction during the response.
    let run = app.run.clone().unwrap();
    app.update(Update::Preview(TurnPreview {
        lease: RunLease {
            run_id: run.id,
            epoch: run.epoch,
        },
        stream_id: "compaction".into(),
        revision: 1,
        phase: TurnPhase::Compacting,
        text: String::new(),
        thinking: String::new(),
        tools: Vec::new(),
        usage: TokenUsage::default(),
        truncated: false,
        text_offset: 0,
        thinking_offset: 0,
    }));
    reload(&mut app, &tx);
    assert!(rx.try_recv().is_err());
    assert_eq!(
        lines(&mut app).last().unwrap(),
        "Warning: Wait for compaction to finish before reloading."
    );

    // `/compact` waits for its receipt, yet the refusal answers at once.
    let mut app = attached();
    app.editor.set_text("/compact").unwrap();
    app.key(key(KeyCode::Enter, KeyModifiers::NONE), &tx);
    assert!(rx.try_recv().is_ok());
    assert!(app.pending);
    reload(&mut app, &tx);
    assert!(rx.try_recv().is_err());
    assert!(!app.reloading());
    assert_eq!(app.editor.text(), "");
    assert_eq!(
        lines(&mut app).last().unwrap(),
        "Warning: Wait for compaction to finish before reloading."
    );
    // Any other `/reload` while a receipt is pending keeps its draft.
    let mut app = attached();
    app.pending = true;
    reload(&mut app, &tx);
    assert_eq!(app.editor.text(), "/reload");
    assert!(!app.reloading());
}

#[test]
fn keys_and_pasted_text_do_nothing_while_a_reload_runs() {
    let (tx, mut rx) = mpsc::channel(4);
    let mut app = attached();
    let id = app.session.as_ref().unwrap().id;
    // The panel's row starts a reload with a draft in the editor.
    app.editor.set_text("draft").unwrap();
    app.reload_after_apply(&tx, "Settings saved.".into());
    assert!(matches!(rx.try_recv().unwrap(), Action::ReloadResources(s) if s == id));
    // Pi's reload box takes every key: a prompt typed meanwhile is neither written nor sent,
    // and the draft stays as it was.
    for ch in " hello".chars() {
        app.key(key(KeyCode::Char(ch), KeyModifiers::NONE), &tx);
    }
    app.event(Event::Paste("pasted".into()), &tx);
    app.key(key(KeyCode::Enter, KeyModifiers::NONE), &tx);
    app.key(key(KeyCode::Esc, KeyModifiers::NONE), &tx);
    assert!(rx.try_recv().is_err());
    assert_eq!(app.editor.text(), "draft");
    assert!(!app.pending);
    assert_eq!(app.status, RELOADING);
    // One Ctrl+C clears nothing; a second one exits.
    assert!(!app.key(key(KeyCode::Char('c'), KeyModifiers::CONTROL), &tx));
    assert_eq!(app.editor.text(), "draft");
    assert!(app.key(key(KeyCode::Char('c'), KeyModifiers::CONTROL), &tx));

    // Once the reload ends, keys reach the editor again.
    app.update(Update::Reloaded {
        session_id: id,
        result: Ok(ResourceInventory::default()),
    });
    assert!(app.poll_reload());
    app.key(key(KeyCode::Char('!'), KeyModifiers::NONE), &tx);
    assert_eq!(app.editor.text(), "draft!");
}

#[test]
fn a_failed_daemon_half_changes_nothing_in_the_terminal() {
    let config = tempfile::tempdir().unwrap();
    let (tx, mut rx) = mpsc::channel(4);
    let mut app = themed_chat(config.path());
    let accent = role("accent");
    app.transcript.add_notice("Earlier notice".into(), false);
    std::fs::write(
        config.path().join("keybindings.toml"),
        "\"app.exit\" = \"ctrl+q\"\n",
    )
    .unwrap();
    theme_file(&config.path().join("themes"), "mint", "#123456");

    reload(&mut app, &tx);
    let id = app.session.as_ref().unwrap().id;
    assert!(matches!(rx.try_recv().unwrap(), Action::ReloadResources(s) if s == id));
    assert_eq!(app.status, RELOADING);
    app.reload.as_mut().unwrap().client = read(client_load(
        config.path(),
        Some(&Saved(Appearance {
            theme: Some("dark".into()),
            ..Appearance::default()
        })),
    ));
    assert!(!app.poll_reload(), "the daemon has not answered");
    app.update(Update::Reloaded {
        session_id: id,
        result: Err("daemon response timed out; reconnecting".into()),
    });
    assert!(app.poll_reload());
    assert!(!app.reloading());
    assert_eq!(app.status, "");
    assert_eq!(
        lines(&mut app),
        [
            "Earlier notice",
            "Error: Reload failed: daemon response timed out; reconnecting",
        ]
    );
    assert_eq!(exit_keys(&app), ["ctrl+d"]);
    assert_eq!(app.theme.setting(), Some("mint"));
    assert_eq!(role("accent"), accent);
    assert!(!app.query_colors);
}

#[test]
fn a_reload_applies_both_halves_in_pi_s_order_with_one_status() {
    let config = tempfile::tempdir().unwrap();
    let (tx, mut rx) = mpsc::channel(4);
    let mut app = themed_chat(config.path());
    assert_eq!(role("accent").fg, Some(Color::Rgb(0x00, 0xff, 0x88)));
    // Ctrl+T shows thinking, which the saved choice hides; Ctrl+O expands tools.
    app.apply_appearance(Appearance {
        hide_thinking: true,
        ..Appearance::default()
    });
    app.thinking = true;
    app.tools = true;
    app.transcript.add_error("Error: an earlier error".into());
    std::fs::write(
        config.path().join("keybindings.toml"),
        "\"app.exit\" = \"ctrl+q\"\n",
    )
    .unwrap();
    // The file and the setting change, and a new theme appears.
    theme_file(&config.path().join("themes"), "mint", "#123456");
    theme_file(&config.path().join("themes"), "rose", "#ff0088");

    reload(&mut app, &tx);
    let id = app.session.as_ref().unwrap().id;
    assert!(matches!(rx.try_recv().unwrap(), Action::ReloadResources(s) if s == id));
    // A second `/reload` while the first runs adds nothing.
    reload(&mut app, &tx);
    assert!(rx.try_recv().is_err());
    app.reload.as_mut().unwrap().client = read(client_load(
        config.path(),
        Some(&Saved(Appearance {
            hide_thinking: true,
            theme: Some("rose".into()),
            ..Appearance::default()
        })),
    ));
    app.update(Update::Reloaded {
        session_id: id,
        result: Ok(ResourceInventory {
            templates: vec![PromptTemplateInfo {
                name: "review".into(),
                description: "Review changes".into(),
                argument_hint: None,
                path: "/project/.pi/prompts/review.md".into(),
            }],
            ..ResourceInventory::default()
        }),
    });
    assert!(app.poll_reload());
    assert_eq!(app.status, "");
    // Pi's rebuild drops the earlier error, and one status follows.
    assert_eq!(lines(&mut app), [RELOADED]);
    assert_eq!(exit_keys(&app), ["ctrl+q"]);
    assert_eq!(app.theme.setting(), Some("rose"));
    assert_eq!(role("accent").fg, Some(Color::Rgb(0xff, 0x00, 0x88)));
    assert_eq!(
        app.theme.registry().names(),
        [SYSTEM, "dark", "light", "mint", "rose"]
    );
    assert!(
        app.query_colors,
        "the terminal is asked for its colors again"
    );
    assert_eq!(app.resources.templates[0].name, "review");
    // The saved Show thinking choice did not change, so Ctrl+T's stays, and Ctrl+O's too.
    assert!(app.thinking);
    assert!(app.tools);

    // A saved choice that changed applies, and a theme that cannot load reports after the
    // rebuild and before the status.
    reload(&mut app, &tx);
    rx.try_recv().unwrap();
    app.reload.as_mut().unwrap().client = read(client_load(
        config.path(),
        Some(&Saved(Appearance {
            hide_thinking: false,
            theme: Some("absent".into()),
            ..Appearance::default()
        })),
    ));
    app.update(Update::Reloaded {
        session_id: id,
        result: Ok(ResourceInventory::default()),
    });
    assert!(app.poll_reload());
    assert_eq!(
        lines(&mut app),
        [
            "Error: Failed to load theme \"absent\": Theme not found: absent",
            "Fell back to the system theme.",
            RELOADED,
        ]
    );
    assert!(app.thinking);
    assert_eq!(app.saved_hide_thinking, Some(false));
}

#[test]
fn a_reload_keeps_use_theme_and_the_setting_when_settings_cannot_be_read() {
    let config = tempfile::tempdir().unwrap();
    let (tx, mut rx) = mpsc::channel(4);
    theme_file(&config.path().join("themes"), "mint", "#00ff88");
    let mut app = attached();
    let load = client_load(config.path(), None);
    app.theme = ThemeController::new(load.themes, Some("dark".into()), Some("mint".into()), None);
    app.theme.set_truecolor(true);
    app.apply_theme();
    theme_file(&config.path().join("themes"), "mint", "#123456");
    reload(&mut app, &tx);
    let id = app.session.as_ref().unwrap().id;
    rx.try_recv().unwrap();
    // No settings host: the saved setting stays as it was.
    app.reload.as_mut().unwrap().client = read(client_load(config.path(), None));
    app.update(Update::Reloaded {
        session_id: id,
        result: Ok(ResourceInventory::default()),
    });
    assert!(app.poll_reload());
    assert_eq!(app.theme.setting(), Some("dark"));
    assert_eq!(app.theme.run_override(), Some("mint"));
    assert_eq!(role("accent").fg, Some(Color::Rgb(0x12, 0x34, 0x56)));
}

#[test]
fn settings_that_cannot_be_read_keep_the_theme_files_their_theme_paths_listed() {
    let config = tempfile::tempdir().unwrap();
    let (tx, _rx) = mpsc::channel(4);
    theme_file(&config.path().join("elsewhere"), "listed", "#00ff88");
    let listing = Listing {
        theme: "listed",
        paths: vec!["elsewhere/listed.json".into()],
    };
    let mut app = App::default();
    let load = client_load(config.path(), Some(&listing));
    app.theme_paths = load.theme_paths;
    app.theme = ThemeController::new(load.themes, Some("listed".into()), None, None);
    app.theme.set_truecolor(true);
    app.apply_theme();
    assert_eq!(app.theme.active(), "listed");
    theme_file(&config.path().join("elsewhere"), "listed", "#123456");

    // The settings file cannot be read at `/reload`: the theme its `theme_paths` listed is
    // read again and stays, with no fallback notice.
    reload(&mut app, &tx);
    app.reload.as_mut().unwrap().client = read(client_load_keeping(
        config.path(),
        Some(&Unreadable),
        &app.theme_paths,
    ));
    assert!(app.poll_reload());
    assert_eq!(lines(&mut app), [RELOADED_CLIENT]);
    assert_eq!(app.theme.setting(), Some("listed"));
    assert_eq!(app.theme.active(), "listed");
    assert_eq!(role("accent").fg, Some(Color::Rgb(0x12, 0x34, 0x56)));
    assert_eq!(app.theme_paths, [PathBuf::from("elsewhere/listed.json")]);

    // Settings read again replace them.
    reload(&mut app, &tx);
    app.reload.as_mut().unwrap().client = read(client_load_keeping(
        config.path(),
        Some(&Saved(Appearance::default())),
        &app.theme_paths,
    ));
    assert!(app.poll_reload());
    assert!(app.theme_paths.is_empty());
    assert_eq!(app.theme.active(), SYSTEM);
}

#[test]
fn without_a_chat_only_the_terminal_s_files_reload() {
    let config = tempfile::tempdir().unwrap();
    let (tx, mut rx) = mpsc::channel(4);
    let mut app = App::default();
    app.transcript.add_notice("Earlier notice".into(), false);
    reload(&mut app, &tx);
    assert!(rx.try_recv().is_err(), "nothing goes to the daemon");
    assert!(app.reloading());
    assert_eq!(app.editor.text(), "");
    std::fs::write(
        config.path().join("keybindings.json"),
        r#"{"app.exit": "ctrl+q"}"#,
    )
    .unwrap();
    app.reload.as_mut().unwrap().client = read(client_load(config.path(), None));
    assert!(app.poll_reload());
    assert_eq!(lines(&mut app), [RELOADED_CLIENT]);
    assert_eq!(exit_keys(&app), ["ctrl+q"]);

    // Without paths, as here, the terminal reads nothing and still answers.
    reload(&mut app, &tx);
    assert!(app.poll_reload());
    assert_eq!(lines(&mut app), [RELOADED_CLIENT]);
}

#[test]
fn each_half_waits_for_the_other() {
    let (tx, mut rx) = mpsc::channel(4);
    let mut app = attached();
    let id = app.session.as_ref().unwrap().id;
    reload(&mut app, &tx);
    rx.try_recv().unwrap();
    let (sender, receiver) = oneshot::channel();
    app.reload.as_mut().unwrap().client = Client::Reading(receiver);
    app.update(Update::Reloaded {
        session_id: id,
        result: Ok(ResourceInventory::default()),
    });
    assert!(
        !app.poll_reload(),
        "the terminal's files are still being read"
    );
    assert_eq!(app.status, RELOADING);
    let config = tempfile::tempdir().unwrap();
    assert!(sender.send(client_load(config.path(), None)).is_ok());
    assert!(app.poll_reload());
    assert_eq!(lines(&mut app), [RELOADED]);
    assert!(std::mem::take(&mut app.query_colors));

    // A read that stopped changes nothing of the terminal's, and the reload still ends.
    reload(&mut app, &tx);
    rx.try_recv().unwrap();
    let (sender, receiver) = oneshot::channel::<ClientLoad>();
    app.reload.as_mut().unwrap().client = Client::Reading(receiver);
    drop(sender);
    app.update(Update::Reloaded {
        session_id: id,
        result: Ok(ResourceInventory::default()),
    });
    assert!(app.poll_reload());
    assert_eq!(lines(&mut app), [RELOADED]);
    assert!(!app.query_colors);
}

#[test]
fn a_reload_of_a_chat_left_meanwhile_ends_without_a_message() {
    let (tx, mut rx) = mpsc::channel(4);
    let mut app = attached();
    let id = app.session.as_ref().unwrap().id;
    reload(&mut app, &tx);
    rx.try_recv().unwrap();
    let other = attached();
    app.session = other.session.clone();
    // The left chat's answer is dropped.
    app.update(Update::Reloaded {
        session_id: id,
        result: Ok(ResourceInventory::default()),
    });
    assert!(app.poll_reload());
    assert!(!app.reloading());
    assert_eq!(app.status, "");
    assert!(lines(&mut app).is_empty());
}

#[test]
fn a_reload_without_a_chat_ends_without_a_message_once_a_chat_opens() {
    let config = tempfile::tempdir().unwrap();
    let (tx, mut rx) = mpsc::channel(4);
    let mut app = App::default();
    let exit = exit_keys(&app);
    reload(&mut app, &tx);
    assert!(rx.try_recv().is_err());
    let (sender, receiver) = oneshot::channel();
    app.reload.as_mut().unwrap().client = Client::Reading(receiver);
    std::fs::write(
        config.path().join("keybindings.json"),
        r#"{"app.exit": "ctrl+q"}"#,
    )
    .unwrap();
    // A chat opens, with a notice of its own, before the terminal's files are read.
    let chat = attached();
    app.session = chat.session.clone();
    app.transcript.add_notice("Chat notice".into(), false);
    assert!(sender.send(client_load(config.path(), None)).is_ok());
    assert!(app.poll_reload());
    assert!(!app.reloading());
    assert_eq!(app.status, "");
    assert_eq!(lines(&mut app), ["Chat notice"]);
    assert_eq!(exit_keys(&app), exit);
}

#[tokio::test]
async fn apply_saved_settings_reloads_as_reload_does() {
    let (tx, mut rx) = mpsc::channel(4);
    let mut app = attached();
    let id = app.session.as_ref().unwrap().id;
    app.transcript.add_notice("Earlier notice".into(), false);
    app.settings = Some(super::super::settings::test_modal());
    // "Apply saved settings / reload resources", with no change in the draft.
    for _ in 0..12 {
        app.key(key(KeyCode::Down, KeyModifiers::NONE), &tx);
    }
    app.key(key(KeyCode::Enter, KeyModifiers::NONE), &tx);
    tokio::time::timeout(Duration::from_secs(5), async {
        while app.settings.is_some() {
            app.poll_settings(&tx);
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("the save finishes");
    assert!(matches!(rx.try_recv().unwrap(), Action::ReloadResources(s) if s == id));
    assert!(app.reloading());
    app.update(Update::Reloaded {
        session_id: id,
        result: Ok(ResourceInventory::default()),
    });
    assert!(app.poll_reload());
    // The panel's message stays after the reload's rebuild, before its status.
    assert_eq!(
        lines(&mut app),
        ["Settings saved. Application pending.", RELOADED]
    );

    // While a response streams, the panel's message is followed by Pi's refusal.
    app.run = Some(running(&app));
    app.reload_after_apply(&tx, "Shared settings applied.".into());
    assert!(rx.try_recv().is_err());
    assert_eq!(
        lines(&mut app)[2..],
        [
            "Shared settings applied.",
            "Warning: Wait for the current response to finish before reloading.",
        ]
    );
}

#[test]
fn a_failed_request_keeps_the_draft_and_starts_no_reload() {
    let (tx, _rx) = mpsc::channel(1);
    let mut app = attached();
    tx.try_send(Action::Latest).unwrap();
    reload(&mut app, &tx);
    assert_eq!(app.editor.text(), "/reload");
    assert!(!app.reloading());
    assert_eq!(app.status, "Client queue is busy; try again shortly.");
    // The panel's message still shows.
    app.reload_after_apply(&tx, "Shared settings applied.".into());
    assert_eq!(lines(&mut app), ["Shared settings applied."]);
}
