use super::*;
use crate::{
    app::{
        models::tests::{
            FIXTURE_BYTES, catalog_model, curated_with, flat, managed_panel, notices, older_service,
        },
        tests::{key, panel_text},
    },
    network::Update,
    settings::{CatalogModel, CatalogModelState, CuratedModels, ModelCatalog, ModelSwitch},
};
use quip_types::{ModelFailureKind, ModelJobFailure, ModelJobId, ModelJobProgress};

mod remote;
mod result;
pub(in crate::app) mod terminal;

const NAME: &str = "Qwen4 35B A3B Standard (8-bit)";

/// What the app sent the worker of the model jobs, and the text it copied.
#[derive(Debug, Default, PartialEq)]
struct Sent {
    jobs: Vec<ModelJobs>,
    copied: Vec<String>,
}

fn sent(messages: &mut mpsc::Receiver<Action>) -> Sent {
    let mut sent = Sent::default();
    while let Ok(action) = messages.try_recv() {
        match action {
            Action::ModelJobs(request) => sent.jobs.push(request),
            Action::CopyText(text) => sent.copied.push(text),
            _ => {}
        }
    }
    sent
}

fn press(app: &mut App, code: KeyCode, actions: &mpsc::Sender<Action>) {
    app.key(key(code, KeyModifiers::NONE), actions);
}

fn screen(app: &App, width: u16) -> String {
    app.install_rows(width, 40)
        .expect("an install screen")
        .iter()
        .map(ToString::to_string)
        .collect::<Vec<_>>()
        .join("\n")
}

/// The fixture's standard-model job in `phase`, as the service reports it.
pub(in crate::app) fn job(id: ModelJobId, phase: ModelJobPhase) -> ModelJob {
    let (present, verified, rate, eta) = match phase {
        ModelJobPhase::Downloading => (12_300_000_000, 0, 85_200_000, Some(590)),
        ModelJobPhase::Verifying => (FIXTURE_BYTES, FIXTURE_BYTES / 2, 1_900_000_000, Some(16)),
        ModelJobPhase::Installed => (FIXTURE_BYTES, FIXTURE_BYTES, 0, Some(0)),
        ModelJobPhase::Cancelled
        | ModelJobPhase::Failed
        | ModelJobPhase::NeedsTerminal
        | ModelJobPhase::Paused => (12_300_000_000, 0, 0, None),
        _ => (0, 0, 0, None),
    };
    let message = match phase {
        ModelJobPhase::Queued => {
            "Waiting for qwen4-abliterated to finish; one model downloads at a time.".into()
        }
        ModelJobPhase::Checking => format!("Checking {NAME}'s files and the free disk space."),
        ModelJobPhase::Downloading => format!("Downloading {NAME} from Hugging Face."),
        ModelJobPhase::Verifying => {
            format!("Verifying {NAME}'s files against their pinned SHA-256.")
        }
        ModelJobPhase::Installed => {
            format!("{NAME} is installed in /Users/fixture/.quip/models/qwen4-standard.")
        }
        ModelJobPhase::Cancelled => format!(
            "Cancelled. 12.3 GB of {NAME} is kept in /Users/fixture/.quip/models/qwen4-standard."
        ),
        ModelJobPhase::Paused => format!(
            "Paused. 12.3 GB of {NAME} is kept in /Users/fixture/.quip/models/qwen4-standard."
        ),
        ModelJobPhase::NeedsTerminal => "Hugging Face did not answer (connection timed out). \
                                         The Quip service downloads models from Hugging Face only."
            .into(),
        _ => format!(
            "The disk holding /Users/fixture/.quip/models filled up while {NAME} downloaded (1.2 GB free)."
        ),
    };
    let (next_step, failure) = match phase {
        ModelJobPhase::Failed => (
            Some(
                "Free space there and run quip model install qwen4-standard again; the files \
                 already downloaded are kept."
                    .into(),
            ),
            Some(ModelJobFailure {
                kind: ModelFailureKind::DiskSpace,
                resumable: true,
                needed_bytes: None,
                free_bytes: Some(1_200_000_000),
            }),
        ),
        ModelJobPhase::NeedsTerminal => (
            Some("Download in this terminal with quip model download qwen4-standard.".into()),
            Some(ModelJobFailure {
                kind: ModelFailureKind::Source,
                resumable: true,
                needed_bytes: None,
                free_bytes: None,
            }),
        ),
        ModelJobPhase::Paused => (
            Some(
                "quip model resume qwen4-standard continues it from the files already \
                 downloaded; quip model cancel qwen4-standard ends it."
                    .into(),
            ),
            None,
        ),
        _ => (None, None),
    };
    ModelJob {
        id,
        model: "qwen4-standard".into(),
        name: NAME.into(),
        phase,
        message,
        next_step,
        failure,
        progress: ModelJobProgress {
            total_bytes: FIXTURE_BYTES,
            present_bytes: present,
            verified_bytes: verified,
            total_files: 9,
            verified_files: 0,
            bytes_per_second: rate,
            eta_seconds: eta,
        },
        destination: Some("/Users/fixture/.quip/models/qwen4-standard".into()),
        created_at: 1,
        updated_at: 1,
    }
}

/// `rows` appear in `text` one after another, trailing blanks aside.
fn assert_rows(text: &str, rows: &[&str]) {
    let lines: Vec<&str> = text.lines().map(str::trim_end).collect();
    assert!(
        lines.windows(rows.len()).any(|window| window == rows),
        "missing {rows:?} in\n{text}"
    );
}

fn update(app: &mut App, update: ModelJobsUpdate, actions: &mpsc::Sender<Action>) {
    app.worker_update(Update::ModelJobs(update), actions);
}

/// `/model` on the managed engine with the standard model in `standard`,
/// its Available row highlighted.
fn on_available(
    standard: CatalogModelState,
) -> (App, mpsc::Sender<Action>, mpsc::Receiver<Action>) {
    let mut app = managed_panel(standard);
    let (actions, messages) = mpsc::channel(16);
    app.command("/model", &actions);
    press(&mut app, KeyCode::Down, &actions);
    press(&mut app, KeyCode::Down, &actions);
    assert!(panel_text(&app, 110).contains("→   Qwen4 35B A3B Standard (8-bit)"));
    (app, actions, messages)
}

/// The single unanswered install in a synthetic app, visible or hidden.
pub(in crate::app) fn install_command(app: &App) -> CommandId {
    let installs = &app.models.installs;
    installs
        .screen
        .as_ref()
        .and_then(|screen| screen.request.as_ref())
        .or_else(|| installs.waiting.first())
        .expect("an unanswered install")
        .command_id
}

/// The confirmation's Install chosen: the request sent, and the job the
/// service answers with `phase`.
fn installing(
    phase: ModelJobPhase,
) -> (
    App,
    mpsc::Sender<Action>,
    mpsc::Receiver<Action>,
    ModelJobId,
) {
    let (mut app, actions, mut messages) =
        on_available(CatalogModelState::Partial("12.3 GB".into()));
    press(&mut app, KeyCode::Enter, &actions);
    press(&mut app, KeyCode::Enter, &actions);
    sent(&mut messages);
    let id = ModelJobId::new();
    let command_id = install_command(&app);
    update(
        &mut app,
        ModelJobsUpdate::InstallJob(command_id, Box::new(job(id, phase))),
        &actions,
    );
    (app, actions, messages, id)
}

#[test]
fn installation_requires_the_active_confirmation_and_preserves_slash_labels() {
    let (mut app, actions, mut messages) = on_available(CatalogModelState::NotDownloaded);
    app.set_keymap(Keymap::test_bindings(&[
        (TuiSelectConfirm, "f1"),
        (TuiSelectDown, "f2"),
        (TuiSelectCancel, "/"),
    ]));
    assert!(panel_text(&app, 130).contains("/ cancel"));
    press(&mut app, KeyCode::Enter, &actions);
    assert!(app.models.installs.screen.is_none());
    press(&mut app, KeyCode::F(1), &actions);
    let _ = sent(&mut messages);
    for code in [KeyCode::Enter, KeyCode::Esc, KeyCode::Down] {
        press(&mut app, code, &actions);
        assert!(screen(&app, 110).contains(" ▸ Install"));
        assert_eq!(sent(&mut messages), Sent::default());
    }
    assert!(screen(&app, 110).contains("up/f2 navigate  f1 select  / close"));
    press(&mut app, KeyCode::F(2), &actions);
    assert!(screen(&app, 110).contains(" ▸ Back"));
    press(&mut app, KeyCode::Char('/'), &actions);
    assert!(app.models.installs.screen.is_none());
    assert_eq!(sent(&mut messages), Sent::default());
}

#[test]
fn only_the_explicit_download_key_starts_a_job_from_the_list() {
    let (mut app, tx, mut rx) = on_available(CatalogModelState::NotDownloaded);
    assert!(panel_text(&app, 110).contains("d to download"));
    let mut repeated = key(KeyCode::Char('d'), KeyModifiers::NONE);
    repeated.kind = crossterm::event::KeyEventKind::Repeat;
    app.key(repeated, &tx);
    assert!(app.models.installs.screen.is_none());
    app.set_keymap(Keymap::test_bindings(&[(AppModelsDownload, "f5")]));
    assert!(panel_text(&app, 110).contains("f5 to download"));
    press(&mut app, KeyCode::F(5), &tx);
    let commands = sent(&mut rx);
    assert!(
        matches!(commands.jobs.as_slice(), [ModelJobs::Install(request, None), ModelJobs::Watch(true)] if request.model == "qwen4-standard")
    );
    let id = install_command(&app);
    press(&mut app, KeyCode::Esc, &tx);
    press(&mut app, KeyCode::F(5), &tx);
    assert_eq!(id, install_command(&app));
    assert!(
        sent(&mut rx)
            .jobs
            .iter()
            .all(|job| matches!(job, ModelJobs::Watch(_)))
    );
}

#[test]
fn typing_a_model_name_with_d_keeps_searching_and_enter_still_reviews() {
    let mut app = managed_panel(CatalogModelState::NotDownloaded);
    let (tx, mut rx) = mpsc::channel(16);
    app.command("/model", &tx);
    for c in "standard".chars() {
        press(&mut app, KeyCode::Char(c), &tx);
    }
    assert_eq!(app.models.modal.as_ref().unwrap().search.text(), "standard");
    assert!(!panel_text(&app, 110).contains("d to download"));
    assert!(app.models.installs.screen.is_none());
    press(&mut app, KeyCode::Enter, &tx);
    assert!(screen(&app, 110).contains("Install model"));
    assert!(sent(&mut rx).jobs.is_empty());
}

#[test]
fn a_settings_download_ignores_old_success_and_clears_a_refused_request() {
    let mut app = managed_panel(CatalogModelState::Installed);
    app.settings = Some(crate::app::settings::test_modal());
    let (tx, _rx) = mpsc::channel(16);
    app.download_settings_model("qwen4-standard", &tx);
    let request = install_command(&app);
    app.model_jobs_update(ModelJobsUpdate::Jobs(vec![job(
        ModelJobId::new(),
        ModelJobPhase::Installed,
    )]));
    assert!(!app.refresh_settings_download());
    assert!(
        app.settings
            .as_ref()
            .unwrap()
            .downloading
            .contains_key("qwen4-standard")
    );
    app.model_jobs_update(ModelJobsUpdate::InstallFailed {
        command_id: request,
        reason: "unavailable".into(),
    });
    assert!(app.settings.as_ref().unwrap().downloading.is_empty());
    press(&mut app, KeyCode::Esc, &tx);
    assert!(app.settings.is_some() && app.models.installs.screen.is_none());
}

#[test]
fn background_settings_downloads_unlock_only_the_matching_models() {
    use crate::app::settings::{Modal, managed_source};
    let paths = quip_runtime::RuntimePaths::new("/fixture/state", "/fixture/config").unwrap();
    let mut snapshot = managed_source().open(&paths).unwrap();
    for model in &mut snapshot.models {
        model.installed = false;
    }
    let mut modal = Modal::from_snapshot(snapshot, &paths, None).unwrap();
    modal.open_model("qwen4-standard");
    let mut app = managed_panel(CatalogModelState::NotDownloaded);
    app.settings = Some(modal);
    let (tx, _rx) = mpsc::channel(32);
    app.download_settings_model("qwen4-standard", &tx);
    let first = install_command(&app);
    press(&mut app, KeyCode::Esc, &tx);
    app.download_settings_model("qwen4-abliterated", &tx);
    let second = install_command(&app);
    let a = ModelJobId::new();
    let b = ModelJobId::new();
    let other = |phase| ModelJob {
        model: "qwen4-abliterated".into(),
        ..job(b, phase)
    };
    app.model_jobs_update(ModelJobsUpdate::InstallJob(
        second,
        Box::new(other(ModelJobPhase::Queued)),
    ));
    app.model_jobs_update(ModelJobsUpdate::InstallJob(
        first,
        Box::new(job(a, ModelJobPhase::Verifying)),
    ));
    assert_eq!(app.settings.as_ref().unwrap().downloading.len(), 2);
    app.model_jobs_update(ModelJobsUpdate::Jobs(vec![
        other(ModelJobPhase::Downloading),
        job(a, ModelJobPhase::Installed),
    ]));
    let pending = &app.settings.as_ref().unwrap().downloading;
    assert_eq!(pending.len(), 1);
    assert!(pending.contains_key("qwen4-abliterated"));
    press(&mut app, KeyCode::Esc, &tx);
    let choices = |app: &mut App| {
        app.settings
            .as_mut()
            .unwrap()
            .rows(120, 40, Default::default(), Default::default())
            .0
            .iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>()
            .join("\n")
    };
    assert!(!choices(&mut app).contains("d to download"));
    press(&mut app, KeyCode::Up, &tx);
    assert!(choices(&mut app).contains("d to download"));
    app.model_jobs_update(ModelJobsUpdate::Jobs(vec![other(ModelJobPhase::Installed)]));
    assert!(app.settings.as_ref().unwrap().downloading.is_empty());
    assert!(!choices(&mut app).contains("d to download"));
}

