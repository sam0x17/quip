use super::*;
use crate::app::{
    models::tests::installed_state,
    tests::{chat_model_update, sent_change},
};

fn connected(state: CatalogModelState, switch: ModelSwitch) -> App {
    let mut app = managed_panel(state.clone());
    app.paths = Some(quip_runtime::RuntimePaths {
        state: "/fixture/ssh".into(),
        config: "/fixture/unused".into(),
        remote: true,
        launch: Default::default(),
    });
    let mut catalog = curated_with(state, switch);
    let ModelCatalog::Managed(models) = &mut catalog else {
        unreachable!()
    };
    for model in &mut models.models {
        model.install.destination = None;
    }
    // Even a snapshot with local command strings must use only the
    // remote service for downloads.
    app.set_model_catalog(Some(catalog));
    app
}

fn only_reads(messages: &mut mpsc::Receiver<Action>) {
    while let Ok(action) = messages.try_recv() {
        assert!(matches!(
            action,
            Action::ModelJobs(ModelJobs::Check) | Action::ReadChatModels(_)
        ));
    }
}

fn save() -> KeyEvent {
    key(KeyCode::Char('s'), KeyModifiers::CONTROL)
}

#[test]
fn remote_inventory_gives_host_instructions_without_a_copy_or_install() {
    for (state, switch, older, advice) in [
        (
            CatalogModelState::NotDownloaded,
            ModelSwitch::Settings,
            true,
            "install or verify",
        ),
        (
            CatalogModelState::Partial("12 GB".into()),
            ModelSwitch::Setup,
            true,
            "quip setup",
        ),
        (
            CatalogModelState::Installed,
            ModelSwitch::Setup,
            false,
            "quip setup",
        ),
    ] {
        for confirm in [key(KeyCode::Enter, KeyModifiers::NONE), save()] {
            let mut app = connected(state.clone(), switch.clone());
            if older {
                older_service(&mut app);
            }
            let (tx, mut rx) = mpsc::channel(16);
            app.command("/model standard", &tx);
            let text = flat(&panel_text(&app, 110));
            assert!(
                text.contains("host instructions") && text.contains(advice),
                "{text}"
            );
            assert!(
                !text.contains("copy command") && !text.contains("enter install"),
                "{text}"
            );
            app.key(confirm, &tx);
            assert!(!app.models.shown() && app.settings.is_none());
            let notice = notices(&mut app).join(" ");
            assert!(
                notice.contains("remote host") && notice.contains(advice),
                "{notice}"
            );
            app.send_install_requests(&tx);
            only_reads(&mut rx);
        }
    }
}

#[test]
fn remote_install_and_removal_commands_never_start_a_request() {
    let mut app = connected(CatalogModelState::Unverified, ModelSwitch::Setup);
    let (tx, mut rx) = mpsc::channel(8);
    app.command("/model install qwen4-standard", &tx);
    let review = screen(&app, 110);
    assert!(
        review.contains("Install model") && review.contains("remote host"),
        "{review}"
    );
    assert!(!review.contains("/Users/fixture"));
    only_reads(&mut rx);
    press(&mut app, KeyCode::Esc, &tx);
    app.command("/model remove qwen4-abliterated", &tx);
    assert!(app.status.contains("remote host"));
    assert!(!app.models.shown() && app.models.installs.pending_open.is_none());
    assert!(!app.model_catalog_reading() && rx.try_recv().is_err());
}

