use super::*;
use crate::settings::RemoteSettings;

#[test]
fn remote_single_key_writes_only_accept_editor_paths() {
    for setting in Setting::ALL {
        assert!(is_immediate_preference(setting.path()));
    }
    for model in ["org/model.3", r#"org/mod"el\v2"#] {
        assert!(is_immediate_preference(&Target::Level(model.into()).path()));
    }
    for path in [
        "external_editor",
        "agents.permission",
        "ui.unrecognized",
        "ui.tui_mode.extra",
        "thinking.models",
        "thinking.models.bare",
        r#"thinking.models."""#,
        r#"thinking.models."m"."key""#,
        r#"thinking.models."m".key"#,
        r#"thinking.models."m" # trailing"#,
        r#"thinking.models."m\u000Akey""#,
        "thinking.models.\"m\"\n[agents]",
    ] {
        assert!(!is_immediate_preference(path), "{path}");
    }
}

struct HostEditor(Arc<Host>);

impl Session for HostEditor {
    fn validate(&self, _: &Draft) -> Result<(), String> {
        Ok(())
    }

    fn replace_preference(
        &self,
        path: &str,
        expected: Option<&str>,
        value: Option<&str>,
    ) -> Option<ReplaceFuture> {
        Some(self.0.replace_preference(&paths(), path, expected, value))
    }

    fn note_preference(&self, path: &str) {
        self.0.session.note_preference(path);
    }

    fn save(self: Arc<Self>, draft: Option<Draft>) -> SaveFuture {
        self.0.session.clone().save(draft)
    }
}

fn paths() -> RuntimePaths {
    let mut paths = RuntimePaths::new("/test/tunnel", "/test/client-config").unwrap();
    paths.remote = true;
    paths
}

fn connected() -> (App, Arc<Host>, Arc<Host>, watch::Sender<bool>) {
    let (mut app, local, _) = with_host(Saved::default(), false, vec![]);
    let mut saved = Saved::default();
    saved.ui.tui_mode = TuiMode::Fullscreen;
    let (_, host, release) = with_host(saved, true, vec![]);
    let remote = host.clone();
    app.paths = Some(paths());
    app.thinking = false;
    app.fullscreen = false;
    app.remote_settings = Some(Arc::new(RemoteSettings {
        connection_id: Arc::new(|| Some([1; 32])),
        host: "build-host".into(),
        prepare_model: Arc::new(|_| panic!("unexpected model preparation")),
        open: Arc::new(move || {
            let host = remote.clone();
            Box::pin(async move {
                let mut snapshot = host.open(&paths())?;
                snapshot.session = Arc::new(HostEditor(host));
                snapshot.hardware_probe = Some("local only".into());
                snapshot.theme_paths = vec!["/test/must-not-load".into()];
                Ok(snapshot)
            })
        }),
    }));
    (app, local, host, release)
}

