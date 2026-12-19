//! `/model`'s install screens on a fullscreen chat: the confirmation of the
//! half-downloaded standard model, its download, the Stop question, its
//! verification and each result, the screen while the service restarts,
//! the footer and `/model` while the job runs in the background, and the
//! notice a service from before model installs leaves. The confirmation on
//! Linux names the quantization, and a disk too full for the download in
//! the warning color. A paused job's screen offers Resume, and the footer
//! says the job is paused.

use super::{Goldens, models::attached};
use crate::{
    app::{
        App,
        models::{
            install::tests::{install_command, job, terminal::enable_download},
            tests::{FIXTURE_BYTES, catalog_model, curated, installed_state},
        },
        tests::chat_model_update,
    },
    network::{Action, ModelJobsUpdate, Update},
    palette::TestPalette,
    settings::{CatalogModelState, CuratedModels, ModelCatalog, ModelSwitch},
};
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use quip_types::{ModelJobId, ModelJobPhase};
use tokio::sync::mpsc;

const SIZES: [(u16, u16); 2] = [(120, 40), (80, 24)];

fn press(app: &mut App, code: KeyCode, actions: &mpsc::Sender<Action>) {
    app.key(KeyEvent::new(code, KeyModifiers::NONE), actions);
}

fn jobs(app: &mut App, update: ModelJobsUpdate, actions: &mpsc::Sender<Action>) {
    app.worker_update(Update::ModelJobs(update), actions);
}

/// `/model` with the standard model half downloaded, and its confirmation
/// open.
fn confirming(actions: &mpsc::Sender<Action>) -> App {
    let mut app = attached(curated(CatalogModelState::Partial("12.3 GB".into())), false);
    app.command("/model", actions);
    press(&mut app, KeyCode::Down, actions);
    press(&mut app, KeyCode::Down, actions);
    press(&mut app, KeyCode::Enter, actions);
    app
}

/// The install sent and the service's job in `phase`.
fn installing(phase: ModelJobPhase, actions: &mpsc::Sender<Action>) -> (App, ModelJobId) {
    let mut app = confirming(actions);
    press(&mut app, KeyCode::Enter, actions);
    let id = ModelJobId::new();
    let command_id = install_command(&app);
    jobs(
        &mut app,
        ModelJobsUpdate::InstallJob(command_id, Box::new(job(id, phase))),
        actions,
    );
    (app, id)
}

#[test]
fn model_install_screens_match_their_goldens() {
    let _palette = TestPalette::Dark.install();
    let mut goldens = Goldens::new();
    for (width, height) in SIZES {
        let (actions, _messages) = mpsc::channel(64);
        let mut app = confirming(&actions);
        goldens.check("model-install-01-confirm", &mut app, width, height);

        let (mut app, id) = installing(ModelJobPhase::Downloading, &actions);
        goldens.check("model-install-02-downloading", &mut app, width, height);
        press(&mut app, KeyCode::Down, &actions);
        press(&mut app, KeyCode::Enter, &actions);
        goldens.check("model-install-03-stop", &mut app, width, height);
        press(&mut app, KeyCode::Esc, &actions);
        jobs(
            &mut app,
            ModelJobsUpdate::Jobs(vec![job(id, ModelJobPhase::Verifying)]),
            &actions,
        );
        goldens.check("model-install-04-verifying", &mut app, width, height);
        jobs(
            &mut app,
            ModelJobsUpdate::Jobs(vec![job(id, ModelJobPhase::Installed)]),
            &actions,
        );
        let state = installed_state(&app);
        chat_model_update(&mut app, &state, None);
        goldens.check("model-install-05-installed", &mut app, width, height);

        let (mut app, id) = installing(ModelJobPhase::Downloading, &actions);
        jobs(
            &mut app,
            ModelJobsUpdate::Jobs(vec![job(id, ModelJobPhase::Failed)]),
            &actions,
        );
        goldens.check("model-install-06-failed", &mut app, width, height);

        let (mut app, id) = installing(ModelJobPhase::Downloading, &actions);
        jobs(
            &mut app,
            ModelJobsUpdate::Jobs(vec![job(id, ModelJobPhase::NeedsTerminal)]),
            &actions,
        );
        let _download = enable_download(&mut app);
        goldens.check("model-install-07-needs-terminal", &mut app, width, height);

        // The service restarts before it takes the install.
        let mut app = confirming(&actions);
        press(&mut app, KeyCode::Enter, &actions);
        jobs(
            &mut app,
            ModelJobsUpdate::Away(Some(
                "The Quip service is restarting; the install starts when it is back.".into(),
            )),
            &actions,
        );
        goldens.check("model-install-08-away", &mut app, width, height);

        // Keep in background: the footer shows the job, and `/model` its
        // row, with no footer segment under the panel.
        let (mut app, _) = installing(ModelJobPhase::Downloading, &actions);
        press(&mut app, KeyCode::Down, &actions);
        press(&mut app, KeyCode::Enter, &actions);
        press(&mut app, KeyCode::Down, &actions);
        press(&mut app, KeyCode::Enter, &actions);
        app.status.clear();
        goldens.check("model-install-09-footer", &mut app, width, height);
        app.command("/model", &actions);
        press(&mut app, KeyCode::Down, &actions);
        press(&mut app, KeyCode::Down, &actions);
        goldens.check("model-install-10-panel-job", &mut app, width, height);

        // A service from before model installs refuses it. The download
        // command it copies waits for the clipboard, so `Copying…` shows.
        let mut app = confirming(&actions);
        press(&mut app, KeyCode::Enter, &actions);
        let command_id = install_command(&app);
        jobs(
            &mut app,
            ModelJobsUpdate::Older {
                state: crate::network::older_service_note(),
                rejected: vec![command_id],
            },
            &actions,
        );
        goldens.check("model-install-11-older", &mut app, width, height);

        // Linux, with too little free disk for the download.
        let mut standard = catalog_model(
            "qwen4-standard",
            "Qwen4 35B A3B Standard (Q3_K_M)",
            CatalogModelState::NotDownloaded,
        );
        standard.install.free_bytes = Some(FIXTURE_BYTES / 2);
        standard.install.quantization = Some("Q3_K_M".into());
        standard.install.destination =
            Some("/home/fixture/.local/share/quip/models/qwen4-standard".into());
        let mut app = attached(
            ModelCatalog::Managed(CuratedModels {
                models: vec![standard],
                switch: ModelSwitch::Settings,
            }),
            false,
        );
        app.command("/model install qwen4-standard", &actions);
        goldens.check("model-install-12-linux-short-disk", &mut app, width, height);

        // A job paused with `quip model pause`: Resume and Done, and once
        // the screen is kept in the background, the footer.
        let (mut app, _) = installing(ModelJobPhase::Paused, &actions);
        goldens.check("model-install-13-paused", &mut app, width, height);
        press(&mut app, KeyCode::Down, &actions);
        press(&mut app, KeyCode::Enter, &actions);
        press(&mut app, KeyCode::Down, &actions);
        press(&mut app, KeyCode::Enter, &actions);
        app.status.clear();
        goldens.check("model-install-14-paused-footer", &mut app, width, height);
    }
    goldens.finish("model-install");
}