#[test]
fn remote_job_progress_does_not_offer_controls_or_local_recovery() {
    let mut app = connected(CatalogModelState::NotDownloaded, ModelSwitch::Settings);
    let (tx, mut rx) = mpsc::channel(16);
    let id = ModelJobId::new();
    app.command("/model standard", &tx);
    app.model_jobs_update(ModelJobsUpdate::Jobs(vec![job(id, ModelJobPhase::Paused)]));
    let text = flat(&panel_text(&app, 110));
    assert!(
        text.contains("paused") && text.contains("show progress"),
        "{text}"
    );
    assert!(
        !text.contains("/Users/fixture") && !text.contains("Resume"),
        "{text}"
    );
    press(&mut app, KeyCode::Enter, &tx);
    let paused = screen(&app, 110);
    assert!(
        paused.contains("Resume") && !paused.contains("/Users/fixture"),
        "{paused}"
    );
    app.model_jobs_update(ModelJobsUpdate::Jobs(vec![job(
        id,
        ModelJobPhase::NeedsTerminal,
    )]));
    let notice = screen(&app, 110);
    assert!(
        notice.contains("install of qwen4-standard stopped"),
        "{notice}"
    );
    assert!(
        !notice.contains("quip model download")
            && !notice.contains("/model install")
            && !notice.contains("Copy download")
            && !notice.contains("Download in this terminal")
    );
    press(&mut app, KeyCode::Enter, &tx);
    assert!(screen(&app, 110).contains("Install model"));
    let commands = sent(&mut rx);
    assert!(commands.copied.is_empty());
    assert!(
        commands
            .jobs
            .iter()
            .all(|job| matches!(job, ModelJobs::Watch(_) | ModelJobs::Check))
    );
}

#[test]
fn remote_save_switches_only_this_chat_even_when_the_model_is_managed() {
    let mut app = connected(CatalogModelState::Installed, ModelSwitch::SettingsNextTurn);
    let state = installed_state(&app);
    chat_model_update(&mut app, &state, None);
    let (tx, mut rx) = mpsc::channel(16);
    app.command("/model", &tx);
    only_reads(&mut rx);
    press(&mut app, KeyCode::Down, &tx);
    assert!(!panel_text(&app, 110).contains("apply + edit default"));
    app.key(save(), &tx);
    assert_eq!(
        sent_change(&mut rx),
        ChatModelChange::Model("qwen4-standard".into())
    );
    assert!(app.models.modal.as_ref().unwrap().pending_default.is_none());
    assert!(app.settings.is_none() && rx.try_recv().is_err());
}

#[test]
fn remote_thinking_save_applies_the_level_without_opening_settings() {
    let mut app = connected(CatalogModelState::Installed, ModelSwitch::Settings);
    let (tx, mut rx) = mpsc::channel(8);
    app.command("/thinking", &tx);
    assert!(!panel_text(&app, 110).contains("/settings"));
    press(&mut app, KeyCode::Down, &tx);
    app.key(save(), &tx);
    assert!(matches!(sent_change(&mut rx), ChatModelChange::Thinking(_)));
    assert!(app.settings.is_none() && app.models.default_refused.is_none());
    assert!(rx.try_recv().is_err());
}

#[test]
fn remote_picker_recovers_an_earlier_install_failure_without_the_host_path() {
    for phase in [ModelJobPhase::Failed, ModelJobPhase::NeedsTerminal] {
        let mut app = connected(
            CatalogModelState::Partial("12 GB".into()),
            ModelSwitch::Settings,
        );
        let (tx, mut rx) = mpsc::channel(16);
        let failure = job(ModelJobId::new(), phase);
        assert!(failure.destination.is_some());
        app.model_jobs_update(ModelJobsUpdate::Jobs(vec![failure]));
        app.command("/model standard", &tx);
        let text = flat(&panel_text(&app, 110));
        assert!(
            text.contains("install failed") && text.contains("quip model jobs"),
            "{text}"
        );
        assert!(!text.contains("/Users/fixture"), "{text}");
        press(&mut app, KeyCode::Enter, &tx);
        let result = screen(&app, 110);
        assert!(
            !result.contains("/Users/fixture") && !result.contains("Copy download"),
            "{result}"
        );
        only_reads(&mut rx);
    }
}