#[test]
fn an_install_from_settings_never_offers_an_unreviewed_retry_or_command() {
    for phase in [
        ModelJobPhase::NeedsTerminal,
        ModelJobPhase::Failed,
        ModelJobPhase::Cancelled,
    ] {
        let mut app = managed_panel(CatalogModelState::NotDownloaded);
        app.settings = Some(crate::app::settings::test_modal());
        let (tx, mut rx) = mpsc::channel(16);
        app.download_settings_model("qwen4-standard", &tx);
        let request = install_command(&app);
        // A delayed result must stay bound to its origin, even after a
        // disconnect or another UI transition replaces the parent draft.
        app.settings = None;
        app.model_jobs_update(ModelJobsUpdate::InstallJob(
            request,
            Box::new(job(ModelJobId::new(), phase)),
        ));
        let result = screen(&app, 110);
        assert!(
            !result.contains("Copy download")
                && !result.contains("Download in this terminal")
                && !result.contains("Try again")
                && !result.contains("Install again"),
            "{result}"
        );
        let controls = app
            .models
            .installs
            .screen
            .as_ref()
            .unwrap()
            .choices(app.install_result());
        assert_eq!(controls, [Choice::Done]);
        sent(&mut rx);
        press(&mut app, KeyCode::Enter, &tx);
        let commands = sent(&mut rx);
        assert!(
            commands.copied.is_empty()
                && !commands
                    .jobs
                    .iter()
                    .any(|job| matches!(job, ModelJobs::Install(..)))
        );
    }
}

/// Enter on an Available row opens "Install model" with what installing
/// it takes; Back and Esc return to `/model`, and Install asks the service
/// for a job and follows it.
#[test]
fn enter_on_an_available_row_opens_the_install_confirmation() {
    let (mut app, actions, mut messages) =
        on_available(CatalogModelState::Partial("12.3 GB".into()));
    press(&mut app, KeyCode::Enter, &actions);
    let text = screen(&app, 110);
    for row in [
        " Install model",
        " Qwen4 35B A3B Standard (8-bit)",
        " ID            qwen4-standard",
        " Repository    fixture-models/qwen4-standard-8bit",
        " Commit        0123456789abcdef0123456789abcdef01234567",
        " Download      49.8 GB (12.3 GB of 62.1 GB already here)",
        " Free disk     762.6 GB after the install, in /Users/fixture/.quip/models/qwen4-standard",
        " License       Apache-2.0",
        " ▸ Install",
        "   Back",
        " ↑↓ navigate  enter select  esc close",
    ] {
        assert!(
            text.lines().any(|line| line.trim_end() == row),
            "missing {row:?} in\n{text}"
        );
    }
    assert!(!text.contains("Quantization"), "{text}");
    assert!(
        flat(&text).contains(
            "The Quip service downloads it from Hugging Face, verifies every file against its \
             pinned SHA-256 and keeps going when this terminal closes."
        ),
        "{text}"
    );
    assert_eq!(sent(&mut messages), Sent::default());

    // Back returns to `/model`, as Esc does.
    press(&mut app, KeyCode::Down, &actions);
    press(&mut app, KeyCode::Enter, &actions);
    assert!(app.install_rows(110, 40).is_none());
    assert!(panel_text(&app, 110).contains("→   Qwen4 35B A3B Standard (8-bit)"));
    press(&mut app, KeyCode::Enter, &actions);
    press(&mut app, KeyCode::Esc, &actions);
    assert!(app.install_rows(110, 40).is_none());
    assert!(app.models.modal.is_some());
    assert_eq!(sent(&mut messages), Sent::default());

    // Install sends the request and shows that it waits for the service.
    press(&mut app, KeyCode::Enter, &actions);
    press(&mut app, KeyCode::Enter, &actions);
    let jobs = sent(&mut messages).jobs;
    let [ModelJobs::Install(request, None), ModelJobs::Watch(true)] = jobs.as_slice() else {
        panic!("{jobs:?}");
    };
    assert_eq!(request.model, "qwen4-standard");
    let text = screen(&app, 110);
    assert!(text.contains(" Installing model"), "{text}");
    assert!(
        text.contains(" Asking the Quip service to install Qwen4 35B A3B Standard (8-bit)."),
        "{text}"
    );
    assert!(
        text.ends_with(" ↑↓ navigate  enter select  esc close\n"),
        "{text:?}"
    );
}

/// The confirmation names the disk space a download lacks, the license
/// when the catalog has one, and on Linux the one quantization offered; a
/// model whose files are all here needs no download.
#[test]
fn the_confirmation_says_what_the_install_takes() {
    let mut standard = catalog_model("qwen4-standard", NAME, CatalogModelState::NotDownloaded);
    standard.install.free_bytes = Some(30_000_000_000);
    standard.install.quantization = Some("Q3_K_M".into());
    let confirm = |model: &CatalogModel| {
        let mut app = managed_panel(CatalogModelState::NotDownloaded);
        app.set_model_catalog(Some(ModelCatalog::Managed(CuratedModels {
            models: vec![model.clone()],
            switch: ModelSwitch::Setup,
        })));
        let (actions, _messages) = mpsc::channel(16);
        app.command("/model install qwen4-standard", &actions);
        screen(&app, 110)
    };
    let mut unlicensed = standard.clone();
    unlicensed.install.license = None;
    let text = confirm(&unlicensed);
    assert!(text.contains(" Download      62.1 GB"), "{text}");
    assert!(!text.contains("License"), "{text}");
    let text = confirm(&standard);
    for row in [
        " Download      62.1 GB",
        " License       Apache-2.0",
        " Quantization  Q3_K_M, the one Quip offers on this platform",
    ] {
        assert!(
            text.lines().any(|line| line.trim_end() == row),
            "missing {row:?} in\n{text}"
        );
    }
    assert!(
        flat(&text).contains(
            "Free disk needs 34.2 GB more free in /Users/fixture/.quip/models/qwen4-standard, with \
             the 2.1 GB the Quip service keeps free"
        ),
        "{text}"
    );

    let (mut app, actions, _messages) = on_available(CatalogModelState::Unverified);
    press(&mut app, KeyCode::Enter, &actions);
    let text = screen(&app, 110);
    assert!(
        text.contains(" Download      nothing: every file is here and needs only verifying"),
        "{text}"
    );
    let (mut app, actions, _messages) = on_available(CatalogModelState::Unknown("denied".into()));
    press(&mut app, KeyCode::Enter, &actions);
    let text = screen(&app, 110);
    assert!(
        text.contains(" Download      up to 62.1 GB; the files already here could not be checked"),
        "{text}"
    );
}

/// The progress screen shows the job's message, a 40-cell bar and the
/// bytes, rate and ETA, then "Verifying model", and the result once the
/// job ends; reads go back to their slow pace.
#[test]
fn the_progress_screen_follows_the_job_to_its_result() {
    let (mut app, actions, mut messages, id) = installing(ModelJobPhase::Downloading);
    let text = screen(&app, 110);
    let rows: Vec<&str> = text.lines().collect();
    assert_eq!(rows[1], " Downloading model");
    assert_eq!(
        rows[3],
        " Downloading Qwen4 35B A3B Standard (8-bit) from Hugging Face."
    );
    assert_eq!(rows[4], format!(" {}{} 19%", "█".repeat(7), "░".repeat(33)));
    assert_eq!(rows[5], " 12.3 GB of 62.1 GB · 85.2 MB/s · ETA 9m 50s");
    assert!(
        text.ends_with(" ↑↓ navigate  enter select  esc close\n"),
        "{text:?}"
    );
    let bar = &app.install_rows(110, 40).unwrap()[4];
    assert_eq!(bar.spans[1].style, role("accent"));
    assert_eq!(bar.spans[2].style, role("dim"));
    assert_eq!(bar.spans[3].style, role("muted"));
    // A narrow terminal gets a shorter bar.
    let narrow = screen(&app, 30);
    assert!(
        narrow.contains(&format!(" {}{} 19%", "█".repeat(4), "░".repeat(19))),
        "{narrow}"
    );

    update(
        &mut app,
        ModelJobsUpdate::Jobs(vec![job(id, ModelJobPhase::Verifying)]),
        &actions,
    );
    let text = screen(&app, 110);
    assert!(text.contains(" Verifying model"), "{text}");
    assert!(
        text.contains(" Verifying Qwen4 35B A3B Standard (8-bit)'s files"),
        "{text}"
    );
    assert!(
        text.contains(&format!(" {}{} 50%", "█".repeat(20), "░".repeat(20))),
        "{text}"
    );
    assert!(text.contains(" 31.0 GB of 62.1 GB verified"), "{text}");
    assert_eq!(sent(&mut messages), Sent::default());

    update(
        &mut app,
        ModelJobsUpdate::Jobs(vec![job(id, ModelJobPhase::Installed)]),
        &actions,
    );
    let text = screen(&app, 110);
    for row in [
        " Model installed",
        " Qwen4 35B A3B Standard (8-bit) is installed in /Users/fixture/.quip/models/qwen4-standard.",
        " ▸ Set as default",
        "   Done",
        " ↑↓ navigate  enter select  esc close",
    ] {
        assert!(
            text.lines().any(|line| line.trim_end() == row),
            "missing {row:?} in\n{text}"
        );
    }
    assert!(
        flat(&text).contains(
            "Set as default opens /settings. Select this model and save. Once the engine lists \
             it, chats without their own model use it on the next turn."
        ),
        "{text}"
    );
    assert!(!text.contains("Measure capacity"), "{text}");
    // No progress shows, so the worker reads slowly again.
    assert_eq!(
        sent(&mut messages),
        Sent {
            jobs: vec![ModelJobs::Watch(false)],
            copied: Vec::new(),
        }
    );
    // Done returns to `/model`.
    press(&mut app, KeyCode::Down, &actions);
    press(&mut app, KeyCode::Enter, &actions);
    assert!(app.install_rows(110, 40).is_none());
    assert!(app.models.modal.is_some());
}

/// Set as default opens `/settings` with the new model selected. The user
/// must still save the change.
#[tokio::test]
async fn set_as_default_opens_settings_on_the_model() {
    let (mut app, actions, _messages, id) = installing(ModelJobPhase::Downloading);
    update(
        &mut app,
        ModelJobsUpdate::Jobs(vec![job(id, ModelJobPhase::Installed)]),
        &actions,
    );
    app.paths =
        Some(quip_runtime::RuntimePaths::new("/quip-test/state", "/quip-test/config").unwrap());
    app.settings_source = Some(crate::app::settings::managed_source());
    assert!(screen(&app, 110).contains(" ▸ Set as default"));
    press(&mut app, KeyCode::Enter, &actions);
    assert!(app.install_rows(110, 40).is_none());
    assert!(app.models.modal.is_none());
    let modal = app.settings.as_mut().expect("/settings opens");
    let (rows, _) = modal.rows(100, 40, Default::default(), Default::default());
    let text: Vec<_> = rows.iter().map(ToString::to_string).collect();
    assert!(
        text.iter()
            .any(|row| row.trim() == "Default model for chats without a selection"),
        "{text:#?}"
    );
    let selected: Vec<_> = text.iter().filter(|row| row.contains('▸')).collect();
    assert_eq!(selected.len(), 1, "{text:#?}");
    assert!(
        selected[0].starts_with(" ▸ Qwen4 35B A3B Standard"),
        "{text:#?}"
    );

    // Without the settings, the screen stays and the status says why.
    let (mut app, actions, _messages, id) = installing(ModelJobPhase::Downloading);
    update(
        &mut app,
        ModelJobsUpdate::Jobs(vec![job(id, ModelJobPhase::Installed)]),
        &actions,
    );
    assert!(screen(&app, 110).contains(" ▸ Set as default"));
    press(&mut app, KeyCode::Enter, &actions);
    assert!(app.install_rows(110, 40).is_some());
    assert_eq!(app.status, "Global settings are unavailable.");
}

pub(in crate::app) fn report_target(app: &mut App, target: Option<&str>) {
    app.update(Update::Capacity {
        status: Ok(Box::new(
            serde_json::from_value(serde_json::json!({
                "backend": "omlx",
                "probe_model": target,
            }))
            .unwrap(),
        )),
        generation: None,
        requested: false,
    });
}

#[test]
fn installing_the_saved_default_does_not_offer_a_probe_for_another_or_unknown_model() {
    for target in [Some("qwen4-abliterated"), None] {
        let (mut app, actions, mut messages, id) = installing(ModelJobPhase::Downloading);
        let mut standard = catalog_model("qwen4-standard", NAME, CatalogModelState::Installed);
        standard.install.configured = true;
        app.set_model_catalog(Some(ModelCatalog::Managed(CuratedModels {
            models: vec![standard],
            switch: ModelSwitch::SettingsNextTurn,
        })));
        report_target(&mut app, target);
        update(
            &mut app,
            ModelJobsUpdate::Jobs(vec![job(id, ModelJobPhase::Installed)]),
            &actions,
        );
        let text = screen(&app, 110);
        assert!(
            !text.contains("Measure capacity") && !text.contains("Set as default"),
            "{text}"
        );
        assert!(
            text.contains(if target.is_some() {
                "quip restart"
            } else {
                "/probe"
            }),
            "{text}"
        );
        sent(&mut messages);
        press(&mut app, KeyCode::Enter, &actions);
        assert!(app.probe.modal.is_none() && messages.try_recv().is_err());
    }
}

