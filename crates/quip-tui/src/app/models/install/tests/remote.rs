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
    // Even an existing snapshot with local command strings cannot be
    // used to copy, download, or manage files from this client.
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
            false,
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
            ModelSwitch::SettingsNextTurn,
            false,
            "default model",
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
    for command in [
        "/model install qwen4-standard",
        "/model remove qwen4-abliterated",
    ] {
        app.command(command, &tx);
        assert!(app.status.contains("remote host"));
        assert!(!app.models.shown() && app.models.installs.pending_open.is_none());
        assert!(!app.model_catalog_reading() && rx.try_recv().is_err());
    }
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
        text.contains("paused") && text.contains("host instructions"),
        "{text}"
    );
    assert!(
        !text.contains("/Users/fixture") && !text.contains("Resume"),
        "{text}"
    );
    press(&mut app, KeyCode::Enter, &tx);
    assert!(!app.models.shown());
    app.model_jobs_update(ModelJobsUpdate::Jobs(vec![job(
        id,
        ModelJobPhase::NeedsTerminal,
    )]));
    let notice = notices(&mut app).join(" ");
    assert!(
        notice.contains("install of qwen4-standard stopped"),
        "{notice}"
    );
    assert!(!notice.contains("quip model download") && !notice.contains("/model install"));
    only_reads(&mut rx);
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
        only_reads(&mut rx);
    }
}