#[test]
fn the_download_shortcut_follows_the_remote_service_and_can_switch_after_verification() {
    let mut app = connected(
        CatalogModelState::NotDownloaded,
        ModelSwitch::SettingsNextTurn,
    );
    let (tx, mut rx) = mpsc::channel(32);
    app.command("/model", &tx);
    press(&mut app, KeyCode::Down, &tx);
    press(&mut app, KeyCode::Down, &tx);
    assert!(panel_text(&app, 110).contains("d to download"));
    only_reads(&mut rx);
    press(&mut app, KeyCode::Char('d'), &tx);
    let commands = sent(&mut rx);
    assert!(commands.copied.is_empty());
    let [ModelJobs::Install(request, None), ModelJobs::Watch(true)] = commands.jobs.as_slice()
    else {
        panic!("{commands:?}")
    };
    assert_eq!(request.model, "qwen4-standard");
    let id = ModelJobId::new();
    update(
        &mut app,
        ModelJobsUpdate::InstallJob(
            request.command_id,
            Box::new(job(id, ModelJobPhase::Downloading)),
        ),
        &tx,
    );
    let progress = screen(&app, 110);
    assert!(
        progress.contains("remote host") && progress.contains('█') && progress.contains("19%"),
        "{progress}"
    );
    update(
        &mut app,
        ModelJobsUpdate::Jobs(vec![job(id, ModelJobPhase::Verifying)]),
        &tx,
    );
    assert!(screen(&app, 110).contains("50%"));
    update(
        &mut app,
        ModelJobsUpdate::Jobs(vec![job(id, ModelJobPhase::Installed)]),
        &tx,
    );
    let state = installed_state(&app);
    chat_model_update(&mut app, &state, None);
    let result = screen(&app, 110);
    assert!(
        result.contains("Switch this chat") && result.contains("installed on the remote host"),
        "{result}"
    );
    assert!(
        !result.contains("Set as default")
            && !result.contains("/Users/fixture")
            && !result.contains("Copy")
    );
    sent(&mut rx);
    press(&mut app, KeyCode::Enter, &tx);
    assert_eq!(
        sent_change(&mut rx),
        ChatModelChange::Model("qwen4-standard".into())
    );
}

#[test]
fn remote_enter_reviews_an_install_and_never_uses_a_local_download() {
    let mut app = connected(CatalogModelState::NotDownloaded, ModelSwitch::Setup);
    let (tx, mut rx) = mpsc::channel(16);
    app.command("/model standard", &tx);
    app.key(save(), &tx);
    assert!(app.models.installs.screen.is_none() && app.models.modal.is_some());
    press(&mut app, KeyCode::Enter, &tx);
    let review = screen(&app, 110);
    assert!(
        review.contains("remote host") && review.contains("62.1 GB"),
        "{review}"
    );
    assert!(!review.contains("quip setup") && !review.contains("/Users/fixture"));
    only_reads(&mut rx);
    press(&mut app, KeyCode::Enter, &tx);
    let request = install_command(&app);
    let commands = sent(&mut rx);
    assert!(commands.copied.is_empty());
    assert!(matches!(
        commands.jobs.as_slice(),
        [ModelJobs::Install(_, None), ModelJobs::Watch(true)]
    ));
    update(
        &mut app,
        ModelJobsUpdate::InstallFailed {
            command_id: request,
            reason: "Run quip model download in /Users/fixture".into(),
        },
        &tx,
    );
    let failure = screen(&app, 110);
    assert!(
        failure.contains("remote host")
            && !failure.contains("quip model download")
            && !failure.contains("/Users/fixture")
    );
}

#[tokio::test]
async fn reconnect_refreshes_an_installed_result_without_an_open_picker() {
    use crate::network::ConnectionView;
    use quip_runtime::daemon_state::DaemonTransition;

    let respond = |app: &mut App, state| {
        assert!(app.model_catalog_reading());
        let (answer, receiver) = tokio::sync::oneshot::channel();
        app.models.catalog.reading = Some(receiver);
        answer
            .send(Some(curated_with(state, ModelSwitch::SettingsNextTurn)))
            .unwrap();
        assert!(app.poll_model_catalog());
    };
    let mut app = connected(
        CatalogModelState::NotDownloaded,
        ModelSwitch::SettingsNextTurn,
    );
    let (tx, mut rx) = mpsc::channel(16);
    app.command("/model install qwen4-standard", &tx);
    respond(&mut app, CatalogModelState::NotDownloaded);
    press(&mut app, KeyCode::Enter, &tx);
    sent(&mut rx);
    let command = install_command(&app);
    update(
        &mut app,
        ModelJobsUpdate::InstallJob(
            command,
            Box::new(job(ModelJobId::new(), ModelJobPhase::Installed)),
        ),
        &tx,
    );
    assert!(app.models.modal.is_none() && app.model_catalog_reading());
    app.update(Update::Connection(Some(ConnectionView {
        transition: DaemonTransition::NoService,
        since_ms: 0,
        draining: false,
        verification: Default::default(),
    })));
    assert!(!app.model_catalog_reading());
    app.update(Update::Connection(None));
    respond(&mut app, CatalogModelState::Installed);
    assert!(screen(&app, 110).contains("Switch this chat"));
}