/// The model the settings already run offers Measure capacity, which
/// opens the probe's plan; without a managed engine the result copies the
/// setup command instead.
#[test]
fn the_result_offers_what_applies_to_the_model() {
    let mut standard = catalog_model("qwen4-standard", NAME, CatalogModelState::NotDownloaded);
    standard.install.configured = true;
    let mut app = managed_panel(CatalogModelState::NotDownloaded);
    report_target(&mut app, Some("qwen4-standard"));
    app.set_model_catalog(Some(ModelCatalog::Managed(CuratedModels {
        models: vec![standard],
        switch: ModelSwitch::SettingsNextTurn,
    })));
    let (actions, mut messages) = mpsc::channel(16);
    app.command("/model install qwen4-standard", &actions);
    press(&mut app, KeyCode::Enter, &actions);
    let id = ModelJobId::new();
    let command_id = install_command(&app);
    update(
        &mut app,
        ModelJobsUpdate::InstallJob(command_id, Box::new(job(id, ModelJobPhase::Installed))),
        &actions,
    );
    let text = screen(&app, 110);
    assert_rows(&text, &[" ▸ Measure capacity", "", "   Done"]);
    assert!(!text.contains("Set as default"), "{text}");
    assert!(flat(&text).contains("This is the default model."), "{text}");
    sent(&mut messages);
    press(&mut app, KeyCode::Enter, &actions);
    assert!(app.install_rows(110, 40).is_none());
    assert!(app.models.modal.is_none());
    assert!(matches!(
        messages.try_recv(),
        Ok(Action::Capacity(quip_types::CapacityCommand::Status))
    ));
    press(&mut app, KeyCode::Enter, &actions);
    assert!(matches!(messages.try_recv(),
        Ok(Action::Capacity(quip_types::CapacityCommand::ProbeModel { model, .. })) if model == "qwen4-standard"
    ));

    let mut app = managed_panel(CatalogModelState::NotDownloaded);
    app.set_model_catalog(Some(curated_with(
        CatalogModelState::NotDownloaded,
        ModelSwitch::Setup,
    )));
    app.command("/model install qwen4-standard", &actions);
    press(&mut app, KeyCode::Enter, &actions);
    let command_id = install_command(&app);
    update(
        &mut app,
        ModelJobsUpdate::InstallJob(command_id, Box::new(job(id, ModelJobPhase::Installed))),
        &actions,
    );
    let text = screen(&app, 110);
    assert_rows(&text, &[" ▸ Copy setup command", "", "   Done"]);
    sent(&mut messages);
    press(&mut app, KeyCode::Enter, &actions);
    assert_eq!(
        sent(&mut messages).copied,
        ["quip setup --model qwen4-standard"]
    );
    assert!(app.install_rows(110, 40).is_none());
    assert!(flat(&notices(&mut app).join("\n")).contains(
        "Run `quip setup --model qwen4-standard` in a terminal to set up Quip's managed \
             engine with Qwen4 35B A3B Standard (8-bit)."
    ));
}

fn choose_stop(app: &mut App, actions: &mpsc::Sender<Action>) {
    press(app, KeyCode::Down, actions);
    assert!(screen(app, 110).contains(" ▸ Stop"));
    press(app, KeyCode::Enter, actions);
}

#[test]
fn escape_closes_only_job_progress_and_the_job_can_reopen() {
    use crate::app::tests::running;

    for phase in [
        ModelJobPhase::Queued,
        ModelJobPhase::Checking,
        ModelJobPhase::Downloading,
        ModelJobPhase::Verifying,
        ModelJobPhase::Paused,
    ] {
        let (mut app, actions, mut messages, id) = installing(phase);
        app.run = Some(running(&app));
        let before = screen(&app, 110);
        sent(&mut messages);
        press(&mut app, KeyCode::Esc, &actions);
        assert!(app.models.installs.screen.is_none());
        assert!(app.models.modal.is_some());
        assert!(matches!(
            messages.try_recv(),
            Ok(Action::ModelJobs(ModelJobs::Watch(false)))
        ));
        assert!(messages.try_recv().is_err());
        press(&mut app, KeyCode::Enter, &actions);
        assert_eq!(screen(&app, 110), before);
        let current = app
            .models
            .installs
            .screen
            .as_ref()
            .unwrap()
            .job
            .as_ref()
            .unwrap();
        assert_eq!((current.id, current.phase), (id, phase));
        assert!(matches!(
            messages.try_recv(),
            Ok(Action::ModelJobs(ModelJobs::Watch(true)))
        ));
        press(&mut app, KeyCode::Esc, &actions);
        assert!(matches!(
            messages.try_recv(),
            Ok(Action::ModelJobs(ModelJobs::Watch(false)))
        ));
        press(&mut app, KeyCode::Esc, &actions);
        assert!(app.models.modal.is_none());
        assert!(messages.try_recv().is_err());
        press(&mut app, KeyCode::Esc, &actions);
        assert!(matches!(messages.try_recv(), Ok(Action::Pause(_))));
    }
}

#[test]
fn closing_before_the_job_receipt_reopens_the_same_request() {
    let (mut app, actions, mut messages) = on_available(CatalogModelState::NotDownloaded);
    press(&mut app, KeyCode::Enter, &actions);
    press(&mut app, KeyCode::Enter, &actions);
    let jobs = sent(&mut messages).jobs;
    let ModelJobs::Install(request, None) = &jobs[0] else {
        panic!("{jobs:?}");
    };
    for close in [KeyCode::Esc, KeyCode::Enter] {
        press(&mut app, close, &actions);
        assert!(app.models.installs.screen.is_none());
        assert!(app.models.modal.is_some());
        press(&mut app, KeyCode::Enter, &actions);
        assert!(screen(&app, 110).contains("Asking the Quip service to install"));
        assert_eq!(
            sent(&mut messages).jobs,
            [ModelJobs::Watch(false), ModelJobs::Watch(true)]
        );
    }
    choose_stop(&mut app, &actions);
    press(&mut app, KeyCode::Up, &actions);
    press(&mut app, KeyCode::Enter, &actions);
    assert_eq!(
        sent(&mut messages).jobs,
        [ModelJobs::Forget(request.clone()), ModelJobs::Watch(false)]
    );
}

fn install_tick(app: &mut App, actions: &mpsc::Sender<Action>) {
    use crate::app::frame_trace::Frames;
    app.draw_tick(actions, &mut Frames::new(None), false, |_, _, _| Ok(()))
        .unwrap();
}

#[test]
fn a_hidden_install_survives_a_full_worker_queue_and_silent_drain() {
    let (mut app, initial, _messages) = on_available(CatalogModelState::NotDownloaded);
    press(&mut app, KeyCode::Enter, &initial);
    let (tx, mut rx) = mpsc::channel(1);
    assert!(tx.try_send(Action::CapacityCheck).is_ok());
    press(&mut app, KeyCode::Enter, &tx);
    press(&mut app, KeyCode::Esc, &tx);
    let request = app.models.installs.waiting[0].clone();
    for _ in 0..4 {
        press(&mut app, KeyCode::Enter, &tx);
        press(&mut app, KeyCode::Esc, &tx);
        install_tick(&mut app, &tx);
    }
    assert_eq!(app.models.installs.outbox.len(), 1);
    assert!(app.ticking());
    assert!(matches!(rx.try_recv(), Ok(Action::CapacityCheck)));
    install_tick(&mut app, &tx);
    assert_eq!(sent(&mut rx).jobs, [ModelJobs::Install(request, None)]);
    install_tick(&mut app, &tx);
    assert!(
        rx.try_recv().is_err(),
        "no duplicate install or stale Watch"
    );
    assert!(!app.ticking());
    let command_id = install_command(&app);
    update(
        &mut app,
        ModelJobsUpdate::InstallJob(
            command_id,
            Box::new(job(ModelJobId::new(), ModelJobPhase::Queued)),
        ),
        &tx,
    );
    assert!(app.models.installs.waiting.is_empty());
}

#[test]
fn stop_withdraws_an_install_that_never_reached_the_worker() {
    let (mut app, initial, _messages) = on_available(CatalogModelState::NotDownloaded);
    press(&mut app, KeyCode::Enter, &initial);
    let (tx, mut rx) = mpsc::channel(1);
    assert!(tx.try_send(Action::CapacityCheck).is_ok());
    press(&mut app, KeyCode::Enter, &tx);
    choose_stop(&mut app, &tx);
    press(&mut app, KeyCode::Up, &tx);
    press(&mut app, KeyCode::Enter, &tx);
    assert!(matches!(rx.try_recv(), Ok(Action::CapacityCheck)));
    install_tick(&mut app, &tx);
    assert!(rx.try_recv().is_err(), "do not start a withdrawn install");
    assert!(app.models.installs.screen.is_none());
    assert!(!app.ticking());
}

#[test]
fn a_full_queue_retries_forget_before_slowing_the_poll() {
    let (mut app, initial, mut messages) = on_available(CatalogModelState::NotDownloaded);
    press(&mut app, KeyCode::Enter, &initial);
    press(&mut app, KeyCode::Enter, &initial);
    let jobs = sent(&mut messages).jobs;
    let ModelJobs::Install(request, None) = &jobs[0] else {
        panic!("{jobs:?}");
    };
    let (tx, mut rx) = mpsc::channel(1);
    assert!(tx.try_send(Action::CapacityCheck).is_ok());
    choose_stop(&mut app, &tx);
    press(&mut app, KeyCode::Up, &tx);
    press(&mut app, KeyCode::Enter, &tx);
    assert!(app.ticking());
    assert!(!app.status.contains("Stopped asking"));
    assert!(matches!(rx.try_recv(), Ok(Action::CapacityCheck)));
    install_tick(&mut app, &tx);
    assert_eq!(sent(&mut rx).jobs, [ModelJobs::Forget(request.clone())]);
    assert!(app.ticking());
    install_tick(&mut app, &tx);
    assert_eq!(sent(&mut rx).jobs, [ModelJobs::Watch(false)]);
    assert!(!app.ticking());
}

/// Stop before the service answers, then install the same model again
/// before the worker accepts the stop. Only the second receipt owns the
/// new screen, even while it is hidden.
#[test]
fn a_replacement_install_waits_for_its_own_receipt() {
    for hidden in [false, true] {
        for outcome in ["job", "failure", "older"] {
            let (mut app, initial, mut messages) = on_available(CatalogModelState::NotDownloaded);
            press(&mut app, KeyCode::Enter, &initial);
            press(&mut app, KeyCode::Enter, &initial);
            let first = install_command(&app);
            assert!(sent(&mut messages).jobs.iter().any(
                |action| matches!(action, ModelJobs::Install(r, None) if r.command_id == first)
            ));
            let (tx, mut rx) = mpsc::channel(1);
            assert!(tx.try_send(Action::CapacityCheck).is_ok());
            choose_stop(&mut app, &tx);
            press(&mut app, KeyCode::Up, &tx);
            press(&mut app, KeyCode::Enter, &tx); // Yes, stop the first request.
            press(&mut app, KeyCode::Enter, &tx); // Open the same model.
            press(&mut app, KeyCode::Enter, &tx); // Confirm a new install.
            let second = install_command(&app);
            assert_ne!(second, first);
            if hidden {
                press(&mut app, KeyCode::Esc, &tx);
            }
            let old_job = ModelJobId::new();
            let late = match outcome {
                "job" => ModelJobsUpdate::InstallJob(
                    first,
                    Box::new(job(old_job, ModelJobPhase::Queued)),
                ),
                "failure" => ModelJobsUpdate::InstallFailed {
                    command_id: first,
                    reason: "stale failure".into(),
                },
                _ => ModelJobsUpdate::Older {
                    state: older_service_note(),
                    rejected: vec![first],
                },
            };
            update(&mut app, late, &tx);
            assert_eq!(install_command(&app), second);
            // The capacity check queued on opening the panel must wait
            // for both the withdrawal and the new install.
            assert!(app.probe.check);
            assert!(!notices(&mut app).join(" ").contains("stale failure"));
            assert!(matches!(rx.try_recv(), Ok(Action::CapacityCheck)));
            install_tick(&mut app, &tx);
            assert!(
                matches!(&sent(&mut rx).jobs[..], [ModelJobs::Forget(request)] if request.command_id == first)
            );
            if outcome == "job" {
                update(
                    &mut app,
                    ModelJobsUpdate::Job(Box::new(job(old_job, ModelJobPhase::Cancelled))),
                    &tx,
                );
                assert_eq!(install_command(&app), second);
            }
            if hidden {
                press(&mut app, KeyCode::Enter, &tx);
            }
            assert!(screen(&app, 110).contains("Asking the Quip service to install"));
            install_tick(&mut app, &tx);
            assert!(matches!(sent(&mut rx).jobs.as_slice(),
                [ModelJobs::Install(r, None)] if r.command_id == second));
            update(
                &mut app,
                ModelJobsUpdate::InstallJob(
                    second,
                    Box::new(job(ModelJobId::new(), ModelJobPhase::Downloading)),
                ),
                &tx,
            );
            assert!(screen(&app, 110).contains(" Downloading model"));
            assert!(app.models.installs.waiting.is_empty());
            // Let the watch update through, then ensure the deferred
            // read survives and is issued exactly once.
            let mut checks = 0;
            for _ in 0..3 {
                while let Ok(action) = rx.try_recv() {
                    checks += usize::from(matches!(action, Action::CapacityCheck));
                }
                install_tick(&mut app, &tx);
            }
            assert_eq!(checks, 1);
            assert!(!app.probe.check);
            assert!(!app.probe.retry_reads);
        }
    }
}

#[test]
fn a_closed_queue_retires_hidden_requests_and_reports_the_failure_once() {
    let (mut app, initial, _messages) = on_available(CatalogModelState::NotDownloaded);
    press(&mut app, KeyCode::Enter, &initial);
    let (tx, rx) = mpsc::channel(1);
    assert!(tx.try_send(Action::CapacityCheck).is_ok());
    press(&mut app, KeyCode::Enter, &tx);
    press(&mut app, KeyCode::Esc, &tx);
    assert!(app.ticking());
    drop(rx);
    install_tick(&mut app, &tx);
    assert!(app.models.installs.waiting.is_empty());
    assert!(app.model_jobs_footer().is_none());
    assert!(app.status.contains("could not send model requests"));
    assert!(!app.ticking());
    let shown = notices(&mut app);
    assert!(shown.join(" ").contains("could not send model requests"));
    install_tick(&mut app, &tx);
    assert_eq!(notices(&mut app), shown);
}

