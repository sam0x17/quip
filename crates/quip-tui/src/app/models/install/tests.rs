use super::*;
use crate::{
    app::{
        models::tests::{
            FIXTURE_BYTES, catalog_model, curated_with, flat, managed_panel, notices, older_service,
        },
        tests::{key, panel_text},
    },
    network::Update,
    settings::{CatalogModelState, CuratedModels, ModelCatalog, ModelSwitch},
};
use quip_types::{ModelFailureKind, ModelJobFailure, ModelJobId, ModelJobProgress};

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
        ModelJobPhase::Cancelled | ModelJobPhase::Failed | ModelJobPhase::NeedsTerminal => {
            (12_300_000_000, 0, 0, None)
        }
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
    assert!(panel_text(&app, 110).contains("→   qwen4-standard"));
    (app, actions, messages)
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
    update(
        &mut app,
        ModelJobsUpdate::Job(Box::new(job(id, phase))),
        &actions,
    );
    (app, actions, messages, id)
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
        " ▸ Install",
        "   Back",
        " ↑↓ navigate  enter select  esc close",
    ] {
        assert!(
            text.lines().any(|line| line.trim_end() == row),
            "missing {row:?} in\n{text}"
        );
    }
    assert!(
        !text.contains("License") && !text.contains("Quantization"),
        "{text}"
    );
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
    assert!(panel_text(&app, 110).contains("→   qwen4-standard"));
    press(&mut app, KeyCode::Enter, &actions);
    press(&mut app, KeyCode::Esc, &actions);
    assert!(app.install_rows(110, 40).is_none());
    assert!(app.models.modal.is_some());
    assert_eq!(sent(&mut messages), Sent::default());

    // Install sends the request and shows that it waits for the service.
    press(&mut app, KeyCode::Enter, &actions);
    press(&mut app, KeyCode::Enter, &actions);
    let jobs = sent(&mut messages).jobs;
    let [ModelJobs::Install(request), ModelJobs::Watch(true)] = jobs.as_slice() else {
        panic!("{jobs:?}");
    };
    assert_eq!(request.model, "qwen4-standard");
    let text = screen(&app, 110);
    assert!(text.contains(" Downloading model"), "{text}");
    assert!(
        text.contains(" Asking the Quip service to install Qwen4 35B A3B Standard (8-bit)."),
        "{text}"
    );
    assert!(text.ends_with(" esc stop\n"), "{text:?}");
}