#[tokio::test]
async fn a_verified_remote_model_prepares_on_the_host_and_switches_only_the_original_chat() {
    use crate::settings::{RemotePreparation, RemoteSettings};
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};
    for outcome in [
        "ready",
        "replaced",
        "different",
        "edited",
        "cancel",
        "failed",
        "expired",
    ] {
        let mut app = connected(CatalogModelState::Installed, ModelSwitch::SettingsNextTurn);
        let (sent, mut calls) = mpsc::channel(4);
        let connected = Arc::new(AtomicBool::new(true));
        let master = connected.clone();
        app.remote_settings = Some(Arc::new(RemoteSettings {
            connection_id: Arc::new(|| Some([1; 32])),
            host: "workstation".into(),
            open: Arc::new(|| panic!("a chat switch must never open the settings editor")),
            prepare_model: Arc::new(move |model| {
                let sent = sent.clone();
                let master = master.clone();
                let task = Box::pin(async move {
                    sent.send(model).await.unwrap();
                    if outcome == "failed" {
                        Err("Engine upgrade refused".into())
                    } else {
                        Ok(())
                    }
                });
                RemotePreparation {
                    task,
                    same_connection: Box::new(move || master.load(Ordering::Relaxed)),
                }
            }),
        }));
        let (tx, mut rx) = mpsc::channel(32);
        app.command("/model standard", &tx);
        only_reads(&mut rx);
        let text = flat(&panel_text(&app, 110));
        assert!(
            text.contains("remote host engine") && text.contains("default stays unchanged"),
            "{text}"
        );
        app.key(save(), &tx);
        assert!(!app.models.install_open() && app.models.modal.is_some());
        press(&mut app, KeyCode::Enter, &tx);
        assert!(screen(&app, 90).contains("Preparing qwen4-standard"));
        press(&mut app, KeyCode::Enter, &tx);
        assert_eq!(calls.recv().await.as_deref(), Some("qwen4-standard"));
        let mut state = installed_state(&app);
        if outcome == "cancel" {
            press(&mut app, KeyCode::Esc, &tx);
        } else if outcome == "different" {
            app.models.reattached(quip_types::SessionId::new());
        } else {
            app.models.reattached(state.session_id);
        }
        app.apply_requested_chat_model(&tx);
        if outcome == "expired" {
            app.models.preparing.as_mut().unwrap().deadline = std::time::Instant::now();
            app.apply_requested_chat_model(&tx);
        }
        only_reads(&mut rx);
        if outcome == "edited" {
            state.preferences.revision += 1;
        }
        chat_model_update(&mut app, &state, None);
        if outcome == "replaced" {
            let occupied = tx.try_reserve_many(tx.max_capacity()).unwrap();
            app.apply_requested_chat_model(&tx);
            assert!(app.models.preparing.is_some() && app.models.unsent.is_none());
            connected.store(false, Ordering::Relaxed);
            drop(occupied);
        }
        app.apply_requested_chat_model(&tx);
        if outcome == "ready" {
            assert_eq!(
                sent_change(&mut rx),
                ChatModelChange::Model("qwen4-standard".into())
            );
        } else if outcome == "failed" {
            assert!(notices(&mut app).join(" ").contains("upgrade refused"));
        } else if outcome == "replaced" {
            assert!(
                notices(&mut app)
                    .join(" ")
                    .contains("SSH connection changed")
            );
        }
        assert!(calls.try_recv().is_err() && rx.try_recv().is_err());
        assert!(!app.models.install_open() && app.settings.is_none());
    }
}