#[test]
fn a_busy_worker_keeps_control_order_and_coalesces_panel_refreshes() {
    let (mut app, _initial, _messages, id) = installing(ModelJobPhase::Paused);
    let (tx, mut rx) = mpsc::channel(1);
    assert!(tx.try_send(Action::CapacityCheck).is_ok());
    press(&mut app, KeyCode::Up, &tx);
    press(&mut app, KeyCode::Enter, &tx);
    assert!(screen(&app, 110).contains("Asking the Quip service to resume"));
    press(&mut app, KeyCode::Down, &tx);
    choose_stop(&mut app, &tx);
    press(&mut app, KeyCode::Up, &tx);
    press(&mut app, KeyCode::Enter, &tx);
    let session = app.session.as_ref().unwrap().id;
    for _ in 0..4 {
        app.models
            .installs
            .queue(Action::ModelJobs(ModelJobs::Check));
        app.models.installs.queue(Action::ReadChatModels(session));
        install_tick(&mut app, &tx);
    }
    assert_eq!(app.models.installs.outbox.len(), 4);
    assert!(matches!(rx.try_recv(), Ok(Action::CapacityCheck)));
    for expected in [
        ModelJobs::Resume(id),
        ModelJobs::Cancel(id),
        ModelJobs::Check,
    ] {
        install_tick(&mut app, &tx);
        assert_eq!(sent(&mut rx).jobs, [expected]);
    }
    install_tick(&mut app, &tx);
    assert!(matches!(rx.try_recv(), Ok(Action::ReadChatModels(id)) if id == session));
    assert!(!app.ticking());
}

#[test]
fn a_late_install_receipt_cannot_turn_withdrawal_into_stopping_a_shared_job() {
    let (mut app, actions, mut messages) = on_available(CatalogModelState::NotDownloaded);
    press(&mut app, KeyCode::Enter, &actions);
    press(&mut app, KeyCode::Enter, &actions);
    let request = install_command(&app);
    choose_stop(&mut app, &actions);
    press(&mut app, KeyCode::Up, &actions);
    assert!(screen(&app, 80).contains("▸ Yes"));
    sent(&mut messages);
    let id = ModelJobId::new();
    update(
        &mut app,
        ModelJobsUpdate::InstallJob(request, Box::new(job(id, ModelJobPhase::Downloading))),
        &actions,
    );
    assert!(screen(&app, 80).contains("▸ No"));
    press(&mut app, KeyCode::Enter, &actions);
    assert!(sent(&mut messages).jobs.is_empty());
    assert!(screen(&app, 80).contains("Downloading model"));
    // The user can still explicitly stop the identified job.
    choose_stop(&mut app, &actions);
    press(&mut app, KeyCode::Up, &actions);
    press(&mut app, KeyCode::Enter, &actions);
    assert_eq!(sent(&mut messages).jobs, [ModelJobs::Cancel(id)]);
}

#[test]
fn a_missing_install_retires_progress_and_queued_controls_once() {
    let (mut app, actions, mut messages, id) = installing(ModelJobPhase::Paused);
    let (busy, _rx) = mpsc::channel(1);
    assert!(busy.try_send(Action::CapacityCheck).is_ok());
    press(&mut app, KeyCode::Up, &busy);
    press(&mut app, KeyCode::Enter, &busy);
    press(&mut app, KeyCode::Down, &busy);
    choose_stop(&mut app, &busy);
    press(&mut app, KeyCode::Up, &busy);
    press(&mut app, KeyCode::Enter, &busy);
    assert!(app.models.installs.pending_resumes.contains(&id));
    assert!(app.models.installs.pending_stops.contains(&id));
    update(
        &mut app,
        ModelJobsUpdate::Away(Some("Reconnecting".into())),
        &busy,
    );
    assert!(screen(&app, 80).contains("Stopping the install"));
    update(&mut app, ModelJobsUpdate::Away(None), &busy);
    assert!(screen(&app, 80).contains("Stopping the install"));

    let (_tx, rx) = tokio::sync::oneshot::channel();
    app.models.catalog.reading = Some(rx);
    update(&mut app, ModelJobsUpdate::Jobs(vec![]), &actions);
    let text = flat(&screen(&app, 48));
    assert!(text.contains("Install status unavailable"), "{text}");
    assert!(text.contains("qwen4-standard. Check /model"), "{text}");
    assert!(text.contains("▸ Done") && !text.contains("Stop") && !text.contains("Resume"));
    assert!(app.models.installs.pending_resumes.is_empty());
    assert!(app.models.installs.pending_stops.is_empty());
    assert!(app.models.catalog.refresh);
    assert!(app.model_jobs_footer().is_none());
    let session = app.session.as_ref().unwrap().id;
    let mut reads = vec![];
    let mut controls = vec![];
    while let Ok(message) = messages.try_recv() {
        match message {
            Action::ReadChatModels(id) => reads.push(id),
            Action::ModelJobs(request) => controls.push(request),
            _ => {}
        }
    }
    assert_eq!(reads, [session]);
    assert_eq!(controls, [ModelJobs::Watch(false)]);

    // An old control response cannot put the job back in the footer.
    update(
        &mut app,
        ModelJobsUpdate::Job(Box::new(job(id, ModelJobPhase::Queued))),
        &actions,
    );
    assert!(app.model_jobs_footer().is_none());
    app.models.catalog.refresh = false;
    update(&mut app, ModelJobsUpdate::Jobs(vec![]), &actions);
    assert!(!app.models.catalog.refresh);
    press(&mut app, KeyCode::Esc, &actions);
    assert!(app.models.installs.screen.is_none() && app.models.modal.is_some());
    assert!(messages.try_recv().is_err());
}

#[test]
fn a_replacement_cascade_install_never_inherits_the_stop_question() {
    use quip_types::models::CASCADE_ID;

    let mut app = managed_panel(CatalogModelState::NotDownloaded);
    let model = catalog_model(
        CASCADE_ID,
        "NVIDIA Nemotron Labs Cascade 3",
        CatalogModelState::NotDownloaded,
    );
    let original = ModelJob {
        model: model.id.clone(),
        name: model.name.clone(),
        destination: model.install.destination.clone(),
        message: "Original download".into(),
        ..job(ModelJobId::new(), ModelJobPhase::Downloading)
    };
    let replacement = ModelJob {
        id: ModelJobId::new(),
        message: "New download".into(),
        created_at: 2,
        updated_at: 2,
        ..original.clone()
    };
    app.set_model_catalog(Some(ModelCatalog::Managed(CuratedModels {
        models: vec![model],
        switch: ModelSwitch::SettingsNextTurn,
    })));
    let (actions, mut messages) = mpsc::channel(16);
    let command = format!("/model install {CASCADE_ID}");
    update(&mut app, ModelJobsUpdate::Jobs(vec![original]), &actions);
    app.command(&command, &actions);
    assert!(app.models.modal.is_none() && screen(&app, 80).contains("Original download"));
    choose_stop(&mut app, &actions);
    press(&mut app, KeyCode::Up, &actions);
    assert!(screen(&app, 80).contains("▸ Yes"));
    sent(&mut messages);

    let (_tx, rx) = tokio::sync::oneshot::channel();
    app.models.catalog.reading = Some(rx);
    update(&mut app, ModelJobsUpdate::Jobs(vec![replacement]), &actions);
    // Enter was intended for the old job. Even before a repaint it can
    // only dismiss the notice, never confirm a stop for either download.
    press(&mut app, KeyCode::Enter, &actions);
    assert!(app.models.installs.screen.is_none());
    assert!(app.models.catalog.refresh);
    assert_eq!(sent(&mut messages).jobs, [ModelJobs::Watch(false)]);
    assert!(app.model_jobs_footer().unwrap().contains(CASCADE_ID));
    app.models.catalog.reading = None;
    app.command(&command, &actions);
    assert!(screen(&app, 80).contains("New download"));
    assert_eq!(sent(&mut messages).jobs, [ModelJobs::Watch(true)]);
}

#[test]
fn a_list_without_a_job_preserves_unanswered_requests_and_known_results() {
    let (mut app, actions, mut messages) = on_available(CatalogModelState::NotDownloaded);
    press(&mut app, KeyCode::Enter, &actions);
    press(&mut app, KeyCode::Enter, &actions);
    let request = install_command(&app);
    sent(&mut messages);
    update(&mut app, ModelJobsUpdate::Jobs(vec![]), &actions);
    assert_eq!(install_command(&app), request);
    assert!(screen(&app, 80).contains("Asking the Quip service to install"));
    assert!(sent(&mut messages).jobs.is_empty());
    update(
        &mut app,
        ModelJobsUpdate::InstallJob(
            request,
            Box::new(job(ModelJobId::new(), ModelJobPhase::Installed)),
        ),
        &actions,
    );
    let result = screen(&app, 80);
    sent(&mut messages);
    update(&mut app, ModelJobsUpdate::Jobs(vec![]), &actions);
    assert!(result.contains("Model installed"));
    assert_eq!(screen(&app, 80), result);
    assert_eq!(inventory_reads(&mut app, &actions, &mut messages), 0);
}

#[test]
fn a_disappearing_progress_choice_cannot_arm_another_action() {
    let (mut app, actions, _messages, id) = installing(ModelJobPhase::Paused);
    press(&mut app, KeyCode::Up, &actions);
    assert!(screen(&app, 110).contains(" ▸ Resume"));
    for phase in [ModelJobPhase::Downloading, ModelJobPhase::Paused] {
        update(
            &mut app,
            ModelJobsUpdate::Jobs(vec![job(id, phase)]),
            &actions,
        );
        assert!(screen(&app, 110).contains(" ▸ Done"));
    }

    for (code, label) in [(KeyCode::Up, " ▸ Resume"), (KeyCode::Down, " ▸ Stop")] {
        let (mut app, actions, mut messages, id) = installing(ModelJobPhase::Paused);
        press(&mut app, code, &actions);
        assert!(screen(&app, 110).contains(label));
        update(
            &mut app,
            ModelJobsUpdate::Jobs(vec![job(id, ModelJobPhase::Failed)]),
            &actions,
        );
        assert!(screen(&app, 110).contains(" ▸ Done"));
        sent(&mut messages);
        press(&mut app, KeyCode::Enter, &actions);
        assert!(messages.try_recv().is_err());
    }
}

#[test]
fn progress_stop_uses_rebound_keys_and_repeated_confirm_cannot_stop_or_resume() {
    let (mut app, actions, mut messages, id) = installing(ModelJobPhase::Paused);
    sent(&mut messages);
    app.set_keymap(Keymap::test_bindings(&[
        (TuiSelectConfirm, "f1"),
        (TuiSelectDown, "f2"),
        (TuiSelectUp, "f3"),
        (TuiSelectCancel, "f4"),
    ]));
    for code in [KeyCode::Esc, KeyCode::Enter, KeyCode::Down] {
        press(&mut app, code, &actions);
        assert!(screen(&app, 110).contains(" ▸ Done"));
    }
    assert!(screen(&app, 110).contains("f3/f2 navigate  f1 select  f4 close"));
    press(&mut app, KeyCode::F(2), &actions);
    press(&mut app, KeyCode::F(1), &actions);
    assert!(screen(&app, 110).contains(" ▸ No"));
    press(&mut app, KeyCode::F(1), &actions);
    assert!(screen(&app, 110).contains(" ▸ Done"));
    press(&mut app, KeyCode::F(2), &actions);
    press(&mut app, KeyCode::F(1), &actions);
    press(&mut app, KeyCode::F(3), &actions);
    let mut held = key(KeyCode::F(1), KeyModifiers::NONE);
    held.kind = crossterm::event::KeyEventKind::Repeat;
    app.key(held, &actions);
    assert!(screen(&app, 110).contains(" ▸ Yes"));
    assert!(messages.try_recv().is_err());
    press(&mut app, KeyCode::F(4), &actions);
    assert!(screen(&app, 110).contains(" ▸ Done"));
    press(&mut app, KeyCode::F(3), &actions);
    app.key(held, &actions);
    assert!(messages.try_recv().is_err());
    press(&mut app, KeyCode::F(1), &actions);
    assert_eq!(sent(&mut messages).jobs, [ModelJobs::Resume(id)]);
    press(&mut app, KeyCode::F(4), &actions);
    assert!(app.models.installs.screen.is_none());
    assert_eq!(sent(&mut messages).jobs, [ModelJobs::Watch(false)]);
}

/// Stop defaults to No. Esc also goes back. Yes stops the job and
/// keeps its files, and Keep in background closes the screen while the job
/// runs on in the footer and in `/model`.
#[test]
fn stop_asks_before_it_ends_the_download() {
    let (mut app, actions, mut messages, id) = installing(ModelJobPhase::Downloading);
    choose_stop(&mut app, &actions);
    let text = screen(&app, 110);
    for row in [
        " Stop download?",
        "   Yes",
        " ▸ No",
        "   Keep in background",
        " ↑↓ navigate  enter select  esc back",
    ] {
        assert!(
            text.lines().any(|line| line.trim_end() == row),
            "missing {row:?} in\n{text}"
        );
    }
    assert!(
        flat(&text).contains(
            "Yes stops downloading Qwen4 35B A3B Standard (8-bit). The files downloaded so far \
             are kept, and installing it again continues from them. No goes back, and Keep in \
             background closes this screen while the Quip service keeps installing it, with its \
             progress in the footer."
        ),
        "{text}"
    );
    press(&mut app, KeyCode::Esc, &actions);
    assert!(screen(&app, 110).contains(" Downloading model"));
    choose_stop(&mut app, &actions);
    press(&mut app, KeyCode::Enter, &actions);
    assert!(screen(&app, 110).contains(" Downloading model"));
    assert_eq!(sent(&mut messages), Sent::default());

    // Yes stops it; the screen says so until the service answers.
    choose_stop(&mut app, &actions);
    press(&mut app, KeyCode::Up, &actions);
    press(&mut app, KeyCode::Enter, &actions);
    assert_eq!(sent(&mut messages).jobs, [ModelJobs::Cancel(id)]);
    let text = screen(&app, 110);
    assert!(
        text.contains(" Stopping the install; the files downloaded so far are kept."),
        "{text}"
    );
    // A stop that did not reach the service says why, and the answers
    // that follow leave it there.
    update(
        &mut app,
        ModelJobsUpdate::CancelFailed {
            job: id,
            reason: "The install did not stop: model job was not found. Choose Stop, then Yes to try again."
                .into(),
            away: false,
        },
        &actions,
    );
    update(
        &mut app,
        ModelJobsUpdate::Jobs(vec![job(id, ModelJobPhase::Downloading)]),
        &actions,
    );
    let text = screen(&app, 110);
    assert!(!text.contains("Stopping the install"), "{text}");
    assert!(
        text.contains(" The install did not stop: model job was not found."),
        "{text}"
    );
    choose_stop(&mut app, &actions);
    press(&mut app, KeyCode::Up, &actions);
    press(&mut app, KeyCode::Enter, &actions);
    assert_eq!(sent(&mut messages).jobs, [ModelJobs::Cancel(id)]);
    update(
        &mut app,
        ModelJobsUpdate::Job(Box::new(job(id, ModelJobPhase::Cancelled))),
        &actions,
    );
    assert!(app.install_rows(110, 40).is_none());
    assert_eq!(
        app.status,
        "Cancelled. 12.3 GB of Qwen4 35B A3B Standard (8-bit) is kept in \
         /Users/fixture/.quip/models/qwen4-standard."
    );
}

