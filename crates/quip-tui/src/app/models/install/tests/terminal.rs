use super::*;
use crate::{
    app::{
        frame_trace::Frames,
        models::tests::{curated, installed_state},
        tests::{chat_model_update, drawn_screen},
    },
    settings::{DownloadFailure, DownloadFuture, SaveControl, Snapshot, Source, TerminalDownload},
};
use quip_runtime::RuntimePaths;
use std::{
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::sync::{oneshot, watch};

type Outcome = Result<PathBuf, DownloadFailure>;

struct Host {
    result: Mutex<Option<oneshot::Receiver<Outcome>>>,
    started: Mutex<Option<oneshot::Sender<SaveControl>>>,
}

impl Source for Host {
    fn open(&self, _: &RuntimePaths) -> Result<Snapshot, String> {
        panic!("a terminal download cannot edit settings")
    }

    fn terminal_download(&self) -> Option<&dyn TerminalDownload> {
        Some(self)
    }

    fn model_catalog(&self, _: &RuntimePaths) -> Option<ModelCatalog> {
        Some(curated(CatalogModelState::Installed))
    }
}

impl TerminalDownload for Host {
    fn download(
        &self,
        _: &RuntimePaths,
        model: &str,
        destination: &Path,
        control: SaveControl,
    ) -> DownloadFuture {
        assert_eq!(model, "qwen4-standard");
        assert_eq!(
            destination,
            Path::new("/Users/fixture/.quip/models/qwen4-standard")
        );
        let result = self.result.lock().unwrap().take().unwrap();
        assert!(
            self.started
                .lock()
                .unwrap()
                .take()
                .unwrap()
                .send(control)
                .is_ok()
        );
        Box::pin(async move { result.await.unwrap() })
    }
}

pub(in crate::app) fn enable_download(
    app: &mut App,
) -> (oneshot::Receiver<SaveControl>, oneshot::Sender<Outcome>) {
    let (started, rx) = oneshot::channel();
    let (tx, result) = oneshot::channel();
    app.paths = Some(RuntimePaths::new("/quip-test/state", "/quip-test/config").unwrap());
    app.settings_source = Some(Arc::new(Host {
        result: Mutex::new(Some(result)),
        started: Mutex::new(Some(started)),
    }));
    (rx, tx)
}

async fn finish(app: &mut App) {
    tokio::time::timeout(Duration::from_secs(2), async {
        while app.downloading_in_terminal() || app.model_catalog_reading() {
            app.poll_terminal_download();
            app.poll_model_catalog();
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn only_an_explicit_request_starts_a_terminal_download() {
    let (mut app, actions, mut messages, _) = installing(ModelJobPhase::NeedsTerminal);
    let (mut started, _finish) = enable_download(&mut app);
    let text = screen(&app, 80);
    assert!(
        flat(&text).contains("A privacy notice and five-second countdown"),
        "{text}"
    );
    assert_rows(
        &text,
        &[
            " ▸ Try again",
            "",
            "   Download in this terminal",
            "",
            "   Copy download command",
            "",
            "   Done",
        ],
    );
    press(&mut app, KeyCode::Down, &actions);
    press(&mut app, KeyCode::Esc, &actions);
    assert!(!app.downloading_in_terminal());
    assert!(matches!(
        started.try_recv(),
        Err(oneshot::error::TryRecvError::Empty)
    ));
    assert!(
        !sent(&mut messages)
            .jobs
            .iter()
            .any(|job| matches!(job, ModelJobs::Install(..)))
    );

    let (mut app, _, _, _) = installing(ModelJobPhase::Failed);
    let _channels = enable_download(&mut app);
    assert!(!screen(&app, 100).contains("Download in this terminal"));
}

#[test]
fn the_picker_ignores_jobs_in_a_different_store() {
    for phase in [ModelJobPhase::Downloading, ModelJobPhase::NeedsTerminal] {
        let (mut app, actions, _messages) = on_available(CatalogModelState::NotDownloaded);
        let mut other = job(ModelJobId::new(), phase);
        other.destination = Some("/other/models/qwen4-standard".into());
        update(&mut app, ModelJobsUpdate::Jobs(vec![other]), &actions);
        press(&mut app, KeyCode::Enter, &actions);
        assert!(screen(&app, 110).contains(" Install model"));
    }
}

#[tokio::test]
async fn a_late_job_with_a_different_or_missing_destination_cannot_resume() {
    for destination in [Some("/other/models/qwen4-standard".into()), None] {
        let (mut app, actions, mut messages, id) = installing(ModelJobPhase::Downloading);
        let (mut started, _finish) = enable_download(&mut app);
        let mut other = job(id, ModelJobPhase::NeedsTerminal);
        other.destination = destination;
        update(&mut app, ModelJobsUpdate::Jobs(vec![other]), &actions);
        let text = screen(&app, 110);
        assert!(
            flat(&text)
                .contains("Review the location and free space with /model install qwen4-standard."),
            "{text}"
        );
        assert!(!text.contains("Download in this terminal") && !text.contains("Try again"));
        assert!(text.contains(" ▸ Done"));
        press(&mut app, KeyCode::Enter, &actions);
        assert!(matches!(
            started.try_recv(),
            Err(oneshot::error::TryRecvError::Empty)
        ));
        assert!(
            !sent(&mut messages)
                .jobs
                .iter()
                .any(|job| matches!(job, ModelJobs::Install(..)))
        );
    }
}

#[test]
fn changed_or_unknown_destinations_require_a_fresh_disk_review_before_retrying() {
    for phase in [ModelJobPhase::Failed, ModelJobPhase::Cancelled] {
        for moved in [true, false] {
            let (mut app, actions, mut messages, id) = installing(phase);
            let before = screen(&app, 110);
            assert!(
                before.contains(" ▸ Try again") || before.contains(" ▸ Install again"),
                "{before}"
            );
            if moved {
                let ModelCatalog::Managed(mut catalog) = curated(CatalogModelState::NotDownloaded)
                else {
                    unreachable!()
                };
                catalog.models[1].install.destination = Some("/other/models/qwen4-standard".into());
                app.set_model_catalog(Some(ModelCatalog::Managed(catalog)));
            } else {
                let mut latest = job(id, phase);
                latest.destination = None;
                update(&mut app, ModelJobsUpdate::Jobs(vec![latest]), &actions);
            }
            let text = screen(&app, 110);
            assert!(
                flat(&text).contains("Review the location and free space"),
                "{text}"
            );
            assert!(text.contains(" ▸ Done"), "{text}");
            assert!(!text.contains("continues from the files"), "{text}");
            press(&mut app, KeyCode::Enter, &actions);
            assert!(
                !sent(&mut messages)
                    .jobs
                    .iter()
                    .any(|job| matches!(job, ModelJobs::Install(..)))
            );
        }
    }
}

#[tokio::test]
async fn a_catalog_change_invalidates_a_highlighted_terminal_download() {
    let (mut app, actions, mut messages, _) = installing(ModelJobPhase::NeedsTerminal);
    let (mut started, _finish) = enable_download(&mut app);
    screen(&app, 110);
    press(&mut app, KeyCode::Down, &actions);
    assert!(screen(&app, 110).contains(" ▸ Download in this terminal"));
    let ModelCatalog::Managed(mut catalog) = curated(CatalogModelState::NotDownloaded) else {
        unreachable!()
    };
    catalog.models[1].install.destination = Some("/other/models/qwen4-standard".into());
    app.set_model_catalog(Some(ModelCatalog::Managed(catalog)));
    // An Enter queued before the redraw must not start the host or the service.
    press(&mut app, KeyCode::Enter, &actions);
    assert!(app.models.installs.screen.is_none());
    assert!(matches!(
        started.try_recv(),
        Err(oneshot::error::TryRecvError::Empty)
    ));
    assert!(
        !sent(&mut messages)
            .jobs
            .iter()
            .any(|job| matches!(job, ModelJobs::Install(..)))
    );
}

#[tokio::test]
async fn a_destination_changed_under_lock_requires_a_fresh_review() {
    let (mut app, actions, mut messages, _) = installing(ModelJobPhase::NeedsTerminal);
    let (started, complete) = enable_download(&mut app);
    screen(&app, 110);
    press(&mut app, KeyCode::Down, &actions);
    press(&mut app, KeyCode::Enter, &actions);
    let _control = started.await.unwrap();
    complete
        .send(Err(DownloadFailure::DestinationChanged))
        .unwrap();
    finish(&mut app).await;
    let text = screen(&app, 110);
    assert!(
        flat(&text)
            .contains("Review the location and free space with /model install qwen4-standard."),
        "{text}"
    );
    assert!(!text.contains("Download in this terminal") && !text.contains("Try again"));
    assert!(text.contains(" ▸ Done"));
    press(&mut app, KeyCode::Enter, &actions);
    assert!(app.models.installs.screen.is_none());
    assert!(
        !sent(&mut messages)
            .jobs
            .iter()
            .any(|job| matches!(job, ModelJobs::Install(..)))
    );
}

const COUNTDOWN: &str = "Starting in 5 s. Press Ctrl-C to cancel.";
const PRIVACY: &str = "Hugging Face refused access to this model (HTTP 403), so Quip is downloading Qwen4 35B A3B Standard (8-bit) (62.1 GB) from the Pirate Face BitTorrent swarm.\n\
     Trackers, DHT nodes and peers in the swarm can see your IP address and which model you are downloading.\n\
     Quip checks every file against its own pinned SHA-256 before installing it, and stops sharing each torrent as soon as all of its files are verified.\n\
     To turn this fallback off: quip settings set pirate_face_fallback false";

fn draw(app: &mut App, actions: &mpsc::Sender<Action>, width: u16, height: u16) -> String {
    let mut text = String::new();
    app.draw_tick(actions, &mut Frames::new(None), true, |app, _, _| {
        text = drawn_screen(app, width, height);
        Ok(())
    })
    .unwrap();
    text
}

#[tokio::test]
async fn only_a_successful_frame_showing_the_full_notice_starts_the_countdown() {
    let (mut app, actions, _messages, _) = installing(ModelJobPhase::NeedsTerminal);
    let (started, _complete) = enable_download(&mut app);
    screen(&app, 110);
    press(&mut app, KeyCode::Down, &actions);
    press(&mut app, KeyCode::Enter, &actions);
    let control = started.await.unwrap();
    control.transfer("Downloading", 35, String::new());
    control.notice("Looking up the model.");
    let (ack, mut shown) = watch::channel(false);
    control.privacy_notice(PRIVACY, COUNTDOWN.into(), ack);

    use crossterm::event::Event;
    app.event(Event::FocusLost, &actions);
    draw(&mut app, &actions, 80, 24);
    assert!(!*shown.borrow());
    assert_eq!(app.event(Event::FocusGained, &actions), (false, true));
    assert!(!*shown.borrow());
    draw(&mut app, &actions, 80, 24);
    assert!(*shown.borrow());
    app.event(Event::FocusLost, &actions);
    assert!(!*shown.borrow());
    assert_eq!(app.event(Event::FocusGained, &actions), (false, true));
    let small = draw(&mut app, &actions, 80, 10);
    assert!(
        small.contains("Enlarge the terminal") && small.contains("escape/ctrl+c cancel"),
        "{small}"
    );
    assert!(!small.contains(COUNTDOWN));
    assert!(!*shown.borrow());
    // Eight notice rows, title, bar and hint fit. A countdown needs one more row.
    draw(&mut app, &actions, 80, 16);
    assert!(!*shown.borrow());
    // More than enough rows, but the cancel hint would be cut off.
    draw(&mut app, &actions, 19, 80);
    assert!(!*shown.borrow());
    let debug = app.composed_lines(80, 24);
    assert!(
        debug
            .iter()
            .any(|row| row.to_string().contains("IP address"))
    );
    assert!(!*shown.borrow());

    // An empty draw cannot reuse the complete debug layout.
    app.draw_tick(&actions, &mut Frames::new(None), true, |_, _, _| Ok(()))
        .unwrap();
    assert!(!*shown.borrow());

    // A successful write can leave the notice partly in scrollback.
    let mut inline = |visible: Option<usize>| {
        app.draw_tick(
            &actions,
            &mut Frames::new(None),
            true,
            |app, frames, dirty| {
                frames.draw_inline(
                    app,
                    ratatui::layout::Size::new(80, 24),
                    dirty,
                    |rows, _, _| {
                        assert!(!*shown.borrow());
                        visible
                            .map(|n: usize| n.min(rows.len()))
                            .ok_or_else(|| crate::TuiError::Message("write failed".into()))
                    },
                )
            },
        )
    };
    assert!(inline(None).is_err());
    assert!(!*shown.borrow());
    inline(Some(5)).unwrap();
    assert!(!*shown.borrow());
    inline(Some(23)).unwrap();
    assert!(*shown.borrow());

    app.event(crossterm::event::Event::Resize(80, 10), &actions);
    assert!(!*shown.borrow());
    draw(&mut app, &actions, 80, 10);
    assert!(!*shown.borrow());
    let full = draw(&mut app, &actions, 80, 24);
    assert!(flat(&full).contains(&flat(PRIVACY)), "{full}");
    assert!(
        full.contains(COUNTDOWN) && full.contains("escape/ctrl+c cancel"),
        "{full}"
    );
    assert!(*shown.borrow_and_update());
    draw(&mut app, &actions, 80, 24);
    assert!(
        !shown.has_changed().unwrap(),
        "redraws must not restart the clock"
    );
    draw(&mut app, &actions, 80, 10);
    assert!(!*shown.borrow());
}

#[tokio::test]
async fn escape_and_interrupt_cancel_while_waiting_for_a_larger_terminal() {
    for cancel in [
        key(KeyCode::Esc, KeyModifiers::NONE),
        key(KeyCode::Char('c'), KeyModifiers::CONTROL),
    ] {
        let (mut app, actions, _messages, _) = installing(ModelJobPhase::NeedsTerminal);
        let (started, complete) = enable_download(&mut app);
        screen(&app, 110);
        press(&mut app, KeyCode::Down, &actions);
        press(&mut app, KeyCode::Enter, &actions);
        let control = started.await.unwrap();
        let (ack, shown) = watch::channel(false);
        control.privacy_notice(PRIVACY, COUNTDOWN.into(), ack);
        draw(&mut app, &actions, 80, 10);
        assert!(!app.key(cancel, &actions));
        assert!(control.cancellation().is_cancelled());
        assert!(shown.has_changed().is_err());
        assert!(!*shown.borrow());
        complete
            .send(Err(DownloadFailure::Failed("interrupted".into())))
            .unwrap();
        finish(&mut app).await;
    }
}

#[tokio::test]
async fn escape_and_interrupt_wait_for_the_terminal_transfer_to_stop() {
    for cancel in [
        key(KeyCode::Esc, KeyModifiers::NONE),
        key(KeyCode::Char('c'), KeyModifiers::CONTROL),
    ] {
        let (mut app, actions, mut messages, id) = installing(ModelJobPhase::NeedsTerminal);
        let (started, complete) = enable_download(&mut app);
        screen(&app, 110);
        press(&mut app, KeyCode::Down, &actions);
        press(&mut app, KeyCode::Enter, &actions);
        let control = started.await.unwrap();
        assert!(app.downloading_in_terminal());
        control.transfer("Downloading", 35, "12 MB".into());
        control.notice("Looking up the model.");
        let (ack, shown) = watch::channel(false);
        control.privacy_notice("BitTorrent peers can see your IP address.\nTo turn this fallback off: quip settings set pirate_face_fallback false", COUNTDOWN.into(), ack);
        assert!(app.poll_terminal_download());
        assert!(screen(&app, 80).contains("BitTorrent peers"));
        assert!(!*shown.borrow());
        draw(&mut app, &actions, 80, 24);
        assert!(*shown.borrow());
        control.detail("Starting in 4 s. Press Ctrl-C to cancel.".into());
        assert!(app.poll_terminal_download());
        assert!(!app.poll_terminal_download());
        let text = screen(&app, 80);
        for item in [
            "35%",
            "BitTorrent peers",
            "pirate_face_fallback false",
            "Starting in 4 s.",
            "escape/ctrl+c cancel",
        ] {
            assert!(text.contains(item), "{item} in {text}");
        }
        update(
            &mut app,
            ModelJobsUpdate::Jobs(vec![job(id, ModelJobPhase::NeedsTerminal)]),
            &actions,
        );
        assert!(!app.key(cancel, &actions));
        assert!(!app.key(cancel, &actions));
        assert!(control.cancellation().is_cancelled());
        assert!(screen(&app, 80).contains("Cancelling"));
        press(&mut app, KeyCode::Enter, &actions);
        assert!(app.downloading_in_terminal());
        complete
            .send(Err(DownloadFailure::Failed("interrupted".into())))
            .unwrap();
        finish(&mut app).await;
        let text = screen(&app, 110);
        assert!(
            text.contains("Terminal download cancelled. Partial files are kept.")
                && text.contains(" ▸ Done"),
            "{text}"
        );
        assert!(
            !sent(&mut messages)
                .jobs
                .iter()
                .any(|job| matches!(job, ModelJobs::Install(..) | ModelJobs::Cancel(_)))
        );
    }
}

#[tokio::test]
async fn a_verified_result_refreshes_inventory_without_rewriting_the_service_job() {
    let (mut app, actions, mut messages, id) = installing(ModelJobPhase::NeedsTerminal);
    let (started, complete) = enable_download(&mut app);
    screen(&app, 110);
    press(&mut app, KeyCode::Down, &actions);
    press(&mut app, KeyCode::Enter, &actions);
    let _control = started.await.unwrap();
    sent(&mut messages);
    complete
        .send(Ok("/Users/fixture/.quip/models/qwen4-standard".into()))
        .unwrap();
    tokio::time::timeout(Duration::from_secs(2), async {
        while app.downloading_in_terminal() {
            app.poll_terminal_download();
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    assert!(screen(&app, 110).contains(" ▸ Done"));
    finish(&mut app).await;
    app.send_install_requests(&actions);
    let state = installed_state(&app);
    assert!(
        matches!(messages.try_recv(), Ok(Action::ReadChatModels(session)) if session == state.session_id)
    );
    assert!(messages.try_recv().is_err());
    let verified = screen(&app, 110);
    assert!(
        verified.contains("Switch this chat") && verified.contains(" ▸ Done"),
        "{verified}"
    );
    chat_model_update(&mut app, &state, None);
    update(
        &mut app,
        ModelJobsUpdate::Jobs(vec![job(id, ModelJobPhase::NeedsTerminal)]),
        &actions,
    );
    let text = screen(&app, 110);
    assert!(
        text.contains(" Model installed")
            && text.contains("   Switch this chat")
            && text.contains(" ▸ Done"),
        "{text}"
    );
    assert!(!text.contains("Try again") && !text.contains("Install failed"));
    assert_eq!(
        app.models.installs.jobs[0].phase,
        ModelJobPhase::NeedsTerminal
    );
    sent(&mut messages);
    press(&mut app, KeyCode::Enter, &actions);
    assert!(app.models.installs.screen.is_none() && app.settings.is_none());
    assert!(messages.try_recv().is_err());
}

#[tokio::test]
async fn closing_the_app_cancels_an_unfinished_terminal_transfer() {
    let (mut app, actions, _messages, _) = installing(ModelJobPhase::NeedsTerminal);
    let (started, complete) = enable_download(&mut app);
    screen(&app, 110);
    press(&mut app, KeyCode::Down, &actions);
    press(&mut app, KeyCode::Enter, &actions);
    let control = started.await.unwrap();
    drop(app);
    assert!(control.cancellation().is_cancelled());
    complete
        .send(Err(DownloadFailure::Failed("interrupted".into())))
        .unwrap();
}

#[tokio::test]
async fn a_newer_install_retires_the_open_results_retry_without_a_completion_notice() {
    for phase in [ModelJobPhase::NeedsTerminal, ModelJobPhase::Failed] {
        let (mut app, actions, mut messages, id) = installing(phase);
        let (mut started, _finish) = enable_download(&mut app);
        let old = job(id, phase);
        let mut verified = job(ModelJobId::new(), ModelJobPhase::Installed);
        verified.created_at = old.created_at + 1;
        let _ = screen(&app, 110);
        let _ = notices(&mut app);
        update(
            &mut app,
            ModelJobsUpdate::Jobs(vec![verified, old]),
            &actions,
        );
        assert!(notices(&mut app).is_empty());
        let text = screen(&app, 110);
        assert!(
            text.contains("A newer install replaced this result"),
            "{text}"
        );
        assert!(
            !text.contains("Try again") && !text.contains("Download in this terminal"),
            "{text}"
        );
        press(&mut app, KeyCode::Enter, &actions);
        assert!(!app.downloading_in_terminal());
        assert!(matches!(
            started.try_recv(),
            Err(oneshot::error::TryRecvError::Empty)
        ));
        assert!(
            !sent(&mut messages)
                .jobs
                .iter()
                .any(|job| matches!(job, ModelJobs::Install(..)))
        );
    }
}

#[tokio::test]
async fn stale_progress_keys_cannot_launch_a_terminal_download() {
    let (mut app, actions, mut messages, id) = installing(ModelJobPhase::Downloading);
    let (mut started, _finish) = enable_download(&mut app);
    assert!(screen(&app, 110).contains(" ▸ Done"));
    update(
        &mut app,
        ModelJobsUpdate::Jobs(vec![job(id, ModelJobPhase::NeedsTerminal)]),
        &actions,
    );
    sent(&mut messages);
    press(&mut app, KeyCode::Down, &actions);
    press(&mut app, KeyCode::Enter, &actions);
    assert!(app.models.installs.screen.is_none());
    assert!(started.try_recv().is_err());
    assert!(
        !sent(&mut messages)
            .jobs
            .iter()
            .any(|job| matches!(job, ModelJobs::Install(..)))
    );
}