/// The confirmation names the disk space a download lacks, the license
/// when the catalog has one, and on Linux the one quantization offered; a
/// model whose files are all here needs no download.
#[test]
fn the_confirmation_says_what_the_install_takes() {
    let mut standard = catalog_model("qwen4-standard", NAME, CatalogModelState::NotDownloaded);
    standard.install.free_bytes = Some(30_000_000_000);
    standard.install.license = Some("Apache-2.0".into());
    standard.install.quantization = Some("Q3_K_M".into());
    let mut app = managed_panel(CatalogModelState::NotDownloaded);
    app.set_model_catalog(Some(ModelCatalog::Managed(CuratedModels {
        models: vec![standard],
        switch: ModelSwitch::Setup,
    })));
    let (actions, _messages) = mpsc::channel(16);
    app.command("/model install qwen4-standard", &actions);
    let text = screen(&app, 110);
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
    assert!(text.ends_with(" esc stop\n"), "{text:?}");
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
        " ▸ Use for all agents",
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
            "Use for all agents opens /settings on the Model row with it selected. Saving there \
             switches every agent to it and restarts the Quip service to load it."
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

/// Use for all agents opens `/settings` on the Model row with the model
/// selected; its save switches every agent and restarts the service.
#[tokio::test]
async fn use_for_all_agents_opens_settings_on_the_model() {
    let (mut app, actions, _messages, id) = installing(ModelJobPhase::Downloading);
    update(
        &mut app,
        ModelJobsUpdate::Jobs(vec![job(id, ModelJobPhase::Installed)]),
        &actions,
    );
    app.paths =
        Some(quip_runtime::RuntimePaths::new("/quip-test/state", "/quip-test/config").unwrap());
    app.settings_source = Some(crate::app::settings::managed_source());
    press(&mut app, KeyCode::Enter, &actions);
    assert!(app.install_rows(110, 40).is_none());
    assert!(app.models.modal.is_none());
    let modal = app.settings.as_mut().expect("/settings opens");
    let (rows, _) = modal.rows(100, 40, Default::default(), Default::default());
    let text: Vec<_> = rows.iter().map(ToString::to_string).collect();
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
    press(&mut app, KeyCode::Enter, &actions);
    assert!(app.install_rows(110, 40).is_some());
    assert_eq!(app.status, "Global settings are unavailable.");
}

/// The model the settings already run offers Measure capacity, which
/// opens the probe's plan; without a managed engine the result copies the
/// setup command instead.
#[test]
fn the_result_offers_what_applies_to_the_model() {
    let mut standard = catalog_model("qwen4-standard", NAME, CatalogModelState::NotDownloaded);
    standard.install.configured = true;
    let mut app = managed_panel(CatalogModelState::NotDownloaded);
    app.set_model_catalog(Some(ModelCatalog::Managed(CuratedModels {
        models: vec![standard],
        switch: ModelSwitch::SettingsDownloads,
    })));
    let (actions, mut messages) = mpsc::channel(16);
    app.command("/model install qwen4-standard", &actions);
    press(&mut app, KeyCode::Enter, &actions);
    let id = ModelJobId::new();
    update(
        &mut app,
        ModelJobsUpdate::Job(Box::new(job(id, ModelJobPhase::Installed))),
        &actions,
    );
    let text = screen(&app, 110);
    assert_rows(&text, &[" ▸ Measure capacity", "", "   Done"]);
    assert!(!text.contains("Use for all agents"), "{text}");
    assert!(
        flat(&text).contains("The saved settings already run it for every agent."),
        "{text}"
    );
    sent(&mut messages);
    press(&mut app, KeyCode::Enter, &actions);
    assert!(app.install_rows(110, 40).is_none());
    assert!(app.models.modal.is_none());

    let mut app = managed_panel(CatalogModelState::NotDownloaded);
    app.set_model_catalog(Some(curated_with(
        CatalogModelState::NotDownloaded,
        ModelSwitch::Setup,
    )));
    app.command("/model install qwen4-standard", &actions);
    press(&mut app, KeyCode::Enter, &actions);
    update(
        &mut app,
        ModelJobsUpdate::Job(Box::new(job(id, ModelJobPhase::Installed))),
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

/// Esc asks before it stops: No and Esc go back, Yes stops the job and
/// keeps its files, and Keep in background closes the screen while the job
/// runs on in the footer and in `/model`.
#[test]
fn esc_asks_before_it_stops_the_download() {
    let (mut app, actions, mut messages, id) = installing(ModelJobPhase::Downloading);
    press(&mut app, KeyCode::Esc, &actions);
    let text = screen(&app, 110);
    for row in [
        " Stop download?",
        " ▸ Yes",
        "   No",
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
            "Qwen4 35B A3B Standard (8-bit) stops downloading. The files downloaded so far are \
             kept, and installing it again continues from them."
        ),
        "{text}"
    );
    press(&mut app, KeyCode::Esc, &actions);
    assert!(screen(&app, 110).contains(" Downloading model"));
    press(&mut app, KeyCode::Esc, &actions);
    press(&mut app, KeyCode::Down, &actions);
    press(&mut app, KeyCode::Enter, &actions);
    assert!(screen(&app, 110).contains(" Downloading model"));
    assert_eq!(sent(&mut messages), Sent::default());

    // Yes stops it; the screen says so until the service answers.
    press(&mut app, KeyCode::Esc, &actions);
    press(&mut app, KeyCode::Enter, &actions);
    assert_eq!(sent(&mut messages).jobs, [ModelJobs::Cancel(id)]);
    let text = screen(&app, 110);
    assert!(
        text.contains(" Stopping the download; the files downloaded so far are kept."),
        "{text}"
    );
    // A stop that did not reach the service says why.
    update(
        &mut app,
        ModelJobsUpdate::CancelFailed(
            "The download did not stop: model job was not found. Esc and Yes try again.".into(),
        ),
        &actions,
    );
    let text = screen(&app, 110);
    assert!(!text.contains("Stopping the download"), "{text}");
    assert!(
        text.contains(" The download did not stop: model job was not found."),
        "{text}"
    );
    press(&mut app, KeyCode::Esc, &actions);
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
    press(&mut app, KeyCode::Esc, &actions);
    press(&mut app, KeyCode::Down, &actions);
    press(&mut app, KeyCode::Down, &actions);
    press(&mut app, KeyCode::Enter, &actions);
    assert!(app.install_rows(110, 40).is_none());
    assert!(app.models.modal.is_none());
    assert_eq!(
        app.status,
        "Qwen4 35B A3B Standard (8-bit) keeps downloading in the Quip service; /model shows its \
         progress."
    );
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
    assert!(text.contains("→   qwen4-standard"), "{text}");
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

/// A job another client stops shows its result; a failure says why and
/// offers to try again, and Hugging Face's failure offers the download in
/// a terminal, with the command copied.
#[test]
fn a_job_that_ends_shows_why_and_what_to_do() {
    let (mut app, actions, mut messages, id) = installing(ModelJobPhase::Downloading);
    update(
        &mut app,
        ModelJobsUpdate::Jobs(vec![job(id, ModelJobPhase::Cancelled)]),
        &actions,
    );
    let text = screen(&app, 110);
    assert!(text.contains(" Download stopped"), "{text}");
    assert!(
        text.contains(" Install again continues from the files already downloaded."),
        "{text}"
    );
    assert_rows(&text, &[" ▸ Install again", "", "   Done"]);
    sent(&mut messages);
    press(&mut app, KeyCode::Enter, &actions);
    let jobs = sent(&mut messages).jobs;
    assert!(
        matches!(
            jobs.as_slice(),
            [ModelJobs::Install(request), ModelJobs::Watch(true)] if request.model == "qwen4-standard"
        ),
        "{jobs:?}"
    );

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
             Standard (8-bit) downloaded (1.2 GB free). Free space there and run quip model \
             install qwen4-standard again; the files already downloaded are kept."
        ),
        "{text}"
    );
    assert_rows(&text, &[" ▸ Try again", "", "   Done"]);
    sent(&mut messages);

    // A failure installing again would not change offers only Done.
    let mut failed = job(id, ModelJobPhase::Failed);
    failed.failure.as_mut().unwrap().resumable = false;
    update(&mut app, ModelJobsUpdate::Jobs(vec![failed]), &actions);
    assert!(screen(&app, 110).contains(" ▸ Done"));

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
            "Download in this terminal copies `quip model download qwen4-standard`, which \
             downloads it in a terminal instead and can continue from the Pirate Face mirror \
             after a privacy notice. The files already downloaded are kept."
        ),
        "{text}"
    );
    assert_rows(&text, &[" ▸ Download in this terminal", "", "   Done"]);
    sent(&mut messages);
    press(&mut app, KeyCode::Enter, &actions);
    assert!(app.install_rows(110, 40).is_none());
    assert!(app.models.modal.is_none());
    assert_eq!(
        sent(&mut messages).copied,
        ["quip model download qwen4-standard"]
    );
    assert!(flat(&notices(&mut app).join("\n")).contains(
        "Run `quip model download qwen4-standard` in a terminal to download Qwen4 35B A3B \
             Standard (8-bit) there."
    ));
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

    let reason = "The Quip service did not come back, so nothing installs qwen4-standard. Start \
                  it with quip start and install the model again, or run quip model download \
                  qwen4-standard in a terminal to download it there.";
    update(
        &mut app,
        ModelJobsUpdate::InstallFailed(reason.into()),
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
    let ModelJobs::Install(request) = &jobs[0] else {
        panic!("{jobs:?}");
    };
    press(&mut app, KeyCode::Esc, &actions);
    press(&mut app, KeyCode::Enter, &actions);
    assert!(app.install_rows(110, 40).is_none());
    assert_eq!(
        sent(&mut messages).jobs,
        [
            ModelJobs::Forget(request.command_id),
            ModelJobs::Watch(false)
        ]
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
    update(
        &mut app,
        ModelJobsUpdate::Older {
            state: quip_types::models::older_service_state(Some("qwen4-standard")),
            requested: true,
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
             quip restart, or quip model download qwen4-standard to download in this terminal."
        ),
        "{shown}"
    );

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