/// Keep in background closes the screen and `/model`, so the footer shows
/// the job; quitting would leave it running, as nothing stops it. Reopened,
/// `/model` shows the job on its row, and Enter its progress.
#[test]
fn keep_in_background_leaves_the_job_running() {
    let (mut app, actions, mut messages, id) = installing(ModelJobPhase::Downloading);
    update(
        &mut app,
        ModelJobsUpdate::Jobs(vec![job(id, ModelJobPhase::Downloading)]),
        &actions,
    );
    choose_stop(&mut app, &actions);
    press(&mut app, KeyCode::Down, &actions);
    press(&mut app, KeyCode::Enter, &actions);
    assert!(app.install_rows(110, 40).is_none());
    assert!(app.models.modal.is_none());
    assert_eq!(
        app.status,
        "qwen4-standard keeps installing in the Quip service; the footer shows it."
    );
    assert!(app.status.chars().count() <= 80);
    assert_eq!(
        sent(&mut messages).jobs,
        [ModelJobs::Watch(false)],
        "no stop is sent"
    );
    assert_eq!(
        app.model_jobs_footer().as_deref(),
        Some("models: qwen4-standard 19% · 9m")
    );

    app.command("/model", &actions);
    press(&mut app, KeyCode::Down, &actions);
    press(&mut app, KeyCode::Down, &actions);
    let (rows, _) = app.model_rows(110, 40).unwrap();
    let text = rows
        .iter()
        .map(ToString::to_string)
        .collect::<Vec<_>>()
        .join("\n");
    assert!(
        text.contains("→   Qwen4 35B A3B Standard (8-bit)"),
        "{text}"
    );
    assert!(text.contains("downloading 19%"), "{text}");
    assert!(
        flat(&text).contains(
            "Downloading Qwen4 35B A3B Standard (8-bit) from Hugging Face. Enter shows its \
             progress."
        ),
        "{text}"
    );
    assert_eq!(
        rows.last().unwrap().to_string(),
        " ↑↓ navigate · enter show progress · escape cancel"
    );
    press(&mut app, KeyCode::Enter, &actions);
    let text = screen(&app, 110);
    assert!(text.contains(" Downloading model"), "{text}");
    assert!(
        text.contains(" 12.3 GB of 62.1 GB · 85.2 MB/s · ETA 9m 50s"),
        "{text}"
    );
    assert_eq!(sent(&mut messages).jobs, [ModelJobs::Watch(true)]);
}

#[test]
fn reopening_progress_waits_for_the_same_jobs_stop() {
    let (mut app, actions, mut messages, id) = installing(ModelJobPhase::Downloading);
    choose_stop(&mut app, &actions);
    press(&mut app, KeyCode::Up, &actions);
    press(&mut app, KeyCode::Enter, &actions);
    assert_eq!(sent(&mut messages).jobs, [ModelJobs::Cancel(id)]);
    press(&mut app, KeyCode::Esc, &actions);
    press(&mut app, KeyCode::Enter, &actions);
    assert!(screen(&app, 110).contains("Stopping the install"));
    update(
        &mut app,
        ModelJobsUpdate::CancelFailed {
            job: ModelJobId::new(),
            reason: "Another stop failed".into(),
            away: false,
        },
        &actions,
    );
    press(&mut app, KeyCode::Down, &actions);
    let text = screen(&app, 110);
    assert!(text.contains("Stopping the install") && text.contains(" ▸ Done"));
    assert!(!text.contains("Another stop failed"));
    assert_eq!(
        sent(&mut messages).jobs,
        [ModelJobs::Watch(false), ModelJobs::Watch(true)]
    );
    update(
        &mut app,
        ModelJobsUpdate::Job(Box::new(job(id, ModelJobPhase::Cancelled))),
        &actions,
    );
    assert!(app.models.installs.screen.is_none());
    assert!(app.models.installs.pending_stops.is_empty());
}

#[test]
fn reopening_progress_does_not_repeat_a_pending_resume() {
    let (mut app, actions, mut messages, id) = installing(ModelJobPhase::Paused);
    press(&mut app, KeyCode::Up, &actions);
    press(&mut app, KeyCode::Enter, &actions);
    assert_eq!(sent(&mut messages).jobs, [ModelJobs::Resume(id)]);
    press(&mut app, KeyCode::Esc, &actions);
    press(&mut app, KeyCode::Enter, &actions);
    update(
        &mut app,
        ModelJobsUpdate::ResumeFailed {
            job: ModelJobId::new(),
            reason: "Another resume failed".into(),
            away: false,
        },
        &actions,
    );
    press(&mut app, KeyCode::Up, &actions);
    press(&mut app, KeyCode::Enter, &actions);
    let text = screen(&app, 110);
    assert!(text.contains("Asking the Quip service to resume"));
    assert!(!text.contains("Another resume failed"));
    assert_eq!(
        sent(&mut messages).jobs,
        [ModelJobs::Watch(false), ModelJobs::Watch(true)]
    );
    press(&mut app, KeyCode::Esc, &actions);
    update(
        &mut app,
        ModelJobsUpdate::ResumeFailed {
            job: id,
            reason: "Try again".into(),
            away: false,
        },
        &actions,
    );
    press(&mut app, KeyCode::Enter, &actions);
    press(&mut app, KeyCode::Up, &actions);
    press(&mut app, KeyCode::Enter, &actions);
    assert_eq!(
        sent(&mut messages).jobs,
        [
            ModelJobs::Watch(false),
            ModelJobs::Watch(true),
            ModelJobs::Resume(id),
        ]
    );
}

fn assert_retry(jobs: &[ModelJobs], id: ModelJobId) {
    let [
        ModelJobs::Install(request, Some((previous, destination))),
        ModelJobs::Watch(true),
    ] = jobs
    else {
        panic!("expected a retry, got {jobs:?}");
    };
    assert_eq!(request.model, "qwen4-standard");
    assert_eq!(*previous, id);
    assert_eq!(
        destination,
        std::path::Path::new("/Users/fixture/.quip/models/qwen4-standard")
    );
}

#[test]
fn refreshing_both_job_and_catalog_cannot_replace_the_reviewed_location() {
    let (mut app, actions, mut messages, id) = installing(ModelJobPhase::NeedsTerminal);
    assert!(screen(&app, 110).contains(" ▸ Try again"));
    let mut latest = job(id, ModelJobPhase::Failed);
    latest.destination = Some("/other/models/qwen4-standard".into());
    let ModelCatalog::Managed(mut catalog) = curated_with(
        CatalogModelState::NotDownloaded,
        ModelSwitch::SettingsNextTurn,
    ) else {
        unreachable!()
    };
    catalog.models[1]
        .install
        .destination
        .clone_from(&latest.destination);
    app.set_model_catalog(Some(ModelCatalog::Managed(catalog)));
    update(&mut app, ModelJobsUpdate::Jobs(vec![latest]), &actions);

    // Enter was pressed on the old result, before the next draw.
    press(&mut app, KeyCode::Enter, &actions);
    assert!(app.models.installs.screen.is_none());
    assert!(
        !sent(&mut messages)
            .jobs
            .iter()
            .any(|job| matches!(job, ModelJobs::Install(..)))
    );
}

/// A job another client stops shows its result; a failure says why and
/// offers to try again, and Hugging Face's failure offers to try again or
/// to copy the command that downloads in another terminal.
#[test]
fn a_job_that_ends_shows_why_and_what_to_do() {
    let (mut app, actions, mut messages, id) = installing(ModelJobPhase::Downloading);
    update(
        &mut app,
        ModelJobsUpdate::Jobs(vec![job(id, ModelJobPhase::Cancelled)]),
        &actions,
    );
    let text = screen(&app, 110);
    assert!(text.contains(" Install stopped"), "{text}");
    assert!(
        text.contains(" Install again continues from the files already downloaded."),
        "{text}"
    );
    assert_rows(&text, &[" ▸ Install again", "", "   Done"]);
    sent(&mut messages);
    press(&mut app, KeyCode::Enter, &actions);
    assert_retry(&sent(&mut messages).jobs, id);

    let (mut app, actions, mut messages, id) = installing(ModelJobPhase::Downloading);
    update(
        &mut app,
        ModelJobsUpdate::Jobs(vec![job(id, ModelJobPhase::Failed)]),
        &actions,
    );
    let text = screen(&app, 110);
    assert!(text.contains(" Install failed"), "{text}");
    assert!(
        flat(&text).contains(
            "The disk holding /Users/fixture/.quip/models filled up while Qwen4 35B A3B \
             Standard (8-bit) downloaded (1.2 GB free). Free space there, then choose Try again; \
             the files already downloaded are kept."
        ),
        "{text}"
    );
    assert!(!text.contains("quip model install"), "{text}");
    assert_rows(&text, &[" ▸ Try again", "", "   Done"]);
    sent(&mut messages);

    // Another resumable failure says Try again continues.
    let mut failed = job(id, ModelJobPhase::Failed);
    failed.failure.as_mut().unwrap().kind = ModelFailureKind::Download;
    update(
        &mut app,
        ModelJobsUpdate::Jobs(vec![failed.clone()]),
        &actions,
    );
    assert!(
        screen(&app, 110).contains(" Try again continues from the files already downloaded."),
        "{}",
        screen(&app, 110)
    );
    // A failure installing again would not change offers only Done, with
    // the service's next step.
    failed.failure.as_mut().unwrap().resumable = false;
    failed.next_step = Some("Choose another location for it.".into());
    update(&mut app, ModelJobsUpdate::Jobs(vec![failed]), &actions);
    let text = screen(&app, 110);
    assert!(text.contains(" ▸ Done"), "{text}");
    assert!(text.contains(" Choose another location for it."), "{text}");

    let (mut app, actions, mut messages, id) = installing(ModelJobPhase::Downloading);
    update(
        &mut app,
        ModelJobsUpdate::Jobs(vec![job(id, ModelJobPhase::NeedsTerminal)]),
        &actions,
    );
    let text = screen(&app, 110);
    assert!(text.contains(" Install failed"), "{text}");
    assert!(
        flat(&text).contains(
            "Try again asks the Quip service again. Copy download command copies `quip model \
             download qwen4-standard` to run in another terminal; if Hugging Face fails there \
             too, it can continue from the Pirate Face mirror after a privacy notice, when that \
             fallback is on. The files already downloaded are kept."
        ),
        "{text}"
    );
    assert!(!text.contains("this terminal"), "{text}");
    assert_rows(
        &text,
        &[
            " ▸ Try again",
            "",
            "   Copy download command",
            "",
            "   Done",
        ],
    );
    sent(&mut messages);
    press(&mut app, KeyCode::Down, &actions);
    press(&mut app, KeyCode::Enter, &actions);
    assert!(app.install_rows(110, 40).is_none());
    assert!(app.models.modal.is_none());
    assert_eq!(
        sent(&mut messages).copied,
        ["quip model download qwen4-standard"]
    );
    let shown = flat(&notices(&mut app).join("\n"));
    assert!(
        shown.contains(
            "Run `quip model download qwen4-standard` in another terminal to download Qwen4 35B \
             A3B Standard (8-bit) there. If Hugging Face fails again, it can continue from the \
             Pirate Face mirror after a privacy notice, when that fallback is on; the Quip \
             service never uses the mirror."
        ),
        "{shown}"
    );

    // Try again asks the service again.
    let (mut app, actions, mut messages, id) = installing(ModelJobPhase::Downloading);
    update(
        &mut app,
        ModelJobsUpdate::Jobs(vec![job(id, ModelJobPhase::NeedsTerminal)]),
        &actions,
    );
    sent(&mut messages);
    assert!(screen(&app, 110).contains(" ▸ Try again"));
    press(&mut app, KeyCode::Enter, &actions);
    assert_retry(&sent(&mut messages).jobs, id);
}

/// An install the service refused, or that waited for a service that did
/// not come back, says why; while the service is away the screen says
/// what happens when it is back.
#[test]
fn an_install_that_waits_or_fails_says_so() {
    let (mut app, actions, _messages) = on_available(CatalogModelState::NotDownloaded);
    press(&mut app, KeyCode::Enter, &actions);
    press(&mut app, KeyCode::Enter, &actions);
    let away = "The Quip service is restarting; the install starts when it is back.";
    update(&mut app, ModelJobsUpdate::Away(Some(away.into())), &actions);
    assert!(screen(&app, 110).contains(&format!(" {away}")));
    update(&mut app, ModelJobsUpdate::Away(None), &actions);
    assert!(!screen(&app, 110).contains(away));

    let reason = "The Quip service did not come back. Check /model for the qwen4-standard install.";
    let command_id = install_command(&app);
    update(
        &mut app,
        ModelJobsUpdate::InstallFailed {
            command_id,
            reason: reason.into(),
        },
        &actions,
    );
    let text = screen(&app, 140);
    assert!(text.contains(" Install failed"), "{text}");
    assert!(flat(&text).contains(reason), "{text}");
    assert!(text.contains(" ▸ Done"), "{text}");

    // Yes before the service took the install forgets it.
    let (mut app, actions, mut messages) = on_available(CatalogModelState::NotDownloaded);
    press(&mut app, KeyCode::Enter, &actions);
    press(&mut app, KeyCode::Enter, &actions);
    let jobs = sent(&mut messages).jobs;
    let ModelJobs::Install(request, None) = &jobs[0] else {
        panic!("{jobs:?}");
    };
    choose_stop(&mut app, &actions);
    press(&mut app, KeyCode::Up, &actions);
    press(&mut app, KeyCode::Enter, &actions);
    assert!(app.install_rows(110, 40).is_none());
    assert_eq!(
        sent(&mut messages).jobs,
        [ModelJobs::Forget(request.clone()), ModelJobs::Watch(false)]
    );
    assert_eq!(
        app.status,
        "Requested a stop for the qwen4-standard install. Check /model for progress."
    );
}