async fn finish_read(app: &mut App, actions: &mpsc::Sender<Action>) {
    assert!(app.settings.is_none() && app.settings_pending());
    tokio::time::timeout(Duration::from_secs(2), async {
        while app.loading_settings.is_some() {
            tokio::task::yield_now().await;
            app.poll_settings(actions);
        }
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn remote_preferences_and_draft_share_one_editor_without_changing_the_client() {
    let (mut app, local, host, release) = connected();
    let (tx, _rx) = mpsc::channel(16);
    app.command("/settings", &tx);
    finish_read(&mut app, &tx).await;
    let view = screen(&mut app, 100).join("\n");
    assert!(view.contains("Remote · build-host"), "{view}");
    assert!(!view.contains("/test/"));
    assert!(modal(&app).hardware_probe.is_none());
    assert_eq!(modal(&app).change_choices(), ["Apply", "Cancel"]);
    assert_eq!(value(&app, Setting::TuiMode), "fullscreen");
    assert_eq!(value(&app, Setting::HideThinking), "false");
    open(&mut app, MainRow::Appearance, &tx);
    let before = modal(&app).draft.appearance.expand_tool_output;
    choose(&mut app, 1, &tx);
    choose(&mut app, 0, &tx);
    choose(&mut app, 0, &tx);
    assert!(!app.thinking && !app.fullscreen);
    press(&mut app, KeyCode::Esc, &tx);
    open(&mut app, MainRow::Save, &tx);
    assert!(modal(&app).pending());
    tokio::task::yield_now().await;
    assert!(host.session.drafts.lock().unwrap().is_empty());
    release.send(true).unwrap();
    tokio::time::timeout(Duration::from_secs(2), async {
        while app.settings.is_some() {
            tokio::task::yield_now().await;
            app.poll_settings(&tx);
        }
    })
    .await
    .unwrap();
    assert_eq!(
        host.writes(),
        [
            recorded("appearance.hide_thinking", "false", "true"),
            recorded("appearance.hide_thinking", "true", "false"),
        ]
    );
    assert_eq!(*host.session.noted_before_save.lock().unwrap(), [2]);
    let drafts = host.session.drafts.lock().unwrap();
    assert_ne!(
        drafts[0].as_ref().unwrap().appearance.expand_tool_output,
        before
    );
    assert!(local.writes().is_empty() && local.session.drafts.lock().unwrap().is_empty());
    assert!(!app.thinking && !app.fullscreen);
}

#[tokio::test]
async fn remote_model_defaults_preserve_the_current_chat_override() {
    for external in [false, true] {
        let (mut app, local, host, release) = connected();
        let mut state = if external {
            let mut state = claude_state(&app);
            on_claude(&mut state);
            state.preferences.effort = Some("low".into());
            state
        } else {
            let mut state = model_state(&app);
            state.preferences.thinking = Some(ReasoningLevel::Low);
            state
        };
        state.display.thinking = "low".into();
        chat_model_update(&mut app, &state, None);
        let (tx, mut rx) = mpsc::channel(16);
        app.command("/settings", &tx);
        finish_read(&mut app, &tx).await;
        open(&mut app, MainRow::ModelThinking, &tx);
        choose(&mut app, 0, &tx);
        let text = screen(&mut app, 100).join("\n");
        assert!(
            text.contains("This chat keeps any explicit choice."),
            "{text}"
        );
        assert!(options(&app)[2].starts_with("high"));
        choose(&mut app, 2, &tx);
        release.send(true).unwrap();
        finish_writes(&mut app, &tx).await;
        assert_eq!(
            host.writes(),
            [(
                Target::Level(state.display.model).path(),
                None,
                Some("high".into())
            )]
        );
        assert!(local.writes().is_empty());
        assert!(
            !std::iter::from_fn(|| rx.try_recv().ok())
                .any(|action| matches!(action, Action::SetChatModels(_)))
        );
    }
}

#[tokio::test]
async fn a_partial_remote_save_preserves_only_the_pending_difference() {
    struct Partial(Draft);

    impl Session for Partial {
        fn validate(&self, _: &Draft) -> Result<(), String> {
            Ok(())
        }

        fn save(self: Arc<Self>, draft: Option<Draft>) -> SaveFuture {
            Box::pin(async move {
                let mut saved = self.0.clone();
                saved.agents = draft.unwrap().agents;
                Ok(crate::settings::Applied {
                    message: "Some remote settings were saved.".into(),
                    profile: None,
                    retry: Some(saved),
                })
            })
        }
    }

    let (mut app, local, _, _) = connected();
    let (tx, _rx) = mpsc::channel(16);
    app.command("/settings", &tx);
    finish_read(&mut app, &tx).await;
    let panel = app.settings.as_mut().unwrap();
    panel.session = Arc::new(Partial(panel.original.clone()));
    panel.draft.agents.permissions = quip_types::AgentPermissions::RESEARCH;
    panel.draft.system_prompt = "pending".into();
    open(&mut app, MainRow::Save, &tx);
    tokio::time::timeout(Duration::from_secs(2), async {
        while modal(&app).pending() {
            tokio::task::yield_now().await;
            app.poll_settings(&tx);
        }
    })
    .await
    .unwrap();
    let panel = modal(&app);
    assert_eq!(
        panel.error.as_deref(),
        Some("Some remote settings were saved.")
    );
    assert_eq!(
        panel.original.agents.permissions,
        quip_types::AgentPermissions::RESEARCH
    );
    let mut expected = panel.original.clone();
    expected.system_prompt = "pending".into();
    assert!(panel.draft == expected && expected != panel.original);
    assert!(local.writes().is_empty() && local.session.drafts.lock().unwrap().is_empty());
}

#[tokio::test]
async fn remote_writes_finish_after_close_and_reopen_reads_the_host_again() {
    let (mut app, local, host, release) = connected();
    let (tx, _rx) = mpsc::channel(16);
    app.command("/appearance", &tx);
    finish_read(&mut app, &tx).await;
    assert!(matches!(modal(&app).mode, Mode::Appearance));
    choose(&mut app, 0, &tx);
    press(&mut app, KeyCode::Esc, &tx);
    open(&mut app, MainRow::Interface, &tx);
    change(&mut app, Setting::TuiMode, &tx);
    press(&mut app, KeyCode::Esc, &tx);
    press(&mut app, KeyCode::Esc, &tx);
    app.command("/settings", &tx);
    assert!(app.loading_settings.is_none() && app.settings.is_none());
    assert!(app.status.contains("Saving remote"));
    release.send(true).unwrap();
    finish_writes(&mut app, &tx).await;
    assert_eq!(
        host.writes(),
        [
            recorded("appearance.hide_thinking", "false", "true"),
            recorded("ui.tui_mode", "fullscreen", "regular"),
        ]
    );
    assert!(app.preference_writes.take_layout().is_none());
    toggle_thinking(&mut app, &tx);
    assert!(host.writes().is_empty() && local.writes().is_empty());
    app.command("/settings", &tx);
    finish_read(&mut app, &tx).await;
    // The fixture still returns the original values.
    assert_eq!(value(&app, Setting::TuiMode), "fullscreen");
    assert_eq!(value(&app, Setting::HideThinking), "false");
}

#[tokio::test]
async fn a_cancelled_or_stale_read_never_opens_over_the_chat_or_falls_back() {
    let (mut app, _, _, _) = connected();
    let (tx, _rx) = mpsc::channel(16);
    app.command("/settings", &tx);
    assert!(app.status.contains("build-host"));
    assert_eq!(app.recipient().1, "settings");
    press(&mut app, KeyCode::Char('a'), &tx);
    app.event(Event::Paste("hidden".into()), &tx);
    press(&mut app, KeyCode::Esc, &tx);
    assert!(app.editor.is_empty());
    assert!(app.loading_settings.is_none());
    tokio::task::yield_now().await;
    app.poll_settings(&tx);
    assert!(app.settings.is_none());
    app.command("/settings", &tx);
    app.switching = true;
    finish_read(&mut app, &tx).await;
    assert!(app.settings.is_none());
    app.switching = false;
    app.remote_settings = Some(Arc::new(RemoteSettings {
        connection_id: Arc::new(|| Some([1; 32])),
        host: "build-host".into(),
        prepare_model: Arc::new(|_| panic!("unexpected model preparation")),
        open: Arc::new(|| Box::pin(async { Err("unreachable".into()) })),
    }));
    app.command("/settings", &tx);
    finish_read(&mut app, &tx).await;
    assert!(app.settings.is_none());
    assert_eq!(app.status, "unreachable");
    app.remote_settings = None;
    app.command("/settings", &tx);
    assert!(app.settings.is_none() && app.loading_settings.is_none());
    assert!(app.status.contains("Remote settings are unavailable"));
}