/// A service from before model installs refuses the install: the screen
/// closes into `/model`'s earlier Enter, which copies the download command,
/// and says the service is older. Known older, Enter does that at once.
#[test]
fn an_older_service_keeps_the_copied_command() {
    let (mut app, actions, mut messages) = on_available(CatalogModelState::NotDownloaded);
    press(&mut app, KeyCode::Enter, &actions);
    press(&mut app, KeyCode::Enter, &actions);
    sent(&mut messages);
    let command_id = install_command(&app);
    update(
        &mut app,
        ModelJobsUpdate::Older {
            state: older_service_note(),
            rejected: vec![command_id],
        },
        &actions,
    );
    assert!(app.install_rows(110, 40).is_none());
    assert!(app.models.modal.is_none());
    assert_eq!(
        sent(&mut messages).copied,
        ["quip model download qwen4-standard"]
    );
    let shown = flat(&notices(&mut app).join("\n"));
    assert!(
        shown.contains(
            "This Quip service is older than model installs; it updates at its next restart. Run \
             quip restart to install from /model."
        ),
        "{shown}"
    );
    // The row's own line names the download command, once.
    assert_eq!(shown.matches("quip model download").count(), 1, "{shown}");
    assert!(!shown.contains("this terminal"), "{shown}");

    // `/model install ID` on an older service copies the command too.
    let mut app = managed_panel(CatalogModelState::NotDownloaded);
    older_service(&mut app);
    app.command("/model install qwen4-standard", &actions);
    assert!(app.install_rows(110, 40).is_none());
    assert_eq!(
        sent(&mut messages).copied,
        ["quip model download qwen4-standard"]
    );
}

/// `/model install ID` opens the confirmation, or a running job's
/// progress, and says why when it cannot.
#[test]
fn model_install_opens_the_confirmation_directly() {
    let (actions, mut messages) = mpsc::channel(16);
    let mut app = managed_panel(CatalogModelState::NotDownloaded);
    app.command("/model install qwen4-standard", &actions);
    assert!(app.models.modal.is_none());
    assert!(screen(&app, 110).contains(" Install model"));
    // Back closes it, with no `/model` under it.
    press(&mut app, KeyCode::Esc, &actions);
    assert!(app.install_rows(110, 40).is_none() && app.models.modal.is_none());

    for (command, status) in [
        ("/model install", "Usage: /model install ID"),
        ("/model install a b", "Usage: /model install ID"),
        (
            "/model install qwen9",
            "qwen9 is not a curated model for this platform; /model lists them under Available.",
        ),
    ] {
        app.command(command, &actions);
        assert!(app.install_rows(110, 40).is_none(), "{command}");
        assert_eq!(app.status, status, "{command}");
    }
    app.set_model_catalog(Some(ModelCatalog::ExternalEndpoint));
    app.command("/model install qwen4-standard", &actions);
    assert_eq!(app.status, "Models are managed by your inference server.");
    app.set_model_catalog(None);
    app.command("/model install qwen4-standard", &actions);
    assert_eq!(
        app.status,
        "Quip offers no curated models to install on this platform."
    );
    // A catalog Quip could not read is not one with no models.
    app.models.catalog.latest = None;
    app.command("/model install qwen4-standard", &actions);
    assert_eq!(
        app.status,
        "Could not read the curated models; /model install qwen4-standard tries again."
    );

    // An installed model has nothing to install: what switches to it.
    let mut app = managed_panel(CatalogModelState::Installed);
    app.command("/model install qwen4-standard", &actions);
    assert!(app.install_rows(110, 40).is_none());
    assert!(!notices(&mut app).is_empty());
    sent(&mut messages);

    // A running job opens its progress.
    let mut app = managed_panel(CatalogModelState::Partial("12.3 GB".into()));
    let id = ModelJobId::new();
    update(
        &mut app,
        ModelJobsUpdate::Jobs(vec![job(id, ModelJobPhase::Downloading)]),
        &actions,
    );
    app.command("/model install qwen4-standard", &actions);
    assert!(screen(&app, 110).contains(" Downloading model"));
    sent(&mut messages);
    press(&mut app, KeyCode::Esc, &actions);
    assert!(app.models.installs.screen.is_none() && app.models.modal.is_none());
    assert_eq!(sent(&mut messages).jobs, [ModelJobs::Watch(false)]);
    assert!(app.model_jobs_footer().unwrap().contains("qwen4-standard"));
}

/// In fullscreen, transcript search does not open over an install screen
/// that `/model install ID` opened with no `/model` under it, so Esc and
/// Ctrl+C still reach the screen (env-robustness 4.5).
#[test]
fn search_does_not_open_over_an_install_screen() {
    let search = key(
        KeyCode::Char('f'),
        KeyModifiers::CONTROL | KeyModifiers::SHIFT,
    );
    let ctrl_c = key(KeyCode::Char('c'), KeyModifiers::CONTROL);
    let (actions, mut messages) = mpsc::channel(16);
    let mut app = managed_panel(CatalogModelState::NotDownloaded);
    app.fullscreen = true;
    app.command("/model install qwen4-standard", &actions);
    assert!(app.models.modal.is_none());
    app.key(search, &actions);
    assert!(app.search.is_none());
    assert!(screen(&app, 110).contains(" Install model"));
    // Esc answers the confirmation, which closes it.
    press(&mut app, KeyCode::Esc, &actions);
    assert!(app.search.is_none());
    assert!(app.install_rows(110, 40).is_none());
    // With the screen gone, the same key opens search.
    app.key(search, &actions);
    assert!(app.search.is_some());
    app.key(search, &actions);
    assert!(app.search.is_none());

    // A running job's progress: Stop asks before it ends, and Ctrl+C keeps
    // the job in the background.
    let mut app = managed_panel(CatalogModelState::Partial("12.3 GB".into()));
    app.fullscreen = true;
    update(
        &mut app,
        ModelJobsUpdate::Jobs(vec![job(ModelJobId::new(), ModelJobPhase::Downloading)]),
        &actions,
    );
    app.command("/model install qwen4-standard", &actions);
    assert!(app.models.modal.is_none());
    sent(&mut messages);
    app.key(search, &actions);
    assert!(app.search.is_none());
    choose_stop(&mut app, &actions);
    assert!(app.search.is_none());
    assert!(screen(&app, 110).contains(" Stop download?"));
    app.key(search, &actions);
    assert!(app.search.is_none());
    assert!(!app.key(ctrl_c, &actions));
    assert!(app.search.is_none());
    assert!(app.install_rows(110, 40).is_none());
    assert_eq!(
        app.status,
        "qwen4-standard keeps installing in the Quip service; the footer shows it."
    );
    assert!(
        !sent(&mut messages)
            .jobs
            .iter()
            .any(|job| matches!(job, ModelJobs::Cancel(_))),
        "nothing stops the job"
    );
}

/// The footer names the running job: its percentage and ETA while it
/// downloads, then its verification, or that it checks or waits.
#[test]
fn the_footer_names_the_running_job() {
    let mut app = managed_panel(CatalogModelState::NotDownloaded);
    let (actions, _messages) = mpsc::channel(16);
    let id = ModelJobId::new();
    let mut no_eta = job(id, ModelJobPhase::Downloading);
    no_eta.progress.eta_seconds = None;
    for (jobs, footer) in [
        (
            vec![job(id, ModelJobPhase::Downloading)],
            Some("models: qwen4-standard 19% · 9m"),
        ),
        (vec![no_eta], Some("models: qwen4-standard 19%")),
        (
            vec![job(id, ModelJobPhase::Verifying)],
            Some("models: qwen4-standard verifying 50%"),
        ),
        (
            vec![job(id, ModelJobPhase::Checking)],
            Some("models: qwen4-standard checking"),
        ),
        (
            vec![job(id, ModelJobPhase::Queued)],
            Some("models: qwen4-standard queued"),
        ),
        (
            vec![job(id, ModelJobPhase::Paused)],
            Some("models: qwen4-standard paused 19%"),
        ),
        (vec![job(id, ModelJobPhase::Installed)], None),
        (vec![job(id, ModelJobPhase::Unknown)], None),
        (Vec::new(), None),
    ] {
        update(&mut app, ModelJobsUpdate::Jobs(jobs.clone()), &actions);
        assert_eq!(app.model_jobs_footer().as_deref(), footer, "{jobs:?}");
    }
    // A job that downloads goes before one that waits.
    let other = ModelJob {
        model: "qwen4-abliterated".into(),
        ..job(ModelJobId::new(), ModelJobPhase::Queued)
    };
    update(
        &mut app,
        ModelJobsUpdate::Jobs(vec![other, job(id, ModelJobPhase::Downloading)]),
        &actions,
    );
    assert_eq!(
        app.model_jobs_footer().as_deref(),
        Some("models: qwen4-standard 19% · 9m")
    );
    // A job that waits goes before one that is paused.
    let waiting = ModelJob {
        model: "qwen4-abliterated".into(),
        ..job(ModelJobId::new(), ModelJobPhase::Queued)
    };
    update(
        &mut app,
        ModelJobsUpdate::Jobs(vec![job(id, ModelJobPhase::Paused), waiting]),
        &actions,
    );
    assert_eq!(
        app.model_jobs_footer().as_deref(),
        Some("models: qwen4-abliterated queued")
    );
    assert_eq!(short_duration(42), "42s");
    assert_eq!(short_duration(3_900), human_duration(3_900));
}

/// Rows an install does not change keep `/model`'s earlier Enter: an
/// earlier install's copy, which setup reuses, and a model Quip could not
/// check because its settings do not read.
#[test]
fn rows_an_install_does_not_change_keep_their_earlier_enter() {
    let (actions, mut messages) = mpsc::channel(16);
    let mut app = managed_panel(CatalogModelState::NotDownloaded);
    app.set_model_catalog(Some(curated_with(
        CatalogModelState::EarlierInstall,
        ModelSwitch::Setup,
    )));
    app.command("/model qwen4-standard", &actions);
    press(&mut app, KeyCode::Enter, &actions);
    assert!(app.install_rows(110, 40).is_none());
    assert_eq!(
        sent(&mut messages).copied,
        ["quip setup --model qwen4-standard"]
    );
    // One copy runs at a time, as a selection's does: the next waits for
    // the clipboard's answer.
    app.update(Update::Copied(Ok(crate::terminal::Delivery::Clipboard)));

    app.set_model_catalog(Some(curated_with(
        CatalogModelState::NotDownloaded,
        ModelSwitch::UnreadableSettings {
            reason: "settings.toml is invalid".into(),
            doctor: "quip doctor".into(),
        },
    )));
    app.command("/model qwen4-standard", &actions);
    press(&mut app, KeyCode::Enter, &actions);
    assert!(app.install_rows(110, 40).is_none());
    assert_eq!(sent(&mut messages).copied, ["quip doctor"]);
}

/// A job kept in the background that ends leaves a notice with how it
/// ended and what to do next, and `/model` shows a failure on the row,
/// where Enter opens its result and Try again installs again. A job
/// already finished when this terminal first reads the jobs says nothing.
#[test]
fn a_job_that_ends_in_the_background_says_how() {
    let (mut app, actions, mut messages, id) = installing(ModelJobPhase::Downloading);
    choose_stop(&mut app, &actions);
    press(&mut app, KeyCode::Down, &actions);
    press(&mut app, KeyCode::Enter, &actions);
    assert!(app.install_rows(110, 40).is_none() && app.models.modal.is_none());
    let before = notices(&mut app).len();
    update(
        &mut app,
        ModelJobsUpdate::Jobs(vec![job(id, ModelJobPhase::Failed)]),
        &actions,
    );
    assert_eq!(app.model_jobs_footer(), None);
    assert!(app.status.is_empty(), "{}", app.status);
    let shown = flat(&notices(&mut app)[before..].join("\n"));
    assert!(
        shown.contains(
            "qwen4-standard did not install: The disk holding /Users/fixture/.quip/models filled \
             up while Qwen4 35B A3B Standard (8-bit) downloaded (1.2 GB free). Free space there, \
             then /model install qwen4-standard tries again; the files already downloaded are \
             kept."
        ),
        "{shown}"
    );
    // Said once.
    let count = notices(&mut app).len();
    update(
        &mut app,
        ModelJobsUpdate::Jobs(vec![job(id, ModelJobPhase::Failed)]),
        &actions,
    );
    assert_eq!(notices(&mut app).len(), count);

    // `/model` shows the failure on the row, and Enter its result.
    app.command("/model", &actions);
    press(&mut app, KeyCode::Down, &actions);
    press(&mut app, KeyCode::Down, &actions);
    let (rows, _) = app.model_rows(110, 40).unwrap();
    let text = rows
        .iter()
        .map(ToString::to_string)
        .collect::<Vec<_>>()
        .join("\n");
    assert!(text.contains("install failed"), "{text}");
    assert!(
        flat(&text).contains("Enter shows what to do next."),
        "{text}"
    );
    assert_eq!(
        rows.last().unwrap().to_string(),
        " ↑↓ navigate · enter show result · escape cancel"
    );
    sent(&mut messages);
    press(&mut app, KeyCode::Enter, &actions);
    let text = screen(&app, 110);
    assert!(text.contains(" Install failed"), "{text}");
    assert_rows(&text, &[" ▸ Try again", "", "   Done"]);
    press(&mut app, KeyCode::Enter, &actions);
    assert_retry(&sent(&mut messages).jobs, id);

    // `/model install ID` asks to install, so it opens the confirmation.
    let mut app = managed_panel(CatalogModelState::Partial("12.3 GB".into()));
    update(
        &mut app,
        ModelJobsUpdate::Jobs(vec![job(ModelJobId::new(), ModelJobPhase::NeedsTerminal)]),
        &actions,
    );
    // A job that had ended before this terminal saw it leaves no notice.
    assert!(
        !flat(&notices(&mut app).join("\n")).contains("did not install"),
        "{:?}",
        notices(&mut app)
    );
    app.command("/model install qwen4-standard", &actions);
    assert!(screen(&app, 110).contains(" Install model"));
}

/// A job started elsewhere that ends says how, with the next step this
/// terminal offers: Hugging Face's failure names `/model install` and the
/// download in another terminal, an install how to use the model, a stop
/// what is kept. The notice shows above `/model` too.
#[test]
fn a_job_started_elsewhere_that_ends_says_what_to_do() {
    let mut app = managed_panel(CatalogModelState::Partial("12.3 GB".into()));
    let (actions, _messages) = mpsc::channel(16);
    let id = ModelJobId::new();
    let mut installed = job(id, ModelJobPhase::Installed);
    installed.next_step = Some(
        "To use it for all agents, choose it in /settings on the Model row; the Quip service \
         restarts to load it."
            .into(),
    );
    for (ended, expected) in [
        (
            job(id, ModelJobPhase::NeedsTerminal),
            "qwen4-standard did not install: Hugging Face did not answer (connection timed out). \
             The Quip service downloads models from Hugging Face only. /model install \
             qwen4-standard asks the service again, or run `quip model download qwen4-standard` \
             in another terminal; if Hugging Face fails there too, it can continue from the \
             Pirate Face mirror after a privacy notice, when that fallback is on.",
        ),
        (
            installed,
            "Qwen4 35B A3B Standard (8-bit) is installed in \
             /Users/fixture/.quip/models/qwen4-standard. To use it for all agents, choose it in \
             /settings on the Model row; the Quip service restarts to load it.",
        ),
        (
            job(id, ModelJobPhase::Cancelled),
            "The install of qwen4-standard stopped: Cancelled. 12.3 GB of Qwen4 35B A3B Standard \
             (8-bit) is kept in /Users/fixture/.quip/models/qwen4-standard. /model install \
             qwen4-standard continues from the files already downloaded.",
        ),
    ] {
        update(
            &mut app,
            ModelJobsUpdate::Jobs(vec![job(id, ModelJobPhase::Downloading)]),
            &actions,
        );
        update(&mut app, ModelJobsUpdate::Jobs(vec![ended]), &actions);
        let shown = flat(&notices(&mut app).join("\n"));
        assert!(shown.contains(expected), "{shown}");
    }

    // Under `/model` too.
    app.command("/model", &actions);
    update(
        &mut app,
        ModelJobsUpdate::Jobs(vec![job(id, ModelJobPhase::Downloading)]),
        &actions,
    );
    let before = notices(&mut app).len();
    update(
        &mut app,
        ModelJobsUpdate::Jobs(vec![job(id, ModelJobPhase::Failed)]),
        &actions,
    );
    assert!(app.models.modal.is_some());
    assert!(
        flat(&notices(&mut app)[before..].join("\n"))
            .contains("qwen4-standard did not install: The disk holding"),
        "{:?}",
        notices(&mut app)
    );
}

fn inventory_reads(
    app: &mut App,
    actions: &mpsc::Sender<Action>,
    messages: &mut mpsc::Receiver<Action>,
) -> usize {
    app.send_install_requests(actions);
    let mut reads = 0;
    while let Ok(action) = messages.try_recv() {
        if let Action::ReadChatModels(id) = action {
            assert_eq!(id, app.session.as_ref().unwrap().id);
            reads += 1;
        }
    }
    reads
}

#[test]
fn a_hidden_install_can_finish_in_the_first_reply() {
    for (phase, expected) in [
        (ModelJobPhase::Installed, "is installed in"),
        (ModelJobPhase::Failed, "Free space there"),
        (ModelJobPhase::NeedsTerminal, "quip model download"),
        (
            ModelJobPhase::Cancelled,
            "The install of qwen4-standard stopped",
        ),
    ] {
        for keep_panel in [true, false] {
            let (mut app, actions, mut messages) = on_available(CatalogModelState::NotDownloaded);
            press(&mut app, KeyCode::Enter, &actions);
            press(&mut app, KeyCode::Enter, &actions);
            if keep_panel {
                press(&mut app, KeyCode::Esc, &actions);
            } else {
                assert!(!app.key(key(KeyCode::Char('c'), KeyModifiers::CONTROL), &actions));
            }
            sent(&mut messages);
            let (_tx, rx) = tokio::sync::oneshot::channel();
            app.models.catalog.reading = Some(rx);
            let command = install_command(&app);
            if !keep_panel && phase == ModelJobPhase::Installed {
                // A second /model install is still reading the previous catalog.
                app.models.installs.pending_open = Some("qwen4-standard".into());
            }
            if !keep_panel && phase == ModelJobPhase::Cancelled {
                app.status = "Waiting for another command.".into();
            }
            let result = job(ModelJobId::new(), phase);
            let receipt = || ModelJobsUpdate::InstallJob(command, Box::new(result.clone()));
            update(&mut app, receipt(), &actions);
            assert_eq!(app.models.modal.is_some(), keep_panel);
            assert!(app.models.installs.screen.is_none());
            assert_eq!(app.model_jobs_footer(), None);
            let shown = notices(&mut app);
            assert!(flat(&shown.join(" ")).contains(expected), "{shown:?}");
            if keep_panel || phase == ModelJobPhase::Installed {
                assert!(app.models.catalog.refresh);
            }
            if !keep_panel && phase == ModelJobPhase::Cancelled {
                assert_eq!(app.status, "Waiting for another command.");
            } else if !keep_panel {
                assert!(app.status.is_empty(), "{}", app.status);
            }
            assert_eq!(
                inventory_reads(&mut app, &actions, &mut messages),
                usize::from(phase == ModelJobPhase::Installed)
            );
            update(&mut app, receipt(), &actions);
            update(&mut app, ModelJobsUpdate::Jobs(vec![result]), &actions);
            assert_eq!(notices(&mut app), shown);
            assert_eq!(inventory_reads(&mut app, &actions, &mut messages), 0);
        }
    }
}

#[test]
fn a_job_list_cannot_answer_a_hidden_install_or_duplicate_its_notice() {
    for saw_running in [false, true] {
        let (mut app, actions, mut messages) = on_available(CatalogModelState::NotDownloaded);
        press(&mut app, KeyCode::Enter, &actions);
        press(&mut app, KeyCode::Enter, &actions);
        press(&mut app, KeyCode::Esc, &actions);
        sent(&mut messages);
        let command = install_command(&app);
        let id = ModelJobId::new();
        let result = job(id, ModelJobPhase::Installed);
        update(
            &mut app,
            ModelJobsUpdate::InstallJob(
                CommandId::new(),
                Box::new(job(ModelJobId::new(), ModelJobPhase::Failed)),
            ),
            &actions,
        );
        assert!(!flat(&notices(&mut app).join(" ")).contains("did not install"));
        if saw_running {
            update(
                &mut app,
                ModelJobsUpdate::Jobs(vec![job(id, ModelJobPhase::Downloading)]),
                &actions,
            );
        }
        update(
            &mut app,
            ModelJobsUpdate::Jobs(vec![result.clone()]),
            &actions,
        );
        assert_eq!(install_command(&app), command);
        assert_eq!(
            flat(&notices(&mut app).join(" ")).contains("is installed in"),
            saw_running
        );
        assert_eq!(inventory_reads(&mut app, &actions, &mut messages), 1);
        update(
            &mut app,
            ModelJobsUpdate::InstallJob(command, Box::new(result)),
            &actions,
        );
        assert_eq!(app.model_jobs_footer(), None);
        assert_eq!(
            flat(&notices(&mut app).join(" "))
                .matches("is installed in")
                .count(),
            1
        );
        assert_eq!(inventory_reads(&mut app, &actions, &mut messages), 0);
    }
}

/// Keep in background before the service answered says the install waits
/// for it, and the footer does; the job it gets shows in the footer, and a
/// refusal or an older service leaves a notice, since no screen shows it.
#[test]
fn keep_in_background_before_the_service_answers_waits_for_it() {
    let (mut app, actions, mut messages) = on_available(CatalogModelState::NotDownloaded);
    press(&mut app, KeyCode::Enter, &actions);
    press(&mut app, KeyCode::Enter, &actions);
    sent(&mut messages);
    choose_stop(&mut app, &actions);
    let text = screen(&app, 110);
    assert!(text.contains(" Stop install?"), "{text}");
    assert!(
        flat(&text).contains(
            "Yes withdraws the request to install Qwen4 35B A3B Standard (8-bit). If a download has started, \
             Quip stops it only if the service confirms this request started it."
        ),
        "{text}"
    );
    press(&mut app, KeyCode::Down, &actions);
    press(&mut app, KeyCode::Enter, &actions);
    assert!(app.install_rows(110, 40).is_none() && app.models.modal.is_none());
    assert_eq!(
        app.status,
        "qwen4-standard installs once the Quip service answers; the footer shows it."
    );
    assert!(app.status.chars().count() <= 80);
    assert_eq!(
        app.model_jobs_footer().as_deref(),
        Some("models: qwen4-standard waits for the service")
    );
    // Nothing is forgotten: the install still goes when the service is back.
    assert!(
        !sent(&mut messages)
            .jobs
            .iter()
            .any(|job| matches!(job, ModelJobs::Forget(_)))
    );
    let before = notices(&mut app).len();
    let command_id = install_command(&app);
    update(
        &mut app,
        ModelJobsUpdate::InstallFailed {
            command_id,
            reason:
                "The Quip service did not come back. Check /model for the qwen4-standard install."
                    .into(),
        },
        &actions,
    );
    assert_eq!(app.model_jobs_footer(), None);
    assert!(app.status.is_empty(), "{}", app.status);
    assert!(flat(&notices(&mut app)[before..].join("\n")).contains(
        "The Quip service did not come back. Check /model for the qwen4-standard install."
    ));

    // The job the service answers with shows in the footer.
    let (mut app, actions, _messages) = on_available(CatalogModelState::NotDownloaded);
    press(&mut app, KeyCode::Enter, &actions);
    press(&mut app, KeyCode::Enter, &actions);
    choose_stop(&mut app, &actions);
    press(&mut app, KeyCode::Down, &actions);
    press(&mut app, KeyCode::Enter, &actions);
    let command_id = install_command(&app);
    update(
        &mut app,
        ModelJobsUpdate::InstallJob(
            command_id,
            Box::new(job(ModelJobId::new(), ModelJobPhase::Queued)),
        ),
        &actions,
    );
    assert_eq!(
        app.model_jobs_footer().as_deref(),
        Some("models: qwen4-standard queued")
    );

    // An older service will not start it, and says so.
    let (mut app, actions, _messages) = on_available(CatalogModelState::NotDownloaded);
    press(&mut app, KeyCode::Enter, &actions);
    press(&mut app, KeyCode::Enter, &actions);
    choose_stop(&mut app, &actions);
    press(&mut app, KeyCode::Down, &actions);
    press(&mut app, KeyCode::Enter, &actions);
    let command_id = install_command(&app);
    update(
        &mut app,
        ModelJobsUpdate::Older {
            state: older_service_note(),
            rejected: vec![command_id],
        },
        &actions,
    );
    assert_eq!(app.model_jobs_footer(), None);
    assert!(flat(&notices(&mut app).join("\n")).contains(
        "qwen4-standard did not install. This Quip service is older than model installs;"
    ));
}

/// Ctrl+C on the progress screen, or its stop question, keeps the job in
/// the background without stopping it, so a second Ctrl+C quits Quip and
/// leaves the job to the service.
#[test]
fn ctrl_c_keeps_the_job_and_a_second_one_quits() {
    let ctrl_c = key(KeyCode::Char('c'), KeyModifiers::CONTROL);
    let (mut app, actions, mut messages, _) = installing(ModelJobPhase::Downloading);
    sent(&mut messages);
    assert!(!app.key(ctrl_c, &actions));
    assert!(app.install_rows(110, 40).is_none() && app.models.modal.is_none());
    assert_eq!(
        app.status,
        "qwen4-standard keeps installing in the Quip service; the footer shows it."
    );
    assert!(app.key(ctrl_c, &actions), "a second Ctrl+C quits");
    assert!(
        !sent(&mut messages)
            .jobs
            .iter()
            .any(|job| matches!(job, ModelJobs::Cancel(_))),
        "nothing stops the job"
    );

    let (mut app, actions, _messages, _) = installing(ModelJobPhase::Downloading);
    choose_stop(&mut app, &actions);
    assert!(screen(&app, 110).contains(" Stop download?"));
    assert!(!app.key(ctrl_c, &actions));
    assert!(app.install_rows(110, 40).is_none());
}

/// A stop that failed because the service was away says so until the
/// service answers again; one it refused stays until the next try.
#[test]
fn a_stop_that_failed_while_away_clears_when_the_service_answers() {
    let away = "The Quip service is away. The install will continue when it returns. \
                To stop it then, choose Stop and confirm with Yes.";
    let (mut app, actions, _messages, id) = installing(ModelJobPhase::Downloading);
    choose_stop(&mut app, &actions);
    press(&mut app, KeyCode::Up, &actions);
    press(&mut app, KeyCode::Enter, &actions);
    let failed = || ModelJobsUpdate::CancelFailed {
        job: id,
        reason: away.into(),
        away: true,
    };
    update(&mut app, failed(), &actions);
    assert!(flat(&screen(&app, 140)).contains(away));
    update(&mut app, ModelJobsUpdate::Away(None), &actions);
    assert!(!flat(&screen(&app, 140)).contains(away));

    update(&mut app, failed(), &actions);
    update(
        &mut app,
        ModelJobsUpdate::Jobs(vec![job(id, ModelJobPhase::Downloading)]),
        &actions,
    );
    assert!(!flat(&screen(&app, 140)).contains(away));
}

/// A job that ends under the stop question shows its result with Done
/// highlighted, so the Enter meant for the question starts nothing.
#[test]
fn a_job_that_ends_under_the_stop_question_starts_on_done() {
    let (mut app, actions, mut messages, id) = installing(ModelJobPhase::Downloading);
    choose_stop(&mut app, &actions);
    press(&mut app, KeyCode::Down, &actions);
    press(&mut app, KeyCode::Down, &actions);
    update(
        &mut app,
        ModelJobsUpdate::Jobs(vec![job(id, ModelJobPhase::Failed)]),
        &actions,
    );
    let text = screen(&app, 110);
    assert!(text.contains(" Install failed"), "{text}");
    assert_rows(&text, &["   Try again", "", " ▸ Done"]);
    sent(&mut messages);
    press(&mut app, KeyCode::Enter, &actions);
    assert!(app.install_rows(110, 40).is_none());
    assert!(
        !sent(&mut messages)
            .jobs
            .iter()
            .any(|job| matches!(job, ModelJobs::Install(..)))
    );
}

/// The title and the stop question name what the job does: it waits in
/// the queue, checks, downloads or verifies.
#[test]
fn the_screens_name_what_the_job_does() {
    for (phase, title, stop, yes) in [
        (
            ModelJobPhase::Queued,
            " Installing model",
            " Stop install?",
            "Yes takes Qwen4 35B A3B Standard (8-bit) out of the queue.",
        ),
        (
            ModelJobPhase::Checking,
            " Installing model",
            " Stop install?",
            "Yes stops installing Qwen4 35B A3B Standard (8-bit).",
        ),
        (
            ModelJobPhase::Verifying,
            " Verifying model",
            " Stop verifying?",
            "Yes stops verifying Qwen4 35B A3B Standard (8-bit).",
        ),
    ] {
        let (mut app, actions, _messages, _) = installing(phase);
        let text = screen(&app, 110);
        assert!(text.contains(title), "{phase:?}: {text}");
        choose_stop(&mut app, &actions);
        let text = screen(&app, 110);
        assert!(text.contains(stop), "{phase:?}: {text}");
        assert!(flat(&text).contains(yes), "{phase:?}: {text}");
    }
}

/// While the service is away the footer drops the stale ETA and says so.
#[test]
fn the_footer_says_when_the_service_is_away() {
    let mut app = managed_panel(CatalogModelState::NotDownloaded);
    let (actions, _messages) = mpsc::channel(16);
    let id = ModelJobId::new();
    update(
        &mut app,
        ModelJobsUpdate::Jobs(vec![job(id, ModelJobPhase::Downloading)]),
        &actions,
    );
    update(
        &mut app,
        ModelJobsUpdate::Away(Some(
            "The Quip service is restarting; the download continues when it is back.".into(),
        )),
        &actions,
    );
    assert_eq!(
        app.model_jobs_footer().as_deref(),
        Some("models: qwen4-standard 19% · service away")
    );
    update(&mut app, ModelJobsUpdate::Away(None), &actions);
    assert_eq!(
        app.model_jobs_footer().as_deref(),
        Some("models: qwen4-standard 19% · 9m")
    );
}

/// In fullscreen an install screen keeps the mouse from the editor and the
/// transcript behind it, as the other dock modals do: a click, a drag or a
/// right click on it moves no cursor and selects or copies nothing, and the
/// screen still takes the keys.
#[test]
fn the_mouse_on_an_install_screen_leaves_the_editor_alone() {
    use crate::app::tests::{redraw, screen as drawn, wheel};
    use crossterm::event::{MouseButton, MouseEventKind};
    use ratatui::{Terminal, backend::TestBackend};

    let (mut app, actions, mut messages, _) = installing(ModelJobPhase::Downloading);
    sent(&mut messages);
    app.fullscreen = true;
    app.editor.set_text("keep this draft").unwrap();
    let cursor = app.editor.cursor();
    let mut terminal = Terminal::new(TestBackend::new(110, 40)).unwrap();
    redraw(&mut app, &mut terminal);
    let rows = drawn(&terminal);
    let title = rows
        .iter()
        .position(|row| row.contains("Downloading model"))
        .unwrap_or_else(|| panic!("no progress screen: {rows:#?}")) as u16;
    for kind in [
        MouseEventKind::Down(MouseButton::Left),
        MouseEventKind::Drag(MouseButton::Left),
        MouseEventKind::Up(MouseButton::Left),
        MouseEventKind::Down(MouseButton::Right),
    ] {
        app.event(wheel(kind, 4, title + 1), &actions);
        redraw(&mut app, &mut terminal);
    }
    assert_eq!(app.editor.text(), "keep this draft");
    assert_eq!(app.editor.cursor(), cursor);
    assert_eq!(app.editor.selection(), None);
    assert!(app.selection.bounds().is_none());
    assert_eq!(sent(&mut messages), Sent::default());
    assert!(screen(&app, 110).contains("Downloading model"));
    choose_stop(&mut app, &actions);
    assert!(screen(&app, 110).contains(" Stop download?"));
}

/// A job paused elsewhere keeps its progress screen, titled "Install
/// paused", with Resume, which asks the service to queue it again, and
/// Done, which leaves it paused; the screen follows it once it runs.
#[test]
fn a_paused_job_shows_its_state_and_resumes_on_request() {
    let (mut app, actions, mut messages, id) = installing(ModelJobPhase::Downloading);
    update(
        &mut app,
        ModelJobsUpdate::Jobs(vec![job(id, ModelJobPhase::Paused)]),
        &actions,
    );
    let text = screen(&app, 110);
    assert_rows(
        &text,
        &[
            " Install paused",
            "",
            " Paused. 12.3 GB of Qwen4 35B A3B Standard (8-bit) is kept in \
             /Users/fixture/.quip/models/qwen4-standard.",
        ],
    );
    assert!(
        text.contains(" 12.3 GB of 62.1 GB\n"),
        "no rate or ETA: {text}"
    );
    assert!(
        flat(&text).contains(
            "Resume puts the install back in the queue, to continue from the files already \
             downloaded; Done leaves it paused."
        ),
        "{text}"
    );
    assert_rows(&text, &[" ▸ Done", "", "   Stop", "", "   Resume"]);
    assert!(
        text.ends_with(" ↑↓ navigate  enter select  esc close\n"),
        "{text:?}"
    );
    sent(&mut messages);

    press(&mut app, KeyCode::Up, &actions);
    press(&mut app, KeyCode::Enter, &actions);
    assert_eq!(sent(&mut messages).jobs, vec![ModelJobs::Resume(id)]);
    assert!(
        screen(&app, 110).contains(" Asking the Quip service to resume the install."),
        "{}",
        screen(&app, 110)
    );
    // A second Enter while the service has not answered sends nothing.
    press(&mut app, KeyCode::Enter, &actions);
    assert_eq!(sent(&mut messages), Sent::default());

    // A service that cannot resume says so on the screen.
    update(
        &mut app,
        ModelJobsUpdate::ResumeFailed {
            job: id,
            reason: crate::network::older_pause_note(),
            away: false,
        },
        &actions,
    );
    let text = screen(&app, 110);
    assert!(
        flat(&text).contains("This Quip service is older than pausing model installs"),
        "{text}"
    );
    assert!(text.contains(" ▸ Resume"), "{text}");

    // Resumed: the screen follows the job again.
    press(&mut app, KeyCode::Enter, &actions);
    assert_eq!(sent(&mut messages).jobs, vec![ModelJobs::Resume(id)]);
    update(
        &mut app,
        ModelJobsUpdate::Job(Box::new(job(id, ModelJobPhase::Queued))),
        &actions,
    );
    let text = screen(&app, 110);
    assert!(text.contains(" Installing model"), "{text}");
    assert!(!text.contains("Resume"), "{text}");
    assert!(!text.contains("older than pausing"), "{text}");
    assert!(
        text.ends_with(" ↑↓ navigate  enter select  esc close\n"),
        "{text:?}"
    );
}

/// A resume the service answers with the job still paused, as when another
/// terminal paused it again at once, says so, and Resume asks again.
#[test]
fn a_resume_answered_with_the_job_still_paused_can_be_asked_again() {
    let (mut app, actions, mut messages, id) = installing(ModelJobPhase::Paused);
    press(&mut app, KeyCode::Up, &actions);
    press(&mut app, KeyCode::Enter, &actions);
    assert_eq!(sent(&mut messages).jobs, vec![ModelJobs::Resume(id)]);
    update(
        &mut app,
        ModelJobsUpdate::Job(Box::new(job(id, ModelJobPhase::Paused))),
        &actions,
    );
    update(
        &mut app,
        ModelJobsUpdate::Jobs(vec![job(id, ModelJobPhase::Paused)]),
        &actions,
    );
    let text = screen(&app, 110);
    assert!(!text.contains("Asking the Quip service"), "{text}");
    assert!(
        flat(&text).contains("The install is still paused; Resume tries again."),
        "{text}"
    );
    assert_rows(&text, &["   Done", "", "   Stop", "", " ▸ Resume"]);

    press(&mut app, KeyCode::Enter, &actions);
    assert_eq!(sent(&mut messages).jobs, vec![ModelJobs::Resume(id)]);
    let text = screen(&app, 110);
    assert!(
        text.contains(" Asking the Quip service to resume the install."),
        "{text}"
    );
    assert!(!text.contains("still paused"), "{text}");
    // Resumed this time: the screen follows the job again.
    update(
        &mut app,
        ModelJobsUpdate::Job(Box::new(job(id, ModelJobPhase::Queued))),
        &actions,
    );
    let text = screen(&app, 110);
    assert!(text.contains(" Installing model"), "{text}");
    assert!(!text.contains("Resume"), "{text}");
    assert!(!text.contains("still paused"), "{text}");
}

/// Done and Ctrl+C leave a paused job paused, which the footer and the
/// job's `/model` row show; Stop and Yes end it.
#[test]
fn a_paused_job_stays_paused_until_resumed_or_stopped() {
    let (mut app, actions, mut messages, id) = installing(ModelJobPhase::Paused);
    press(&mut app, KeyCode::Enter, &actions);
    assert!(
        app.install_rows(110, 40).is_none(),
        "Done closes the screen"
    );
    assert!(app.models.modal.is_some());
    assert!(
        panel_text(&app, 110).contains("paused 19%"),
        "{}",
        panel_text(&app, 110)
    );
    assert!(
        flat(&panel_text(&app, 110)).contains(
            "Paused. 12.3 GB of Qwen4 35B A3B Standard (8-bit) is kept in \
             /Users/fixture/.quip/models/qwen4-standard. Enter shows it, with Resume to continue \
             the install."
        ),
        "{}",
        panel_text(&app, 110)
    );
    // Enter on the row opens the paused screen again.
    press(&mut app, KeyCode::Enter, &actions);
    assert!(screen(&app, 110).contains(" Install paused"));
    app.key(key(KeyCode::Char('c'), KeyModifiers::CONTROL), &actions);
    assert!(app.install_rows(110, 40).is_none());
    assert_eq!(
        app.status,
        "qwen4-standard stays paused; the footer shows it."
    );
    assert_eq!(
        app.model_jobs_footer().as_deref(),
        Some("models: qwen4-standard paused 19%")
    );
    sent(&mut messages);

    // Choosing Stop and then Yes ends the paused job.
    app.command("/model install qwen4-standard", &actions);
    assert!(screen(&app, 110).contains(" Install paused"));
    choose_stop(&mut app, &actions);
    let text = screen(&app, 110);
    assert!(text.contains(" Stop install?"), "{text}");
    assert!(
        flat(&text).contains(
            "Yes ends the paused install of Qwen4 35B A3B Standard (8-bit). The files downloaded \
             so far are kept, and installing it again continues from them. No goes back, and \
             Keep in background closes this screen; the install stays paused, as the footer \
             shows."
        ),
        "{text}"
    );
    sent(&mut messages);
    press(&mut app, KeyCode::Up, &actions);
    press(&mut app, KeyCode::Enter, &actions);
    assert_eq!(sent(&mut messages).jobs, vec![ModelJobs::Cancel(id)]);
    assert!(
        screen(&app, 110).contains(" Stopping the install;"),
        "{}",
        screen(&app, 110)
    );
    assert!(!screen(&app, 110).contains("Resume"));
}

#[test]
fn late_install_confirmation_never_takes_keys_from_a_newer_dialog() {
    for command in ["/rename", "/import saved.jsonl", "/delete"] {
        let mut app = managed_panel(CatalogModelState::NotDownloaded);
        let (actions, mut messages) = mpsc::channel(16);
        let (tx, rx) = tokio::sync::oneshot::channel();
        let catalog = app.models.catalog.latest.take().unwrap();
        app.models.catalog.reading = Some(rx);
        app.command("/model install qwen4-standard", &actions);
        assert!(app.models.installs.pending_open.is_some());
        app.command(command, &actions);
        assert!(app.dialog_open(), "{command}");
        assert!(tx.send(catalog).is_ok());
        assert!(app.poll_model_catalog());
        assert!(app.models.installs.screen.is_none(), "{command}");
        assert!(app.models.installs.pending_open.is_none());
        press(&mut app, KeyCode::Esc, &actions);
        assert!(!app.dialog_open(), "{command}");
        assert!(sent(&mut messages).jobs.is_empty());
    }
}

#[test]
fn a_buffered_submit_for_a_paste_cannot_confirm_a_late_install() {
    use crate::app::attachments::Pasted;
    use crossterm::event::Event;

    let mut app = managed_panel(CatalogModelState::NotDownloaded);
    let (actions, mut messages) = mpsc::channel(16);
    let (tx, rx) = tokio::sync::oneshot::channel();
    let catalog = app.models.catalog.latest.take().unwrap();
    app.models.catalog.reading = Some(rx);
    app.command("/model install qwen4-standard", &actions);
    assert!(app.models.installs.pending_open.is_some());
    app.attachments.reading = true;
    app.event(
        Event::Key(key(KeyCode::Enter, KeyModifiers::NONE)),
        &actions,
    );
    assert!(tx.send(catalog).is_ok());
    assert!(app.poll_model_catalog());
    assert!(app.models.installs.screen.is_none());
    assert!(app.models.installs.pending_open.is_none());
    let session = app.session.as_ref().unwrap().id;
    assert!(app.finish_paste(session, Pasted::Text("/rename".into())));
    app.attachments.reading = false;
    let enter = app.attachments.next_event().unwrap();
    app.event(enter, &actions);
    assert!(app.rename_dialog.is_some());
    assert!(sent(&mut messages).jobs.is_empty());
}
